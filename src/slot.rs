//! Build slots: a checkout at a fixed path and the target directory only it
//! uses.
//!
//! A slot is an ordinary git repository whose objects come from the source
//! repository through `objects/info/alternates`, so checking out a snapshot
//! copies nothing but the files that differ from the slot's previous
//! checkout. Cargo then sees ordinary edits, and the slot's path, and with it
//! every fingerprint in its target, never changes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::cargo::Compilation;
use crate::git;
use crate::log::log;
use crate::snapshot::Revision;

/// What a slot keeps on disk that its checkout and target do not tell: the
/// worktree it last built for, what its builds of each compilation used, and
/// the compiled units its target holds. A daemon reads it back when it
/// starts.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct SlotRecord {
    pub(crate) worktree: Option<PathBuf>,
    /// Latest runs, least recently run first; execution order survives
    /// tied or adjusted wall-clock timestamps.
    #[serde(default)]
    pub(crate) compilations: Vec<CompilationRun>,
    /// When a build last used each compiled unit, by [`unit_key`].
    #[serde(default)]
    pub(crate) units: BTreeMap<String, LastUse>,
    /// The test binaries that passed in it, as later runs may skip them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) passed: Vec<crate::passed::PassedBinary>,
}

/// When a build last used a compiled unit: when that build ended, in seconds
/// since the Unix epoch, and how many of the units it used Cargo reported
/// after this one. Cargo reports a unit after every unit it depends on, so
/// among the units one build used last, those with fewer after them go
/// first: removing a unit makes everything depending on it compile again,
/// so it outlasts them.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub(crate) struct LastUse {
    pub(crate) at: u64,
    pub(crate) after: u32,
}

/// The compiled units, by [`unit_key`], that a slot's latest build of
/// `compilation` used, `at` seconds since the Unix epoch. Unit keys name the
/// same unit in every slot of a repository, so this is what the compilation
/// needs wherever it runs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct CompilationRun {
    pub(crate) compilation: Compilation,
    pub(crate) at: u64,
    pub(crate) units: BTreeSet<String>,
    /// The wall time of the latest successful build, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) build_ms: Option<u64>,
    /// Largest measured peak for this compilation, its processes summed,
    /// in bytes. Execution filters must not erase a broader run's peak.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) peak_memory: Option<u64>,
    /// Largest sampled test-phase peak at the recorded test concurrency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) test_memory: Option<crate::protocol::TestMemory>,
    /// What the latest build of it measured alone added to the slot's
    /// target, and the target's size after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) disk: Option<DiskUse>,
}

/// What one build added to its slot's target, in bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct DiskUse {
    pub(crate) added: u64,
}

/// A slot directory a daemon left behind.
#[derive(Debug)]
pub(crate) struct ExistingSlot {
    pub(crate) repository: PathBuf,
    pub(crate) index: usize,
    pub(crate) directory: SlotDirectory,
}

/// The slot directories under `home` whose repository is known: each
/// project directory names its repository in a `repository` file.
pub(crate) fn existing_slots(home: &Path) -> Result<Vec<ExistingSlot>, String> {
    let slots = home.join("slots");
    if !slots.exists() {
        return Ok(Vec::new());
    }
    let mut existing = Vec::new();
    for project in read_directory(&slots)? {
        let children = read_directory(&project)?;
        let numbered = children
            .into_iter()
            .filter_map(|slot| {
                let index = slot.file_name()?.to_str()?.parse::<usize>().ok()?;
                Some((slot, index))
            })
            .collect::<Vec<_>>();
        if numbered.is_empty() {
            continue;
        }
        let repository = std::fs::read(project.join("repository")).map_err(|error| {
            format!(
                "{}: cannot restore slots without their repository identity: {error}",
                project.display()
            )
        })?;
        #[cfg(unix)]
        let repository = {
            use std::os::unix::ffi::OsStringExt as _;
            PathBuf::from(std::ffi::OsString::from_vec(repository))
        };
        #[cfg(windows)]
        let repository = PathBuf::from(String::from_utf8(repository).map_err(|_| {
            format!(
                "{}: a repository identity is a path in UTF-8",
                project.display()
            )
        })?);
        if !repository.is_absolute()
            || project.file_name() != Some(std::ffi::OsStr::new(&project_name(&repository)))
        {
            return Err(format!(
                "{}: invalid repository identity or slot directory; refusing to retarget its artifacts",
                project.join("repository").display()
            ));
        }
        for (slot, index) in numbered {
            existing.push(ExistingSlot {
                repository: repository.clone(),
                index,
                directory: SlotDirectory(slot),
            });
        }
    }
    existing.sort_by(|a, b| (&a.repository, a.index).cmp(&(&b.repository, b.index)));
    Ok(existing)
}

/// The directory of slot `index` of `repository` under `home`.
#[derive(Clone, Debug)]
pub(crate) struct SlotDirectory(PathBuf);

impl SlotDirectory {
    pub(crate) fn new(home: &Path, repository: &Path, index: usize) -> Self {
        Self(
            home.join("slots")
                .join(project_name(repository))
                .join(index.to_string()),
        )
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// The slot's checkout.
    pub(crate) fn source(&self) -> PathBuf {
        self.0.join("src")
    }

    /// The slot's Cargo target directory.
    pub(crate) fn target(&self) -> PathBuf {
        self.0.join("target")
    }

    /// What the slot keeps for runs into kept target `name`.
    pub(crate) fn kept(&self, name: &str) -> KeptTarget {
        KeptTarget(self.target().join(kept_unit(name)))
    }

    /// The tree the slot's checkout holds.
    pub(crate) fn tree(&self) -> Result<Revision, String> {
        let mut command = git::command(&self.source());
        command.args(["rev-parse", "HEAD^{tree}"]);
        git::run(command).map(|tree| Revision::of_tree(&tree))
    }

    /// The slot's record; empty when it has none.
    pub(crate) fn read_record(&self) -> Result<SlotRecord, String> {
        let path = self.0.join("record.json");
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(SlotRecord::default()),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    /// Replaces the slot's record, never leaving a partly written one.
    pub(crate) fn write_record(&self, record: &SlotRecord) -> Result<(), String> {
        let path = self.0.join("record.json");
        let partial = self.0.join("record.json.partial");
        let text = serde_json::to_string(record).expect("records serialize");
        std::fs::create_dir_all(&self.0)
            .and_then(|()| std::fs::write(&partial, text))
            .and_then(|()| std::fs::rename(&partial, &path))
            .map_err(|error| format!("could not write {}: {error}", path.display()))
    }

    /// Makes the checkout hold exactly `revision`, as [`check_out`] does,
    /// once the slot is claimed for `repository`.
    pub(crate) fn materialize(&self, repository: &Path, revision: &Revision) -> Result<(), String> {
        self.claim(repository)?;
        check_out(&self.source(), repository, revision)
    }

    /// Records that the slot belongs to `repository`, as a daemon restoring
    /// slots reads it, before anything is built in it.
    pub(crate) fn claim(&self, repository: &Path) -> Result<(), String> {
        let project = self
            .0
            .parent()
            .expect("a slot lives in a project directory");
        std::fs::create_dir_all(project)
            .map_err(|error| format!("could not create {}: {error}", project.display()))?;
        // The identity is immutable. Each slot stages independently so two
        // first builds cannot race on one partial file. A full disk can only
        // damage an unpublished partial, never the identity already in use.
        write_identity(
            &project.join("repository"),
            &project.join(format!(
                "repository.{}.partial",
                self.0
                    .file_name()
                    .expect("a slot has an index")
                    .to_string_lossy(),
            )),
            repository.as_os_str().as_encoded_bytes(),
        )
    }

    /// What the slot's target holds: everything eviction may remove, with
    /// what removing each frees, and the disk it takes in all. Only call
    /// this while no build runs in the slot.
    pub(crate) fn inventory(&self) -> Result<Inventory, String> {
        let target = self.target();
        if !target.exists() {
            return Ok(Inventory::default());
        }
        let mut items = evictables(&target)?;
        let usage = disk_usage(&target, &items)?;
        for ((item, freeable), bytes) in items.iter_mut().zip(usage.freeable).zip(usage.bytes) {
            item.freeable = freeable;
            item.bytes = bytes;
        }
        Ok(Inventory {
            items,
            total: usage.total,
            shared: usage.shared,
        })
    }
}

/// Makes the git checkout at `source`, whose objects come from
/// `repository`, hold exactly `revision`: files that differ are written,
/// files the tree lacks are removed, and every other file keeps its
/// modification time.
fn check_out(source: &Path, repository: &Path, revision: &Revision) -> Result<(), String> {
    if !source.join(".git").exists() {
        std::fs::create_dir_all(source)
            .map_err(|error| format!("could not create {}: {error}", source.display()))?;
        let mut init = git::command(source);
        init.args(["init", "-q", "--template="]);
        git::run(init)?;
    }
    let alternates = source.join(".git/objects/info/alternates");
    std::fs::create_dir_all(alternates.parent().expect("alternates has a parent"))
        .map_err(|error| format!("could not write {}: {error}", alternates.display()))?;
    write_identity(
        &alternates,
        &alternates.with_extension("partial"),
        format!("{}\n", repository.join("objects").display()).as_bytes(),
    )?;

    let commit = git::snapshot_commit(git::command(source), revision, None)?;
    let mut reset = git::command(source);
    reset.args(["reset", "-q", "--hard", &commit]);
    git::run(reset)?;
    let mut clean = git::command(source);
    clean.args(["clean", "-q", "-ffdx"]);
    git::run(clean)?;
    Ok(())
}

/// The checkout and Cargo target a slot keeps for runs into one kept
/// target, inside the slot's own target, so measurement, disk admission
/// and eviction count them like the rest. The checkout is its own: other
/// trees built in the slot never rewrite its files, so Cargo finds the
/// target as current as the last run into it left it.
pub(crate) struct KeptTarget(PathBuf);

impl KeptTarget {
    /// The checkout runs into it run in.
    pub(crate) fn source(&self) -> PathBuf {
        self.0.join("src")
    }

    /// The Cargo target directory Cargo those runs start builds into.
    pub(crate) fn target(&self) -> PathBuf {
        self.0.join("target")
    }

    /// Makes its checkout hold exactly `revision`, as [`check_out`] does.
    pub(crate) fn materialize(&self, repository: &Path, revision: &Revision) -> Result<(), String> {
        check_out(&self.source(), repository, revision)
    }
}

/// Publishes an immutable identity only after the complete file reaches
/// disk. Existing identities are checked, never rewritten or repaired by a
/// build. Slot ownership excludes another writer of the same partial path.
fn write_identity(path: &Path, partial: &Path, identity: &[u8]) -> Result<(), String> {
    match std::fs::read(path) {
        Ok(existing) if existing == identity => return Ok(()),
        Ok(_) => return Err(format!("{}: repository identity differs", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not read {}: {error}", path.display())),
    }
    let result = (|| {
        let mut file = std::fs::File::create(partial)?;
        file.write_all(identity)?;
        file.sync_all()?;
        std::fs::rename(partial, path)
    })();
    if result.is_err() {
        // This slot owns the unpublished partial, including a failed write.
        if let Err(error) = std::fs::remove_file(partial)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log!("could not remove {}: {error}", partial.display());
        }
    }
    result.map_err(|error| format!("could not publish {}: {error}", path.display()))
}

/// What a slot's target holds: everything eviction may remove, and the disk
/// the target takes in all, every file counted once however many hard links
/// it has. It stays true while no build runs in the slot.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Inventory {
    pub(crate) items: Vec<Evictable>,
    pub(crate) total: u64,
    /// Files whose target links span multiple evictable items.
    pub(crate) shared: Vec<SharedFile>,
}

impl Inventory {
    /// What its kept targets hold: their items' blocks.
    pub(crate) fn kept(&self) -> u64 {
        self.items
            .iter()
            .filter(|item| item.kept())
            .map(|item| item.bytes)
            .sum()
    }

    /// What its incremental caches take in memory.
    pub(crate) fn in_memory(&self) -> u64 {
        self.items
            .iter()
            .map(|item| match item.kind {
                Kind::MemoryCache(bytes) => bytes,
                Kind::Cache | Kind::Unit(_) | Kind::TestFiles => 0,
            })
            .sum()
    }

    /// Forget removed items and update the remaining inventory without
    /// walking the target again. Returns the items and bytes freed on disk;
    /// dropping the last target link also reduces `total` when an external
    /// link keeps the file's blocks allocated.
    pub(crate) fn remove(&mut self, chosen: &[usize]) -> (Vec<Evictable>, u64) {
        let chosen = chosen.iter().copied().collect::<BTreeSet<_>>();
        let mut indices = vec![None; self.items.len()];
        let (mut gone, mut kept) = (Vec::new(), Vec::new());
        let (mut bytes, mut freed) = (0, 0);
        for (index, item) in std::mem::take(&mut self.items).into_iter().enumerate() {
            if chosen.contains(&index) {
                bytes += item.bytes;
                freed += item.freeable;
                gone.push(item);
            } else {
                indices[index] = Some(kept.len());
                kept.push(item);
            }
        }
        assert_eq!(gone.len(), chosen.len(), "only present items are removed");
        self.shared.retain_mut(|file| {
            file.owners = file
                .owners
                .iter()
                .filter_map(|index| indices[*index])
                .collect();
            match file.owners.len() {
                0 => {
                    bytes += file.bytes;
                    if !file.external {
                        freed += file.bytes;
                    }
                    false
                }
                1 => {
                    let item = &mut kept[file.owners[0]];
                    item.bytes += file.bytes;
                    if !file.external {
                        item.freeable += file.bytes;
                    }
                    false
                }
                _ => true,
            }
        });
        self.items = kept;
        self.total = self
            .total
            .checked_sub(bytes)
            .expect("removal is part of the target");
        (gone, freed)
    }

    /// How many crates have their library compiled in more than one variant
    /// in a profile: what builds selecting different features leave behind,
    /// besides crates the lockfile holds in two versions.
    pub(crate) fn duplicated_crates(&self) -> usize {
        let mut variants = BTreeMap::<(&str, &str), usize>::new();
        for item in &self.items {
            let Kind::Unit(key) = &item.kind else {
                continue;
            };
            let (profile, _) = key.rsplit_once('/').expect("a unit key names its profile");
            let library = item.paths.iter().find_map(|path| {
                let in_deps = path
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|parent| parent == "deps");
                let (name, _) = path
                    .file_name()?
                    .to_str()?
                    .strip_prefix("lib")?
                    .strip_suffix(".rlib")?
                    .rsplit_once('-')?;
                in_deps.then_some(name)
            });
            if let Some(name) = library {
                *variants.entry((profile, name)).or_default() += 1;
            }
        }
        variants.values().filter(|count| **count > 1).count()
    }
}

/// Something eviction may remove from a target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Evictable {
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) kind: Kind,
    /// When it was last written: how long ago builds used it, unless they
    /// are known to have used it later.
    pub(crate) written: SystemTime,
    /// What removing it frees for certain: its directories and the files
    /// with no hard link outside it. Object files kept for debug info and
    /// uplifted binaries are such links.
    pub(crate) freeable: u64,
    /// Blocks whose last link inside the target belongs to this item,
    /// including files whose external links prevent freeing their blocks.
    /// Shared files count here only once this is their last target owner.
    pub(crate) bytes: u64,
}

impl Evictable {
    /// Whether it is a kept target, which the disk budget leaves out.
    pub(crate) fn kept(&self) -> bool {
        matches!(&self.kind, Kind::Unit(key) if is_kept_unit(key))
    }
}

/// One file's blocks shared by several evictable items. They leave the
/// target when every owner goes, and are freed unless linked outside it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SharedFile {
    pub(crate) bytes: u64,
    pub(crate) owners: Vec<usize>,
    pub(crate) external: bool,
}

/// What an [`Evictable`] is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    /// One compilation unit's incremental cache: removing it makes the
    /// unit's next compilation start from scratch.
    Cache,
    /// One compilation unit's incremental cache kept in memory, and the
    /// bytes it takes there: no part of the target's disk.
    MemoryCache(u64),
    /// One compiled unit's files, by [`unit_key`]: a build that needs the
    /// unit compiles it again.
    Unit(String),
    /// A directory or file a test left in the target's `tmp` directory
    /// (`CARGO_TARGET_TMPDIR`), whose content tests manage themselves.
    TestFiles,
}

/// Removes `paths`, files or directories with everything under them; one
/// already gone counts as removed.
///
/// # Errors
/// When one cannot be removed; the ones before it are gone.
pub(crate) fn remove(paths: &[PathBuf]) -> Result<(), String> {
    paths.iter().try_for_each(|path| remove_path(path))
}

/// The disk space free for unprivileged use on the volume holding `path`.
///
/// # Errors
/// When the volume cannot be queried.
pub(crate) fn free_disk(path: &Path) -> Result<u64, String> {
    #[cfg(unix)]
    {
        let stat = rustix::fs::statvfs(path)
            .map_err(|error| format!("could not query free disk at {}: {error}", path.display()))?;
        Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        let wide = path
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>();
        let mut free = 0;
        // SAFETY: `wide` is NUL-terminated, `free` is valid for writes, and
        // the other outputs are optional.
        let queried = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &raw mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if queried == 0 {
            return Err(format!(
                "could not query free disk at {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(free)
    }
}

/// The directories of a profile whose entries are named with the hash of the
/// compiled unit they belong to.
pub(crate) const UNIT_DIRECTORIES: [&str; 4] = ["deps", ".fingerprint", "build", "examples"];

/// The key of the compiled unit a file under `target` belongs to: its
/// profile directory and the hash Cargo names all of the unit's files with,
/// as in `debug/deps/libfoo-0123456789abcdef.rlib`,
/// `debug/.fingerprint/foo-0123456789abcdef`,
/// `debug/build/foo-0123456789abcdef/out` and
/// `debug/examples/foo-0123456789abcdef`. None for files outside a unit,
/// such as uplifted binaries.
pub(crate) fn unit_key(target: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(target).ok()?;
    let parts = relative
        .components()
        .map(|part| part.as_os_str().to_str())
        .collect::<Option<Vec<_>>>()?;
    // Cargo's kind directory follows a profile, optionally preceded by a
    // target triple. A custom profile itself may be named `build` or `deps`.
    parts
        .iter()
        .enumerate()
        .skip(1)
        .take(2)
        .find_map(|(at, part)| {
            if !UNIT_DIRECTORIES.contains(part) {
                return None;
            }
            let hash = unit_hash(parts.get(at + 1)?)?;
            Some(format!("{}/{hash}", parts[..at].join("/")))
        })
}

/// The 16-digit hash in a unit's file or directory name: after its last
/// `-`, before any extension.
fn unit_hash(name: &str) -> Option<&str> {
    let stem = name.split('.').next()?;
    let hash = stem.rsplit_once('-')?.1;
    (hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(hash)
}

/// The directory of a target where tests keep files (`CARGO_TARGET_TMPDIR`).
const TEST_FILES: &str = "tmp";

/// The directory of a slot's target holding the Cargo target directories it
/// keeps for runs. No Cargo profile or target triple starts with `.`.
const KEPT: &str = ".kept";

/// The unit key of kept target `name`, which is also its path in the slot's
/// target. It is one unit: a run that needs it and finds it gone builds
/// everything again, and eviction gives it up whole.
pub(crate) fn kept_unit(name: &str) -> String {
    format!("{KEPT}/{name}")
}

/// Whether unit key `key` names a kept target, as [`kept_unit`] makes them.
pub(crate) fn is_kept_unit(key: &str) -> bool {
    key.strip_prefix(KEPT)
        .is_some_and(|name| name.starts_with('/'))
}

/// The profile directories under `target`, for the host and each target
/// triple: `<target>/[<triple>/]<profile>`, each with the target-relative
/// name used in unit keys.
fn real_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

pub(crate) fn profile_directories(target: &Path) -> Result<Vec<(PathBuf, String)>, String> {
    if !real_directory(target) {
        return Err(format!(
            "{} is not a real target directory",
            target.display()
        ));
    }
    let is_profile = |path: &Path| {
        ["deps", ".fingerprint", "incremental"]
            .iter()
            .any(|part| real_directory(&path.join(part)))
    };
    let mut profiles = Vec::new();
    for entry in read_directory(target)? {
        let name = entry
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned);
        let Some(name) = name.filter(|name| name != TEST_FILES && name != KEPT) else {
            continue;
        };
        if real_directory(&entry) && is_profile(&entry) {
            profiles.push((entry, name));
        } else if real_directory(&entry) {
            for profile in read_directory(&entry)? {
                if real_directory(&profile)
                    && is_profile(&profile)
                    && let Some(inner) = profile.file_name().and_then(|inner| inner.to_str())
                {
                    let relative = format!("{name}/{inner}");
                    profiles.push((profile, relative));
                }
            }
        }
    }
    Ok(profiles)
}

/// Everything under `target` eviction may remove; what each frees is
/// filled in later.
fn evictables(target: &Path) -> Result<Vec<Evictable>, String> {
    let modified = |path: &Path| {
        std::fs::symlink_metadata(path)
            .and_then(|metadata| metadata.modified())
            .map_err(|error| format!("{}: {error}", path.display()))
    };
    let mut items = Vec::new();
    for (profile, relative) in profile_directories(target)? {
        let incremental = profile.join("incremental");
        if real_directory(&incremental) {
            // rustc replaces a cache's session directory on every
            // incremental compilation of its unit.
            for path in read_directory(&incremental)? {
                items.push(Evictable {
                    written: modified(&path)?,
                    paths: vec![path],
                    kind: Kind::Cache,
                    freeable: 0,
                    bytes: 0,
                });
            }
        }
        let mut units = BTreeMap::<String, (Vec<PathBuf>, SystemTime)>::new();
        for kind in UNIT_DIRECTORIES {
            let directory = profile.join(kind);
            if !real_directory(&directory) {
                continue;
            }
            for path in read_directory(&directory)? {
                let Some(hash) = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(unit_hash)
                else {
                    continue;
                };
                let written = modified(&path)?;
                let unit = units
                    .entry(format!("{relative}/{hash}"))
                    .or_insert_with(|| (Vec::new(), SystemTime::UNIX_EPOCH));
                unit.0.push(path);
                unit.1 = unit.1.max(written);
            }
        }
        for (key, (paths, written)) in units {
            items.push(Evictable {
                paths,
                kind: Kind::Unit(key),
                written,
                freeable: 0,
                bytes: 0,
            });
        }
    }
    let kept = target.join(KEPT);
    if real_directory(&kept) {
        for path in read_directory(&kept)? {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            items.push(Evictable {
                written: modified(&path)?,
                kind: Kind::Unit(kept_unit(name)),
                paths: vec![path],
                freeable: 0,
                bytes: 0,
            });
        }
    }
    let test_files = target.join(TEST_FILES);
    if real_directory(&test_files) {
        for path in read_directory(&test_files)? {
            items.push(Evictable {
                written: modified(&path)?,
                paths: vec![path],
                kind: Kind::TestFiles,
                freeable: 0,
                bytes: 0,
            });
        }
    }
    Ok(items)
}

/// The disk space under a directory.
struct DiskUsage {
    /// Every file counted once, however many hard links it has.
    total: u64,
    /// For each item asked about, what removing it frees: its directories
    /// and the files with no hard link outside it.
    freeable: Vec<u64>,
    bytes: Vec<u64>,
    shared: Vec<SharedFile>,
}

/// One file's blocks and where its hard links were found.
struct Inode {
    bytes: u64,
    links: u64,
    seen: u64,
    /// The items holding its target links; None for a non-evictable link.
    owners: BTreeSet<Option<usize>>,
}

/// The disk space under `path`, not following symbolic links. rustc's
/// incremental sessions and Cargo's artifacts are hard links, so each file
/// counts once.
fn disk_usage(path: &Path, items: &[Evictable]) -> Result<DiskUsage, String> {
    fn walk(
        path: &Path,
        item: Option<usize>,
        items: &HashMap<&Path, usize>,
        inodes: &mut HashMap<(u64, u64), Inode>,
        usage: &mut DiskUsage,
    ) -> Result<(), String> {
        let item = items.get(path).copied().or(item);
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let facts = crate::facts::Facts::read(path, &metadata)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let bytes = facts.bytes;
        if metadata.is_dir() {
            usage.total += bytes;
            if let Some(item) = item {
                usage.freeable[item] += bytes;
                usage.bytes[item] += bytes;
            }
            for child in read_directory(path)? {
                walk(&child, item, items, inodes, usage)?;
            }
            return Ok(());
        }
        if facts.links == 1 {
            usage.total += bytes;
            if let Some(item) = item {
                usage.bytes[item] += bytes;
                usage.freeable[item] += bytes;
            }
            return Ok(());
        }
        let inode = inodes.entry((facts.dev, facts.inode)).or_insert_with(|| {
            usage.total += bytes;
            Inode {
                bytes,
                links: facts.links,
                seen: 0,
                owners: BTreeSet::new(),
            }
        });
        inode.seen += 1;
        inode.owners.insert(item);
        Ok(())
    }
    let index = items
        .iter()
        .enumerate()
        .flat_map(|(index, item)| item.paths.iter().map(move |path| (path.as_path(), index)))
        .collect::<HashMap<_, _>>();
    let mut inodes = HashMap::new();
    let mut usage = DiskUsage {
        total: 0,
        freeable: vec![0; items.len()],
        bytes: vec![0; items.len()],
        shared: Vec::new(),
    };
    walk(path, None, &index, &mut inodes, &mut usage)?;
    for inode in inodes.values() {
        // A non-evictable target link keeps the file regardless of which
        // items go. External links prevent freeing blocks, but not removing
        // them from this target's footprint.
        if inode.owners.contains(&None) {
            continue;
        }
        let owners = inode
            .owners
            .iter()
            .map(|owner| owner.expect("all owned"))
            .collect::<Vec<_>>();
        assert!(!owners.is_empty(), "a file has a target link");
        if let [item] = owners[..] {
            usage.bytes[item] += inode.bytes;
            if inode.seen == inode.links {
                usage.freeable[item] += inode.bytes;
            }
        } else {
            usage.shared.push(SharedFile {
                bytes: inode.bytes,
                owners,
                external: inode.seen < inode.links,
            });
        }
    }
    Ok(usage)
}

/// The space everything under `path` takes, every file counted once.
pub(crate) fn disk_total(path: &Path) -> Result<u64, String> {
    disk_usage(path, &[]).map(|usage| usage.total)
}

/// Removes a file, or a directory with everything under it; one already
/// gone counts as removed.
fn remove_path(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => remove_tree(path),
        Ok(_) => std::fs::remove_file(path)
            .map_err(|error| format!("could not remove {}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("could not remove {}: {error}", path.display())),
    }
}

/// Removes `path` and everything under it. Builds can leave directories
/// without write permission behind, such as a test's read-only install of a
/// tool, which would make the removal fail: they are made writable first.
fn remove_tree(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    fn writable(path: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_dir() {
            return Ok(());
        }
        let mut permissions = metadata.permissions();
        if permissions.mode() & 0o700 != 0o700 {
            permissions.set_mode(permissions.mode() | 0o700);
            std::fs::set_permissions(path, permissions)?;
        }
        for entry in std::fs::read_dir(path)? {
            writable(&entry?.path())?;
        }
        Ok(())
    }
    // Windows removes read-only entries with their directory.
    #[cfg(windows)]
    fn writable(_path: &Path) -> std::io::Result<()> {
        Ok(())
    }
    writable(path)
        .and_then(|()| std::fs::remove_dir_all(path))
        .map_err(|error| format!("could not remove {}: {error}", path.display()))
}

pub(crate) fn read_directory(path: &Path) -> Result<Vec<PathBuf>, String> {
    std::fs::read_dir(path)
        .and_then(|entries| {
            entries
                .map(|entry| entry.map(|entry| entry.path()))
                .collect()
        })
        .map_err(|error| format!("could not read {}: {error}", path.display()))
}

/// A slot's display name: its project and index.
pub(crate) fn slot_name(repository: &Path, index: usize) -> String {
    format!("{}/{index}", project_name(repository))
}

/// The directory name of a repository's slots: a readable name and a hash of
/// the repository's path, so two repositories never share slots.
pub(crate) fn project_name(repository: &Path) -> String {
    let readable = if repository.file_name().is_some_and(|name| name == ".git") {
        repository.parent().and_then(Path::file_name)
    } else {
        repository.file_name()
    };
    let readable = readable.map_or_else(|| "repository".into(), |name| name.to_string_lossy());
    format!(
        "{readable}-{:016x}",
        fnv1a(repository.as_os_str().as_encoded_bytes())
    )
}

/// The 64-bit FNV-1a hash: stable across builds and platforms.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::snapshot::resolve;
    use crate::snapshot::tests::{TempDir, git, repository};

    fn modified(path: &Path) -> SystemTime {
        std::fs::metadata(path).unwrap().modified().unwrap()
    }

    #[test]
    fn a_checkout_holds_exactly_its_revision_and_rewrites_only_what_changed() {
        let repository = repository();
        let home = TempDir::new();
        let scratch = TempDir::new();
        let source = resolve(&repository.0).unwrap();
        let first = source.snapshot(&scratch.0).unwrap();
        let slot = SlotDirectory::new(&home.0, &source.repository, 0);
        slot.materialize(&source.repository, &first).unwrap();
        let checkout = slot.source();
        assert_eq!(
            std::fs::read_to_string(checkout.join("a.txt")).unwrap(),
            "a\n"
        );
        let b_written = modified(&checkout.join("b.txt"));

        std::fs::write(repository.0.join("a.txt"), "changed\n").unwrap();
        std::fs::remove_file(repository.0.join("b.txt")).unwrap();
        std::fs::write(repository.0.join("c.txt"), "c\n").unwrap();
        let second = source.snapshot(&scratch.0).unwrap();
        // Leftovers of a build in the checkout: an untracked file, an ignored
        // one and an edit to a tracked one.
        std::fs::write(checkout.join("junk.txt"), "junk\n").unwrap();
        std::fs::create_dir(checkout.join("ignored")).unwrap();
        std::fs::write(checkout.join("ignored/x.txt"), "x\n").unwrap();
        std::fs::write(checkout.join(".gitignore"), "edited\n").unwrap();
        slot.materialize(&source.repository, &second).unwrap();

        let mut files = std::fs::read_dir(&checkout)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        files.sort();
        assert_eq!(files, [".git", ".gitignore", "a.txt", "c.txt"]);
        assert_eq!(
            std::fs::read_to_string(checkout.join("a.txt")).unwrap(),
            "changed\n"
        );
        assert_eq!(
            std::fs::read_to_string(checkout.join(".gitignore")).unwrap(),
            "ignored/\n"
        );

        // Restoring b.txt writes b.txt alone.
        let c_written = modified(&checkout.join("c.txt"));
        std::fs::write(repository.0.join("b.txt"), "b\n").unwrap();
        let third = source.snapshot(&scratch.0).unwrap();
        slot.materialize(&source.repository, &third).unwrap();
        assert_eq!(modified(&checkout.join("c.txt")), c_written);
        assert!(modified(&checkout.join("b.txt")) > b_written);
        assert_eq!(
            git(&checkout, &["rev-parse", "HEAD^{tree}"]).trim(),
            third.to_string()
        );
    }

    /// Writes `bytes` of data to `path`, creating its directories.
    fn file(path: &Path, bytes: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![7; bytes]).unwrap();
    }

    fn set_modified(path: &Path, seconds_ago: u64) {
        let time = SystemTime::now() - std::time::Duration::from_secs(seconds_ago);
        let mut options = std::fs::File::options();
        #[cfg(unix)]
        options.read(true);
        // Windows opens a directory only when asked to, and sets its times
        // only through a handle that may write.
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::custom_flags(
            options.write(true),
            windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS,
        );
        options.open(path).unwrap().set_modified(time).unwrap();
    }

    #[test]
    fn crates_compiled_in_several_variants_are_counted_per_profile() {
        let home = TempDir::new();
        let slot = SlotDirectory::new(&home.0, Path::new("/repo/.git"), 0);
        let target = slot.target();
        assert_eq!(slot.inventory().unwrap().duplicated_crates(), 0);
        for name in [
            "debug/deps/libserde-0123456789abcdef.rlib",
            "debug/deps/libserde-fedcba9876543210.rlib",
            "debug/deps/libserde-fedcba9876543210.rmeta",
            "debug/deps/libone-1111111111111111.rlib",
            "release/deps/libserde-0123456789abcdef.rlib",
        ] {
            file(&target.join(name), 10);
        }
        assert_eq!(slot.inventory().unwrap().duplicated_crates(), 1);
    }

    /// The inventory's items by what they are, with the file names of their
    /// paths, in a stable order.
    fn listed(inventory: &Inventory) -> Vec<(String, Vec<String>)> {
        let mut items = inventory
            .items
            .iter()
            .map(|item| {
                let kind = match &item.kind {
                    Kind::Cache | Kind::MemoryCache(_) => "cache".to_owned(),
                    Kind::Unit(key) => format!("unit {key}"),
                    Kind::TestFiles => "test files".to_owned(),
                };
                let mut names = item
                    .paths
                    .iter()
                    .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
                    .collect::<Vec<_>>();
                names.sort();
                (kind, names)
            })
            .collect::<Vec<_>>();
        items.sort();
        items
    }

    #[test]
    fn an_inventory_lists_caches_units_and_test_files_of_every_profile() {
        let home = TempDir::new();
        let slot = SlotDirectory::new(&home.0, Path::new("/repo/.git"), 0);
        assert_eq!(slot.inventory(), Ok(Inventory::default()));
        let target = slot.target();
        for name in [
            "debug/incremental/app-1abc/s-1/query.bin",
            "debug/deps/libapp-0123456789abcdef.rlib",
            "debug/deps/libapp-0123456789abcdef.rmeta",
            "debug/.fingerprint/app-0123456789abcdef/lib-app",
            "debug/build/app-fedcba9876543210/out/generated.rs",
            "debug/examples/demo-1111111111111111",
            "debug/examples/demo-1111111111111111.demo.1a2b-cgu.0.rcgu.o",
            "debug/examples/demo",
            "debug/app",
            "aarch64-apple-darwin/release/incremental/x-2def/s-1/q.bin",
            "tmp/fixture-4242/data.json",
            "CACHEDIR.TAG",
        ] {
            file(&target.join(name), 1000);
        }
        set_modified(&target.join("debug/incremental/app-1abc"), 3600);
        let inventory = slot.inventory().unwrap();
        assert_eq!(
            listed(&inventory),
            [
                ("cache".to_owned(), vec!["app-1abc".to_owned()]),
                ("cache".to_owned(), vec!["x-2def".to_owned()]),
                ("test files".to_owned(), vec!["fixture-4242".to_owned()]),
                (
                    "unit debug/0123456789abcdef".to_owned(),
                    vec![
                        "app-0123456789abcdef".to_owned(),
                        "libapp-0123456789abcdef.rlib".to_owned(),
                        "libapp-0123456789abcdef.rmeta".to_owned(),
                    ]
                ),
                (
                    "unit debug/1111111111111111".to_owned(),
                    vec![
                        "demo-1111111111111111".to_owned(),
                        "demo-1111111111111111.demo.1a2b-cgu.0.rcgu.o".to_owned(),
                    ]
                ),
                (
                    "unit debug/fedcba9876543210".to_owned(),
                    vec!["app-fedcba9876543210".to_owned()]
                ),
            ]
        );
        assert_eq!(inventory.total, disk_usage(&target, &[]).unwrap().total);
        let cache = inventory
            .items
            .iter()
            .find(|item| item.paths[0].ends_with("app-1abc"))
            .unwrap();
        let hour = std::time::Duration::from_secs(3600);
        assert!(cache.written <= SystemTime::now() - hour + std::time::Duration::from_secs(5));
        assert!(cache.freeable >= 1000);
    }

    #[test]
    fn a_kept_target_is_one_unit_and_its_profiles_are_not_the_slots() {
        let home = TempDir::new();
        let slot = SlotDirectory::new(&home.0, Path::new("/repo/.git"), 0);
        let kept = slot.kept("release");
        assert_eq!(kept.source(), slot.target().join(".kept/release/src"));
        assert_eq!(kept.target(), slot.target().join(".kept/release/target"));
        for name in [
            "debug/deps/libapp-0123456789abcdef.rlib",
            ".kept/release/target/aarch64-apple-darwin/release/deps/libapp-fedcba9876543210.rlib",
            ".kept/release/src/src/lib.rs",
        ] {
            file(&slot.target().join(name), 1000);
        }
        let inventory = slot.inventory().unwrap();
        assert_eq!(
            listed(&inventory),
            [
                ("unit .kept/release".to_owned(), vec!["release".to_owned()]),
                (
                    "unit debug/0123456789abcdef".to_owned(),
                    vec!["libapp-0123456789abcdef.rlib".to_owned()]
                ),
            ]
        );
        let item = inventory
            .items
            .iter()
            .find(|item| item.kind == Kind::Unit(kept_unit("release")))
            .unwrap();
        assert!(item.freeable >= 2000, "the whole kept target goes with it");
        assert!(inventory.total >= 3000);
    }

    #[test]
    fn a_kept_target_checks_out_its_own_tree_and_leaves_the_slots_alone() {
        let repository = repository();
        let home = TempDir::new();
        let scratch = TempDir::new();
        let source = resolve(&repository.0).unwrap();
        let first = source.snapshot(&scratch.0).unwrap();
        std::fs::write(repository.0.join("a.txt"), "changed\n").unwrap();
        let second = source.snapshot(&scratch.0).unwrap();
        let slot = SlotDirectory::new(&home.0, &source.repository, 0);
        slot.materialize(&source.repository, &first).unwrap();
        let kept = slot.kept("release");
        kept.materialize(&source.repository, &second).unwrap();
        let slot_file = slot.source().join("a.txt");
        let written = modified(&slot_file);
        // Another tree in the slot rewrites the slot's checkout, never the
        // kept one's: its files keep the times Cargo last saw.
        let kept_file = kept.source().join("a.txt");
        let kept_written = modified(&kept_file);
        slot.materialize(&source.repository, &second).unwrap();
        slot.materialize(&source.repository, &first).unwrap();
        kept.materialize(&source.repository, &second).unwrap();
        assert_eq!(std::fs::read_to_string(&slot_file).unwrap(), "a\n");
        assert_eq!(std::fs::read_to_string(&kept_file).unwrap(), "changed\n");
        assert_eq!(modified(&kept_file), kept_written);
        assert!(modified(&slot_file) >= written);
        assert_eq!(
            git(&kept.source(), &["rev-parse", "HEAD^{tree}"]).trim(),
            second.to_string()
        );
    }

    #[test]
    fn an_item_frees_only_the_files_with_no_link_outside_it() {
        let home = TempDir::new();
        let slot = SlotDirectory::new(&home.0, Path::new("/repo/.git"), 0);
        let target = slot.target();
        // The cache's object file is also linked into deps, as rustc does
        // for debug info: removing the cache alone frees only its query file.
        file(
            &target.join("debug/incremental/app-1abc/s-1/cgu.o"),
            400_000,
        );
        file(
            &target.join("debug/incremental/app-1abc/s-1/query.bin"),
            100_000,
        );
        std::fs::create_dir_all(target.join("debug/deps")).unwrap();
        std::fs::hard_link(
            target.join("debug/incremental/app-1abc/s-1/cgu.o"),
            target.join("debug/deps/app-0123456789abcdef.cgu.o"),
        )
        .unwrap();
        let inventory = slot.inventory().unwrap();
        let freeable = |name: &str| {
            inventory
                .items
                .iter()
                .find(|item| item.paths.iter().any(|path| path.ends_with(name)))
                .unwrap()
                .freeable
        };
        let cache = freeable("app-1abc");
        assert!((100_000..400_000).contains(&cache), "{cache}");
        assert!(freeable("app-0123456789abcdef.cgu.o") < 100_000);
        assert!(inventory.total >= 500_000 && inventory.total < 900_000);
    }

    #[test]
    fn removing_linked_items_updates_the_footprint_and_the_last_owners_reclaimable_bytes() {
        for external in [false, true] {
            let home = TempDir::new();
            let slot = SlotDirectory::new(&home.0, Path::new("/repo/.git"), 0);
            let target = slot.target();
            let first = target.join("debug/incremental/a/file");
            file(&first, 400_000);
            let blocks = crate::facts::Facts::read(&first, &std::fs::metadata(&first).unwrap())
                .unwrap()
                .bytes;
            for cache in ["b", "c"] {
                let path = target.join(format!("debug/incremental/{cache}/file"));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::hard_link(&first, path).unwrap();
            }
            if external {
                std::fs::hard_link(&first, home.0.join("outside")).unwrap();
            }
            let mut inventory = slot.inventory().unwrap();
            assert_eq!(inventory.shared.len(), 1);
            assert_eq!(inventory.shared[0].owners.len(), 3);
            let mut freed = 0;
            for remaining in (0..3).rev() {
                remove(&inventory.items[0].paths).unwrap();
                freed += inventory.remove(&[0]).1;
                assert_eq!(inventory.items.len(), remaining);
                assert_eq!(inventory.total, disk_usage(&target, &[]).unwrap().total);
                if remaining == 1 {
                    assert!(
                        inventory.shared.is_empty(),
                        "the last owner holds the blocks"
                    );
                    assert!(inventory.items[0].bytes >= blocks);
                    assert_eq!(inventory.items[0].freeable >= blocks, !external);
                }
            }
            assert_eq!(freed >= blocks, !external);
            assert_eq!(home.0.join("outside").exists(), external);
        }
    }

    #[test]
    fn an_uplifted_binary_keeps_its_blocks_when_its_unit_is_removed() {
        let home = TempDir::new();
        let slot = SlotDirectory::new(&home.0, Path::new("/repo/.git"), 0);
        let target = slot.target();
        let artifact = target.join("debug/examples/demo-1111111111111111");
        file(&artifact, 400_000);
        std::fs::create_dir_all(target.join("debug/deps")).unwrap();
        std::fs::hard_link(&artifact, target.join("debug/examples/demo")).unwrap();
        let mut inventory = slot.inventory().unwrap();
        assert_eq!(inventory.items.len(), 1);
        assert_eq!(inventory.items[0].bytes, 0);
        remove(&inventory.items[0].paths).unwrap();
        assert_eq!(inventory.remove(&[0]).1, 0);
        assert_eq!(inventory.total, disk_usage(&target, &[]).unwrap().total);
        assert!(target.join("debug/examples/demo").exists());
    }

    #[test]
    fn units_are_named_by_profile_and_hash() {
        let target = Path::new("/slot/target");
        for (path, key) in [
            (
                "debug/deps/libapp_model-0123456789abcdef.rlib",
                Some("debug/0123456789abcdef"),
            ),
            (
                "debug/deps/app-fedcba9876543210",
                Some("debug/fedcba9876543210"),
            ),
            (
                "debug/build/foo-00112233aabbccdd/out",
                Some("debug/00112233aabbccdd"),
            ),
            (
                "debug/.fingerprint/foo-00112233aabbccdd",
                Some("debug/00112233aabbccdd"),
            ),
            (
                "aarch64-apple-darwin/release/deps/libx-0123456789abcdef.rmeta",
                Some("aarch64-apple-darwin/release/0123456789abcdef"),
            ),
            (
                "debug/examples/demo-0123456789abcdef",
                Some("debug/0123456789abcdef"),
            ),
            ("debug/examples/demo", None),
            (
                "build/deps/libapp-0123456789abcdef.rlib",
                Some("build/0123456789abcdef"),
            ),
            (
                "deps/.fingerprint/app-0123456789abcdef",
                Some("deps/0123456789abcdef"),
            ),
            (
                "x86_64-unknown-linux-gnu/build/build/app-0123456789abcdef/out",
                Some("x86_64-unknown-linux-gnu/build/0123456789abcdef"),
            ),
            ("deps/app-0123456789abcdef", None),
            (
                "debug/out/deps/app-0123456789abcdef",
                Some("debug/out/0123456789abcdef"),
            ),
            ("debug/app", None),
            ("debug/deps/libnohash.rlib", None),
            ("debug/deps/libshort-0123.rlib", None),
        ] {
            assert_eq!(
                unit_key(target, &target.join(path)).as_deref(),
                key,
                "{path}"
            );
        }
        assert_eq!(
            unit_key(
                target,
                Path::new("/elsewhere/debug/deps/libx-0123456789abcdef.rlib")
            ),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn removing_an_items_paths_takes_read_only_directories_too() {
        let home = TempDir::new();
        let slot = SlotDirectory::new(&home.0, Path::new("/repo/.git"), 0);
        let target = slot.target();
        let locked = target.join("tmp/test-data/runtime");
        file(&locked.join("bin/tool"), 1000);
        file(
            &target.join("debug/deps/libbig-0123456789abcdef.rlib"),
            1000,
        );
        for directory in [locked.join("bin"), locked.clone()] {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        let paths = slot
            .inventory()
            .unwrap()
            .items
            .into_iter()
            .flat_map(|item| item.paths)
            .collect::<Vec<_>>();
        remove(&paths).unwrap();
        assert!(!target.join("tmp/test-data").exists());
        assert!(
            !target
                .join("debug/deps/libbig-0123456789abcdef.rlib")
                .exists()
        );
        // Paths already gone count as removed.
        remove(&paths).unwrap();
    }

    #[test]
    fn hard_linked_files_count_once() {
        let directory = TempDir::new();
        file(&directory.0.join("a/data"), 100_000);
        let single = disk_usage(&directory.0, &[]).unwrap().total;
        std::fs::create_dir(directory.0.join("b")).unwrap();
        std::fs::hard_link(directory.0.join("a/data"), directory.0.join("b/data")).unwrap();
        let linked = disk_usage(&directory.0, &[]).unwrap().total;
        assert!(linked < single + 50_000, "{single} then {linked}");
    }

    #[test]
    fn slots_are_found_again_with_their_record_and_tree() {
        let repository = repository();
        let home = TempDir::new();
        let scratch = TempDir::new();
        let source = resolve(&repository.0).unwrap();
        let tree = source.snapshot(&scratch.0).unwrap();
        let slot = SlotDirectory::new(&home.0, &source.repository, 1);
        assert_eq!(slot.read_record(), Ok(SlotRecord::default()));
        slot.materialize(&source.repository, &tree).unwrap();
        let record = SlotRecord {
            worktree: Some(repository.0.clone()),
            compilations: vec![CompilationRun {
                compilation: Compilation::new(
                    Path::new("crates/x"),
                    &crate::cargo::Operation {
                        command: crate::cargo::Command::Test,
                        args: vec!["--lib".into()],
                        rustflags: Vec::new(),
                        kept_target: None,
                        env: std::collections::BTreeMap::new(),
                    },
                ),
                at: 7,
                units: ["debug/0123456789abcdef".to_owned()].into(),
                build_ms: Some(4200),
                peak_memory: None,
                test_memory: None,
                disk: None,
            }],
            units: [(
                "debug/0123456789abcdef".to_owned(),
                LastUse { at: 7, after: 0 },
            )]
            .into(),
            passed: Vec::new(),
        };
        slot.write_record(&record).unwrap();

        let [existing] = &existing_slots(&home.0).unwrap()[..] else {
            panic!("one slot");
        };
        assert_eq!(existing.repository, source.repository);
        assert_eq!(existing.index, 1);
        assert_eq!(existing.directory.read_record(), Ok(record));
        assert_eq!(existing.directory.tree(), Ok(tree));
    }

    #[test]
    fn a_failed_first_identity_publication_does_not_leave_an_unowned_slot() {
        let repository = repository();
        let home = TempDir::new();
        let scratch = TempDir::new();
        let source = resolve(&repository.0).unwrap();
        let tree = source.snapshot(&scratch.0).unwrap();
        let slot = SlotDirectory::new(&home.0, &source.repository, 0);
        let project = slot.path().parent().unwrap();
        // A blocked staging path produces a real publication error without
        // requiring a full filesystem. No numbered slot may precede identity.
        std::fs::create_dir_all(project.join("repository.0.partial")).unwrap();
        assert!(slot.materialize(&source.repository, &tree).is_err());
        assert!(!slot.path().exists());
        assert!(!project.join("repository").exists());
        assert!(existing_slots(&home.0).unwrap().is_empty());
    }

    #[test]
    fn established_slot_identities_are_not_rewritten_on_later_builds() {
        let repository = repository();
        let home = TempDir::new();
        let scratch = TempDir::new();
        let source = resolve(&repository.0).unwrap();
        let tree = source.snapshot(&scratch.0).unwrap();
        let slot = SlotDirectory::new(&home.0, &source.repository, 0);
        slot.materialize(&source.repository, &tree).unwrap();
        let identity = slot.path().parent().unwrap().join("repository");
        let alternates = slot.source().join(".git/objects/info/alternates");
        let before = [modified(&identity), modified(&alternates)];
        // Established identities need no writable staging file. In
        // particular they survive later builds when the volume is full.
        std::fs::create_dir(identity.with_file_name("repository.0.partial")).unwrap();
        std::fs::create_dir(alternates.with_extension("partial")).unwrap();
        slot.materialize(&source.repository, &tree).unwrap();
        assert_eq!([modified(&identity), modified(&alternates)], before);
        assert_eq!(
            std::fs::read(&identity).unwrap(),
            source.repository.as_os_str().as_encoded_bytes()
        );
        assert_eq!(existing_slots(&home.0).unwrap().len(), 1);
    }

    #[test]
    fn invalid_slot_identities_fail_without_retargeting_or_erasing_artifacts() {
        let repository = repository();
        let home = TempDir::new();
        let scratch = TempDir::new();
        let source = resolve(&repository.0).unwrap();
        let tree = source.snapshot(&scratch.0).unwrap();
        let slot = SlotDirectory::new(&home.0, &source.repository, 0);
        slot.materialize(&source.repository, &tree).unwrap();
        std::fs::create_dir(slot.target()).unwrap();
        let artifact = slot.target().join("keep");
        std::fs::write(&artifact, "compiled output").unwrap();
        let identity = slot.path().parent().unwrap().join("repository");
        for invalid in [b"".as_slice(), b".", b"/another/repository/.git"] {
            std::fs::write(&identity, invalid).unwrap();
            assert!(existing_slots(&home.0).unwrap_err().contains("identity"));
            assert!(slot.materialize(&source.repository, &tree).is_err());
            assert_eq!(std::fs::read(&identity).unwrap(), invalid);
            assert_eq!(
                std::fs::read_to_string(&artifact).unwrap(),
                "compiled output"
            );
            assert_eq!(slot.tree(), Ok(tree.clone()));
        }
        std::fs::remove_file(identity).unwrap();
        assert!(
            existing_slots(&home.0)
                .unwrap_err()
                .contains("without their repository identity")
        );
        assert!(artifact.is_file());
    }

    #[test]
    fn concurrent_first_builds_publish_one_complete_repository_identity() {
        let repository = repository();
        let home = TempDir::new();
        let scratch = TempDir::new();
        let source = resolve(&repository.0).unwrap();
        let tree = source.snapshot(&scratch.0).unwrap();
        std::thread::scope(|threads| {
            let builds = (0..2)
                .map(|index| {
                    let slot = SlotDirectory::new(&home.0, &source.repository, index);
                    let source = &source;
                    let tree = &tree;
                    threads.spawn(move || slot.materialize(&source.repository, tree).unwrap())
                })
                .collect::<Vec<_>>();
            for build in builds {
                build.join().unwrap();
            }
        });
        let slots = existing_slots(&home.0).unwrap();
        assert_eq!(slots.len(), 2);
        for slot in slots {
            assert_eq!(slot.repository, source.repository);
            assert_eq!(slot.directory.tree(), Ok(tree.clone()));
            assert!(
                !slot
                    .directory
                    .path()
                    .parent()
                    .unwrap()
                    .join(format!("repository.{}.partial", slot.index))
                    .exists()
            );
        }
    }

    #[test]
    fn repositories_get_distinct_readable_slot_directories() {
        let a = slot_name(Path::new("/work/app/.git"), 0);
        let b = slot_name(Path::new("/other/app/.git"), 1);
        assert!(a.starts_with("app-") && a.ends_with("/0"), "{a}");
        assert!(b.starts_with("app-") && b.ends_with("/1"), "{b}");
        assert_ne!(a.trim_end_matches("/0"), b.trim_end_matches("/1"));
        assert!(slot_name(Path::new("/srv/bare.git"), 0).starts_with("bare.git-"));
    }
}
