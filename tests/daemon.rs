//! The daemon end to end: a real daemon process, git repositories and Cargo.
#![cfg(unix)]

mod planning_end_to_end {
    use super::*;

    #[test]
    fn explicit_trees_ignore_broken_worktree_and_reuse_the_slot() {
        let daemon = Daemon::start(1);
        let repo = crate_repository(None);
        let file = repo.0.join("src/lib.rs");
        let committed = git(&repo.0, &["rev-parse", "HEAD^{tree}"]);
        std::fs::write(&file, "pub fn answer() -> u32 { 7 }\n").unwrap();
        git(&repo.0, &["add", "src/lib.rs"]);
        let unattached = git(&repo.0, &["write-tree"]);
        git(&repo.0, &["restore", "--staged", "src/lib.rs"]);
        std::fs::write(&file, "pub fn broken(").unwrap();

        for tree in [committed.trim(), unattached.trim()] {
            let output = Process::new(env!("CARGO_BIN_EXE_buildd"))
                .args(["check", "--tree", tree, "--json"])
                .current_dir(&repo.0)
                .env("BUILDD_HOME", &daemon.home.0)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            let last: Message = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
            assert!(
                matches!(last, Message::Finished { revision, outcome, .. }
                if revision.to_string() == tree && outcome.success()),
                "{stdout}"
            );

            let mut input = request(&repo.0, Command::Check, &[]);
            input.tree = Some(tree.parse().unwrap());
            let plan = client::plan(daemon.connect(), input).unwrap();
            assert_eq!(plan.revision.to_string(), tree);
            let slot = &plan.hosts[0].forecast.as_ref().unwrap().slots[0];
            assert!(!slot.new && slot.exact_history);
        }
        assert_eq!(daemon.status().slots.len(), 1);
        assert_eq!(git(&repo.0, &["write-tree"]), committed);
        assert_eq!(std::fs::read_to_string(file).unwrap(), "pub fn broken(");
    }

    #[test]
    fn exact_worktree_plans_leave_the_index_queue_and_slots_untouched() {
        let daemon = Daemon::start(1);
        let repository = crate_repository(None);
        std::fs::write(
            repository.0.join("src/lib.rs"),
            "pub fn answer() -> u32 { 7 }\n",
        )
        .unwrap();
        git(&repository.0, &["add", "src/lib.rs"]);
        std::fs::write(
            repository.0.join("src/lib.rs"),
            "pub fn answer() -> u32 { 9 }\n",
        )
        .unwrap();
        let staged = git(&repository.0, &["diff", "--cached"]);
        let unstaged = git(&repository.0, &["diff"]);
        let input = request(&repository.0, Command::Check, &[]);
        let plan = client::plan(daemon.connect(), input.clone()).unwrap();
        assert_eq!(plan.recommended_host.as_deref(), Some("local"));
        let forecast = plan.hosts[0].forecast.as_ref().unwrap();
        assert!(forecast.slots[0].new);
        assert_eq!(forecast.queue_ms, Some(0));
        assert!(forecast.historical_build_ms.is_none());
        assert!(forecast.slots[0].compile_ms.is_none());
        assert!(daemon.status().slots.is_empty());
        assert!(daemon.status().queue.is_empty());
        assert_eq!(daemon.activity().totals.builds, 0);
        assert_eq!(git(&repository.0, &["diff", "--cached"]), staged);
        assert_eq!(git(&repository.0, &["diff"]), unstaged);

        let output = Process::new(env!("CARGO_BIN_EXE_buildd"))
            .args(["plan", "check", "--json", "--exclusive"])
            .current_dir(&repository.0)
            .env("BUILDD_HOME", &daemon.home.0)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json: buildd::protocol::Plan = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json.revision, plan.revision);
        assert!(
            json.hosts[0]
                .forecast
                .as_ref()
                .unwrap()
                .notes
                .iter()
                .any(|note| note.contains("runs alone"))
        );
        assert_eq!(daemon.activity().totals.builds, 0);
        let output = Process::new(env!("CARGO_BIN_EXE_buildd"))
            .args(["plan", "check"])
            .current_dir(&repository.0)
            .env("BUILDD_HOME", &daemon.home.0)
            .output()
            .unwrap();
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("observation only; no reservation"));
        assert!(text.contains("unknown"));
        let output = Process::new(env!("CARGO_BIN_EXE_buildd"))
            .args(["plan", "run", "--json", "--", "touch", "should-not-run"])
            .current_dir(&repository.0)
            .env("BUILDD_HOME", &daemon.home.0)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(!repository.0.join("should-not-run").exists());
        assert!(daemon.status().slots.is_empty());

        let messages = daemon.submit(input.clone());
        assert!(outcome(&messages).success(), "{messages:?}");
        assert!(messages.iter().any(|message| matches!(message,
            Message::Started { revision, .. } if revision == &plan.revision)));
        let warm = client::plan(daemon.connect(), input).unwrap();
        let forecast = warm.hosts[0].forecast.as_ref().unwrap();
        assert!(!forecast.slots[0].new);
        assert!(forecast.slots[0].exact_history);
        assert!(forecast.historical_build_ms.is_some());
        assert_eq!(daemon.activity().totals.builds, 1);
    }

    #[test]
    fn remote_plans_do_not_create_mirrors_or_upload_source() {
        let hosts = RemoteHost::start();
        let repository = crate_repository(None);
        let mut input = request(&repository.0, Command::Check, &[]);
        input.os = Some(hosts.os.into());
        let plan = client::plan(hosts.local.connect(), input.clone()).unwrap();
        assert_eq!(plan.recommended_host.as_deref(), Some("far"));
        let remote = plan
            .hosts
            .iter()
            .find(|host| host.host.name == "far")
            .unwrap();
        assert!(remote.exclusion.is_none());
        assert!(remote.transfer_ms.is_none());
        let forecast = remote.forecast.as_ref().unwrap();
        assert!(forecast.slots[0].new);
        assert!(forecast.slots[0].compile_ms.is_none());
        assert!(hosts.local.status().slots.is_empty());
        assert!(hosts.remote.status().slots.is_empty());
        assert!(!hosts.remote.home.0.join("mirrors").exists());
        assert_eq!(hosts.remote.activity().totals.builds, 0);

        let built = hosts.local.submit(input.clone());
        assert!(outcome(&built).success(), "{built:?}");
        let same = client::plan(hosts.local.connect(), input.clone()).unwrap();
        let forecast = same.hosts[0].forecast.as_ref().unwrap();
        assert!(forecast.slots[0].exact_history);
        assert_eq!(forecast.slots[0].source_work, Some(0));
        let mirrors = std::fs::read_dir(hosts.remote.home.0.join("mirrors"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(mirrors.len(), 1);
        let references = git(&mirrors[0], &["show-ref"]);
        std::fs::write(
            repository.0.join("src/lib.rs"),
            "pub fn answer() -> u32 { 10 }\n",
        )
        .unwrap();
        let changed = client::plan(hosts.local.connect(), input).unwrap();
        assert_ne!(changed.revision, same.revision);
        let forecast = changed.hosts[0].forecast.as_ref().unwrap();
        assert!(forecast.slots[0].source_work.is_none());
        assert!(forecast.slots[0].compile_ms.is_none());
        assert_eq!(git(&mirrors[0], &["show-ref"]), references);
        assert_eq!(hosts.remote.activity().totals.builds, 1);
    }

    #[test]
    fn planning_refuses_invalid_input_and_explains_unavailable_hosts() {
        let daemon = Daemon::start(1);
        let repository = crate_repository(None);
        let invalid = request(&repository.0, Command::Check, &["--target-dir", "/other"]);
        assert!(client::plan(daemon.connect(), invalid).is_err());
        let mut unknown = request(&repository.0, Command::Check, &[]);
        unknown.host = Some("missing".into());
        assert!(
            client::plan(daemon.connect(), unknown)
                .unwrap_err()
                .contains("unknown build host")
        );
        client::drain(daemon.connect(), true).unwrap();
        let plan = client::plan(
            daemon.connect(),
            request(&repository.0, Command::Check, &[]),
        )
        .unwrap();
        assert!(plan.recommended_host.is_none());
        assert!(
            plan.hosts[0]
                .exclusion
                .as_ref()
                .unwrap()
                .contains("draining")
        );
        assert!(daemon.status().slots.is_empty());
        client::drain(daemon.connect(), false).unwrap();
        client::set_host(daemon.connect(), "local".into(), false).unwrap();
        let plan = client::plan(
            daemon.connect(),
            request(&repository.0, Command::Check, &[]),
        )
        .unwrap();
        assert!(plan.recommended_host.is_none());
        assert!(
            plan.hosts[0]
                .exclusion
                .as_ref()
                .unwrap()
                .contains("disabled")
        );
    }
}

#[test]
fn cache_capabilities_and_foreign_owner_round_trip() {
    use buildd::cache::{Operation, Refusal, Response};
    let daemon = Daemon::start(1);
    let Response::Capabilities(capabilities) =
        client::cache(daemon.connect(), None, Operation::Capabilities).unwrap()
    else {
        panic!("typed capabilities");
    };
    assert_eq!(capabilities.protocol, 2);
    let mut owner = capabilities.owner;
    let Response::Slots { slots, next, .. } = client::cache(
        daemon.connect(),
        None,
        Operation::Slots {
            owner: owner.clone(),
            after: None,
        },
    )
    .unwrap() else {
        panic!("typed slot listing");
    };
    assert!(slots.is_empty());
    assert!(next.is_none());
    owner.host = "foreign".into();
    assert_eq!(
        client::cache(
            daemon.connect(),
            None,
            Operation::Slots { owner, after: None }
        )
        .unwrap(),
        Response::Refused {
            reason: Refusal::ForeignOwner
        }
    );
}

mod cache_end_to_end {
    use super::*;
    use buildd::cache::{Inventory, Operation, Outcome, Preview, Refusal, Response};
    use std::io::{BufRead as _, BufReader, Write as _};

    // All artifact mutation and cleanup in these tests is under this daemon's
    // temporary home. Its slot and source checkout are created by a real build.
    fn fixture() -> (Daemon, TempDir, PathBuf) {
        let daemon = Daemon::start(1);
        let repository = crate_repository(None);
        let built = daemon.build(&repository.0, Command::Check, &[]);
        assert!(super::outcome(&built).success(), "{built:#?}");
        let projects = std::fs::read_dir(daemon.home.0.join("slots"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(projects.len(), 1);
        let target = projects[0].join("0/target");
        for directory in [
            "debug/deps",
            "debug/.fingerprint/pkg-aaaaaaaaaaaaaaaa",
            "debug/incremental/approval-unselected",
        ] {
            std::fs::create_dir_all(target.join(directory)).unwrap();
        }
        for path in [
            "debug/deps/pkg-aaaaaaaaaaaaaaaa",
            "debug/.fingerprint/pkg-aaaaaaaaaaaaaaaa/file",
            "debug/incremental/approval-unselected/file",
            "debug/approval-keep",
        ] {
            std::fs::write(target.join(path), [7_u8; 8192]).unwrap();
        }
        std::fs::write(daemon.home.0.join("approval-keep.log"), "keep").unwrap();
        (daemon, repository, target)
    }

    fn operate(daemon: &Daemon, operation: Operation) -> Response {
        let owner = match &operation {
            Operation::Preview { owner, .. } | Operation::PreviewStatus { owner, .. } => {
                Some(owner.clone())
            }
            _ => None,
        };
        let until = Instant::now() + Duration::from_secs(5);
        let mut response = client::cache(daemon.connect(), None, operation).unwrap();
        loop {
            assert!(
                Instant::now() < until,
                "cache owner work did not complete: {response:?}"
            );
            let next = match &response {
                Response::Preparing { preparation } => Operation::PreviewStatus {
                    owner: owner.clone().expect("preparation owner"),
                    preparation: preparation.clone(),
                },
                Response::Receipt {
                    preview,
                    executing: true,
                    ..
                } => Operation::Receipt {
                    preview: preview.clone(),
                },
                _ => return response,
            };
            response = client::cache(daemon.connect(), None, next).unwrap();
        }
    }

    fn inventory(daemon: &Daemon) -> Inventory {
        let Response::Capabilities(capabilities) = operate(daemon, Operation::Capabilities) else {
            panic!("cache capabilities");
        };
        let Response::Slots {
            slots, next: None, ..
        } = operate(
            daemon,
            Operation::Slots {
                owner: capabilities.owner.clone(),
                after: None,
            },
        )
        else {
            panic!("fixture slot listing")
        };
        let Response::Inventory(mut inventory) = operate(
            daemon,
            Operation::Inventory {
                owner: capabilities.owner,
                slots: slots.into_iter().map(|slot| slot.id).collect(),
            },
        ) else {
            panic!("cache inventory");
        };
        while inventory.items.is_empty() && inventory.next.is_some() && !inventory.complete {
            let Response::Inventory(page) = operate(
                daemon,
                Operation::InventoryPage {
                    owner: inventory.owner.clone(),
                    inventory: inventory.revision.clone(),
                    after: inventory.next.take().unwrap(),
                },
            ) else {
                panic!("inventory progress")
            };
            inventory = page;
        }
        inventory
    }

    fn preview(daemon: &Daemon, inventory: &Inventory) -> Preview {
        let item = inventory
            .items
            .iter()
            .find(|item| item.unit.as_deref() == Some("debug/aaaaaaaaaaaaaaaa"))
            .unwrap();
        let Response::Preview(preview) = operate(
            daemon,
            Operation::Preview {
                owner: inventory.owner.clone(),
                inventory: inventory.revision.clone(),
                items: vec![item.id.clone()],
            },
        ) else {
            panic!("exact cleanup preview");
        };
        preview
    }

    #[test]
    fn cache_cleanup_preview_is_inert_and_receipt_replay_is_exact() {
        let (daemon, repository, target) = fixture();
        let inventory = inventory(&daemon);
        assert!(inventory.complete, "{inventory:?}");
        let preview = preview(&daemon, &inventory);
        let artifact = target.join("debug/deps/pkg-aaaaaaaaaaaaaaaa");
        assert!(artifact.exists());
        let pending = Response::Receipt {
            preview: preview.clone(),
            result: None,
            executing: false,
        };
        assert_eq!(
            operate(
                &daemon,
                Operation::Receipt {
                    preview: preview.clone()
                }
            ),
            pending
        );

        let mut changed = preview.clone();
        changed.items[0].reclaimable_bytes = Some(changed.items[0].reclaimable_bytes.unwrap() + 1);
        assert_eq!(
            operate(&daemon, Operation::Execute { preview: changed }),
            Response::Refused {
                reason: Refusal::PayloadChanged
            }
        );
        assert!(artifact.exists());

        let cancelled = self::preview(&daemon, &inventory);
        let cancelled_receipt = Response::Receipt {
            preview: cancelled.clone(),
            result: Some(Outcome::Cancelled),
            executing: false,
        };
        assert_eq!(
            operate(
                &daemon,
                Operation::Cancel {
                    preview: cancelled.clone()
                }
            ),
            cancelled_receipt
        );
        assert_eq!(
            operate(&daemon, Operation::Execute { preview: cancelled }),
            cancelled_receipt
        );
        assert!(artifact.exists());

        assert_eq!(
            operate(
                &daemon,
                Operation::ReleaseInventory {
                    owner: inventory.owner.clone(),
                    inventory: inventory.revision.clone(),
                }
            ),
            Response::Released {
                inventory: inventory.revision.clone()
            }
        );
        assert_eq!(
            operate(
                &daemon,
                Operation::Receipt {
                    preview: preview.clone()
                }
            ),
            pending
        );

        let complete = Response::Receipt {
            preview: preview.clone(),
            result: Some(Outcome::Completed {
                removed: vec![preview.items[0].id.clone()],
            }),
            executing: false,
        };
        assert_eq!(
            operate(
                &daemon,
                Operation::Execute {
                    preview: preview.clone()
                }
            ),
            complete
        );
        assert!(!artifact.exists());
        assert!(
            !target
                .join("debug/.fingerprint/pkg-aaaaaaaaaaaaaaaa")
                .exists()
        );
        for path in [
            "debug/incremental/approval-unselected/file",
            "debug/approval-keep",
        ] {
            assert_eq!(std::fs::read(target.join(path)).unwrap(), [7_u8; 8192]);
        }
        assert_eq!(
            std::fs::read_to_string(daemon.home.0.join("approval-keep.log")).unwrap(),
            "keep"
        );
        assert!(repository.0.join("src/lib.rs").exists());
        assert!(target.parent().unwrap().join("src/src/lib.rs").exists());
        let record: serde_json::Value = serde_json::from_slice(
            &std::fs::read(target.parent().unwrap().join("record.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(record["units"], serde_json::json!({}));
        assert_eq!(record["compilations"], serde_json::json!([]));
        assert!(
            record
                .get("passed")
                .is_none_or(|passed| passed.as_array().unwrap().is_empty())
        );

        // A replay returns the original outcome; it must not delete a new
        // artifact that subsequently occupies the formerly approved path.
        std::fs::write(&artifact, "new artifact").unwrap();
        assert_eq!(
            operate(
                &daemon,
                Operation::Execute {
                    preview: preview.clone()
                }
            ),
            complete
        );
        assert_eq!(operate(&daemon, Operation::Receipt { preview }), complete);
        assert_eq!(std::fs::read_to_string(artifact).unwrap(), "new artifact");
    }

    #[test]
    fn cache_owned_execution_survives_requester_disconnect_and_keeps_status_responsive() {
        let (daemon, _, target) = fixture();
        let group = target.join("debug/incremental/approval-unselected");
        for index in 0..2000 {
            std::fs::write(group.join(format!("artifact-{index:04}")), "artifact").unwrap();
        }
        let inventory = inventory(&daemon);
        let item = inventory
            .items
            .iter()
            .find(|item| {
                item.unit.is_none() && item.reclaimable_bytes.is_some_and(|bytes| bytes > 100_000)
            })
            .expect("large measured incremental scope");
        let Response::Preview(preview) = operate(
            &daemon,
            Operation::Preview {
                owner: inventory.owner.clone(),
                inventory: inventory.revision.clone(),
                items: vec![item.id.clone()],
            },
        ) else {
            panic!("approval");
        };
        let mut requester = daemon.connect();
        serde_json::to_writer(
            &mut requester,
            &buildd::protocol::Request::Cache {
                host: None,
                operation: Operation::Execute {
                    preview: preview.clone(),
                },
            },
        )
        .unwrap();
        requester.write_all(b"\n").unwrap();
        let mut line = String::new();
        let mut requester = BufReader::new(requester);
        requester.read_line(&mut line).unwrap();
        let response: Result<Response, buildd::client::CacheError> =
            serde_json::from_str(&line).unwrap();
        assert!(
            matches!(
                response.unwrap(),
                Response::Receipt {
                    executing: true,
                    result: None,
                    ..
                }
            ),
            "acceptance owns execution before a worker completion"
        );
        drop(requester);
        let status = daemon.connect();
        status
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        assert_eq!(
            client::status(status).unwrap().slots.len(),
            1,
            "status is serviced by the event loop while filesystem work has its own worker"
        );
        assert!(matches!(
            operate(
                &daemon,
                Operation::Receipt {
                    preview: preview.clone()
                }
            ),
            Response::Receipt {
                result: Some(Outcome::Completed { .. }),
                executing: false,
                ..
            }
        ));
        let completed = operate(
            &daemon,
            Operation::Receipt {
                preview: preview.clone(),
            },
        );
        assert_eq!(operate(&daemon, Operation::Execute { preview }), completed);
        assert!(!group.exists());
        assert!(target.join("debug/deps/pkg-aaaaaaaaaaaaaaaa").exists());
    }

    #[test]
    fn cache_remote_forwarding_preserves_typed_failures_and_old_daemon_rejection() {
        use buildd::client::CacheError;
        use std::os::unix::fs::PermissionsExt as _;

        // Only this fixture daemon gets a PATH containing the fixture SSH.
        // Exercise its actual request dispatch and forwarding wire boundary
        // without contacting hosts or changing the process-wide environment.
        let commands = TempDir::new();
        let ssh = commands.0.join("ssh");
        std::fs::write(
            &ssh,
            r#"#!/usr/bin/env python3
import json, sys
request = json.loads(sys.stdin.readline())
assert request == {'type':'cache', 'host':None, 'operation':{'operation':'capabilities'}}
sys.stdout.write(sys.argv[-1] + '\n')
sys.stdout.flush()
"#,
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut paths = vec![commands.0.clone()];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let path = std::env::join_paths(paths).unwrap();
        let cases = [
            (
                "transport",
                serde_json::to_string(&Err::<Response, _>(CacheError::Transport(
                    "fixture remote transport lost".into(),
                )))
                .unwrap(),
            ),
            (
                "invalid",
                serde_json::to_string(&Err::<Response, _>(CacheError::InvalidResponse(
                    "fixture invalid reply".into(),
                )))
                .unwrap(),
            ),
            (
                "old",
                serde_json::to_string(&Message::Rejected {
                    reason: "fixture unsupported cache request".into(),
                })
                .unwrap(),
            ),
            ("malformed", "{}".into()),
            (
                "valid",
                serde_json::to_string(&Ok::<_, CacheError>(Response::Refused {
                    reason: Refusal::Busy,
                }))
                .unwrap(),
            ),
        ];
        let remote_os = if std::env::consts::OS == "linux" {
            "macos"
        } else {
            "linux"
        };
        let mut config = "slots = 1\njobs = 4\nmin_free_gib = 0\n".to_owned();
        for (name, reply) in &cases {
            config.push_str(&format!(
                "\n[[remote]]\nname = {name:?}\nssh = \"fixture\"\nos = {remote_os:?}\ncommand = {}\n",
                serde_json::to_string(reply).unwrap()
            ));
        }
        let daemon = Daemon::configured_path(&config, Some(&path));
        let ask = |host: &str| {
            client::cache(daemon.connect(), Some(host.into()), Operation::Capabilities)
        };
        assert!(
            matches!(ask("transport"), Err(CacheError::Transport(reason)) if reason.contains("fixture remote transport lost"))
        );
        assert!(
            matches!(ask("invalid"), Err(CacheError::InvalidResponse(reason)) if reason.contains("fixture invalid reply"))
        );
        assert!(
            matches!(ask("old"), Err(CacheError::Rejected(reason)) if reason.contains("fixture unsupported cache request"))
        );
        assert!(matches!(
            ask("malformed"),
            Err(CacheError::InvalidResponse(_))
        ));
        assert_eq!(
            ask("valid"),
            Ok(Response::Refused {
                reason: Refusal::Busy
            })
        );
        assert!(
            matches!(ask("absent"), Err(CacheError::Rejected(reason)) if reason.contains("unknown cache host"))
        );
    }

    #[test]
    fn cache_changed_targets_are_terminal_refusals_and_symlink_leaves_preserve_sources() {
        let (daemon, _repository, target) = fixture();
        let inventory = inventory(&daemon);
        assert!(inventory.complete, "{inventory:?}");
        let preview = preview(&daemon, &inventory);
        let artifact = target.join("debug/deps/pkg-aaaaaaaaaaaaaaaa");
        std::fs::write(&artifact, [9_u8; 8193]).unwrap();
        let refused = Response::Receipt {
            preview: preview.clone(),
            result: Some(Outcome::Refused {
                reason: Refusal::Changed,
            }),
            executing: false,
        };
        assert_eq!(
            operate(
                &daemon,
                Operation::Execute {
                    preview: preview.clone()
                }
            ),
            refused
        );
        assert_eq!(operate(&daemon, Operation::Receipt { preview }), refused);
        assert_eq!(std::fs::read(&artifact).unwrap(), [9_u8; 8193]);
        assert!(
            target
                .join("debug/.fingerprint/pkg-aaaaaaaaaaaaaaaa/file")
                .exists()
        );
        let source = target.parent().unwrap().join("src/src/lib.rs");
        let before = std::fs::read(&source).unwrap();
        let link = target.join("debug/incremental/approval-link");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        let fresh = self::inventory(&daemon);
        assert!(fresh.complete, "{fresh:?}");
        let Response::Preview(preview) = operate(
            &daemon,
            Operation::Preview {
                owner: fresh.owner.clone(),
                inventory: fresh.revision.clone(),
                items: fresh
                    .items
                    .iter()
                    .filter(|item| item.unit.is_none())
                    .map(|item| item.id.clone())
                    .collect(),
            },
        ) else {
            panic!("symlink leaf preview")
        };
        assert!(matches!(
            operate(&daemon, Operation::Execute { preview }),
            Response::Receipt {
                result: Some(Outcome::Completed { .. }),
                ..
            }
        ));
        assert!(std::fs::symlink_metadata(link).is_err());
        assert_eq!(std::fs::read(source).unwrap(), before);
    }
}

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use buildd::cargo::{Command, Operation};
use buildd::client;
use buildd::protocol::{
    Activity, BuildRequest, DiskWait, EventKind, Headroom, Message, Outcome, Status, Wait,
};

#[test]
fn serve_publishes_a_queued_frame_before_waiting_for_more_output_and_relays_eof() {
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::os::unix::net::UnixListener;
    use std::process::Stdio;

    let home = TempDir::new();
    let listener = UnixListener::bind(home.0.join("sock")).unwrap();
    let queued = b"{\"type\":\"queued\",\"revision\":\"abc\"}\n";
    let withdrawn = b"{\"type\":\"rejected\",\"reason\":\"withdrawn\"}\n";
    let mut serve = Process::new(env!("CARGO_BIN_EXE_buildd"))
        .arg("serve")
        .env("BUILDD_HOME", &home.0)
        .env_remove("BUILDD_SOCKET")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let daemon = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut input = BufReader::new(stream.try_clone().unwrap());
        let mut request = String::new();
        input.read_line(&mut request).unwrap();
        assert_eq!(request, "{\"type\":\"status\"}\n");
        stream.write_all(queued).unwrap();
        // The next message cannot arrive until the requester withdraws.
        // Waiting must leave the already-published stdout pipe readable.
        let mut tail = Vec::new();
        input.read_to_end(&mut tail).unwrap();
        assert!(tail.is_empty());
        stream.write_all(withdrawn).unwrap();
    });
    let mut input = serve.stdin.take().unwrap();
    input.write_all(b"{\"type\":\"status\"}\n").unwrap();
    let output = serve.stdout.take().unwrap();
    let (published, publication) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut output = BufReader::new(output);
        let mut frame = Vec::new();
        output.read_until(b'\n', &mut frame).unwrap();
        published.send(frame).unwrap();
        let mut rest = Vec::new();
        output.read_to_end(&mut rest).unwrap();
        rest
    });
    let first = publication.recv_timeout(Duration::from_secs(2));
    // Release the fixture even when the first frame was stranded. This
    // lets the old splice finish too, so a regression fails without hanging.
    drop(input);
    assert!(serve.wait().unwrap().success());
    let rest = reader.join().unwrap();
    daemon.join().unwrap();
    assert_eq!(
        first.expect("queued frame arrives before requester EOF"),
        queued
    );
    assert_eq!(rest, withdrawn);
}

/// A temporary directory, removed when dropped. Its path is short: socket
/// paths are limited to about a hundred bytes.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bd-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(std::fs::canonicalize(&path).unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A daemon process with its own home, killed when dropped.
struct Daemon {
    home: TempDir,
    process: Child,
}

impl Daemon {
    /// A daemon with no floor of free disk: the machine's own free disk must
    /// not decide what these tests see.
    fn start(slots: usize) -> Self {
        Self::configured(&format!("slots = {slots}\njobs = 4\nmin_free_gib = 0\n"))
    }

    fn configured(config: &str) -> Self {
        Self::configured_path(config, None)
    }

    fn configured_path(config: &str, path: Option<&std::ffi::OsStr>) -> Self {
        let home = TempDir::new();
        let config = format!("build_headroom_gib = 0\n{config}");
        std::fs::write(home.0.join("config.toml"), config).unwrap();
        let mut command = Process::new(env!("CARGO_BIN_EXE_buildd"));
        command.arg("daemon").env("BUILDD_HOME", &home.0);
        if let Some(path) = path {
            command.env("PATH", path);
        }
        let process = command.spawn().unwrap();
        let daemon = Self { home, process };
        let deadline = Instant::now() + Duration::from_secs(10);
        while client::connect(&daemon.home.0).is_err() {
            assert!(Instant::now() < deadline, "the daemon listens");
            std::thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    /// Stops the daemon and starts another for the same home, which reads
    /// its configuration again.
    fn restart(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        self.process = Process::new(env!("CARGO_BIN_EXE_buildd"))
            .arg("daemon")
            .env("BUILDD_HOME", &self.home.0)
            .spawn()
            .unwrap();
        wait_until("the restarted daemon listens", || {
            client::connect(&self.home.0).is_ok()
        });
    }

    fn connect(&self) -> UnixStream {
        client::connect(&self.home.0).unwrap()
    }

    fn status(&self) -> Status {
        client::status(self.connect()).unwrap()
    }

    fn activity(&self) -> Activity {
        client::activity(self.connect()).unwrap()
    }

    /// Builds and collects every message.
    fn build(&self, directory: &Path, command: Command, args: &[&str]) -> Vec<Message> {
        self.submit(request(directory, command, args))
    }

    /// Sends `request` and collects every message.
    fn submit(&self, request: BuildRequest) -> Vec<Message> {
        let mut messages = Vec::new();
        client::build(self.connect(), request, |message| {
            messages.push(message.clone());
        })
        .unwrap();
        messages
    }
}

/// A daemon and the remote host it builds on for another OS: a second
/// daemon on this machine, reached through an `ssh` that runs the remote
/// command here.
struct RemoteHost {
    local: Daemon,
    remote: Daemon,
    /// The OS the remote host builds for, as requests name it.
    os: &'static str,
    _commands: TempDir,
}

impl RemoteHost {
    fn start() -> Self {
        Self::for_os(if std::env::consts::OS == "linux" {
            "macos"
        } else {
            "linux"
        })
    }

    fn for_os(os: &'static str) -> Self {
        Self::with_remote(os, Daemon::start(1))
    }

    fn with_remote(os: &'static str, remote: Daemon) -> Self {
        use std::os::unix::fs::PermissionsExt as _;

        let commands = TempDir::new();
        let ssh = commands.0.join("ssh");
        std::fs::write(
            &ssh,
            "#!/bin/sh\nfor last; do :; done\nexec sh -c \"$last\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut paths = vec![commands.0.clone()];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let path = std::env::join_paths(paths).unwrap();
        let serve = format!(
            "BUILDD_HOME='{}' '{}' serve",
            remote.home.0.display(),
            env!("CARGO_BIN_EXE_buildd")
        );
        let local = Daemon::configured_path(
            &format!(
                "slots = 1\njobs = 4\nmin_free_gib = 0\n\n[[remote]]\nname = \"far\"\n\
                 ssh = \"fixture\"\nos = {os:?}\ncommand = {}\n",
                serde_json::to_string(&serve).unwrap()
            ),
            Some(&path),
        );
        Self {
            local,
            remote,
            os,
            _commands: commands,
        }
    }
}

mod exclusive_end_to_end {
    use super::*;
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc::{Receiver, channel};

    fn submit(
        daemon: &Daemon,
        request: BuildRequest,
    ) -> (std::thread::JoinHandle<Vec<Message>>, Receiver<Message>) {
        let stream = daemon.connect();
        let (events, received) = channel();
        let client = std::thread::spawn(move || {
            let mut messages = Vec::new();
            client::build(stream, request, |message| {
                messages.push(message.clone());
                events.send(message.clone()).unwrap();
            })
            .unwrap();
            messages
        });
        (client, received)
    }

    fn accept(listener: &UnixListener) -> UnixStream {
        let mut ready = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: the listener owns this live descriptor throughout poll.
        assert_eq!(
            unsafe { libc::poll(&raw mut ready, 1, 5000) },
            1,
            "command reaches its gate"
        );
        listener.accept().unwrap().0
    }

    fn queued(events: &Receiver<Message>) {
        loop {
            match events.recv_timeout(Duration::from_secs(5)).unwrap() {
                Message::Queued { .. } => return,
                Message::Stderr { .. } => {} // Source-upload progress precedes admission.
                other => panic!("expected queue admission, got {other:?}"),
            }
        }
    }

    fn holds_the_host(coordinator: &Daemon, building: &Daemon, host: &str) {
        let first_repository = crate_repository(None);
        let exclusive_repository = crate_repository(None);
        let gates = TempDir::new();
        let socket = gates.0.join("gate");
        let gate = UnixListener::bind(&socket).unwrap();
        let script = format!(
            "import socket\ns=socket.socket(socket.AF_UNIX)\ns.connect({socket:?})\nassert s.recv(1)==b'x'\n"
        );
        let mut first = run_request(&first_repository.0, &["python3", "-c", &script]);
        first.host = Some(host.into());
        let (first, first_events) = submit(coordinator, first);
        queued(&first_events);
        let mut first_gate = accept(&gate);

        let mut exclusive = run_request(&exclusive_repository.0, &["python3", "-c", &script]);
        exclusive.host = Some(host.into());
        exclusive.exclusive = true;
        let (exclusive_client, exclusive_events) = submit(coordinator, exclusive.clone());
        queued(&exclusive_events);
        let plan = client::plan(coordinator.connect(), exclusive).unwrap();
        let forecast = plan
            .hosts
            .iter()
            .find(|plan| plan.host.name == host)
            .unwrap()
            .forecast
            .as_ref()
            .unwrap();
        assert_eq!(forecast.queue_ms, None);
        assert!(
            forecast
                .notes
                .iter()
                .any(|note| note.contains("all active builds"))
        );

        let mut later = run_request(&first_repository.0, &["true"]);
        later.host = Some(host.into());
        let (later_client, later_events) = submit(coordinator, later.clone());
        queued(&later_events);
        let status = building.status();
        assert_eq!(status.capacity, 3);
        assert_eq!(
            status
                .slots
                .iter()
                .filter(|slot| slot.build.is_some())
                .count(),
            1
        );
        assert_eq!(status.queue.len(), 2);
        assert!(status.queue[0].exclusive);
        assert!(!status.queue[1].exclusive);

        first_gate.write_all(b"x").unwrap();
        let messages = first.join().unwrap();
        assert!(outcome(&messages).success(), "{messages:?}");
        let mut exclusive_gate = accept(&gate);
        let status = building.status();
        let active = status
            .slots
            .iter()
            .filter_map(|slot| slot.build.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(active.len(), 1);
        assert!(active[0].exclusive);
        assert_eq!(status.queue.len(), 1);
        let plan = client::plan(coordinator.connect(), later).unwrap();
        let forecast = plan
            .hosts
            .iter()
            .find(|plan| plan.host.name == host)
            .unwrap()
            .forecast
            .as_ref()
            .unwrap();
        assert!(
            forecast
                .notes
                .iter()
                .any(|note| note.contains("exclusive work holds admission"))
        );

        exclusive_gate.write_all(b"x").unwrap();
        let messages = exclusive_client.join().unwrap();
        assert!(outcome(&messages).success(), "{messages:?}");
        let messages = later_client.join().unwrap();
        assert!(outcome(&messages).success(), "{messages:?}");
        assert!(building.status().queue.is_empty());
    }

    const CONFIG: &str = "slots = 3\njobs = 4\ntest_jobs = 1\nmin_free_gib = 0\nmemory_gib = 8\nunmeasured_memory_gib = 1\n";

    #[test]
    fn local_commands_reserve_all_repositories_despite_spare_slots_and_memory() {
        let daemon = Daemon::configured(CONFIG);
        holds_the_host(&daemon, &daemon, "local");
    }

    #[test]
    fn remote_commands_enforce_isolation_at_the_building_daemon() {
        let hosts = RemoteHost::with_remote(std::env::consts::OS, Daemon::configured(CONFIG));
        holds_the_host(&hosts.local, &hosts.remote, "far");
        assert!(hosts.local.status().slots.is_empty());
    }
}

#[test]
fn automatic_routing_honors_same_os_hosts_and_persistent_policy() {
    let mut hosts = RemoteHost::for_os(std::env::consts::OS);
    let repository = crate_repository(None);
    client::set_host(hosts.local.connect(), "local".into(), false).unwrap();
    let request = run_request(&repository.0, &["sh", "-c", "printf 'selected remote\\n'"]);
    let messages = hosts.local.submit(request.clone());
    assert!(outcome(&messages).success(), "{messages:?}");
    assert!(
        messages.iter().any(
            |message| matches!(message, Message::Started {slot, ..} if slot.starts_with("far:"))
        ),
        "{messages:?}"
    );
    assert_eq!(hosts.remote.activity().totals.builds, 1);
    let mut local = request.clone();
    local.host = Some("local".into());
    let rejected = |messages: Vec<Message>| match messages.last() {
        Some(Message::Rejected { reason }) => reason.clone(),
        _ => panic!("expected a rejection: {messages:?}"),
    };
    assert_eq!(
        rejected(hosts.local.submit(local)),
        "no build host accepts this request: local: host is disabled; \
         far: excluded by the request's host, OS or artifact destination"
    );
    client::set_host(hosts.local.connect(), "far".into(), false).unwrap();
    assert_eq!(
        rejected(hosts.local.submit(request.clone())),
        "no build host accepts this request: local: host is disabled; far: host is disabled"
    );
    hosts.local.restart();
    assert!(
        client::hosts(hosts.local.connect())
            .unwrap()
            .iter()
            .all(|host| !host.enabled)
    );
    client::set_host(hosts.local.connect(), "local".into(), true).unwrap();
    assert!(outcome(&hosts.local.submit(request)).success());
}

#[test]
fn the_daemon_a_client_asks_records_how_long_it_waited_wherever_it_was_built() {
    let hosts = RemoteHost::for_os(std::env::consts::OS);
    let repository = crate_repository(None);
    let mut request = run_request(&repository.0, &["sh", "-c", "printf 'far\\n'"]);
    request.host = Some("far".into());
    let messages = hosts.local.submit(request);
    assert!(outcome(&messages).success(), "{messages:?}");
    let waits = client::waits(hosts.local.connect(), 1).unwrap();
    assert_eq!(waits.all.requests, 1, "{waits:?}");
    assert!(waits.all.waited_ms > 0);
    assert_eq!(waits.hosts[0].name, "far");
    assert_eq!(waits.commands[0].name, "run");
    // The remote host built it, but only the daemon asked records the wait.
    assert_eq!(
        client::waits(hosts.remote.connect(), 1)
            .unwrap()
            .all
            .requests,
        0
    );
}

#[test]
fn a_build_a_host_gives_up_before_starting_goes_to_the_next_host() {
    // The remote's larger memory budget ranks it first; its upload fails.
    let hosts = RemoteHost::with_remote(
        std::env::consts::OS,
        Daemon::configured("slots = 1\njobs = 4\nmin_free_gib = 0\nmemory_gib = 100000\n"),
    );
    std::fs::write(
        hosts._commands.0.join("ssh"),
        "#!/bin/sh\nfor last; do :; done\ncase \"$last\" in\n\
         git-receive-pack*) echo 'no upload here' >&2; exit 1 ;;\n\
         *) exec sh -c \"$last\" ;;\nesac\n",
    )
    .unwrap();
    let repository = crate_repository(None);
    let messages = hosts.local.submit(run_request(
        &repository.0,
        &["sh", "-c", "printf 'built\\n'"],
    ));
    assert!(outcome(&messages).success(), "{messages:?}");
    assert!(
        messages.iter().any(|message| matches!(
            message,
            Message::Stderr { line } if line.starts_with("buildd: far gave the build up before starting it")
        )),
        "{messages:?}"
    );
    assert!(
        messages.iter().any(
            |message| matches!(message, Message::Started { slot, .. } if !slot.starts_with("far:"))
        ),
        "{messages:?}"
    );
    assert_eq!(hosts.remote.activity().totals.builds, 0);
}

#[test]
fn withdrawing_during_upload_stops_git_and_its_ssh_child() {
    use std::io::{Read as _, Write as _};
    use std::os::fd::AsRawFd as _;
    let hosts = RemoteHost::start();
    let repository = crate_repository(None);
    let events = hosts._commands.0.join("upload-events");
    let listener = std::os::unix::net::UnixListener::bind(&events).unwrap();
    let fixture = hosts._commands.0.join("upload.py");
    std::fs::write(&fixture, format!("import signal,socket\ns=socket.socket(socket.AF_UNIX)\ns.connect({events:?})\ns.sendall(b'R')\nsignal.pause()\n")).unwrap();
    std::fs::write(hosts._commands.0.join("ssh"), format!("#!/bin/sh\nfor last; do :; done\ncase \"$last\" in\ngit-receive-pack*) exec python3 '{fixture}' ;;\n*) exec sh -c \"$last\" ;;\nesac\n", fixture=fixture.display())).unwrap();
    let mut stream = hosts.local.connect();
    let mut request = run_request(&repository.0, &["true"]);
    request.host = Some("far".into());
    let mut bytes = serde_json::to_vec(&buildd::protocol::Request::Build(request)).unwrap();
    bytes.push(b'\n');
    stream.write_all(&bytes).unwrap();
    let mut ready = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: the listener owns this live descriptor throughout poll.
    assert_eq!(
        unsafe { libc::poll(&raw mut ready, 1, 5000) },
        1,
        "upload reaches the fixture"
    );
    let (mut event, _) = listener.accept().unwrap();
    event
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    event.read_exact(&mut [0]).unwrap();
    stream.shutdown(std::net::Shutdown::Both).unwrap();
    assert_eq!(
        event.read(&mut [0]).unwrap(),
        0,
        "the upload's SSH child ends on withdrawal"
    );
    assert_eq!(
        hosts.remote.activity().totals.builds,
        0,
        "withdrawn before submission"
    );
    // The client went away; the host did not give the build up.
    wait_until("the coordinator records the withdrawal", || {
        client::waits(hosts.local.connect(), 1)
            .unwrap()
            .all
            .requests
            == 1
    });
    let waits = client::waits(hosts.local.connect(), 1).unwrap();
    assert_eq!(
        (waits.withdrawn, waits.rejected, waits.passed_on),
        (1, 0, 0),
        "{waits:?}"
    );
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn request(directory: &Path, command: Command, args: &[&str]) -> BuildRequest {
    BuildRequest {
        directory: directory.to_owned(),
        tree: None,
        operation: Operation {
            command,
            args: args.iter().map(|argument| (*argument).to_owned()).collect(),
            rustflags: Vec::new(),
            kept_target: None,
            env: std::collections::BTreeMap::new(),
        },
        label: None,
        copy_to: None,
        rerun_all: false,
        exclusive: false,
        urgent: false,
        optional: false,
        os: None,
        host: None,
    }
}

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = Process::new("git")
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// A committed crate named `fixture`, with `build_script` as its build.rs.
fn crate_repository(build_script: Option<&str>) -> TempDir {
    let directory = TempDir::new();
    std::fs::create_dir(directory.0.join("src")).unwrap();
    std::fs::write(
        directory.0.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(
        directory.0.join("src/lib.rs"),
        "pub fn answer() -> u32 {\n    42\n}\n",
    )
    .unwrap();
    std::fs::write(directory.0.join(".gitignore"), "/target/\n").unwrap();
    if let Some(script) = build_script {
        std::fs::write(directory.0.join("build.rs"), script).unwrap();
    }
    git(&directory.0, &["init", "-q", "-b", "main"]);
    git(&directory.0, &["add", "--all"]);
    git(&directory.0, &["commit", "-q", "-m", "fixture"]);
    directory
}

fn outcome(messages: &[Message]) -> &Outcome {
    match messages.last() {
        Some(Message::Finished { outcome, .. }) => outcome,
        other => panic!("the last message is Finished: {other:?}"),
    }
}

fn started(messages: &[Message]) -> String {
    messages
        .iter()
        .find_map(|message| match message {
            Message::Started { revision, .. } => Some(revision.to_string()),
            _ => None,
        })
        .expect("the build started")
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_build_compiles_the_worktrees_uncommitted_content_outside_the_worktree() {
    let daemon = Daemon::start(1);
    let repository = crate_repository(None);
    std::fs::write(
        repository.0.join("src/lib.rs"),
        "pub fn answer() -> u32 {\n    \"forty-two\"\n}\n",
    )
    .unwrap();
    let broken = daemon.build(&repository.0, Command::Check, &[]);
    assert_eq!(outcome(&broken), &Outcome::Exited { code: 101 });
    let diagnostics = broken
        .iter()
        .filter_map(|message| match message {
            Message::Stdout { line } if line.contains("compiler-message") => Some(line.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        diagnostics
            .iter()
            .any(|line| line.contains("mismatched types") && line.contains("src/lib.rs")),
        "{diagnostics:#?}"
    );
    // The reported revision is the tree of what was on disk.
    git(&repository.0, &["add", "--all"]);
    assert_eq!(started(&broken), git(&repository.0, &["write-tree"]).trim());

    std::fs::write(
        repository.0.join("src/lib.rs"),
        "pub fn answer() -> u32 {\n    7\n}\n",
    )
    .unwrap();
    let fixed = daemon.build(&repository.0, Command::Test, &[]);
    assert!(outcome(&fixed).success(), "{fixed:#?}");
    assert!(
        fixed.iter().any(|message| matches!(message, Message::Stdout { line } if line.contains("test result: ok"))),
        "{fixed:#?}"
    );
    assert!(
        matches!(
            fixed.last(),
            Some(Message::Finished {
                test_ms: Some(_),
                ..
            })
        ),
        "a test build reports how long its tests ran: {fixed:#?}"
    );
    assert!(
        !repository.0.join("target").exists(),
        "nothing builds in the worktree"
    );
    let status = daemon.status();
    assert_eq!(status.slots.len(), 1);
    assert_eq!(
        status.slots[0].worktree.as_deref(),
        Some(repository.0.as_path())
    );
    // Every event also went to the event file, for hindsight.
    let events = std::fs::read_to_string(daemon.home.0.join("events.jsonl")).unwrap();
    assert_eq!(
        events.lines().count(),
        daemon.activity().events.len(),
        "{events}"
    );
}

#[test]
fn compiling_tests_without_running_does_not_enter_the_test_phase() {
    let daemon = Daemon::start(1);
    let repository = crate_repository(None);
    let messages = daemon.build(&repository.0, Command::Test, &["--no-run"]);
    assert!(outcome(&messages).success(), "{messages:#?}");
    assert!(
        matches!(
            messages.last(),
            Some(Message::Finished { test_ms: None, .. })
        ),
        "{messages:#?}"
    );
    let event = daemon
        .activity()
        .events
        .into_iter()
        .find_map(|event| match event.kind {
            buildd::protocol::EventKind::Finished { usage, .. } => usage,
            _ => None,
        })
        .expect("the compilation's resource usage");
    assert!(event.test_memory.is_none());
}

#[test]
fn executables_are_copied_out_and_rustflags_reach_the_compiler() {
    let daemon = Daemon::start(1);
    let repository = crate_repository(None);
    std::fs::create_dir(repository.0.join("src/bin")).unwrap();
    // The binary compiles only with the flag the request passes.
    std::fs::write(
        repository.0.join("src/bin/tool.rs"),
        "#[cfg(not(buildd_flag))]\ncompile_error!(\"no flag\");\nfn main() {}\n",
    )
    .unwrap();
    let out = TempDir::new();
    let mut request = request(&repository.0, Command::Build, &["--bins"]);
    request.copy_to = Some(out.0.join("bin"));
    let build = |request: BuildRequest| daemon.submit(request);

    let refused = build(request.clone());
    assert_eq!(outcome(&refused), &Outcome::Exited { code: 101 });
    assert!(!out.0.join("bin").exists(), "a failed build copies nothing");

    request.operation.rustflags = vec!["--cfg".into(), "buildd_flag".into()];
    // Copying fails under a file: the build fails although Cargo succeeded.
    std::fs::write(out.0.join("file"), "").unwrap();
    let mut blocked = request.clone();
    blocked.copy_to = Some(out.0.join("file/bin"));
    let not_copied = build(blocked);
    assert!(
        matches!(outcome(&not_copied), Outcome::Failed { reason } if reason.contains("could not create")),
        "{not_copied:#?}"
    );
    let built = build(request);
    assert!(outcome(&built).success(), "{built:#?}");
    let copy = out.0.join("bin/tool");
    let artifacts = built
        .iter()
        .filter_map(|message| match message {
            Message::Copied { artifact } => {
                Some(serde_json::from_str::<serde_json::Value>(artifact).unwrap())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let [artifact] = &artifacts[..] else {
        panic!("one executable: {built:#?}");
    };
    assert_eq!(artifact["executable"], copy.to_str().unwrap());
    assert_eq!(artifact["target"]["name"], "tool");
    assert!(
        std::process::Command::new(&copy)
            .status()
            .unwrap()
            .success(),
        "the copy runs"
    );
}

#[test]
fn a_remote_build_copies_its_executables_on_the_machine_that_built_them() {
    let host = RemoteHost::start();
    let repository = crate_repository(None);
    std::fs::create_dir(repository.0.join("src/bin")).unwrap();
    std::fs::write(repository.0.join("src/bin/tool.rs"), "fn main() {}\n").unwrap();
    let mut request = request(&repository.0, Command::Build, &["--bins"]);
    request.os = Some(host.os.into());
    request.copy_to = Some("bin".into());
    let relative = host.local.submit(request.clone());
    assert!(
        matches!(&relative[..], [Message::Rejected { reason }] if reason.contains("absolute")),
        "{relative:#?}"
    );
    request.copy_to = Some(host.remote.home.0.join("bin"));
    let into_home = host.local.submit(request.clone());
    assert!(
        matches!(&into_home[..], [.., Message::Rejected { reason }] if reason.contains("buildd's home")),
        "the remote daemon refuses its own home: {into_home:#?}"
    );

    // Here, the remote machine's directory is this machine's too.
    let out = TempDir::new();
    request.copy_to = Some(out.0.join("bin"));
    let built = host.local.submit(request);
    assert!(outcome(&built).success(), "{built:#?}");
    assert!(
        built.iter().any(
            |message| matches!(message, Message::Started { slot, .. } if slot.starts_with("far:"))
        ),
        "{built:#?}"
    );
    let copied = built
        .iter()
        .filter_map(|message| match message {
            Message::Copied { artifact } => {
                Some(serde_json::from_str::<serde_json::Value>(artifact).unwrap())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let copy = out.0.join("bin/tool");
    assert_eq!(copied.len(), 1, "{built:#?}");
    assert_eq!(copied[0]["executable"], copy.to_str().unwrap());
    assert!(Process::new(&copy).status().unwrap().success());
    assert!(host.local.status().slots.is_empty(), "built remotely only");
    assert_eq!(host.remote.status().slots.len(), 1);
}

/// A request to run `command` in `directory`.
fn run_request(directory: &Path, command: &[&str]) -> BuildRequest {
    request(directory, Command::Run, command)
}

fn lines(messages: &[Message], stdout: bool) -> Vec<String> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Stdout { line } if stdout => Some(line.clone()),
            Message::Stderr { line } if !stdout => Some(line.clone()),
            _ => None,
        })
        .collect()
}

fn delivered(messages: &[Message]) -> Vec<PathBuf> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Delivered { path } => Some(path.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn builds_run_below_interactive_work_and_exclusive_work_at_the_daemons_priority() {
    // What the scheduler gives a process the command starts: on macOS its
    // priority, on Linux its nice value and policy.
    let report = if cfg!(target_os = "macos") {
        "sh -c 'ps -o pri= -p $$'"
    } else {
        "awk '{ print $19, $41 }' /proc/self/stat"
    };
    let direct = Process::new("sh").args(["-c", report]).output().unwrap();
    let direct = String::from_utf8(direct.stdout).unwrap();
    let daemon = Daemon::start(1);
    let repository = crate_repository(None);
    let mut request = run_request(&repository.0, &["sh", "-c", report]);
    let low = daemon.submit(request.clone());
    assert!(outcome(&low).success(), "{low:#?}");
    let low = lines(&low, true).join("\n");
    if cfg!(target_os = "macos") {
        // The utility QoS class's base priority.
        assert_eq!(low.trim(), "20");
    } else {
        let (nice, policy) = low.split_once(' ').unwrap();
        assert!(nice.parse::<i32>().unwrap() >= 10, "{low}");
        assert_eq!(policy, "3", "SCHED_BATCH: {low}");
    }
    request.exclusive = true;
    let exclusive = daemon.submit(request);
    assert!(outcome(&exclusive).success(), "{exclusive:#?}");
    assert_eq!(lines(&exclusive, true).join("\n"), direct.trim_end());
}

#[test]
fn a_command_runs_on_the_worktrees_snapshot_in_a_slot_and_delivers_its_outputs() {
    use std::os::unix::fs::PermissionsExt as _;

    let daemon = Daemon::start(1);
    let repository = crate_repository(None);
    // Uncommitted, as the command sees them.
    std::fs::write(repository.0.join("note.txt"), "uncommitted note\n").unwrap();
    let tools = repository.0.join("tools");
    std::fs::create_dir(&tools).unwrap();
    let script = tools.join("report.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\nset -e\n\
         echo \"dir $PWD\"\necho \"tree $BUILDD_TREE\"\necho \"jobs $BUILDD_JOBS\"\n\
         echo \"target $CARGO_TARGET_DIR\"\ncat ../note.txt\necho \"argument $1\"\n\
         echo image > \"$BUILDD_OUT/disk.img\"\n\
         mkdir \"$BUILDD_OUT/kernel\"\necho kernel > \"$BUILDD_OUT/kernel/image\"\n\
         echo stray > stray.txt\necho changed > ../note.txt\necho 'on stderr' >&2\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = TempDir::new();
    let mut request = run_request(&tools, &["./report.sh", "two words"]);
    request.copy_to = Some(out.0.join("products"));
    let ran = daemon.submit(request);
    assert!(outcome(&ran).success(), "{ran:#?}");
    let tree = started(&ran);
    git(&repository.0, &["add", "--all"]);
    assert_eq!(
        tree,
        git(&repository.0, &["write-tree"]).trim(),
        "the snapshot ran"
    );

    let project = std::fs::read_dir(daemon.home.0.join("slots"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let checkout = project.join("0/src");
    let stdout = lines(&ran, true);
    let target = stdout[3].strip_prefix("target ").unwrap().to_owned();
    assert_eq!(
        stdout,
        [
            format!("dir {}", checkout.join("tools").display()),
            format!("tree {tree}"),
            "jobs 2".to_owned(),
            format!("target {target}"),
            "uncommitted note".to_owned(),
            "argument two words".to_owned(),
        ]
    );
    assert!(
        Path::new(&target).starts_with(daemon.home.0.join("runs")),
        "Cargo the command starts has a target of its own: {target}"
    );
    assert!(
        lines(&ran, false).contains(&"on stderr".to_owned()),
        "{ran:#?}"
    );
    assert_eq!(
        delivered(&ran),
        [
            out.0.join("products/disk.img"),
            out.0.join("products/kernel")
        ]
    );
    assert_eq!(
        std::fs::read_to_string(out.0.join("products/kernel/image")).unwrap(),
        "kernel\n"
    );
    // The slot holds the snapshot again, and the command's own directories
    // are gone.
    assert!(!checkout.join("tools/stray.txt").exists());
    assert_eq!(
        std::fs::read_to_string(checkout.join("note.txt")).unwrap(),
        "uncommitted note\n"
    );
    assert_eq!(
        std::fs::read_dir(daemon.home.0.join("runs"))
            .unwrap()
            .count(),
        0
    );
    assert!(
        !project.join("0/target").exists(),
        "the slot's target is untouched"
    );

    // A failing command delivers nothing and its status is the result.
    let mut request = run_request(
        &repository.0,
        &["sh", "-c", "echo partial > \"$BUILDD_OUT/partial\"; exit 3"],
    );
    request.copy_to = Some(out.0.join("failed"));
    let failed = daemon.submit(request);
    assert_eq!(
        outcome(&failed),
        &Outcome::Exited { code: 3 },
        "{failed:#?}"
    );
    assert!(delivered(&failed).is_empty());
    assert!(!out.0.join("failed").exists());

    let finished = daemon
        .activity()
        .events
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Finished { operation, .. } => Some(operation.to_string()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        finished,
        [
            "run ./report.sh two words",
            "run sh -c echo partial > \"$BUILDD_OUT/partial\"; exit 3"
        ]
    );
}

#[test]
fn commands_without_a_program_or_with_rustc_flags_are_refused() {
    let daemon = Daemon::start(1);
    let repository = crate_repository(None);
    let empty = daemon.submit(run_request(&repository.0, &[]));
    assert!(
        matches!(&empty[..], [Message::Rejected { reason }] if reason.contains("needs a command")),
        "{empty:#?}"
    );
    let mut flagged = run_request(&repository.0, &["true"]);
    flagged.operation.rustflags = vec!["-g".into()];
    let flagged = daemon.submit(flagged);
    assert!(
        matches!(&flagged[..], [Message::Rejected { reason }] if reason.contains("rustc flags")),
        "{flagged:#?}"
    );
    let mut relative = run_request(&repository.0, &["true"]);
    relative.copy_to = Some("out".into());
    let relative = daemon.submit(relative);
    assert!(
        matches!(&relative[..], [Message::Rejected { reason }] if reason.contains("absolute")),
        "{relative:#?}"
    );
    let missing = daemon.submit(run_request(&repository.0, &["./absent.sh"]));
    assert!(
        matches!(outcome(&missing), Outcome::Failed { reason } if reason.contains("could not start")),
        "{missing:#?}"
    );
}

#[test]
fn a_command_nobody_waits_for_is_stopped_with_its_whole_process_group() {
    let daemon = Daemon::start(1);
    let repository = crate_repository(None);
    let marks = TempDir::new();
    let pid = marks.0.join("pid");
    let stream = daemon.connect();
    let reader = stream.try_clone().unwrap();
    let request = run_request(
        &repository.0,
        &[
            "sh",
            "-c",
            "sleep 300 & echo $! > \"$1\"; wait",
            "sh",
            pid.to_str().unwrap(),
        ],
    );
    let client = std::thread::spawn(move || client::build(stream, request, |_| {}));
    wait_until("the command started its child", || {
        std::fs::read_to_string(&pid).is_ok_and(|text| text.ends_with('\n'))
    });
    let sleeping = rustix::process::Pid::from_raw(
        std::fs::read_to_string(&pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap(),
    )
    .expect("a pid is positive");
    let status = daemon.status();
    let running = status.slots[0].build.as_ref().unwrap();
    assert_eq!(running.phase, buildd::protocol::Phase::Running);
    assert_eq!(running.tokens, 2, "charged its fixed share: {status:?}");

    reader.shutdown(std::net::Shutdown::Both).unwrap();
    assert!(
        client.join().unwrap().is_err(),
        "the withdrawn client hears no end"
    );
    wait_until("the slot is idle", || {
        daemon.status().slots[0].build.is_none()
    });
    wait_until("the command's child is gone", || {
        rustix::process::test_kill_process(sleeping).is_err()
    });
    wait_until("every job is free again", || {
        let status = daemon.status();
        status.idle_jobs == status.jobs
    });
}

#[test]
fn a_remote_command_delivers_its_outputs_on_the_machine_that_ran_it() {
    let host = RemoteHost::start();
    let repository = crate_repository(None);
    let out = TempDir::new();
    let mut request = run_request(
        &repository.0,
        &["sh", "-c", "echo \"$BUILDD_TREE\" > \"$BUILDD_OUT/tree\""],
    );
    request.os = Some(host.os.into());
    request.copy_to = Some(out.0.join("results"));
    let ran = host.local.submit(request);
    assert!(outcome(&ran).success(), "{ran:#?}");
    assert!(
        ran.iter().any(
            |message| matches!(message, Message::Started { slot, .. } if slot.starts_with("far:"))
        ),
        "{ran:#?}"
    );
    assert_eq!(delivered(&ran), [out.0.join("results/tree")]);
    assert_eq!(
        std::fs::read_to_string(out.0.join("results/tree"))
            .unwrap()
            .trim(),
        started(&ran)
    );
}

#[test]
fn nextest_runs_the_tests_test_compiles_and_reports_the_phase() {
    let daemon = Daemon::start(1);
    let repository = crate_repository(None);
    std::fs::write(
        repository.0.join("src/lib.rs"),
        "pub fn answer() -> u32 {\n    42\n}\n\n#[test]\nfn answers() {\n    assert_eq!(answer(), 42);\n}\n",
    )
    .unwrap();
    let compiled = daemon.build(&repository.0, Command::Test, &["--no-run"]);
    assert!(outcome(&compiled).success(), "{compiled:#?}");
    let run = daemon.build(&repository.0, Command::Nextest, &[]);
    assert!(outcome(&run).success(), "{run:#?}");
    assert!(
        run.iter().any(|message| matches!(
            message,
            Message::Stderr { line } | Message::Stdout { line } if line.contains("answers")
        )),
        "{run:#?}"
    );
    assert!(
        matches!(
            run.last(),
            Some(Message::Finished {
                test_ms: Some(_),
                ..
            })
        ),
        "{run:#?}"
    );
    let activity = daemon.activity();
    let started = activity
        .events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Started { warm, .. } => Some(*warm),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        started,
        [false, true],
        "nextest reuses what test --no-run compiled"
    );
}

#[test]
fn every_build_leaves_a_log_and_reports_its_errors_and_failed_tests() {
    let daemon = Daemon::start(1);
    let repository = crate_repository(None);
    let reports = || {
        daemon
            .activity()
            .events
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::Finished { report, .. } => Some(report),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    std::fs::write(
        repository.0.join("src/lib.rs"),
        "pub fn answer() -> u32 {\n    \"forty-two\"\n}\n",
    )
    .unwrap();
    daemon.build(&repository.0, Command::Check, &[]);
    let broken = reports().pop().unwrap();
    assert_eq!(
        broken.errors.first().map(String::as_str),
        Some("mismatched types (src/lib.rs:2)"),
        "{broken:#?}"
    );
    let log = std::fs::read_to_string(
        daemon
            .home
            .0
            .join("logs")
            .join(broken.log.as_deref().unwrap()),
    )
    .unwrap();
    assert!(log.starts_with("# buildd check for "), "{log}");
    assert!(log.contains("error[E0308]: mismatched types"), "{log}");

    std::fs::write(
        repository.0.join("src/lib.rs"),
        "pub fn answer() -> u32 {\n    42\n}\n\n#[test]\nfn answers() {\n    assert_eq!(answer(), 41);\n}\n",
    )
    .unwrap();
    daemon.build(&repository.0, Command::Test, &[]);
    daemon.build(&repository.0, Command::Nextest, &[]);
    let reports = reports();
    let [.., test, nextest] = reports.as_slice() else {
        panic!("three builds: {reports:#?}");
    };
    assert_eq!(test.failed_tests, ["answers"], "{test:#?}");
    assert_eq!(nextest.failed_tests, ["fixture answers"], "{nextest:#?}");
    assert_eq!(nextest.slowest_tests[0].test, "fixture answers");

    let failures = buildd::client::failures(daemon.connect(), 1, None).unwrap();
    assert_eq!((failures.builds, failures.failed), (3, 3), "{failures:#?}");
    assert_eq!(failures.recent[0].report.failed_tests, ["fixture answers"]);
    assert_eq!(failures.logs, daemon.home.0.join("logs"));
}

#[test]
fn a_configured_branch_is_built_before_anyone_asks() {
    let repository = crate_repository(None);
    let daemon = Daemon::configured(&format!(
        "slots = 2\njobs = 4\nmin_free_gib = 0\n\
         [[prewarm]]\nrepository = {:?}\nbranch = \"main\"\nbuilds = [[\"check\"]]\n",
        repository.0.display().to_string()
    ));
    let head = git(&repository.0, &["rev-parse", "HEAD^{tree}"]);
    let finished = || {
        daemon
            .activity()
            .events
            .into_iter()
            .find_map(|event| match event.kind {
                EventKind::Finished {
                    who,
                    revision,
                    outcome,
                    ..
                } if who == ["prewarm main"] => Some((revision, outcome)),
                _ => None,
            })
    };
    wait_until("the prewarm build finishes", || finished().is_some());
    let (revision, outcome) = finished().unwrap();
    assert_eq!(revision.to_string(), head.trim(), "the branch's commit");
    assert!(outcome.success(), "{outcome:?}");
    // The worktree it built from is buildd's own, at that commit.
    let prewarmed = std::fs::read_dir(daemon.home.0.join("prewarm"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(
        git(&prewarmed, &["rev-parse", "HEAD^{tree}"]).trim(),
        head.trim()
    );
}

#[cfg(unix)]
#[test]
fn incremental_caches_stay_in_memory_and_survive_losing_it() {
    let memory = TempDir::new();
    let caches = memory.0.join("caches");
    let repository = crate_repository(None);
    let daemon = Daemon::configured(&format!(
        "slots = 1\njobs = 4\nmin_free_gib = 0\nincremental_dir = {:?}\nincremental_gib = 1\n",
        caches.display().to_string()
    ));
    let build = |content: &str| {
        std::fs::write(repository.0.join("src/lib.rs"), content).unwrap();
        let messages = daemon.build(&repository.0, Command::Build, &[]);
        assert!(outcome(&messages).success(), "{messages:#?}");
    };
    let project = || {
        let mut projects = std::fs::read_dir(&caches).unwrap();
        projects
            .next()
            .expect("the project's caches")
            .unwrap()
            .path()
    };
    let kept = || {
        std::fs::read_dir(project().join("0/debug"))
            .unwrap()
            .count()
    };
    build("pub fn one() {}\n");
    assert!(kept() > 0, "rustc's caches are in memory");
    // A restarted machine lost them; Cargo would refuse the dangling link.
    std::fs::remove_dir_all(project()).unwrap();
    build("pub fn two() {}\n");
    assert!(kept() > 0);
}

/// A committed workspace of two independent packages, `a` and `b`, each
/// with a unit test.
fn two_package_workspace() -> TempDir {
    let directory = TempDir::new();
    std::fs::write(
        directory.0.join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for name in ["a", "b"] {
        std::fs::create_dir_all(directory.0.join(name).join("src")).unwrap();
        std::fs::write(
            directory.0.join(name).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        )
        .unwrap();
        std::fs::write(
            directory.0.join(name).join("src/lib.rs"),
            "#[test]\nfn works() {}\n",
        )
        .unwrap();
    }
    std::fs::write(directory.0.join(".gitignore"), "/target/\n").unwrap();
    git(&directory.0, &["init", "-q", "-b", "main"]);
    git(&directory.0, &["add", "--all"]);
    git(&directory.0, &["commit", "-q", "-m", "workspace"]);
    directory
}

#[test]
fn unmeasured_commands_can_run_together_under_a_configured_reservation() {
    let daemon = Daemon::configured(
        "slots = 2\njobs = 4\nmin_free_gib = 0\nmemory_gib = 2\nunmeasured_memory_gib = 1\n",
    );
    let repository = crate_repository(None);
    let gates = TempDir::new();
    let (ready, started) = std::sync::mpsc::channel();
    let mut clients = Vec::new();
    for name in ["a", "b"] {
        let gate = gates.0.join(name);
        assert!(
            Process::new("mkfifo")
                .arg(&gate)
                .status()
                .unwrap()
                .success()
        );
        let stream = daemon.connect();
        let request = run_request(
            &repository.0,
            &[
                "sh",
                "-c",
                "echo ready; read -r line < \"$1\"",
                "sh",
                gate.to_str().unwrap(),
            ],
        );
        let ready = ready.clone();
        clients.push(std::thread::spawn(move || {
            let mut messages = Vec::new();
            client::build(stream, request, |message| {
                if matches!(message, Message::Stdout { line } if line == "ready") {
                    ready.send(()).unwrap();
                }
                messages.push(message.clone());
            })
            .unwrap();
            messages
        }));
    }
    // The commands block on FIFOs, so both must have started before either
    // can finish. Release them even on failure before checking the result.
    let first = started.recv_timeout(Duration::from_secs(10));
    let second = started.recv_timeout(Duration::from_secs(10));
    let status = daemon.status();
    std::thread::scope(|scope| {
        for name in ["a", "b"] {
            let gate = gates.0.join(name);
            scope.spawn(move || std::fs::write(gate, "continue\n").unwrap());
        }
    });
    for client in clients {
        let messages = client.join().unwrap();
        assert!(outcome(&messages).success(), "{messages:?}");
    }
    assert!(
        first.is_ok() && second.is_ok(),
        "both start before either finishes: {status:?}"
    );
    assert_eq!(status.unmeasured_memory, Some(1 << 30));
    assert_eq!(status.memory_in_use, 2 << 30);
}

#[test]
fn a_scoped_build_learns_its_peak_without_inheriting_an_oversized_workspace_run() {
    let daemon = Daemon::configured("slots = 1\njobs = 4\nmin_free_gib = 0\nmemory_gib = 0.001\n");
    let repository = two_package_workspace();
    // An unmeasured request learns alone. This real Cargo invocation uses
    // more than the tiny fixture's shared-memory admission budget.
    let broad = daemon.build(&repository.0, Command::Test, &["--workspace", "--no-run"]);
    assert!(outcome(&broad).success(), "{broad:#?}");
    let refused = daemon.build(&repository.0, Command::Test, &["--workspace", "--no-run"]);
    assert!(
        matches!(refused.last(), Some(Message::Rejected { reason }) if reason.contains("exceeds memory budget")),
        "{refused:#?}"
    );
    // The exact package selection has no measurement. A router must not
    // mistake the unrelated workspace peak for evidence it cannot run.
    let scoped = daemon.build(&repository.0, Command::Test, &["-p", "a", "--no-run"]);
    assert!(outcome(&scoped).success(), "{scoped:#?}");
    let refused = daemon.build(&repository.0, Command::Test, &["-p", "a", "--no-run"]);
    assert!(
        matches!(refused.last(), Some(Message::Rejected { reason }) if reason.contains("exceeds memory budget")),
        "the scoped peak is now measured: {refused:#?}"
    );
}

#[test]
fn test_binaries_that_passed_unchanged_are_skipped_until_their_package_changes() {
    let daemon = Daemon::start(1);
    let repository = two_package_workspace();
    let skipped = |messages: &[Message]| {
        messages.iter().find_map(|message| match message {
            Message::Stderr { line } if line.contains("unchanged since they passed") => {
                Some(line.split(' ').nth(1).unwrap().to_owned())
            }
            _ => None,
        })
    };
    let first = daemon.build(&repository.0, Command::Nextest, &["--workspace"]);
    assert!(outcome(&first).success(), "{first:#?}");
    assert_eq!(skipped(&first), None, "nothing passed before");
    // The slot is measured once quiet, which reads the workspace's packages.
    wait_until("the workspace is known", || {
        daemon.status().slots[0].size.is_some()
    });
    let second = daemon.build(&repository.0, Command::Nextest, &["--workspace"]);
    assert!(outcome(&second).success(), "{second:#?}");
    assert_eq!(skipped(&second).as_deref(), Some("2"), "{second:#?}");

    std::fs::write(
        repository.0.join("b/src/lib.rs"),
        "#[test]\nfn works() {}\n\n#[test]\nfn also() {}\n",
    )
    .unwrap();
    let third = daemon.build(&repository.0, Command::Nextest, &["--workspace"]);
    assert!(outcome(&third).success(), "{third:#?}");
    assert_eq!(
        skipped(&third).as_deref(),
        Some("1"),
        "a stays skipped: {third:#?}"
    );

    let mut request = request(&repository.0, Command::Nextest, &["--workspace"]);
    request.rerun_all = true;
    let mut all = Vec::new();
    client::build(daemon.connect(), request, |message| {
        all.push(message.clone())
    })
    .unwrap();
    assert!(outcome(&all).success(), "{all:#?}");
    assert_eq!(skipped(&all), None, "--rerun-all runs everything");
    assert_eq!(daemon.activity().totals.skipped, 3);
}

#[test]
fn a_tree_pushed_into_a_mirror_builds_like_a_worktree_and_drain_stops_new_builds() {
    use buildd::protocol::{Mirror, Request, RevisionRequest};
    use std::io::{BufRead as _, BufReader, Write as _};

    let daemon = Daemon::start(1);
    let ask = |request: &Request| {
        let mut stream = daemon.connect();
        let mut text = serde_json::to_string(request).unwrap();
        text.push('\n');
        stream.write_all(text.as_bytes()).unwrap();
        BufReader::new(stream)
            .lines()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
    };
    let rejected = ask(&Request::Mirror {
        project: "../escape".into(),
    });
    assert!(rejected[0].contains("not a project name"), "{rejected:?}");
    let answer = ask(&Request::Mirror {
        project: "fixture-1".into(),
    });
    let mirror: Mirror = serde_json::from_str(&answer[0]).unwrap();

    // Another machine's daemon pushes a commit of the tree it built.
    let repository = crate_repository(None);
    let tree = git(&repository.0, &["rev-parse", "HEAD^{tree}"])
        .trim()
        .to_owned();
    git(
        &repository.0,
        &[
            "push",
            "-q",
            mirror.path.to_str().unwrap(),
            &format!("HEAD:refs/buildd/{tree}"),
        ],
    );
    let build = |tree: &str| {
        let request = Request::BuildRevision(RevisionRequest {
            project: "fixture-1".into(),
            revision: serde_json::from_value(serde_json::Value::String(tree.into())).unwrap(),
            worktree: "/elsewhere/worktree".into(),
            prefix: "".into(),
            operation: Operation {
                command: Command::Check,
                args: Vec::new(),
                rustflags: Vec::new(),
                kept_target: None,
                env: std::collections::BTreeMap::new(),
            },
            label: Some("remote".into()),
            copy_to: None,
            rerun_all: false,
            exclusive: false,
            urgent: false,
            optional: false,
        });
        ask(&request)
            .iter()
            .map(|line| serde_json::from_str::<Message>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let built = build(&tree);
    assert!(outcome(&built).success(), "{built:#?}");
    assert_eq!(started(&built), tree);
    let unknown = build(&"0".repeat(40));
    assert!(
        matches!(&unknown[..], [Message::Rejected { reason }] if reason.contains("was not pushed")),
        "{unknown:#?}"
    );

    let drained = client::drain(daemon.connect(), true).unwrap();
    assert!(drained.draining);
    let refused = build(&tree);
    assert!(
        matches!(&refused[..], [Message::Rejected { reason }] if reason.contains("draining")),
        "{refused:#?}"
    );
    assert!(!client::drain(daemon.connect(), false).unwrap().draining);
}

#[test]
fn equal_requests_share_one_cargo_run() {
    let daemon = Daemon::start(2);
    let marks = TempDir::new();
    let script = format!(
        "fn main() {{\n    \
             let path = {path:?};\n    \
             let mut text = std::fs::read_to_string(path).unwrap_or_default();\n    \
             text.push_str(\"ran\\n\");\n    \
             std::fs::write(path, text).unwrap();\n    \
             std::thread::sleep(std::time::Duration::from_secs(2));\n\
         }}\n",
        path = marks.0.join("runs").display().to_string()
    );
    let repository = crate_repository(Some(&script));

    let (first_started, first) = std::sync::mpsc::channel();
    let directory = repository.0.clone();
    let stream = daemon.connect();
    let first_build = std::thread::spawn(move || {
        let mut messages = Vec::new();
        client::build(
            stream,
            request(&directory, Command::Check, &[]),
            |message| {
                if matches!(message, Message::Started { .. }) {
                    first_started.send(()).unwrap();
                }
                messages.push(message.clone());
            },
        )
        .unwrap();
        messages
    });
    first.recv().unwrap();
    let second = daemon.build(&repository.0, Command::Check, &[]);
    let first = first_build.join().unwrap();

    assert!(outcome(&first).success(), "{first:#?}");
    assert!(outcome(&second).success(), "{second:#?}");
    assert_eq!(started(&first), started(&second));
    assert_eq!(
        std::fs::read_to_string(marks.0.join("runs")).unwrap(),
        "ran\n"
    );
    // The second request never needed a second slot.
    assert_eq!(daemon.status().slots.len(), 1);

    // The daemon tells people watching what it did.
    let activity = daemon.activity();
    let totals = &activity.totals;
    assert_eq!((totals.requests, totals.shared, totals.builds), (2, 1, 1));
    assert_eq!((totals.worktrees, totals.first_builds), (1, 1));
    assert!(
        totals.compiled >= 2,
        "the build script and the library: {totals:?}"
    );
    assert!(totals.cpu_ms > 0, "{totals:?}");
    let finished = activity.events.iter().find_map(|event| match &event.kind {
        EventKind::Finished { who, usage, .. } => Some((who.len(), usage.is_some())),
        _ => None,
    });
    assert_eq!(finished, Some((2, true)));
}

#[test]
fn a_build_nobody_waits_for_is_stopped_with_everything_it_started() {
    let daemon = Daemon::start(1);
    let marks = TempDir::new();
    let hold = marks.0.join("hold");
    let pid = marks.0.join("pid");
    std::fs::write(&hold, "").unwrap();
    // The build script takes two job tokens and keeps them, records its
    // pid, and sleeps while `hold` exists.
    let script = format!(
        "use std::io::Read as _;\n\
         use std::os::fd::FromRawFd as _;\n\
         fn main() {{\n    \
             let flags = std::env::var(\"CARGO_MAKEFLAGS\").unwrap();\n    \
             let auth = flags.split(' ').find_map(|flag| flag.strip_prefix(\"--jobserver-auth=\")).unwrap();\n    \
             let read: i32 = auth.split(',').next().unwrap().parse().unwrap();\n    \
             let mut jobs = unsafe {{ std::fs::File::from_raw_fd(read) }};\n    \
             jobs.read_exact(&mut [0; 2]).unwrap();\n    \
             std::mem::forget(jobs);\n    \
             std::fs::write({pid:?}, std::process::id().to_string()).unwrap();\n    \
             if std::path::Path::new({hold:?}).exists() {{\n        \
                 std::thread::sleep(std::time::Duration::from_secs(120));\n    \
             }}\n\
         }}\n",
        pid = pid.display().to_string(),
        hold = hold.display().to_string(),
    );
    let repository = crate_repository(Some(&script));
    let stream = daemon.connect();
    let reader = stream.try_clone().unwrap();
    let directory = repository.0.clone();
    let client = std::thread::spawn(move || {
        client::build(stream, request(&directory, Command::Check, &[]), |_| {})
    });
    wait_until("the build script runs", || {
        pid.exists() && !std::fs::read_to_string(&pid).unwrap().is_empty()
    });
    let script_process =
        rustix::process::Pid::from_raw(std::fs::read_to_string(&pid).unwrap().parse().unwrap())
            .expect("a pid is positive");
    let status = daemon.status();
    assert!(
        status.idle_jobs + 3 <= status.jobs,
        "Cargo's job and the script's two are charged: {status:?}"
    );

    let stopping = Instant::now();
    reader.shutdown(std::net::Shutdown::Both).unwrap();
    assert!(
        client.join().unwrap().is_err(),
        "the withdrawn client hears no end"
    );
    wait_until("the slot is idle", || {
        daemon.status().slots[0].build.is_none()
    });
    wait_until("the build script is gone", || {
        rustix::process::test_kill_process(script_process).is_err()
    });
    assert!(
        stopping.elapsed() < Duration::from_secs(10),
        "{:?}",
        stopping.elapsed()
    );
    // The killed script never gave its tokens back; the budget has them.
    wait_until("every job is free again", || {
        let status = daemon.status();
        status.idle_jobs == status.jobs
    });

    // The slot builds again.
    std::fs::remove_file(&hold).unwrap();
    let next = daemon.build(&repository.0, Command::Check, &[]);
    assert!(outcome(&next).success(), "{next:#?}");
}

#[test]
fn below_the_disk_floor_idle_slots_are_evicted_and_new_placements_are_refused() {
    let mut daemon = Daemon::start(1);
    let repository = crate_repository(None);
    let built = daemon.build(&repository.0, Command::Check, &[]);
    assert!(outcome(&built).success(), "{built:#?}");
    // Raising the floor models a volume becoming full after a build. Its
    // idle output is reclaimed, and subsequent routing avoids the host.
    std::fs::write(
        daemon.home.0.join("config.toml"),
        "slots = 1\njobs = 4\nmin_free_gib = 1000000\n",
    )
    .unwrap();
    daemon.restart();
    wait_until("the measured slot gave up everything", || {
        daemon.activity().events.iter().any(|event| {
            matches!(
                &event.kind,
                // Everything was used a moment ago, and goes all the same.
                EventKind::Evicted { shortage, units: 1.., in_use: 1.., .. }
                    if shortage.under_floor > 0
            )
        })
    });
    wait_until("the slot is idle again", || {
        daemon.status().slots[0].chore.is_none()
    });
    let status = daemon.status();
    assert!(status.free_disk.is_some_and(|free| free < status.min_free));
    assert!(status.undersized);
    let again = daemon.build(&repository.0, Command::Check, &[]);
    assert!(
        matches!(again.last(), Some(Message::Rejected {reason}) if reason.contains("free disk floor")),
        "{again:?}"
    );
}

#[test]
fn requests_outside_a_worktree_or_taking_over_the_slot_are_rejected() {
    let daemon = Daemon::start(1);
    let plain = TempDir::new();
    let outside = daemon.build(&plain.0, Command::Check, &[]);
    assert!(
        matches!(&outside[..], [Message::Rejected { reason }] if reason.contains("rev-parse")),
        "{outside:?}"
    );
    let repository = crate_repository(None);
    let taking_over = daemon.build(&repository.0, Command::Build, &["--target-dir", "/tmp/x"]);
    assert!(
        matches!(&taking_over[..], [Message::Rejected { reason }] if reason.contains("--target-dir")),
        "{taking_over:?}"
    );
    assert!(daemon.status().slots.is_empty());
}

#[test]
fn a_missing_original_repository_keeps_its_cache_accounted_and_can_be_restored() {
    let mut daemon = Daemon::start(1);
    let repository = crate_repository(None);
    let first = daemon.build(&repository.0, Command::Check, &[]);
    assert!(outcome(&first).success(), "{first:#?}");
    let retained = TempDir::new();
    let moved = retained.0.join("source");
    std::fs::rename(&repository.0, &moved).unwrap();
    daemon.restart();
    wait_until("the unavailable repository's cache is inventoried", || {
        let status = daemon.status();
        status.slots.len() == 1
            && status.slots[0].size.is_some_and(|bytes| bytes > 0)
            && status.slots[0].chore.is_none()
    });
    let status = daemon.status();
    assert_eq!(Some(status.disk_used), status.slots[0].size);
    std::fs::rename(moved, &repository.0).unwrap();
    let recovered = daemon.build(&repository.0, Command::Check, &[]);
    assert!(outcome(&recovered).success(), "{recovered:#?}");
    assert!(daemon.activity().events.iter().any(|event| matches!(
        &event.kind,
        EventKind::Finished {
            compiled: 0,
            fresh: 1..,
            ..
        }
    )));
}

#[test]
fn a_restarted_daemon_meets_its_budget_by_retiring_old_cache_and_keeps_dependencies_warm() {
    let mut daemon = Daemon::start(1);
    let repository = crate_repository(None);
    let messages = daemon.build(&repository.0, Command::Check, &[]);
    assert!(outcome(&messages).success(), "{messages:#?}");
    let project = std::fs::read_dir(daemon.home.0.join("slots"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let old = project.join("0/target/debug/incremental/old-variant");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("cache.bin"), vec![7_u8; 2 * 1024 * 1024]).unwrap();
    std::fs::File::open(&old)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
        .unwrap();
    // 1 MiB holds the real tiny crate's warm output, but not the obsolete
    // compiler state. Restarting must account for both before admission.
    std::fs::write(
        daemon.home.0.join("config.toml"),
        "slots = 1\njobs = 4\ndisk_gib = 0.001\nmin_free_gib = 0\nbuild_headroom_gib = 0\n",
    )
    .unwrap();
    daemon.restart();
    wait_until("the slot retired obsolete cache", || {
        daemon.activity().events.iter().any(|event| {
            matches!(
                &event.kind,
                EventKind::Evicted { shortage, caches: 1, units: 0, .. } if shortage.over_budget > 0
            )
        })
    });
    wait_until("the slot is idle again", || {
        daemon.status().slots[0].chore.is_none()
    });
    let status = daemon.status();
    assert!(status.disk_used <= status.disk_budget, "{status:?}");
    assert_eq!(status.slots[0].size, Some(status.disk_used));
    assert!(!old.exists());
    let again = daemon.build(&repository.0, Command::Check, &[]);
    assert!(outcome(&again).success(), "{again:#?}");
    assert!(
        daemon.activity().events.iter().any(|event| matches!(
            &event.kind,
            EventKind::Finished {
                compiled: 0,
                fresh: 1..,
                ..
            }
        )),
        "the dependency output was reused"
    );
}

#[test]
fn a_build_hears_why_it_waits_for_disk_and_is_refused_when_nothing_will_free_it() {
    // Output no volume covers, for a build without history: only someone
    // freeing space could admit it, and a second is allowed for that.
    let mut daemon = Daemon::start(1);
    std::fs::write(
        daemon.home.0.join("config.toml"),
        "slots = 1\njobs = 4\nmin_free_gib = 0\nbuild_headroom_gib = 16777216\ndisk_wait_secs = 1\n",
    )
    .unwrap();
    daemon.restart();
    let repository = crate_repository(None);
    let messages = daemon.build(&repository.0, Command::Check, &[]);
    let [
        Message::Queued { .. },
        Message::Waiting {
            wait:
                Wait::Disk {
                    disk:
                        DiskWait::Headroom(Headroom {
                            build: Some(growth),
                            ..
                        }),
                },
        },
        Message::Rejected { reason },
    ] = &messages[..]
    else {
        panic!("{messages:#?}");
    };
    assert_eq!(growth.bytes, 16_777_216 << 30);
    assert!(!growth.measured);
    assert!(
        reason.starts_with(
            "refused: for 1 s no build ran on this host and idle build artifacts could not cover"
        ),
        "{reason}"
    );
    assert!(daemon.status().queue.is_empty());
    assert!(
        daemon
            .activity()
            .events
            .iter()
            .any(|event| matches!(&event.kind, EventKind::Refused { reason: refused, .. } if refused == reason))
    );
}

#[test]
fn reducing_concurrency_preserves_and_reuses_every_cache() {
    let mut daemon = Daemon::configured(
        "slots = 2\njobs = 4\nmin_free_gib = 0\nmemory_gib = 2\nunmeasured_memory_gib = 1\n",
    );
    let repository = crate_repository(None);
    let gates = TempDir::new();
    let gate = gates.0.join("hold-first-slot");
    assert!(
        Process::new("mkfifo")
            .arg(&gate)
            .status()
            .unwrap()
            .success()
    );
    let (ready, started) = std::sync::mpsc::channel();
    let stream = daemon.connect();
    let request = run_request(
        &repository.0,
        &[
            "sh",
            "-c",
            "echo ready; read -r line < \"$1\"",
            "sh",
            gate.to_str().unwrap(),
        ],
    );
    let holder = std::thread::spawn(move || {
        let mut messages = Vec::new();
        client::build(stream, request, |message| {
            if matches!(message, Message::Stdout { line } if line == "ready") {
                ready.send(()).unwrap();
            }
            messages.push(message.clone());
        })
        .unwrap();
        messages
    });
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    // Build real artifacts in slot 1 while slot 0 is occupied. They must
    // remain at this exact checkout path when only one build may run.
    let first = daemon.build(&repository.0, Command::Check, &[]);
    std::fs::write(gate, "continue\n").unwrap();
    let held = holder.join().unwrap();
    assert!(outcome(&held).success(), "{held:#?}");
    assert!(outcome(&first).success(), "{first:#?}");
    assert!(
        first.iter().any(
            |message| matches!(message, Message::Started { slot, .. } if slot.ends_with("/1"))
        )
    );
    let project = std::fs::read_dir(daemon.home.0.join("slots"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let record = std::fs::read(project.join("1/record.json")).unwrap();
    std::fs::write(
        daemon.home.0.join("config.toml"),
        "slots = 1\njobs = 4\nmin_free_gib = 0\nbuild_headroom_gib = 0\n",
    )
    .unwrap();
    daemon.restart();
    assert_eq!(
        std::fs::read(project.join("1/record.json")).unwrap(),
        record
    );
    wait_until("both retained caches are inventoried", || {
        let status = daemon.status();
        status.slots.len() == 2
            && status
                .slots
                .iter()
                .all(|slot| slot.size.is_some() && slot.chore.is_none())
    });
    let status = daemon.status();
    assert_eq!(status.capacity, 1);
    assert_eq!(
        status.disk_used,
        status
            .slots
            .iter()
            .map(|slot| slot.size.unwrap())
            .sum::<u64>()
    );
    assert!(status.disk_used > 0);
    let again = daemon.build(&repository.0, Command::Check, &[]);
    assert!(outcome(&again).success(), "{again:#?}");
    assert!(
        again.iter().any(
            |message| matches!(message, Message::Started { slot, .. } if slot.ends_with("/1"))
        )
    );
    assert!(
        daemon.activity().events.iter().any(|event| matches!(
            event.kind,
            EventKind::Finished {
                compiled: 0,
                fresh: 1..,
                ..
            }
        )),
        "the retained cache is reused without recompiling"
    );
}

#[test]
fn a_slot_whose_record_cannot_be_read_comes_back_without_it() {
    let mut daemon = Daemon::start(1);
    let repository = crate_repository(None);
    let first = daemon.build(&repository.0, Command::Check, &[]);
    assert!(outcome(&first).success(), "{first:#?}");
    let project = std::fs::read_dir(daemon.home.0.join("slots"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(
        project.join("0/record.json"),
        "{ written by an older buildd",
    )
    .unwrap();

    daemon.restart();
    let slots = daemon.status().slots;
    assert_eq!(slots.len(), 1, "{slots:?}");
    assert_eq!(slots[0].worktree, None, "the record is gone");
    let again = daemon.build(&repository.0, Command::Check, &[]);
    assert!(outcome(&again).success(), "{again:#?}");
    assert!(
        again.iter().any(
            |message| matches!(message, Message::Started { slot, .. } if slot.ends_with("/0"))
        ),
        "{again:#?}"
    );
}
