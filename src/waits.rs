//! How long builds kept whoever asked for them waiting: the `answered`
//! events of the daemon clients ask, summed up.
//!
//! ```text
//! answered events since a time ─┬─▶ all       requests, total wait, median, p90, p99
//!   (optional work left out)    ├─▶ split     queued, compiling, testing; the rest
//!                               │             placing, transfer and no build
//!                               ├─▶ without   rejected, withdrawn; passed on
//!                               └─▶ by        command, host
//! ```

use std::collections::HashMap;

use crate::protocol::{Answer, Event, EventKind, WaitGroup, Waits};

/// How long the requests answered at or after `since_ms` among `events`
/// waited, optional work aside.
pub(crate) fn summarize(events: &[Event], since_ms: u64) -> Waits {
    let mut waits = Waits {
        since_ms,
        ..Waits::default()
    };
    let mut all = Vec::new();
    let mut commands = HashMap::<&str, Vec<u64>>::new();
    let mut hosts = HashMap::<&str, Vec<u64>>::new();
    for event in events.iter().filter(|event| event.at_ms >= since_ms) {
        let EventKind::Answered {
            operation,
            host,
            optional: false,
            waited_ms,
            answer,
            passed_on,
            ..
        } = &event.kind
        else {
            continue;
        };
        all.push(*waited_ms);
        commands
            .entry(operation.command.as_str())
            .or_default()
            .push(*waited_ms);
        hosts
            .entry(host.as_deref().unwrap_or("none"))
            .or_default()
            .push(*waited_ms);
        waits.passed_on += u64::from(!passed_on.is_empty());
        match answer {
            Answer::Finished {
                queued_ms,
                build_ms,
                test_ms,
                ..
            } => {
                let testing = test_ms.unwrap_or(0).min(*build_ms);
                waits.queued_ms += queued_ms;
                waits.compiling_ms += build_ms - testing;
                waits.testing_ms += testing;
            }
            Answer::Rejected { .. } => {
                waits.rejected += 1;
                waits.rejected_ms += waited_ms;
            }
            Answer::Withdrawn => {
                waits.withdrawn += 1;
                waits.withdrawn_ms += waited_ms;
            }
        }
    }
    waits.all = group("all", all);
    waits.commands = by_most_waited(commands);
    waits.hosts = by_most_waited(hosts);
    waits
}

/// The requests that waited `waited` milliseconds each.
fn group(name: &str, mut waited: Vec<u64>) -> WaitGroup {
    waited.sort_unstable();
    // The value at or above `share` percent of them.
    let at = |share: usize| {
        waited
            .len()
            .checked_sub(1)
            .map_or(0, |last| waited[(waited.len() * share / 100).min(last)])
    };
    WaitGroup {
        name: name.to_owned(),
        requests: waited.len() as u64,
        waited_ms: waited.iter().sum(),
        median_ms: at(50),
        p90_ms: at(90),
        p99_ms: at(99),
    }
}

fn by_most_waited(groups: HashMap<&str, Vec<u64>>) -> Vec<WaitGroup> {
    let mut groups = groups
        .into_iter()
        .map(|(name, waited)| group(name, waited))
        .collect::<Vec<_>>();
    groups.sort_by(|a, b| {
        b.waited_ms
            .cmp(&a.waited_ms)
            .then_with(|| a.name.cmp(&b.name))
    });
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cargo::{Command, Operation};
    use crate::protocol::Outcome;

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
                },
                host: Some(host.into()),
                optional: false,
                waited_ms,
                answer,
                passed_on: Vec::new(),
            },
        }
    }

    fn finished(queued_ms: u64, build_ms: u64, test_ms: Option<u64>) -> Answer {
        Answer::Finished {
            outcome: Outcome::Exited { code: 0 },
            queued_ms,
            build_ms,
            test_ms,
            wait_time: crate::protocol::QueueWait::default(),
        }
    }

    #[test]
    fn waits_split_into_queue_compilation_and_tests_by_command_and_host() {
        let mut prewarm = answered(5, Command::Build, "far", 9_000, finished(0, 9_000, None));
        if let EventKind::Answered { optional, .. } = &mut prewarm.kind {
            *optional = true;
        }
        let mut passed_on = answered(6, Command::Clippy, "far", 4_000, finished(0, 3_000, None));
        if let EventKind::Answered { passed_on, .. } = &mut passed_on.kind {
            passed_on.push("near".into());
        }
        let events = [
            answered(1, Command::Clippy, "far", 1_000, finished(0, 900, None)),
            answered(
                2,
                Command::Nextest,
                "far",
                10_000,
                finished(2_000, 7_000, Some(3_000)),
            ),
            answered(3, Command::Clippy, "local", 3_000, Answer::Withdrawn),
            answered(
                4,
                Command::Check,
                "local",
                500,
                Answer::Rejected {
                    reason: "refused".into(),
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
        assert_eq!((waits.withdrawn, waits.withdrawn_ms), (1, 3_000));
        assert_eq!((waits.rejected, waits.rejected_ms), (1, 500));
        assert_eq!(waits.passed_on, 1);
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
    }

    #[test]
    fn no_requests_wait_nothing() {
        let waits = summarize(&[], 0);
        assert_eq!(waits.all.requests, 0);
        assert_eq!(waits.all.p99_ms, 0);
        assert!(waits.commands.is_empty());
    }
}
