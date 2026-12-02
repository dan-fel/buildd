//! How long builds kept whoever asked for them waiting: the `answered`
//! events of the daemon clients ask, summed up.
//!
//! ```text
//! answered events since a time ─┬─▶ all       requests, total wait, median, p90, p99
//!   (optional work left out)    ├─▶ split     queued (by wait reason), compiling, testing;
//!                               │             placing & transfer (probe, push), no result
//!                               ├─▶ causes    rejections, skipped hosts, pass-ons, withdrawals
//!                               └─▶ by        command, host (with per-group split)
//! ```

use std::collections::HashMap;

use crate::protocol::{Answer, CauseGroup, Event, EventKind, HostHealth, Status, WaitGroup, Waits};

/// Maximum grouped causes kept per breakdown in [`Waits`].
const MAX_CAUSES: usize = 10;
/// Evictions freeing less than this count as tiny, flagging micro-eviction
/// thrashing.
const TINY_EVICTION_BYTES: u64 = 50 << 20;

#[derive(Default)]
struct GroupAcc {
    waited: Vec<u64>,
    queued_ms: u64,
    compiling_ms: u64,
    testing_ms: u64,
    rejected: u64,
    withdrawn: u64,
}

impl GroupAcc {
    fn record(&mut self, waited_ms: u64, answer: &Answer) {
        self.waited.push(waited_ms);
        match answer {
            Answer::Finished {
                queued_ms,
                build_ms,
                test_ms,
                ..
            } => {
                let testing = test_ms.unwrap_or(0).min(*build_ms);
                self.queued_ms += queued_ms;
                self.compiling_ms += build_ms - testing;
                self.testing_ms += testing;
            }
            Answer::Rejected { .. } => self.rejected += 1,
            Answer::Withdrawn { .. } => self.withdrawn += 1,
        }
    }

    fn finish(mut self, name: &str) -> WaitGroup {
        self.waited.sort_unstable();
        let at = |share: usize| {
            self.waited.len().checked_sub(1).map_or(0, |last| {
                self.waited[(self.waited.len() * share / 100).min(last)]
            })
        };
        WaitGroup {
            name: name.to_owned(),
            requests: self.waited.len() as u64,
            waited_ms: self.waited.iter().sum(),
            median_ms: at(50),
            p90_ms: at(90),
            p99_ms: at(99),
            queued_ms: self.queued_ms,
            compiling_ms: self.compiling_ms,
            testing_ms: self.testing_ms,
            rejected: self.rejected,
            withdrawn: self.withdrawn,
        }
    }
}

/// How long the requests answered at or after `since_ms` among `events`
/// waited, optional work aside.
pub(crate) fn summarize(events: &[Event], since_ms: u64) -> Waits {
    let mut waits = Waits {
        since_ms,
        ..Waits::default()
    };
    let mut all = GroupAcc::default();
    let mut commands = HashMap::<&str, GroupAcc>::new();
    let mut hosts = HashMap::<&str, GroupAcc>::new();
    let mut rejections = HashMap::<String, (u64, u64)>::new();
    let mut skipped_hosts = HashMap::<String, (u64, u64)>::new();
    let mut pass_ons = HashMap::<String, (u64, u64)>::new();
    let mut withdrawals = HashMap::<String, (u64, u64)>::new();
    for event in events.iter().filter(|event| event.at_ms >= since_ms) {
        let EventKind::Answered {
            operation,
            host,
            optional: false,
            waited_ms,
            answer,
            passed_on,
            probe_ms,
            push_ms,
            skipped,
            ..
        } = &event.kind
        else {
            continue;
        };
        let host_name = host.as_deref().unwrap_or("none");
        all.record(*waited_ms, answer);
        commands
            .entry(operation.command.as_str())
            .or_default()
            .record(*waited_ms, answer);
        hosts
            .entry(host_name)
            .or_default()
            .record(*waited_ms, answer);
        waits.probe_ms = waits.probe_ms.saturating_add(*probe_ms);
        waits.push_ms = waits.push_ms.saturating_add(*push_ms);
        for skip in skipped {
            let key = format!("{}: {}", skip.host, normalize_reason(&skip.reason));
            let entry = skipped_hosts.entry(key).or_default();
            entry.0 += 1;
        }
        if !passed_on.is_empty() {
            waits.passed_on += 1;
            let route = format!("{} -> {host_name}", passed_on.join(" -> "));
            let entry = pass_ons.entry(route).or_default();
            entry.0 += 1;
            entry.1 = entry.1.saturating_add(*waited_ms);
        }
        match answer {
            Answer::Finished {
                queued_ms,
                build_ms,
                test_ms,
                wait_time,
                ..
            } => {
                let testing = test_ms.unwrap_or(0).min(*build_ms);
                waits.queued_ms += queued_ms;
                waits.compiling_ms += build_ms - testing;
                waits.testing_ms += testing;
                waits.wait_time.merge(*wait_time);
            }
            Answer::Rejected { reason } => {
                waits.rejected += 1;
                waits.rejected_ms += waited_ms;
                let cause = normalize_reason(reason);
                let entry = rejections.entry(cause).or_default();
                entry.0 += 1;
                entry.1 = entry.1.saturating_add(*waited_ms);
            }
            Answer::Withdrawn { last_wait } => {
                waits.withdrawn += 1;
                waits.withdrawn_ms += waited_ms;
                let key = match last_wait {
                    Some(phase) => format!("{host_name} ({phase})"),
                    None => host_name.to_owned(),
                };
                let entry = withdrawals.entry(key).or_default();
                entry.0 += 1;
                entry.1 = entry.1.saturating_add(*waited_ms);
            }
        }
    }
    waits.all = all.finish("all");
    waits.commands = by_most_waited(commands);
    waits.hosts = by_most_waited(hosts);
    waits.rejections = top_causes(rejections, true);
    waits.skipped_hosts = top_causes(skipped_hosts, false);
    waits.pass_ons = top_causes(pass_ons, true);
    waits.withdrawals = top_causes(withdrawals, true);
    waits
}

/// Summarizes one host's cache, eviction, queue and reservation health over
/// events at or after `since_ms`, combined with its live `status`.
pub(crate) fn summarize_health(events: &[Event], since_ms: u64, status: &Status) -> HostHealth {
    let mut health = HostHealth {
        since_ms,
        version: status.version.clone(),
        ..HostHealth::default()
    };
    for event in events.iter().filter(|event| event.at_ms >= since_ms) {
        match &event.kind {
            EventKind::Finished {
                queued_ms,
                wait_time,
                reservation,
                compiled,
                fresh,
                usage,
                ..
            } => {
                health.builds += 1;
                health.compiled = health.compiled.saturating_add(*compiled);
                health.fresh = health.fresh.saturating_add(*fresh);
                health.queued_ms = health.queued_ms.saturating_add(*queued_ms);
                health.wait_time.merge(*wait_time);
                if let Some(reservation) = reservation {
                    health.disk_reserved_samples += 1;
                    health.disk_reserved_bytes =
                        health.disk_reserved_bytes.saturating_add(reservation.disk);
                    if let Some(usage) = usage {
                        health.memory_reserved_samples += 1;
                        health.memory_reserved_bytes = health
                            .memory_reserved_bytes
                            .saturating_add(reservation.memory);
                        health.memory_actual_bytes =
                            health.memory_actual_bytes.saturating_add(usage.peak_memory);
                    }
                }
            }
            EventKind::Held { .. } => health.held += 1,
            EventKind::Refused { .. } => health.refused += 1,
            EventKind::Replaced { .. } => health.replaced += 1,
            EventKind::Preempted { .. } => health.preempted += 1,
            EventKind::Evicted { freed, in_use, .. } => {
                health.evictions += 1;
                if *freed < TINY_EVICTION_BYTES {
                    health.tiny_evictions += 1;
                }
                if *in_use > 0 {
                    health.in_use_evictions += 1;
                }
                health.evicted_bytes = health.evicted_bytes.saturating_add(*freed);
            }
            _ => {}
        }
    }
    let mut min_slot = u64::MAX;
    let mut max_slot = 0_u64;
    for slot in &status.slots {
        if let Some(size) = slot.size
            && size > 0
        {
            min_slot = min_slot.min(size);
            max_slot = max_slot.max(size);
        }
        if let Some(build) = &slot.build {
            health.total_waiters += build.who.len();
        }
    }
    for queued in &status.queue {
        health.total_waiters += queued.who.len();
    }
    health.min_slot_bytes = if min_slot == u64::MAX { 0 } else { min_slot };
    health.max_slot_bytes = max_slot;
    health
}

/// Collapses volatile per-request numbers (free GiB, wait seconds, hashes)
/// in rejection and exclusion reasons so identical failure modes group
/// together cleanly.
fn normalize_reason(reason: &str) -> String {
    let reason = reason.trim();
    if let Some(rest) =
        reason.strip_prefix("no enabled, reachable build host satisfies this request: ")
    {
        return normalize_reason(rest);
    }
    if reason.contains("idle build artifacts could not cover the disk this build needs") {
        let floor = reason.find("(floor ").and_then(|start| {
            reason[start..]
                .find(" GiB")
                .map(|len| &reason[start + 1..start + len + 4])
        });
        return match floor {
            Some(floor) => format!("disk refused ({floor})"),
            None => "disk refused".to_owned(),
        };
    }
    if reason.contains("SSH session exceeded its deadline") {
        if let Some((prefix, _)) = reason.split_once(": cache transport failed:") {
            return format!("{prefix}: SSH deadline exceeded");
        }
        return "SSH deadline exceeded".to_owned();
    }
    if reason.contains("SSH output ended before the build's final message") {
        if let Some((prefix, _)) = reason.split_once(": SSH output ended") {
            return format!("{prefix}: SSH output ended mid-build");
        }
        return "SSH output ended mid-build".to_owned();
    }
    if reason.starts_with("estimated peak ") && reason.contains(" exceeds memory budget ") {
        return "estimated peak exceeds memory budget".to_owned();
    }
    reason.chars().take(120).collect()
}

fn by_most_waited(groups: HashMap<&str, GroupAcc>) -> Vec<WaitGroup> {
    let mut groups = groups
        .into_iter()
        .map(|(name, acc)| acc.finish(name))
        .collect::<Vec<_>>();
    groups.sort_by(|a, b| {
        b.waited_ms
            .cmp(&a.waited_ms)
            .then_with(|| a.name.cmp(&b.name))
    });
    groups
}

fn top_causes(groups: HashMap<String, (u64, u64)>, by_wait: bool) -> Vec<CauseGroup> {
    let mut list = groups
        .into_iter()
        .map(|(cause, (count, waited_ms))| CauseGroup {
            cause,
            count,
            waited_ms,
        })
        .collect::<Vec<_>>();
    list.sort_by(|a, b| {
        if by_wait {
            b.waited_ms
                .cmp(&a.waited_ms)
                .then_with(|| b.count.cmp(&a.count))
        } else {
            b.count
                .cmp(&a.count)
                .then_with(|| b.waited_ms.cmp(&a.waited_ms))
        }
        .then_with(|| a.cause.cmp(&b.cause))
    });
    list.truncate(MAX_CAUSES);
    list
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cargo::{Command, Operation};
    use crate::protocol::{Outcome, QueueWait, SkippedHost};

    fn answered(at_ms: u64, command: Command, host: &str, waited_ms: u64, answer: Answer) -> Event {
        Event {
            at_ms,
            kind: EventKind::Answered {
                who: "a".into(),
                worktree: "/a".into(),
                operation: Operation {
                    command,
                    args: Vec::new(),
                    rustflags: Vec::new(),
                    kept_target: None,
                    env: std::collections::BTreeMap::new(),
                },
                host: Some(host.into()),
                optional: false,
                waited_ms,
                answer,
                passed_on: Vec::new(),
                placement: None,
                probe_ms: 0,
                push_ms: 0,
                skipped: Vec::new(),
            },
        }
    }

    fn finished(queued_ms: u64, build_ms: u64, test_ms: Option<u64>) -> Answer {
        Answer::Finished {
            outcome: Outcome::Exited { code: 0 },
            queued_ms,
            build_ms,
            test_ms,
            wait_time: QueueWait::default(),
        }
    }

    #[test]
    fn waits_split_into_queue_compilation_and_tests_by_command_and_host() {
        let mut prewarm = answered(5, Command::Build, "far", 9_000, finished(0, 9_000, None));
        if let EventKind::Answered { optional, .. } = &mut prewarm.kind {
            *optional = true;
        }
        let mut passed_on = answered(6, Command::Clippy, "far", 4_000, finished(0, 3_000, None));
        if let EventKind::Answered {
            passed_on,
            probe_ms,
            push_ms,
            skipped,
            ..
        } = &mut passed_on.kind
        {
            passed_on.push("near".into());
            *probe_ms = 250;
            *push_ms = 750;
            skipped.push(SkippedHost {
                host: "busy".into(),
                reason: "busy (b): cache transport failed: SSH session exceeded its deadline"
                    .into(),
            });
        }
        let mut waited_nextest = finished(2_000, 7_000, Some(3_000));
        if let Answer::Finished { wait_time, .. } = &mut waited_nextest {
            wait_time.memory = 1_500;
            wait_time.slot = 500;
        }
        let events = [
            answered(1, Command::Clippy, "far", 1_000, finished(0, 900, None)),
            answered(2, Command::Nextest, "far", 10_000, waited_nextest),
            answered(
                3,
                Command::Clippy,
                "local",
                3_000,
                Answer::Withdrawn {
                    last_wait: Some("memory".into()),
                },
            ),
            answered(
                4,
                Command::Check,
                "local",
                500,
                Answer::Rejected {
                    reason: "refused: for 120 s no build ran on this host and idle build artifacts could not cover the disk this build needs: 30.0 GiB free, needs 36.4 GiB (floor 8.0 GiB + 28.4 GiB)".into(),
                },
            ),
            prewarm,
            passed_on,
        ];
        let waits = summarize(&events, 2);
        // The first is too old and the prewarm is optional.
        assert_eq!(waits.all.requests, 4);
        assert_eq!(waits.all.waited_ms, 17_500);
        assert_eq!(waits.all.median_ms, 4_000);
        assert_eq!(waits.all.p99_ms, 10_000);
        assert_eq!(
            (waits.queued_ms, waits.compiling_ms, waits.testing_ms),
            (2_000, 7_000, 3_000)
        );
        assert_eq!((waits.wait_time.memory, waits.wait_time.slot), (1_500, 500));
        assert_eq!((waits.probe_ms, waits.push_ms), (250, 750));
        assert_eq!((waits.withdrawn, waits.withdrawn_ms), (1, 3_000));
        assert_eq!((waits.rejected, waits.rejected_ms), (1, 500));
        assert_eq!(waits.passed_on, 1);
        assert_eq!(
            waits.rejections,
            [CauseGroup {
                cause: "disk refused (floor 8.0 GiB)".into(),
                count: 1,
                waited_ms: 500,
            }]
        );
        assert_eq!(
            waits.skipped_hosts,
            [CauseGroup {
                cause: "busy: busy (b): SSH deadline exceeded".into(),
                count: 1,
                waited_ms: 0,
            }]
        );
        assert_eq!(
            waits.pass_ons,
            [CauseGroup {
                cause: "near -> far".into(),
                count: 1,
                waited_ms: 4_000,
            }]
        );
        assert_eq!(
            waits.withdrawals,
            [CauseGroup {
                cause: "local (memory)".into(),
                count: 1,
                waited_ms: 3_000,
            }]
        );
        let names = |groups: &[WaitGroup]| {
            groups
                .iter()
                .map(|group| (group.name.clone(), group.requests, group.waited_ms))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&waits.commands),
            [
                ("nextest".into(), 1, 10_000),
                ("clippy".into(), 2, 7_000),
                ("check".into(), 1, 500),
            ]
        );
        assert_eq!(
            names(&waits.hosts),
            [("far".into(), 2, 14_000), ("local".into(), 2, 3_500)]
        );
        assert_eq!(waits.hosts[0].queued_ms, 2_000);
        assert_eq!(waits.hosts[1].withdrawn, 1);
        assert_eq!(waits.hosts[1].rejected, 1);
    }

    #[test]
    fn old_withdrawn_events_deserialize_without_last_wait() {
        let answer: Answer = serde_json::from_str(r#"{"kind":"withdrawn"}"#).unwrap();
        assert_eq!(answer, Answer::Withdrawn { last_wait: None });
    }

    #[test]
    fn no_requests_wait_nothing() {
        let waits = summarize(&[], 0);
        assert_eq!(waits.all.requests, 0);
        assert_eq!(waits.all.p99_ms, 0);
        assert!(waits.commands.is_empty());
    }

    #[test]
    fn health_summarizes_fresh_rate_evictions_reservations_and_live_slots() {
        use crate::protocol::{
            BuildReport, QueuedBuild, Reservation, RunningBuild, Shortage, SlotStatus, Usage,
        };
        let tree = |s: &str| serde_json::from_value(serde_json::Value::String(s.into())).unwrap();
        let op = Operation {
            command: Command::Clippy,
            args: Vec::new(),
            rustflags: Vec::new(),
            kept_target: None,
            env: std::collections::BTreeMap::new(),
        };
        let wait_time = QueueWait {
            memory: 4_000,
            ..QueueWait::default()
        };
        let events = [
            Event {
                at_ms: 10,
                kind: EventKind::Finished {
                    slot: "s/0".into(),
                    who: vec!["a".into()],
                    operation: op.clone(),
                    revision: tree("t1"),
                    outcome: Outcome::Exited { code: 0 },
                    build_ms: 5_000,
                    test_ms: None,
                    skipped: 0,
                    queued_ms: 4_000,
                    wait_time,
                    reservation: Some(Reservation {
                        memory: 24 << 30,
                        memory_measured: false,
                        disk: 10 << 30,
                        disk_measured: false,
                        expected_ms: Some(3_000),
                    }),
                    compiled: 10,
                    fresh: 90,
                    usage: Some(Box::new(Usage {
                        cpu_ms: 8_000,
                        peak_memory: 4 << 30,
                        test_memory: None,
                    })),
                    report: BuildReport::default(),
                },
            },
            Event {
                at_ms: 11,
                kind: EventKind::Evicted {
                    shortage: Shortage {
                        over_budget: 0,
                        under_floor: 1 << 20,
                        over_fair_share: 0,
                    },
                    freed: 10 << 20,
                    caches: 1,
                    units: 2,
                    test_files: 0,
                    in_use: 1,
                    slots: vec!["s/1".into()],
                },
            },
            Event {
                at_ms: 12,
                kind: EventKind::Evicted {
                    shortage: Shortage {
                        over_budget: 1 << 30,
                        under_floor: 0,
                        over_fair_share: 0,
                    },
                    freed: 2 << 30,
                    caches: 0,
                    units: 5,
                    test_files: 0,
                    in_use: 0,
                    slots: vec!["s/1".into()],
                },
            },
        ];
        let status = Status {
            jobs: 8,
            idle_jobs: 4,
            capacity: 2,
            disk_budget: 50 << 30,
            disk_used: 35 << 30,
            kept_disk: 0,
            free_disk: Some(40 << 30),
            min_free: 10 << 30,
            build_headroom: 10 << 30,
            disk_reserved: 0,
            disk_wait: None,
            undersized: false,
            memory: 24 << 30,
            memory_in_use: 0,
            unmeasured_memory: None,
            draining: false,
            version: Some("abc1234567".into()),
            slots: vec![
                SlotStatus {
                    name: "s/0".into(),
                    worktree: None,
                    size: Some(5 << 30),
                    chore: None,
                    build: Some(RunningBuild {
                        revision: tree("t2"),
                        operation: op.clone(),
                        who: vec!["w1".into()],
                        elapsed_ms: 100,
                        compiled: 0,
                        fresh: 0,
                        cancelled: false,
                        preempted: false,
                        exclusive: false,
                        urgent: false,
                        tokens: 4,
                        phase: crate::protocol::Phase::Compiling,
                    }),
                    duplicated: None,
                    last: None,
                },
                SlotStatus {
                    name: "s/1".into(),
                    worktree: None,
                    size: Some(30 << 30),
                    chore: None,
                    build: None,
                    duplicated: None,
                    last: None,
                },
            ],
            queue: vec![QueuedBuild {
                revision: tree("t3"),
                operation: op,
                who: vec!["w2".into(), "w3".into()],
                waited_ms: 500,
                exclusive: false,
                urgent: false,
                optional: false,
                estimate_ms: None,
                wait: None,
            }],
        };
        let health = summarize_health(&events, 10, &status);
        assert_eq!(health.version.as_deref(), Some("abc1234567"));
        assert_eq!((health.builds, health.compiled, health.fresh), (1, 10, 90));
        assert_eq!(health.wait_time.memory, 4_000);
        assert_eq!(
            (
                health.evictions,
                health.tiny_evictions,
                health.in_use_evictions
            ),
            (2, 1, 1)
        );
        assert_eq!(health.evicted_bytes, (10 << 20) + (2 << 30));
        assert_eq!(
            (
                health.memory_reserved_samples,
                health.memory_reserved_bytes,
                health.memory_actual_bytes
            ),
            (1, 24 << 30, 4 << 30)
        );
        assert_eq!(
            (health.min_slot_bytes, health.max_slot_bytes),
            (5 << 30, 30 << 30)
        );
        assert_eq!(health.total_waiters, 3);
    }
}
