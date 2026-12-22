//! Building new commits of chosen branches before anyone asks, so the
//! worktrees branching from them find warm slots.
//!
//! ```text
//! every minute, for each [[prewarm]] branch:
//!   commit moved,
//!   or a day passed? ─yes─▶ $BUILDD_HOME/prewarm/<project>, a worktree of the
//!                          repository, checked out at the new commit
//!                            └─▶ each configured build submitted to this
//!                                daemon as optional work
//! ```
//!
//! Optional work runs only while the host has no other work and leaves a
//! slot free; any other work stops it, and it continues from what it
//! compiled once the host is idle again. A newer commit's builds replace
//! queued older ones, as for any worktree. A run into a kept target keeps
//! that target at the branch's latest commit, so a later run of the same
//! commit into it, such as a release, finds nothing to compile. The daily
//! build of a commit that did not move compiles nothing while its caches
//! last; it tells the host, which knows nothing of this configuration, that
//! the kept target is still used, and makes good a build that failed.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use crate::config::{Prewarm, prewarm_operation};
use crate::git;
use crate::log::log;
use crate::protocol::{BuildRequest, Message};

/// How often branches are looked at.
const POLL: Duration = Duration::from_secs(60);
/// How long after its latest builds a branch that did not move is built
/// again: well within the days hosts keep an unused kept target.
const REFRESH: Duration = Duration::from_secs(24 * 60 * 60);

/// The commit of a branch last built, and when its builds were submitted,
/// on the clock that goes on while the machine sleeps.
#[derive(Clone, Debug)]
struct Built {
    commit: String,
    at: SystemTime,
}

impl Built {
    fn current(&self, commit: &str) -> bool {
        // A clock set back since makes the age unknown: build once more.
        self.commit == commit && self.at.elapsed().is_ok_and(|age| age < REFRESH)
    }
}

/// One in-flight prewarm submission. Shutting its socket down withdraws the
/// obsolete request (and any remote `buildd serve` session waiting on it)
/// before a newer commit takes its place.
struct ActiveBuild {
    stream: crate::socket::UnixStream,
    superseded: Arc<AtomicBool>,
}

impl ActiveBuild {
    fn supersede(self) {
        self.superseded.store(true, Ordering::Relaxed);
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// Follows `prewarms` on a thread of its own for as long as the daemon runs.
pub(crate) fn spawn(home: &Path, prewarms: Vec<Prewarm>) {
    if prewarms.is_empty() {
        return;
    }
    let home = home.to_owned();
    let spawned = std::thread::Builder::new()
        .name("buildd-prewarm".into())
        .spawn(move || {
            let mut seen = vec![None::<Built>; prewarms.len()];
            let mut active = prewarms
                .iter()
                .map(|prewarm| (0..prewarm.builds.len()).map(|_| None).collect::<Vec<_>>())
                .collect::<Vec<_>>();
            loop {
                for ((prewarm, seen), active) in prewarms.iter().zip(&mut seen).zip(&mut active) {
                    match follow(&home, prewarm, seen.as_ref(), active) {
                        Ok(built) => *seen = Some(built),
                        Err(error) => log!("prewarm of {}: {error}", prewarm.branch),
                    }
                }
                std::thread::sleep(POLL);
            }
        });
    if let Err(error) = spawned {
        log!("could not start prewarming: {error}");
    }
}

/// Builds `prewarm`'s branch if it moved from `seen` or was built long ago;
/// returns what is built now.
fn follow(
    home: &Path,
    prewarm: &Prewarm,
    seen: Option<&Built>,
    active: &mut [Option<ActiveBuild>],
) -> Result<Built, String> {
    let mut resolve = git::command(&prewarm.repository);
    resolve
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("refs/heads/{}^{{commit}}", prewarm.branch));
    let commit = git::run(resolve)?.trim().to_owned();
    if let Some(built) = seen.filter(|built| built.current(&commit)) {
        return Ok(built.clone());
    }
    let source = crate::snapshot::resolve(&prewarm.repository)?;
    let worktree = home
        .join("prewarm")
        .join(crate::slot::project_name(&source.repository));
    check_out(&prewarm.repository, &worktree, &commit)?;
    log!(
        "prewarm: {} {} {}; building it",
        prewarm.branch,
        if seen.is_some_and(|built| built.commit == commit) {
            "is still at"
        } else {
            "moved to"
        },
        &commit[..commit.len().min(10)]
    );
    for (build, slot) in prewarm.builds.iter().zip(active.iter_mut()) {
        if let Some(previous) = slot.take() {
            previous.supersede();
        }
        *slot = Some(submit(home, prewarm, &worktree, build)?);
    }
    Ok(Built {
        commit,
        at: SystemTime::now(),
    })
}

/// Puts `worktree`, a worktree of `repository`, at `commit` with nothing
/// else in it.
fn check_out(repository: &Path, worktree: &Path, commit: &str) -> Result<(), String> {
    if worktree.join(".git").exists() {
        let mut checkout = git::command(worktree);
        checkout.args(["checkout", "--quiet", "--detach", "--force", commit]);
        git::run(checkout)?;
        let mut clean = git::command(worktree);
        clean.args(["clean", "--quiet", "-ffdx"]);
        git::run(clean)?;
    } else {
        let parent = worktree
            .parent()
            .expect("the prewarm worktree is under the home");
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
        let mut add = git::command(repository);
        add.args(["worktree", "add", "--quiet", "--detach", "--force"])
            .arg(worktree)
            .arg(commit);
        git::run(add)?;
    }
    Ok(())
}

/// Asks this daemon for `build` of `worktree` as optional work, on a thread
/// that waits for it and logs how it ended. Returns a handle whose
/// [`ActiveBuild::supersede`] withdraws the request when a newer commit
/// arrives.
fn submit(
    home: &Path,
    prewarm: &Prewarm,
    worktree: &Path,
    build: &[String],
) -> Result<ActiveBuild, String> {
    let operation = prewarm_operation(build)?;
    let request = BuildRequest {
        directory: worktree.to_owned(),
        tree: None,
        operation,
        label: Some(format!("prewarm {}", prewarm.branch)),
        copy_to: None,
        rerun_all: false,
        os: prewarm.os.clone(),
        host: prewarm.host.clone(),
        exclusive: false,
        urgent: false,
        optional: true,
    };
    let stream = crate::client::connect(home).map_err(|error| error.to_string())?;
    let control = stream
        .try_clone()
        .map_err(|error| format!("could not clone prewarm connection: {error}"))?;
    let superseded = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::clone(&superseded);
    let described = build.join(" ");
    std::thread::Builder::new()
        .name("buildd-prewarm-build".into())
        .spawn(move || {
            let ended = crate::client::build(stream, request, |_| {});
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            match ended {
                Ok(Message::Finished { outcome, .. }) if outcome.success() => {}
                Ok(Message::Finished { outcome, .. }) => {
                    log!("prewarm build {described} ended: {outcome:?}");
                }
                Ok(other) => log!("prewarm build {described}: {other:?}"),
                Err(error) => log!("prewarm build {described}: {error}"),
            }
        })
        .map_err(|error| format!("could not start a prewarm build: {error}"))?;
    Ok(ActiveBuild {
        stream: control,
        superseded,
    })
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader, Read as _};

    use super::*;
    use crate::snapshot::tests::TempDir;

    fn git(directory: &Path, args: &[&str]) {
        let mut command = git::command(directory);
        command.args(args);
        git::run(command).unwrap();
    }

    #[test]
    fn moving_branch_withdraws_the_previous_prewarm_connection() {
        let repository = TempDir::new();
        git(&repository.0, &["init", "-q", "-b", "main"]);
        git(&repository.0, &["config", "user.email", "test@example.com"]);
        git(&repository.0, &["config", "user.name", "Test"]);
        std::fs::write(repository.0.join("a.txt"), "one\n").unwrap();
        git(&repository.0, &["add", "a.txt"]);
        git(&repository.0, &["commit", "-q", "-m", "first"]);

        let home = TempDir::new();
        let listener = crate::socket::UnixListener::bind(crate::config::socket(&home.0)).unwrap();
        let prewarm = Prewarm {
            repository: repository.0.clone(),
            branch: "main".into(),
            os: None,
            host: None,
            builds: vec![vec!["check".into()]],
        };
        let mut active = vec![None];
        let first = follow(&home.0, &prewarm, None, &mut active).unwrap();
        let (first_conn, _) = listener.accept().unwrap();
        let mut first_reader = BufReader::new(first_conn);
        let mut line = String::new();
        first_reader.read_line(&mut line).unwrap();
        assert!(line.contains("\"optional\":true"), "{line}");

        std::fs::write(repository.0.join("a.txt"), "two\n").unwrap();
        git(&repository.0, &["add", "a.txt"]);
        git(&repository.0, &["commit", "-q", "-m", "second"]);

        let second = follow(&home.0, &prewarm, Some(&first), &mut active).unwrap();
        assert_ne!(first.commit, second.commit);
        let mut byte = [0_u8; 1];
        assert_eq!(
            first_reader.read(&mut byte).unwrap(),
            0,
            "the superseded prewarm connection closed"
        );
        let (second_conn, _) = listener.accept().unwrap();
        let mut second_reader = BufReader::new(second_conn);
        line.clear();
        second_reader.read_line(&mut line).unwrap();
        assert!(line.contains("\"optional\":true"), "{line}");

        // The same commit is built again only once its builds are old.
        let same = follow(&home.0, &prewarm, Some(&second), &mut active).unwrap();
        assert_eq!(same.at, second.at, "nothing was submitted");
        let old = Built {
            at: second.at - REFRESH,
            ..second
        };
        let again = follow(&home.0, &prewarm, Some(&old), &mut active).unwrap();
        assert_eq!(again.commit, old.commit);
        assert!(again.at > old.at);
        let (_third, _) = listener.accept().unwrap();
        if let Some(build) = active.pop().flatten() {
            build.supersede();
        }
    }
}
