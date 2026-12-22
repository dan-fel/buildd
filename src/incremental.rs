//! Slots' incremental caches in memory, on a file system such as
//! `/dev/shm`: rustc rewrites them on every build, far more than everything
//! else a build writes, and they are worth nothing once lost but time.
//!
//! ```text
//! <slot>/target/debug/incremental ──link──▶ <dir>/<project>/<slot>/debug/<unit>
//! ```
//!
//! Cargo keeps using the path it knows, so nothing it compiled changes. The
//! link is checked before each build: a restarted machine has lost what it
//! led to, and Cargo refuses to build over a link to nothing.

use std::path::{Path, PathBuf};

use crate::config::IncrementalMemory;
use crate::log::log;
use crate::slot::{self, Evictable, Kind, SlotDirectory};

const INCREMENTAL: &str = "incremental";

impl IncrementalMemory {
    /// Creates the directory, for this user alone.
    ///
    /// # Errors
    /// When it cannot be created, or someone else could write to it: shared
    /// memory is open to every user of the machine.
    pub(crate) fn open(&self) -> Result<(), String> {
        let describe = |error| format!("incremental_dir {}: {error}", self.dir.display());
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
            match std::fs::DirBuilder::new().mode(0o700).create(&self.dir) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(describe(error.to_string())),
            }
            let metadata = std::fs::symlink_metadata(&self.dir)
                .map_err(|error| describe(error.to_string()))?;
            if !metadata.is_dir()
                || metadata.uid() != rustix::process::geteuid().as_raw()
                || metadata.mode() & 0o022 != 0
            {
                return Err(describe(
                    "is not a directory only this user can write to".into(),
                ));
            }
            Ok(())
        }
        #[cfg(windows)]
        Err(describe("is not supported on Windows".into()))
    }

    /// What `slot` keeps here.
    fn of(&self, slot: &SlotDirectory) -> PathBuf {
        let index = slot.path().file_name().expect("a slot has an index");
        let project = slot
            .path()
            .parent()
            .and_then(Path::file_name)
            .expect("a slot lives in a project directory");
        self.dir.join(project).join(index)
    }

    /// Below this much free memory a build starts without its slot's caches.
    fn reserve(&self) -> u64 {
        self.limit / 4
    }

    fn short(&self) -> Result<bool, String> {
        Ok(slot::free_disk(&self.dir)? < self.reserve())
    }

    /// Everything `slot` keeps here, for its inventory. Only call this while
    /// no build runs in the slot.
    pub(crate) fn items(&self, slot: &SlotDirectory) -> Result<Vec<Evictable>, String> {
        let own = self.of(slot);
        let mut items = Vec::new();
        if !own.exists() {
            return Ok(items);
        }
        for profile in slot::read_directory(&own)? {
            for path in slot::read_directory(&profile)? {
                let written = std::fs::symlink_metadata(&path)
                    .and_then(|metadata| metadata.modified())
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                items.push(Evictable {
                    kind: Kind::MemoryCache(slot::disk_total(&path)?),
                    paths: vec![path],
                    written,
                    freeable: 0,
                    bytes: 0,
                });
            }
        }
        Ok(items)
    }
}

/// Makes the profiles of `slot`'s target keep their incremental caches in
/// `memory`, or in the target itself without one. While memory is short the
/// slot gives up what it keeps there, and if that is not enough this build's
/// caches go to disk. Only call this while the slot is the caller's.
pub(crate) fn prepare(
    memory: Option<&IncrementalMemory>,
    slot: &SlotDirectory,
) -> Result<(), String> {
    match memory {
        Some(memory) => place(memory, slot, || memory.short()),
        None => detach(&slot.target()),
    }
}

fn place(
    memory: &IncrementalMemory,
    slot: &SlotDirectory,
    short: impl Fn() -> Result<bool, String>,
) -> Result<(), String> {
    let (own, target) = (memory.of(slot), slot.target());
    if short()? {
        log!(
            "slot {}: memory for incremental caches is short; starting without them",
            slot.path().display()
        );
        slot::remove(std::slice::from_ref(&own))?;
        if short()? {
            return detach(&target);
        }
    }
    // The profile nearly every build uses, before its first build too.
    let first = target.join("debug");
    create(&first)?;
    let mut profiles = slot::profile_directories(&target)?;
    if !profiles.iter().any(|(profile, _)| *profile == first) {
        profiles.push((first, "debug".into()));
    }
    for (profile, name) in profiles {
        // One level for every profile, those of a target triple too.
        let caches = own.join(name.replace('/', "+"));
        create(&caches)?;
        let link = profile.join(INCREMENTAL);
        if std::fs::read_link(&link).is_ok_and(|held| held == caches) {
            continue;
        }
        slot::remove(std::slice::from_ref(&link))?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&caches, &link)
            .map_err(|error| format!("could not link {}: {error}", link.display()))?;
    }
    Ok(())
}

/// Removes the links [`place`] made under `target`.
fn detach(target: &Path) -> Result<(), String> {
    if !target.exists() {
        return Ok(());
    }
    for (profile, _) in slot::profile_directories(target)? {
        let link = profile.join(INCREMENTAL);
        if std::fs::symlink_metadata(&link).is_ok_and(|metadata| metadata.is_symlink()) {
            slot::remove(&[link])?;
        }
    }
    Ok(())
}

fn create(directory: &Path) -> Result<(), String> {
    std::fs::create_dir_all(directory)
        .map_err(|error| format!("could not create {}: {error}", directory.display()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::snapshot::tests::TempDir;

    struct Fixture {
        _home: TempDir,
        memory: IncrementalMemory,
        slot: SlotDirectory,
        _root: TempDir,
    }

    fn fixture() -> Fixture {
        let (home, root) = (TempDir::new(), TempDir::new());
        let memory = IncrementalMemory {
            dir: root.0.join("caches"),
            limit: 100,
        };
        memory.open().unwrap();
        let slot = SlotDirectory::new(&home.0, Path::new("/work/app/.git"), 3);
        Fixture {
            _home: home,
            memory,
            slot,
            _root: root,
        }
    }

    fn write(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![7; 10_000]).unwrap();
    }

    #[test]
    fn every_profile_keeps_its_caches_in_memory_and_they_are_not_the_targets() {
        let Fixture { memory, slot, .. } = &fixture();
        let target = slot.target();
        // An earlier build left caches on disk, in two profiles.
        write(&target.join("debug/incremental/old-1/s/file"));
        write(&target.join("x86_64-pc-windows-msvc/release/deps/liba-0123456789abcdef.rlib"));
        place(memory, slot, || Ok(false)).unwrap();
        for profile in ["debug", "x86_64-pc-windows-msvc/release"] {
            let caches = target.join(profile).join(INCREMENTAL);
            assert!(
                std::fs::read_link(&caches)
                    .unwrap()
                    .starts_with(&memory.dir)
            );
            assert_eq!(slot::read_directory(&caches).unwrap().len(), 0);
            write(&caches.join("unit-1/s/file"));
        }
        // Preparing again keeps what builds wrote.
        place(memory, slot, || Ok(false)).unwrap();
        let items = memory.items(slot).unwrap();
        assert_eq!(items.len(), 2);
        for item in &items {
            assert!(
                matches!(item.kind, Kind::MemoryCache(bytes) if bytes >= 10_000),
                "{item:?}"
            );
            assert_eq!((item.bytes, item.freeable), (0, 0), "none of it on disk");
        }
        assert!(
            slot.inventory()
                .unwrap()
                .items
                .iter()
                .all(|item| item.kind != Kind::Cache)
        );
    }

    #[test]
    fn a_link_whose_memory_is_gone_leads_somewhere_again() {
        let Fixture { memory, slot, .. } = &fixture();
        place(memory, slot, || Ok(false)).unwrap();
        std::fs::remove_dir_all(memory.of(slot)).unwrap();
        let caches = slot.target().join("debug").join(INCREMENTAL);
        assert!(!caches.exists());
        place(memory, slot, || Ok(false)).unwrap();
        assert!(caches.is_dir());
    }

    #[test]
    fn short_memory_costs_the_slot_its_caches_and_then_the_link() {
        let Fixture { memory, slot, .. } = &fixture();
        place(memory, slot, || Ok(false)).unwrap();
        let caches = slot.target().join("debug").join(INCREMENTAL);
        write(&caches.join("unit-1/s/file"));
        // Giving up its own is enough.
        place(memory, slot, || Ok(caches.join("unit-1").exists())).unwrap();
        assert!(caches.is_dir() && !caches.join("unit-1").exists());
        // It is not: Cargo makes a directory on disk.
        write(&slot.target().join("debug/deps/liba-0123456789abcdef.rlib"));
        place(memory, slot, || Ok(true)).unwrap();
        assert!(std::fs::symlink_metadata(&caches).is_err());
    }

    #[test]
    fn without_memory_caches_links_go_and_directories_stay() {
        let Fixture { memory, slot, .. } = &fixture();
        prepare(None, slot).unwrap();
        write(&slot.target().join("debug/deps/liba-0123456789abcdef.rlib"));
        place(memory, slot, || Ok(false)).unwrap();
        prepare(None, slot).unwrap();
        let caches = slot.target().join("debug").join(INCREMENTAL);
        assert!(std::fs::symlink_metadata(&caches).is_err());
        write(&caches.join("unit-1/s/file"));
        prepare(None, slot).unwrap();
        assert!(caches.join("unit-1").exists());
    }

    #[test]
    fn a_directory_others_can_write_to_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let Fixture { memory, .. } = &fixture();
        std::fs::set_permissions(&memory.dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(memory.open().is_err());
    }
}
