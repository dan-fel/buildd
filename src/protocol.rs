//! The daemon's wire protocol: one JSON object per line over a Unix socket.
//!
//! A client sends one [`Request`]. For [`Request::Build`] the daemon answers
//! with [`Message`]s ending in [`Message::Finished`] or
//! [`Message::Rejected`]. Closing the connection earlier withdraws the
//! request; a build nobody waits for any more is cancelled. For
//! [`Request::Status`] it answers with one [`Status`], for
//! [`Request::Activity`] with one [`Activity`], for [`Request::Remotes`]
//! with a list of [`RemoteActivity`]. [`Request::Plan`] returns a
//! `Result<Plan, String>` and [`Request::PlanRevision`] a
//! `Result<Forecast, String>`, without accepting work.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::cargo::Operation;
use crate::snapshot::Revision;

/// What a client asks the daemon.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Cache-owner operations. `host` is a configured remote name, not a path.
    Cache {
        host: Option<String>,
        operation: crate::cache::Operation,
    },
    /// Build a tree from the worktree holding `directory`.
    // Older daemons ignore unknown fields. Version these requests so they
    // reject explicit trees, exclusive or urgent work and kept targets instead of silently
    // running them as ordinary builds.
    #[serde(
        rename = "schedule_v4",
        alias = "schedule_v3",
        alias = "schedule_v2",
        alias = "schedule",
        alias = "build"
    )]
    Build(BuildRequest),
    /// Explain placement for the requested tree without
    /// submitting, reserving capacity, or transferring its source.
    #[serde(
        rename = "plan_v4",
        alias = "plan_v3",
        alias = "plan_v2",
        alias = "plan"
    )]
    Plan(BuildRequest),
    /// A remote host's forecast. The tree need not have been pushed yet;
    /// source comparisons that cannot be made remain unknown.
    #[serde(
        rename = "plan_revision_v3",
        alias = "plan_revision_v2",
        alias = "plan_revision"
    )]
    PlanRevision(RevisionRequest),
    /// Build a tree another machine's daemon pushed into this daemon's
    /// mirror of a project; answered like [`Request::Build`].
    #[serde(
        rename = "build_revision_v3",
        alias = "build_revision_v2",
        alias = "build_revision"
    )]
    BuildRevision(RevisionRequest),
    /// The bare repository this daemon keeps for `project`, created when
    /// absent: where another daemon pushes trees. Answered with one
    /// [`Mirror`].
    Mirror { project: String },
    /// Stop taking builds (`drain`), letting running and queued ones end,
    /// or take them again. Answered with one [`Status`].
    Drain { drain: bool },
    /// Describe the slots and the queue.
    Status,
    /// Describe the slots and the queue, what the daemon did since it
    /// started, and its recent events.
    Activity,
    /// What each remote host's daemon does, asked in parallel: as slow as
    /// the slowest host, so apart from [`Request::Activity`].
    Remotes,
    /// Configured hosts and the coordinator's persisted admission policy.
    Hosts,
    /// Change policy for new placements; accepted work keeps running.
    SetHost { name: String, enabled: bool },
    /// Read the local scheduler's resource estimate. Never forwards work.
    Capacity {
        project: String,
        prefix: PathBuf,
        operation: Operation,
    },
    /// Sum up the builds that failed in the last `hours`, from the event
    /// file: on the remote host for `os` when that is not this machine's.
    /// Answered with one [`Failures`].
    Failures {
        hours: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        os: Option<String>,
    },
    /// Sum up how long the builds clients asked this daemon for in the last
    /// `hours` waited for their results, wherever they were built, from the
    /// event file. Answered with one [`Waits`].
    Waits { hours: u64 },
    /// Summarize this daemon's cache, eviction, queue and reservation health
    /// over the last `hours`. Answered with one [`HostHealth`].
    Health { hours: u64 },
    /// Summarize [`HostHealth`] across this host and every enabled remote in
    /// parallel. Answered with `Vec<RemoteHealth>`.
    FleetHealth { hours: u64 },
}

/// How long the builds clients asked for since `since_ms` waited, from
/// asking to their last message: what builds cost whoever waits for them.
/// Optional work, which nobody waits for, is left out.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Waits {
    pub since_ms: u64,
    /// Every request together.
    pub all: WaitGroup,
    /// Of `all.waited_ms`, the builds' time in their host's queue, compiling
    /// and running tests; the rest went to placing and transferring them,
    /// and to requests answered without a build.
    pub queued_ms: u64,
    pub compiling_ms: u64,
    pub testing_ms: u64,
    /// How queued time split across wait reasons, when reported by the
    /// building daemon.
    #[serde(default, skip_serializing_if = "QueueWait::is_empty")]
    pub wait_time: QueueWait,
    /// Of placing and transfer, time spent probing hosts and pushing trees.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub probe_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub push_ms: u64,
    /// Requests answered without a build, and their clients' wait for that.
    pub rejected: u64,
    pub rejected_ms: u64,
    /// Requests their clients gave up before their last message.
    pub withdrawn: u64,
    pub withdrawn_ms: u64,
    /// Requests a host gave up before starting them, passed on to another.
    pub passed_on: u64,
    /// By command, most waited first.
    pub commands: Vec<WaitGroup>,
    /// By the host that built them, most waited first.
    pub hosts: Vec<WaitGroup>,
    /// Normalized rejection causes, most waited first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejections: Vec<CauseGroup>,
    /// Eligible hosts skipped during placement (probe timeouts, exclusions),
    /// most frequent first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_hosts: Vec<CauseGroup>,
    /// Routes taken when a host gave a build up (`from -> to`), most waited
    /// first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pass_ons: Vec<CauseGroup>,
    /// Client withdrawals grouped by host and last known phase, most waited
    /// first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withdrawals: Vec<CauseGroup>,
}

/// Requests and how long they waited for their results.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct WaitGroup {
    pub name: String,
    pub requests: u64,
    pub waited_ms: u64,
    pub median_ms: u64,
    pub p90_ms: u64,
    pub p99_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub queued_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub compiling_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub testing_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rejected: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub withdrawn: u64,
}

/// A grouped failure, skip, pass-on or withdrawal cause in [`Waits`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CauseGroup {
    pub cause: String,
    pub count: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub waited_ms: u64,
}

/// An eligible host excluded or unreachable during placement of a request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SkippedHost {
    pub host: String,
    pub reason: String,
}

/// One host's internal cache, eviction, queue and reservation health over a
/// window, from its own event log and live status.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostHealth {
    pub since_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub builds: u64,
    pub compiled: u64,
    pub fresh: u64,
    pub queued_ms: u64,
    #[serde(default, skip_serializing_if = "QueueWait::is_empty")]
    pub wait_time: QueueWait,
    pub held: u64,
    pub refused: u64,
    pub replaced: u64,
    pub preempted: u64,
    pub evictions: u64,
    /// Evictions that freed under 50 MiB, flagging micro-eviction thrashing.
    pub tiny_evictions: u64,
    /// Evictions that removed artifacts used in the last ten minutes.
    pub in_use_evictions: u64,
    pub evicted_bytes: u64,
    /// Finished builds that recorded both a memory reservation and peak usage.
    pub memory_reserved_samples: u64,
    pub memory_reserved_bytes: u64,
    pub memory_actual_bytes: u64,
    /// Finished builds that recorded a disk reservation.
    pub disk_reserved_samples: u64,
    pub disk_reserved_bytes: u64,
    /// Smallest and largest non-empty measured slot size on this host.
    pub min_slot_bytes: u64,
    pub max_slot_bytes: u64,
    /// Total waiters attached to running and queued builds right now.
    pub total_waiters: usize,
}

/// One host's health in a fleet-wide [`Request::FleetHealth`] response.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteHealth {
    pub name: String,
    pub os: String,
    pub health: Result<HostHealth, String>,
}

/// The builds that failed since `since_ms`, summed up to find what keeps
/// failing: tests, errors, and code whose outcome changed between runs.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Failures {
    pub since_ms: u64,
    /// Where the daemon keeps build logs.
    pub logs: PathBuf,
    pub builds: u64,
    pub failed: u64,
    /// The latest failed builds, newest first.
    pub recent: Vec<FailedBuild>,
    /// Tests by how many builds they failed in, most first.
    pub tests: Vec<FailingTest>,
    /// Errors by how many builds reported them, most first; without the
    /// file and line they point at.
    pub errors: Vec<CommonError>,
    /// The same tree and command, built more than once, passing one time and
    /// failing another: flaky tests, or trouble outside the code.
    pub mixed: Vec<MixedOutcome>,
    /// The slowest tests, by their latest time, slowest first.
    pub slowest: Vec<TestTime>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FailedBuild {
    pub at_ms: u64,
    pub who: Vec<String>,
    pub operation: Operation,
    pub revision: Revision,
    pub outcome: Outcome,
    pub report: BuildReport,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FailingTest {
    pub test: String,
    /// Builds it failed in.
    pub failures: u64,
    /// Distinct trees among them.
    pub trees: u64,
    pub who: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CommonError {
    pub error: String,
    pub builds: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MixedOutcome {
    pub revision: Revision,
    pub operation: Operation,
    pub passed: u64,
    pub failed: u64,
}

/// A build from a worktree or an existing tree.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BuildRequest {
    /// A directory inside a git worktree. Cargo runs in the same directory
    /// of the snapshot.
    pub directory: PathBuf,
    /// Use this exact tree from the repository instead of snapshotting files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<Revision>,
    pub operation: Operation,
    /// Who asks, for people watching: an agent's or a task's name. The
    /// worktree's folder name when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// An absolute directory on the machine that builds (this one, or the
    /// remote host for `os`) to copy the executables Cargo produced into,
    /// with their debug information, once the build succeeds; for `run`,
    /// what the command left in `BUILDD_OUT`. Requests that copy elsewhere
    /// are different builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_to: Option<PathBuf>,
    /// For a `nextest` run of every test: run the test binaries that passed
    /// before and are unchanged too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rerun_all: bool,
    /// The OS to build on, as Rust names it (`linux`, `macos`): a remote
    /// host or this machine can satisfy it. Any enabled OS when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    /// A configured host name, or `local`. Absent means any enabled host
    /// matching `os`. Artifact exports without an OS or host stay local.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Run alone on the selected host, across all repositories. Existing
    /// builds finish first; later submissions wait until this build ends.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exclusive: bool,
    /// Urgent work, such as a release: it goes ahead of every other build on
    /// the selected host, which stops the builds running there and queues
    /// them again, and starts nothing else until urgent work is done.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub urgent: bool,
    /// Optional work, such as prewarming a branch: it runs only while the
    /// host has no other work and another slot stays free, and stops and is
    /// queued again when other work arrives. A build anyone else asks for
    /// is no longer optional.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

impl BuildRequest {
    /// Whether policy and explicit constraints permit this destination.
    #[must_use]
    pub fn accepts_host(&self, host: &Host) -> bool {
        host.enabled
            && self.os.as_ref().is_none_or(|os| os == &host.os)
            && self.host.as_ref().is_none_or(|name| name == &host.name)
            && !(self.copy_to.is_some()
                && self.os.is_none()
                && self.host.is_none()
                && host.name != "local")
    }
}

/// A build of a tree pushed into a project's mirror.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RevisionRequest {
    /// The mirror's name, as [`Request::Mirror`] gave it.
    pub project: String,
    pub revision: Revision,
    /// The worktree the tree came from on the other machine: who is
    /// building, for supersession and people watching.
    pub worktree: PathBuf,
    /// Where in the tree Cargo runs.
    pub prefix: PathBuf,
    pub operation: Operation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// An absolute directory on this machine, as [`BuildRequest::copy_to`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_to: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rerun_all: bool,
    /// Host-wide isolation, as [`BuildRequest::exclusive`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exclusive: bool,
    /// Precedence over other work, as [`BuildRequest::urgent`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub urgent: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

/// Where a project's mirror is.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Mirror {
    pub path: PathBuf,
}

/// One host's local admission information, freshly read by the router.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Capacity {
    pub status: Status,
    /// A measured peak of this exact compilation. An unmeasured request
    /// uses the host's configured reservation, exclusive by default.
    pub peak_memory: Option<u64>,
    /// Output this compilation is expected to add to its slot, in bytes.
    #[serde(default)]
    pub disk_growth: u64,
    /// How long a build of this compilation is expected to take on this
    /// host, as its queue orders builds: the latest successful build of it,
    /// else the average of its command's, else of every build of its
    /// repository. None without builds of the repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_ms: Option<u64>,
}

/// A point-in-time explanation, never a reservation or an accepted build.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub revision: Revision,
    pub recommended_host: Option<String>,
    pub reason: String,
    /// Eligible hosts first, in the same order automatic routing uses.
    pub hosts: Vec<HostPlan>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostPlan {
    pub host: Host,
    /// None when policy excludes the host or it could not be reached.
    pub forecast: Option<Forecast>,
    pub exclusion: Option<String>,
    /// Source transfer is not measured yet. Local placement needs none.
    pub transfer_ms: Option<u64>,
}

/// The local scheduler's observations for one exact request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Forecast {
    pub capacity: Capacity,
    pub recommended_slot: Option<String>,
    /// A running identical build this request would join, when present.
    pub shared_slot: Option<String>,
    /// Latest successful wall time for this exact compilation, including
    /// tests. Historical, rather than a prediction for a particular slot.
    pub historical_build_ms: Option<u64>,
    /// Only known to be zero when admission has no current blockers.
    pub queue_ms: Option<u64>,
    pub slots: Vec<SlotPlan>,
    pub notes: Vec<String>,
}

/// Cache and timing evidence for an existing or prospective slot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SlotPlan {
    pub slot: String,
    pub available: bool,
    pub new: bool,
    /// Whether the needed units came from this exact compilation's history.
    pub exact_history: bool,
    pub reused_units: u64,
    pub missing_units: u64,
    /// Scheduler distance: changed paths, or affected packages when the
    /// workspace is known. None means the trees could not be compared.
    pub source_work: Option<u64>,
    /// Until this slot's current build ends, excluding other queued work.
    pub slot_wait_ms: Option<u64>,
    /// The scheduler's learned compilation cost, excluding test execution.
    pub compile_ms: Option<u64>,
    pub note: Option<String>,
}

/// A host in the coordinator's policy. Reachability is observed separately.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Host {
    pub name: String,
    pub os: String,
    pub enabled: bool,
}

/// What the daemon tells a client about its build.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    /// The request waits for a slot. Sent again with a newer revision when a
    /// later request from the same worktree supersedes it.
    Queued { revision: Revision },
    /// Why the queued request has not started: sent when it first waits and
    /// whenever the reason changes.
    Waiting { wait: Wait },
    /// Cargo runs for `revision` in `slot`.
    Started { revision: Revision, slot: String },
    /// Urgent work on the host, or for optional work any other work,
    /// stopped the running build; it is queued again and starts over, with a
    /// new [`Message::Started`], once that work is done. Output so far
    /// belongs to the stopped run.
    Preempted { slot: String },
    /// A line of Cargo's standard output: JSON messages (diagnostics, the
    /// final build message) and test output; for `run`, of the command's.
    Stdout { line: String },
    /// A line of Cargo's standard error, or the command's.
    Stderr { line: String },
    /// An executable was copied out of the slot as the request asked:
    /// Cargo's `compiler-artifact` message for it, with every path naming the
    /// copy.
    Copied { artifact: String },
    /// An output a `run` command left in `BUILDD_OUT` was moved to `path`,
    /// on the machine that ran it, as the request asked.
    Delivered { path: PathBuf },
    /// The build of `revision` ended. For `test`, `test_ms` is the part of
    /// `build_ms` after compilation finished: running the tests.
    Finished {
        revision: Revision,
        outcome: Outcome,
        queued_ms: u64,
        build_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        test_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "QueueWait::is_empty")]
        wait_time: QueueWait,
    },
    /// The request was not accepted, or was given up before it started.
    Rejected { reason: String },
}

impl Message {
    /// Whether this is the last message of a build.
    #[must_use]
    pub fn is_final(&self) -> bool {
        matches!(self, Self::Finished { .. } | Self::Rejected { .. })
    }
}

/// What a build left for later: the log of its whole output, and what that
/// output said about its tests and errors.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BuildReport {
    /// Its log's file name in the daemon's `logs` directory, when one was
    /// written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    /// The tests that failed: nextest's `binary test`, or libtest's test
    /// path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_tests: Vec<String>,
    /// The slowest tests nextest timed, slowest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slowest_tests: Vec<TestTime>,
    /// The first errors the compiler or Cargo reported.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

/// How long a test took.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TestTime {
    pub test: String,
    pub ms: u64,
}

/// How a build ended.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Outcome {
    /// Cargo, or a `run` command, exited with `code`.
    Exited { code: i32 },
    /// Cargo, or a `run` command, was killed by `signal`.
    Signaled { signal: i32 },
    /// Cargo or the command could not run (preparing the slot or starting
    /// it failed), or it succeeded and copying its products out failed.
    Failed { reason: String },
}

impl Outcome {
    /// Whether Cargo succeeded.
    #[must_use]
    pub fn success(&self) -> bool {
        matches!(self, Self::Exited { code: 0 })
    }
}

/// The daemon's state.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Status {
    /// Jobs the daemon's budget deals out across all builds.
    pub jobs: usize,
    /// Of those, the ones no build holds now.
    pub idle_jobs: usize,
    /// Builds that run at once, and slots per repository.
    pub capacity: usize,
    /// Disk the targets of all slots may keep together, in bytes, and what
    /// they kept when last measured, kept targets aside.
    #[serde(default)]
    pub disk_budget: u64,
    #[serde(default)]
    pub disk_used: u64,
    /// What kept targets hold besides, in bytes: runs keep them between
    /// runs on purpose, and the budget leaves them out.
    #[serde(default)]
    pub kept_disk: u64,
    /// Disk free on the volume holding the slots, in bytes, when it could be
    /// read, and the floor below which idle slots give up what builds used
    /// longest ago.
    #[serde(default)]
    pub free_disk: Option<u64>,
    #[serde(default)]
    pub min_free: u64,
    /// Output growth assumed for a build whose slot has no measured growth
    /// of its kind of build, in bytes.
    #[serde(default)]
    pub build_headroom: u64,
    /// Free space the running builds reserve for their expected output.
    #[serde(default)]
    pub disk_reserved: u64,
    /// Disk maintenance or space is holding build admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_wait: Option<DiskWait>,
    /// The latest eviction took caches or compiled units builds used in the
    /// last ten minutes: the budget or free disk is below what builds use,
    /// so they compile from scratch.
    #[serde(default)]
    pub undersized: bool,
    /// Memory admission budget, in bytes, and the running builds' reservations
    /// (measured peaks, or the host's policy for unmeasured compilations).
    #[serde(default)]
    pub memory: u64,
    #[serde(default)]
    pub memory_in_use: u64,
    /// Reservation for each unmeasured compilation; None learns exclusively.
    #[serde(default)]
    pub unmeasured_memory: Option<u64>,
    pub slots: Vec<SlotStatus>,
    /// Waiting builds, next first.
    pub queue: Vec<QueuedBuild>,
    /// It takes no new builds; running and queued ones end.
    #[serde(default)]
    pub draining: bool,
    /// The build identity of the running daemon, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// A build slot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SlotStatus {
    pub name: String,
    /// The worktree the slot last built for.
    pub worktree: Option<PathBuf>,
    /// Disk its target used after its last build, in bytes, when measured.
    pub size: Option<u64>,
    /// What it does while no build runs in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chore: Option<Chore>,
    pub build: Option<RunningBuild>,
    /// Crates its target holds in more than one variant, when counted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicated: Option<usize>,
    /// How its latest build ended, since the daemon started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<LastBuild>,
}

/// What an idle slot is busy with.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Chore {
    /// Its target is read: what it holds and what removing each part frees.
    Measuring,
    /// It gives up what builds used longest ago.
    Evicting,
    /// Its target is reserved for a cache inventory or approved cleanup.
    Cache,
}

/// Why disk admission is waiting. No running slot is reclaimed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiskWait {
    Measuring,
    /// Cache-owner work holds an inventory needed for disk admission.
    Protected,
    MaintenanceFailed {
        slot: String,
        reason: String,
    },
    Evicting,
    /// The slots' targets hold `used` bytes, more than the `budget`, and
    /// idle artifacts cannot yet cover the excess.
    Budget {
        used: u64,
        budget: u64,
    },
    /// Free disk does not cover what admission requires.
    Headroom(Headroom),
    /// Reading the volume's free space failed. Admission fails closed.
    Unavailable,
}

/// What disk admission requires, in bytes: the volume's `floor`, what
/// running builds reserve for their output and, when one is being admitted,
/// what the next build is expected to add; against what is `free`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Headroom {
    pub free: u64,
    pub floor: u64,
    pub running: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<Growth>,
}

impl Headroom {
    /// The free space admission requires.
    #[must_use]
    pub fn required(&self) -> u64 {
        self.floor
            .saturating_add(self.running)
            .saturating_add(self.build.map_or(0, |build| build.bytes))
    }

    /// Whether free space covers what admission requires.
    #[must_use]
    pub fn covered(&self) -> bool {
        self.free >= self.required()
    }
}

impl std::fmt::Display for Headroom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::log::gib;
        let required = self.required();
        write!(
            f,
            "{} free, needs {} (floor {}",
            gib(self.free),
            gib(required),
            gib(self.floor)
        )?;
        if self.running > 0 {
            write!(f, " + {} reserved by running builds", gib(self.running))?;
        }
        if let Some(build) = self.build {
            write!(
                f,
                " + {} for this build, {}",
                gib(build.bytes),
                build.basis()
            )?;
        }
        write!(
            f,
            "); free {} more on this volume",
            crate::log::gib_up(required.saturating_sub(self.free))
        )
    }
}

/// What a build is expected to add to its slot's target.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Growth {
    pub bytes: u64,
    /// From the slot's measured growth for this kind of build; otherwise
    /// the host's `build_headroom_gib` for a build without history.
    pub measured: bool,
}

impl Growth {
    fn basis(self) -> &'static str {
        if self.measured {
            "from its slot's history"
        } else {
            "no history: build_headroom_gib"
        }
    }
}

impl std::fmt::Display for DiskWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::log::gib;
        match self {
            Self::Measuring => f.write_str("measuring build artifacts"),
            Self::Protected => f.write_str("waiting for protected artifact inventories"),
            Self::MaintenanceFailed { slot, reason } => {
                write!(f, "artifact maintenance failed for {slot}: {reason}")
            }
            Self::Evicting => f.write_str("reclaiming idle build artifacts"),
            Self::Budget { used, budget } => write!(
                f,
                "build artifacts hold {}, over their {} budget, and none idle can be removed",
                gib(*used),
                gib(*budget)
            ),
            Self::Headroom(headroom) => headroom.fmt(f),
            Self::Unavailable => f.write_str("free disk could not be read"),
        }
    }
}

/// A slot's latest finished build.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LastBuild {
    pub operation: Operation,
    pub outcome: Outcome,
    pub build_ms: u64,
    /// For `test`, the part of `build_ms` spent running the tests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_ms: Option<u64>,
}

/// A build in a slot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RunningBuild {
    pub revision: Revision,
    pub operation: Operation,
    /// Who waits for it, one entry per request it serves.
    pub who: Vec<String>,
    pub elapsed_ms: u64,
    /// Crates Cargo compiled so far, and crates it found up to date.
    pub compiled: u64,
    pub fresh: u64,
    /// Nobody waits for it any more; it is being stopped.
    pub cancelled: bool,
    /// Urgent work stopped it; it is being stopped and will run again.
    #[serde(default)]
    pub preempted: bool,
    /// This build owns the host until its processes and cleanup finish.
    #[serde(default)]
    pub exclusive: bool,
    /// Urgent work: nothing else runs on the host meanwhile.
    #[serde(default)]
    pub urgent: bool,
    /// Jobs of the budget it uses now: Cargo's own and the tokens its
    /// processes took, and at least the tests' share while its tests run.
    #[serde(default)]
    pub tokens: usize,
    pub phase: Phase,
}

/// What a running build does.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Compiling,
    /// A `test` build whose compilation finished runs its tests.
    Testing,
    /// A `run` command runs.
    Running,
    /// Cargo or the command succeeded; its products are copied out.
    Copying,
}

/// A build waiting for a slot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QueuedBuild {
    pub revision: Revision,
    pub operation: Operation,
    /// Who waits for it, one entry per request it serves.
    pub who: Vec<String>,
    pub waited_ms: u64,
    /// This build will run alone on the host.
    #[serde(default)]
    pub exclusive: bool,
    /// Urgent work: it goes ahead of everything else on the host.
    #[serde(default)]
    pub urgent: bool,
    /// Only optional work waits for it: other work goes first.
    #[serde(default)]
    pub optional: bool,
    /// How long it is expected to take, from earlier builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate_ms: Option<u64>,
    /// Why it has not started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<Wait>,
}

/// Why a queued build has not started.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Wait {
    /// Every slot it may use is busy.
    Slot,
    /// Exclusive work holds the host, or this exclusive build waits for the
    /// running builds to end.
    Exclusive,
    /// Urgent work is queued or running on the host.
    Urgent,
    /// The run's kept target is in busy slot `slot`, where it waits to
    /// build incrementally instead of starting cold in an idle one.
    Kept { slot: String },
    /// It waits behind earlier builds that wait.
    Queue,
    /// Optional work waits for the host to have no other work.
    Idle,
    /// It is expected to need `needed` bytes at its peak, more than the
    /// `available` bytes running builds leave of the memory budget.
    Memory { needed: u64, available: u64 },
    /// It waits for a busy slot that has what it needs, although another
    /// slot is idle.
    Warm { hold: Hold },
    /// Disk admission holds it.
    Disk { disk: DiskWait },
}

impl Wait {
    /// Whether a build waiting for this reason keeps a build asked for after
    /// it from starting: it waits for capacity that one needs too, rather
    /// than for a particular busy slot or the host to be idle.
    #[must_use]
    pub fn holds_later_work(&self) -> bool {
        match self {
            Self::Slot
            | Self::Exclusive
            | Self::Urgent
            | Self::Queue
            | Self::Memory { .. }
            | Self::Disk { .. } => true,
            Self::Kept { .. } | Self::Warm { .. } | Self::Idle => false,
        }
    }

    /// Short name for this wait reason, for diagnostics and summaries.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Slot => "slot",
            Self::Memory { .. } => "memory",
            Self::Disk { .. } => "disk",
            Self::Warm { .. } => "warm hold",
            Self::Exclusive => "exclusive",
            Self::Urgent => "urgent",
            Self::Kept { .. } => "kept target",
            Self::Queue => "behind queue",
            Self::Idle => "idle",
        }
    }

    /// Whether `other` is the same reason, whatever its current numbers:
    /// a client hears again only when the reason changes.
    #[must_use]
    pub fn same_reason(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Warm { hold }, Self::Warm { hold: other }) => hold.slot == other.slot,
            (Self::Kept { slot }, Self::Kept { slot: other }) => slot == other,
            (Self::Disk { disk }, Self::Disk { disk: other }) => {
                std::mem::discriminant(disk) == std::mem::discriminant(other)
            }
            _ => std::mem::discriminant(self) == std::mem::discriminant(other),
        }
    }
}

impl std::fmt::Display for Wait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::log::gib;
        match self {
            Self::Slot => f.write_str("waiting for a free slot"),
            Self::Exclusive => f.write_str("waiting for exclusive work on this host"),
            Self::Urgent => f.write_str("waiting for urgent work on this host"),
            Self::Kept { slot } => write!(f, "waiting for slot {slot}, which keeps its target"),
            Self::Queue => f.write_str("waiting behind earlier builds"),
            Self::Idle => f.write_str("optional: waiting for the host to have no other work"),
            Self::Memory { needed, available } => write!(
                f,
                "waiting for memory: needs {}, {} available",
                gib(*needed),
                gib(*available)
            ),
            Self::Warm { hold } => write!(
                f,
                "waiting for warm slot {}: ~{} s there against ~{} s cold",
                hold.slot,
                hold.wait_ms / 1000,
                hold.cold_ms / 1000
            ),
            Self::Disk { disk } => write!(f, "waiting for disk: {disk}"),
        }
    }
}

/// Milliseconds a build spent queued under each [`Wait`] reason.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct QueueWait {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub slot: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub memory: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub disk: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub warm: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub exclusive: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub urgent: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub kept: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub queue: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub idle: u64,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if"
)]
fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl QueueWait {
    /// Whether no queued wait time was recorded under any reason.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }

    /// Total milliseconds recorded across all wait reasons.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.slot
            + self.memory
            + self.disk
            + self.warm
            + self.exclusive
            + self.urgent
            + self.kept
            + self.queue
            + self.idle
    }

    /// Attributes `ms` to the bucket matching `wait`.
    pub fn add(&mut self, wait: &Wait, ms: u64) {
        if ms == 0 {
            return;
        }
        let field = match wait {
            Wait::Slot => &mut self.slot,
            Wait::Memory { .. } => &mut self.memory,
            Wait::Disk { .. } => &mut self.disk,
            Wait::Warm { .. } => &mut self.warm,
            Wait::Exclusive => &mut self.exclusive,
            Wait::Urgent => &mut self.urgent,
            Wait::Kept { .. } => &mut self.kept,
            Wait::Queue => &mut self.queue,
            Wait::Idle => &mut self.idle,
        };
        *field = field.saturating_add(ms);
    }

    /// Adds every bucket of `other` into `self`.
    pub fn merge(&mut self, other: Self) {
        self.slot = self.slot.saturating_add(other.slot);
        self.memory = self.memory.saturating_add(other.memory);
        self.disk = self.disk.saturating_add(other.disk);
        self.warm = self.warm.saturating_add(other.warm);
        self.exclusive = self.exclusive.saturating_add(other.exclusive);
        self.urgent = self.urgent.saturating_add(other.urgent);
        self.kept = self.kept.saturating_add(other.kept);
        self.queue = self.queue.saturating_add(other.queue);
        self.idle = self.idle.saturating_add(other.idle);
    }

    /// Named non-zero buckets, largest first, for summaries.
    #[must_use]
    pub fn parts(&self) -> Vec<(&'static str, u64)> {
        let mut parts = [
            ("slot", self.slot),
            ("memory", self.memory),
            ("disk", self.disk),
            ("warm hold", self.warm),
            ("exclusive", self.exclusive),
            ("urgent", self.urgent),
            ("kept target", self.kept),
            ("behind queue", self.queue),
            ("idle", self.idle),
        ]
        .into_iter()
        .filter(|(_, ms)| *ms > 0)
        .collect::<Vec<_>>();
        parts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        parts
    }
}

/// What admission reserved and expected for a build, recorded beside its
/// measured outcome so over- and under-reservations stay visible.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Reservation {
    /// Memory reserved in bytes (measured peak, `unmeasured_memory_gib`, or
    /// the whole host memory budget when unmeasured runs exclusively).
    pub memory: u64,
    pub memory_measured: bool,
    /// Free disk reserved for output growth in bytes.
    pub disk: u64,
    pub disk_measured: bool,
    /// Expected build wall time in milliseconds, when history gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_ms: Option<u64>,
}

/// Why a build waits for a busy slot: building cold in an idle one was
/// expected to take `cold_ms`, waiting for `slot` and building there
/// `wait_ms`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Hold {
    pub slot: String,
    pub wait_ms: u64,
    pub cold_ms: u64,
}

/// What `buildd top` shows.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Activity {
    pub status: Status,
    /// When the daemon started, in milliseconds since the Unix epoch.
    pub started_at_ms: u64,
    /// Everything the daemon did since it started.
    pub totals: Totals,
    /// Its most recent events, oldest first.
    pub events: Vec<Event>,
    /// How fast builds went lately.
    #[serde(default)]
    pub speed: Speed,
}

/// How fast builds went over the last [`Speed::window_ms`]: queue waits, and
/// wall time per kind of build, as medians and 90th percentiles.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Speed {
    pub window_ms: u64,
    pub builds: u64,
    pub wait: Percentiles,
    pub kinds: Vec<KindSpeed>,
}

/// The wall time of one kind of build.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct KindSpeed {
    /// `checks`, `scoped tests`, `workspace tests` or `builds`.
    pub kind: String,
    pub builds: u64,
    pub wall: Percentiles,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Percentiles {
    pub median_ms: u64,
    pub p90_ms: u64,
}

/// A remote host as `buildd top` shows it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteActivity {
    pub name: String,
    pub os: String,
    pub activity: Result<Box<Activity>, String>,
}

/// Counts since the daemon started, derived from its events.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Totals {
    /// Build requests accepted.
    pub requests: u64,
    /// Of those, the ones served by a build another request started.
    pub shared: u64,
    /// Queued requests moved to a newer tree of their own worktree.
    pub replaced: u64,
    /// Cargo runs started.
    pub builds: u64,
    /// Queued builds nobody waited for any more.
    pub dropped: u64,
    /// Running builds stopped because nobody waited for them any more.
    pub cancelled: u64,
    /// Crates Cargo compiled, and crates it found up to date.
    pub compiled: u64,
    pub fresh: u64,
    /// CPU time of every Cargo run and the compilers it started.
    pub cpu_ms: u64,
    /// Test binaries not run because they were unchanged since they passed.
    #[serde(default)]
    pub skipped: u64,
    /// Worktrees that asked for a build.
    pub worktrees: u64,
    /// Builds that were the first of their worktree, and of those, the ones
    /// that ran in a slot that had already done their compilation.
    pub first_builds: u64,
    pub warm_first_builds: u64,
}

/// Something the daemon did.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// When, in milliseconds since the Unix epoch.
    pub at_ms: u64,
    pub kind: EventKind,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    /// `who` asked for a build of their worktree; `shared` when an equal
    /// build was already queued or running and serves it too.
    Requested {
        who: String,
        worktree: PathBuf,
        operation: Operation,
        revision: Revision,
        shared: bool,
    },
    /// `who`'s queued request now waits for a newer tree of its worktree.
    Replaced {
        who: String,
        operation: Operation,
        from: Revision,
        to: Revision,
    },
    /// A build waits for busy `slot` although another slot is idle, as
    /// `hold` explains.
    Held {
        who: Vec<String>,
        operation: Operation,
        hold: Hold,
    },
    /// Cargo started. `warm` when the slot had done this compilation before;
    /// `first` when this is the first build of its worktree.
    Started {
        slot: String,
        who: Vec<String>,
        operation: Operation,
        revision: Revision,
        warm: bool,
        first: bool,
    },
    /// Cargo ended.
    Finished {
        slot: String,
        who: Vec<String>,
        operation: Operation,
        revision: Revision,
        outcome: Outcome,
        build_ms: u64,
        /// For `test`, the part of `build_ms` spent running the tests.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        test_ms: Option<u64>,
        /// Test binaries not run: unchanged since they passed.
        #[serde(default)]
        skipped: u64,
        /// How long its longest-waiting request waited in the queue.
        #[serde(default)]
        queued_ms: u64,
        /// How its queued time split across wait reasons.
        #[serde(default, skip_serializing_if = "QueueWait::is_empty")]
        wait_time: QueueWait,
        /// What admission reserved and expected when the build started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reservation: Option<Reservation>,
        compiled: u64,
        fresh: u64,
        /// What the build and its processes used, when it ran.
        usage: Option<Box<Usage>>,
        #[serde(default)]
        report: BuildReport,
    },
    /// A queued build nobody waited for any more was dropped.
    Dropped {
        operation: Operation,
        revision: Revision,
        #[serde(default, skip_serializing_if = "QueueWait::is_empty")]
        wait_time: QueueWait,
    },
    /// A queued build was given up before it started, as `reason` says.
    Refused {
        who: Vec<String>,
        operation: Operation,
        revision: Revision,
        reason: String,
        #[serde(default, skip_serializing_if = "QueueWait::is_empty")]
        wait_time: QueueWait,
    },
    /// A running build nobody waited for any more was stopped.
    Cancelled {
        slot: String,
        operation: Operation,
        revision: Revision,
    },
    /// Urgent work, or for optional work any other work, stopped `who`'s
    /// running build in `slot`; it is queued again.
    Preempted {
        slot: String,
        who: Vec<String>,
        operation: Operation,
        revision: Revision,
    },
    /// More crates than before are compiled in several variants in `slot`:
    /// builds there select different features.
    Duplicated { slot: String, crates: usize },
    /// The daemon `who` asked answered: after `waited_ms` from the request
    /// to its last message, as `answer` says, built on `host` after the
    /// hosts in `passed_on` gave it up before starting it. Only the daemon a
    /// client asks records this, wherever the build ran.
    Answered {
        who: String,
        worktree: PathBuf,
        operation: Operation,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        optional: bool,
        waited_ms: u64,
        answer: Answer,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        passed_on: Vec<String>,
        /// How the request constrained placement (`auto`, `os:...`, `host:...`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placement: Option<String>,
        /// Time spent probing host capacities before placement.
        #[serde(default, skip_serializing_if = "is_zero")]
        probe_ms: u64,
        /// Time spent transferring the tree and starting remote execution.
        #[serde(default, skip_serializing_if = "is_zero")]
        push_ms: u64,
        /// Eligible hosts that failed probes or were excluded during placement.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skipped: Vec<SkippedHost>,
    },
    /// Idle `slots` gave up what builds used longest ago to cover
    /// `shortage`, or without one kept targets no run had used for long:
    /// `caches` incremental caches, `units` compiled units and
    /// `test_files` directories tests left, `in_use` of them used in the last
    /// ten minutes, freeing at least `freed` bytes, in memory when that was
    /// short.
    Evicted {
        shortage: Shortage,
        freed: u64,
        caches: usize,
        units: usize,
        test_files: usize,
        in_use: usize,
        slots: Vec<String>,
    },
}

/// How a request ended for its client.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Answer {
    /// Its build ran, as [`Message::Finished`] says.
    Finished {
        outcome: Outcome,
        queued_ms: u64,
        build_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        test_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "QueueWait::is_empty")]
        wait_time: QueueWait,
    },
    /// It was answered without a build, as `reason` says.
    Rejected { reason: String },
    /// Its client went away before the last message.
    Withdrawn {
        /// What the build was waiting on (or `"building"`) when its client left.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_wait: Option<String>,
    },
}

/// How far build disk is from its limits, in bytes: the slots' targets
/// over their budget, or free disk under its floor. None when kept
/// targets went because no run had used them for long.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Shortage {
    pub over_budget: u64,
    /// Shortfall against the volume floor plus build output reservations.
    pub under_floor: u64,
    /// Memory incremental caches take over what they may.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub over_memory: u64,
}

impl Shortage {
    /// What eviction must free on disk to meet both limits.
    #[must_use]
    pub fn needed(self) -> u64 {
        self.over_budget.max(self.under_floor)
    }
}

/// What a build and the processes it started used.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub cpu_ms: u64,
    /// Peak summed resident memory of its process tree and process group,
    /// sampled every second, in bytes.
    pub peak_memory: u64,
    /// Its test phase, when it was sampled separately from compilation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_memory: Option<TestMemory>,
}

/// A measured test-phase peak and the concurrency under which it was measured.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TestMemory {
    pub jobs: usize,
    pub peak_memory: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cargo::Command;

    #[test]
    fn a_waiting_client_reads_the_disk_shortfall_with_its_numbers() {
        const GIB: u64 = 1 << 30;
        let wait = Wait::Disk {
            disk: DiskWait::Headroom(Headroom {
                free: 25 * GIB - 400 * (1 << 20),
                floor: 15 * GIB,
                running: 0,
                build: Some(Growth {
                    bytes: 10 * GIB,
                    measured: false,
                }),
            }),
        };
        assert_eq!(
            wait.to_string(),
            "waiting for disk: 24.6 GiB free, needs 25.0 GiB (floor 15.0 GiB + 10.0 GiB for \
             this build, no history: build_headroom_gib); free 0.4 GiB more on this volume"
        );
        let measured = Headroom {
            free: 15 * GIB,
            floor: 15 * GIB,
            running: 2 * GIB,
            build: Some(Growth {
                bytes: GIB / 2,
                measured: true,
            }),
        };
        assert_eq!(
            measured.to_string(),
            "15.0 GiB free, needs 17.5 GiB (floor 15.0 GiB + 2.0 GiB reserved by running \
             builds + 0.5 GiB for this build, from its slot's history); free 2.5 GiB more on \
             this volume"
        );
        // `--json` prints the same message as a tagged line.
        let line = serde_json::to_string(&Message::Waiting { wait: wait.clone() }).unwrap();
        assert!(
            line.starts_with(
                r#"{"type":"waiting","wait":{"kind":"disk","disk":{"kind":"headroom","#
            ),
            "{line}"
        );
        assert_eq!(
            serde_json::from_str::<Message>(&line).unwrap(),
            Message::Waiting { wait }
        );
    }

    #[test]
    fn requests_and_messages_are_tagged_json_lines() {
        let request = Request::Build(BuildRequest {
            directory: "/work".into(),
            tree: None,
            operation: Operation {
                command: Command::Check,
                args: vec!["-p".into(), "a".into()],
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
        });
        let text = serde_json::to_string(&request).unwrap();
        assert_eq!(
            text,
            r#"{"type":"schedule_v4","directory":"/work","operation":{"command":"check","args":["-p","a"]}}"#
        );
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);
        for older in ["schedule_v3", "schedule_v2", "schedule"] {
            assert_eq!(
                serde_json::from_str::<Request>(&text.replace("schedule_v4", older)).unwrap(),
                request
            );
        }
        let Request::Build(mut input) = request else {
            unreachable!()
        };
        input.exclusive = true;
        input.urgent = true;
        let revision = RevisionRequest {
            project: "fixture".into(),
            revision: serde_json::from_value(serde_json::json!("abc")).unwrap(),
            worktree: input.directory.clone(),
            prefix: PathBuf::new(),
            operation: input.operation.clone(),
            label: None,
            copy_to: None,
            rerun_all: false,
            exclusive: true,
            urgent: true,
            optional: false,
        };
        // The previous tags are the only ones an older daemon understands.
        // Unknown fields alone cannot protect isolation or precedence.
        #[derive(Debug, Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum PreviousRequest {
            Schedule,
            Plan,
            BuildRevision,
            PlanRevision,
            ScheduleV2,
            PlanV2,
            BuildRevisionV2,
            PlanRevisionV2,
        }
        for request in [
            Request::Build(input.clone()),
            Request::Plan(input),
            Request::BuildRevision(revision.clone()),
            Request::PlanRevision(revision),
        ] {
            let value = serde_json::to_value(&request).unwrap();
            assert_eq!(value["exclusive"], true);
            assert_eq!(value["urgent"], true);
            assert!(serde_json::from_value::<PreviousRequest>(value.clone()).is_err());
            assert_eq!(serde_json::from_value::<Request>(value).unwrap(), request);
        }
        assert_eq!(
            serde_json::to_string(&Request::Status).unwrap(),
            r#"{"type":"status"}"#
        );
        let finished: Message = serde_json::from_str(
            r#"{"type":"finished","revision":"abc","outcome":{"kind":"exited","code":0},"queued_ms":1,"build_ms":2}"#,
        )
        .unwrap();
        assert!(finished.is_final());
    }
}
