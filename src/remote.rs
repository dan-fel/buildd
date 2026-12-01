//! Builds on another machine: its buildd daemon, reached over SSH.
//!
//! The remote daemon knows nothing about this one. This daemon pushes the
//! snapshot's commit, on the worktree's `HEAD`, into the remote's mirror of
//! the project (`git push` sends only objects the mirror lacks),
//! then asks it, through `buildd serve` on the other end, to build that
//! tree, and passes its messages on. Closing the client closes the SSH
//! session, which withdraws the build there as a closed socket does here.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use serde::de::DeserializeOwned;

use crate::config::Remote;
use crate::git;
use crate::protocol::{Activity, Failures, Message, Mirror, Request, RevisionRequest};
use crate::snapshot::{Revision, Source};

/// Each request owns its SSH connection. No detached multiplex master can
/// outlive the request, retain its pipes or block unrelated builds.
fn ssh_options() -> [&'static str; 10] {
    [
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=5",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "-o",
        "ServerAliveInterval=15",
    ]
}

/// `buildd serve` on `remote`, with its standard input and output piped.
fn serve(remote: &Remote) -> Result<Child, String> {
    Command::new("ssh")
        .args(ssh_options())
        .args(["-o", "ServerAliveCountMax=2"])
        .arg(&remote.ssh)
        .arg(&remote.command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|error| format!("could not run ssh: {error}"))
}

/// Deadline for one-line remote RPCs (`capacity`, `activity`, `mirror`,
/// `failures`, `forecast`) over a fresh SSH session. `ConnectTimeout=5` still
/// fails unreachable hosts quickly, while giving saturated build hosts room
/// above 3 s to answer.
const ASK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Sends `request` to `remote`'s daemon and reads its one-line answer.
fn ask<T: DeserializeOwned>(
    remote: &Remote,
    request: &Request,
    requester: Option<&crate::socket::UnixStream>,
) -> Result<T, String> {
    let answer = exchange(
        serve(remote)?,
        request,
        requester,
        std::time::Instant::now() + ASK_TIMEOUT,
        8 * 1024 * 1024,
    )
    .map_err(|error| format!("{} ({}): {error}", remote.name, remote.ssh))?;
    if let Ok(Message::Rejected { reason }) = serde_json::from_slice(&answer) {
        return Err(format!("{}: {reason}", remote.name));
    }
    serde_json::from_slice(&answer)
        .map_err(|error| format!("{} sent an invalid answer: {error}", remote.name))
}

/// Ends what an SSH session started on this machine: its process group.
pub(crate) fn kill_session(child: &Child) {
    let pid =
        rustix::process::Pid::from_raw(i32::try_from(child.id()).expect("process ID fits i32"))
            .expect("nonzero PID");
    let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
}

/// Whether the client on `requester` went away. A client sends nothing
/// after its request, so its socket holds at most the end of its stream.
pub(crate) fn withdrawn(requester: &crate::socket::UnixStream) -> bool {
    use std::os::fd::AsRawFd as _;
    let mut byte = 0_u8;
    // SAFETY: peek into one writable byte without blocking or consuming
    // input from the requester's Unix socket.
    let received = unsafe {
        libc::recv(
            requester.as_raw_fd(),
            (&raw mut byte).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    received == 0
        || (received == -1
            && !matches!(
                std::io::Error::last_os_error().kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
            ))
}

const CACHE_REQUEST_TIME: std::time::Duration = std::time::Duration::from_secs(10);

pub(crate) fn cache(
    _home: &Path,
    remote: &Remote,
    operation: crate::cache::Operation,
    requester: &crate::socket::UnixStream,
) -> Result<crate::cache::Response, crate::client::CacheError> {
    let deadline = std::time::Instant::now() + CACHE_REQUEST_TIME;
    let child = serve(remote).map_err(crate::client::CacheError::Transport)?;
    cache_request(
        child,
        operation,
        requester,
        deadline,
        crate::client::MAX_CACHE_RESPONSE_BYTES,
    )
    .map_err(|mut error| {
        let (crate::client::CacheError::Transport(reason)
        | crate::client::CacheError::Rejected(reason)
        | crate::client::CacheError::InvalidResponse(reason)) = &mut error;
        *reason = format!("{} ({}): {reason}", remote.name, remote.ssh);
        error
    })
}

/// One SSH session owns one cache exchange. Every pipe stays nonblocking:
/// readiness allows progress, never an unbounded read or write. The same
/// absolute deadline and requester lifetime cover writing and reading alike.
/// Retiring transport never cancels, retries or replaces a cleanup approval.
fn cache_request(
    child: Child,
    operation: crate::cache::Operation,
    requester: &crate::socket::UnixStream,
    deadline: std::time::Instant,
    limit: usize,
) -> Result<crate::cache::Response, crate::client::CacheError> {
    exchange(
        child,
        &Request::Cache {
            host: None,
            operation,
        },
        Some(requester),
        deadline,
        limit,
    )
    .and_then(|answer| crate::client::decode_cache_response(&answer))
}

fn exchange(
    mut child: Child,
    request: &Request,
    requester: Option<&crate::socket::UnixStream>,
    deadline: std::time::Instant,
    limit: usize,
) -> Result<Vec<u8>, crate::client::CacheError> {
    use crate::client::CacheError;
    use std::os::fd::AsRawFd as _;

    let mut diagnostics = Vec::new();
    let mut response = (|| {
        let mut input = child.stdin.take().expect("piped");
        let mut output = child.stdout.take().expect("piped");
        let mut errors = child.stderr.take().expect("piped");
        for fd in [input.as_raw_fd(), output.as_raw_fd(), errors.as_raw_fd()] {
            // SAFETY: each descriptor is owned by a live pipe above. Preserve
            // its other flags while making all subsequent I/O nonblocking.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags == -1
                || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
            {
                return Err(CacheError::Transport(
                    std::io::Error::last_os_error().to_string(),
                ));
            }
        }
        let mut request = serde_json::to_vec(request).expect("requests serialize");
        request.push(b'\n');
        let mut written = 0;
        let mut answer = Vec::new();
        let mut stderr_open = true;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(CacheError::Transport(
                    "SSH session exceeded its deadline".into(),
                ));
            }
            let mut fds = [
                libc::pollfd {
                    fd: if written < request.len() {
                        input.as_raw_fd()
                    } else {
                        -1
                    },
                    events: libc::POLLOUT,
                    revents: 0,
                },
                libc::pollfd {
                    fd: output.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: if stderr_open { errors.as_raw_fd() } else { -1 },
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: requester.map_or(-1, std::os::fd::AsRawFd::as_raw_fd),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let timeout =
                i32::try_from(remaining.as_millis().saturating_add(1)).unwrap_or(i32::MAX);
            // SAFETY: fds is writable for the supplied count and every
            // nonnegative descriptor stays owned for the complete exchange.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
            if ready == -1 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(CacheError::Transport(error.to_string()));
            }
            if std::time::Instant::now() >= deadline {
                return Err(CacheError::Transport(
                    "SSH session exceeded its deadline".into(),
                ));
            }
            if fds[3].revents != 0 {
                let mut byte = 0_u8;
                // SAFETY: peek into one writable byte without blocking or
                // consuming input from the requester's live Unix socket.
                let received = unsafe {
                    libc::recv(
                        requester.expect("a readable requester exists").as_raw_fd(),
                        (&mut byte as *mut u8).cast(),
                        1,
                        libc::MSG_PEEK | libc::MSG_DONTWAIT,
                    )
                };
                if received == 0
                    || fds[3].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
                {
                    return Err(CacheError::Transport("requester disconnected".into()));
                }
                if received > 0 {
                    return Err(CacheError::Transport(
                        "requester sent data after its request".into(),
                    ));
                }
                let error = std::io::Error::last_os_error();
                if !matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) {
                    return Err(CacheError::Transport(error.to_string()));
                }
            }
            if fds[2].revents != 0 {
                let mut bytes = [0_u8; 8192];
                match errors.read(&mut bytes) {
                    Ok(0) => stderr_open = false,
                    Ok(count) => {
                        // Keep bounded diagnostic context, but continue
                        // draining so a full stderr pipe cannot stall SSH.
                        let keep = count.min(4097_usize.saturating_sub(diagnostics.len()));
                        diagnostics.extend_from_slice(&bytes[..keep]);
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(error) => return Err(CacheError::Transport(error.to_string())),
                }
            }
            if fds[0].revents != 0 {
                match input.write(&request[written..]) {
                    Ok(0) => {
                        return Err(CacheError::Transport("could not send the request".into()));
                    }
                    Ok(count) => written += count,
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(error) => {
                        return Err(CacheError::Transport(format!(
                            "could not send the request: {error}"
                        )));
                    }
                }
            }
            if fds[1].revents != 0 {
                let mut bytes = [0_u8; 8192];
                let room = (limit + 1 - answer.len()).min(bytes.len());
                match output.read(&mut bytes[..room]) {
                    Ok(0) => {
                        return Err(CacheError::Transport(
                            "the daemon closed the connection before its answer ended".into(),
                        ));
                    }
                    Ok(count) => {
                        let end = bytes[..count].iter().position(|byte| *byte == b'\n');
                        answer.extend_from_slice(&bytes[..end.map_or(count, |at| at + 1)]);
                        if answer.len() > limit {
                            return Err(CacheError::InvalidResponse(format!(
                                "answer exceeds {limit} bytes"
                            )));
                        }
                        if end.is_some() {
                            return Ok(answer);
                        }
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(error) => return Err(CacheError::Transport(error.to_string())),
                }
            }
        }
    })();
    let _ = child.kill();
    let _ = child.wait();
    if let Err(CacheError::Transport(reason)) = &mut response {
        let details = String::from_utf8_lossy(&diagnostics[..diagnostics.len().min(4096)]);
        if !details.trim().is_empty() {
            reason.push_str(": ");
            reason.push_str(details.trim());
        }
        if diagnostics.len() > 4096 {
            reason.push_str(" [SSH diagnostics exceeded 4 KiB]");
        }
    }
    response
}

fn send(child: &mut Child, request: &Request) -> Result<(), String> {
    let mut text = serde_json::to_string(request).expect("requests serialize");
    text.push('\n');
    child
        .stdin
        .as_mut()
        .expect("piped")
        .write_all(text.as_bytes())
        .map_err(|error| format!("could not send the request: {error}"))
}

/// What `remote`'s daemon is doing.
pub(crate) fn activity(_home: &Path, remote: &Remote) -> Result<Activity, String> {
    ask(remote, &Request::Activity, None)
}

pub(crate) fn capacity(
    remote: &Remote,
    project: String,
    prefix: std::path::PathBuf,
    operation: crate::cargo::Operation,
) -> Result<crate::protocol::Capacity, String> {
    let capacity = ask::<Result<crate::protocol::Capacity, String>>(
        remote,
        &Request::Capacity {
            project,
            prefix,
            operation,
        },
        None,
    )??;
    validate_capacity(remote, &capacity)?;
    Ok(capacity)
}

fn validate_capacity(remote: &Remote, capacity: &crate::protocol::Capacity) -> Result<(), String> {
    if capacity.status.capacity == 0
        || capacity.status.jobs == 0
        || capacity.status.idle_jobs > capacity.status.jobs
        || capacity.status.memory == 0
    {
        return Err(format!("{} sent invalid resource limits", remote.name));
    }
    Ok(())
}

pub(crate) fn forecast(
    remote: &Remote,
    request: RevisionRequest,
    requester: &crate::socket::UnixStream,
) -> Result<crate::protocol::Forecast, String> {
    let forecast = ask::<Result<crate::protocol::Forecast, String>>(
        remote,
        &Request::PlanRevision(request),
        Some(requester),
    )??;
    validate_capacity(remote, &forecast.capacity)?;
    Ok(forecast)
}

/// The builds that failed on `remote` in the last `hours`.
pub(crate) fn failures(_home: &Path, remote: &Remote, hours: u64) -> Result<Failures, String> {
    ask::<Result<Failures, String>>(remote, &Request::Failures { hours, os: None }, None)?
}

/// Internal cache, eviction, queue and reservation health of `remote` over
/// the last `hours`.
pub(crate) fn health(
    _home: &Path,
    remote: &Remote,
    hours: u64,
) -> Result<crate::protocol::HostHealth, String> {
    ask(remote, &Request::Health { hours }, None)
}

/// Pushes tree `revision` of `source`'s repository into `remote`'s mirror
/// of it, and returns the mirror's project name.
fn push(
    remote: &Remote,
    source: &Source,
    revision: &Revision,
    requester: &crate::socket::UnixStream,
    started: &impl Fn(&std::sync::Arc<std::sync::Mutex<Child>>),
) -> Result<String, String> {
    let project = crate::slot::project_name(&source.repository);
    let mirror: Mirror = ask(
        remote,
        &Request::Mirror {
            project: project.clone(),
        },
        Some(requester),
    )?;
    let ssh = std::iter::once("ssh".to_owned())
        .chain(ssh_options().into_iter().map(str::to_owned))
        .chain(["-o".to_owned(), "ServerAliveCountMax=2".to_owned()])
        .collect::<Vec<_>>()
        .join(" ");
    let git = || {
        let mut command = git::command(&source.repository);
        command
            .env("GIT_SSH_COMMAND", &ssh)
            .env("GIT_ALLOW_PROTOCOL", "ssh:ext")
            .arg("--git-dir")
            .arg(&source.repository);
        command
    };
    let destination = destination(remote, &ssh, &mirror.path);
    push_snapshot_with(git, source, revision, &destination, |command| {
        run_git(command, started)
    })?;
    Ok(project)
}

/// Where to push `remote`'s mirror at `path`. Git quotes the path of an SSH
/// destination in single quotes, which the shell of a Windows host keeps as part
/// of the path, so a Windows host gets its command spelled out through git's
/// `ext` transport, in which `%` escapes a space.
fn destination(remote: &Remote, ssh: &str, path: &Path) -> String {
    if remote.os != "windows" {
        return format!("{}:{}", remote.ssh, path.display());
    }
    let path = path
        .display()
        .to_string()
        .replace('\\', "/")
        .replace(' ', "% ");
    format!("ext::{ssh} {} git receive-pack \"{path}\"", remote.ssh)
}

/// Pushes tree `revision` of `source` to the repository at `destination`,
/// as a commit under a reference of its own; `git` makes a git command for
/// `source`'s repository.
///
/// The commit sits on the worktree's `HEAD`, so it shares history with what
/// earlier pushes sent and git sends only the objects that changed since. A
/// commit without a parent shares no history, and git sent its whole tree.
#[cfg(test)]
fn push_snapshot(
    git: impl Fn() -> Command,
    source: &Source,
    revision: &Revision,
    destination: &str,
) -> Result<(), String> {
    push_snapshot_with(git, source, revision, destination, git::run)
}

fn push_snapshot_with(
    git: impl Fn() -> Command,
    source: &Source,
    revision: &Revision,
    destination: &str,
    run: impl Fn(Command) -> Result<String, String>,
) -> Result<(), String> {
    let parent = git::head_commit(&source.worktree)?;
    let commit = git::snapshot_commit(git(), revision, parent.as_deref())?;
    let reference = format!("refs/buildd/{commit}");
    let mut push = git();
    push.args(["push", "--quiet", "--no-verify", destination])
        .arg(format!("{commit}:{reference}"));
    let Err(failed) = run(push) else {
        return Ok(());
    };
    // Two builds of one tree on one HEAD push its commit at once: the mirror
    // refuses the second creation of the reference, though both name the
    // same commit. That push failed only in form.
    let mut listed = git();
    listed.args(["ls-remote", destination, &reference]);
    let there = run(listed)?;
    if there.split_whitespace().next() == Some(commit.as_str()) {
        Ok(())
    } else {
        Err(failed)
    }
}

/// The transfer process group belongs to this request as completely as the
/// later SSH build session. Withdrawal kills git and its SSH/pack children.
fn run_git(
    mut command: Command,
    started: &impl Fn(&std::sync::Arc<std::sync::Mutex<Child>>),
) -> Result<String, String> {
    let mut child = command
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not start git transfer: {error}"))?;
    let mut output = child.stdout.take().expect("piped");
    let mut errors = child.stderr.take().expect("piped");
    let child = std::sync::Arc::new(std::sync::Mutex::new(child));
    started(&child);
    let (stdout, stderr) = std::thread::scope(|scope| {
        let errors = scope.spawn(|| {
            let mut bytes = Vec::new();
            errors.read_to_end(&mut bytes).map(|_| bytes)
        });
        let mut bytes = Vec::new();
        let stdout = output.read_to_end(&mut bytes).map(|_| bytes);
        (stdout, errors.join().expect("reading stderr cannot panic"))
    });
    let mut child = child.lock().expect("child cannot panic");
    let status = child
        .wait()
        .map_err(|error| format!("could not wait for git transfer: {error}"))?;
    let stdout = stdout.map_err(|error| format!("could not read git transfer: {error}"))?;
    let stderr =
        stderr.map_err(|error| format!("could not read git transfer diagnostics: {error}"))?;
    if !status.success() {
        return Err(format!(
            "git transfer failed: {}",
            String::from_utf8_lossy(&stderr).trim()
        ));
    }
    String::from_utf8(stdout).map_err(|_| "git transfer returned invalid UTF-8".into())
}

/// Builds tree `revision` of `source` on `remote` as `request` asks,
/// passing each message to `pass` until the last one or until `pass` says
/// the client is gone. `started` gets the SSH session once the build is
/// asked for: killing it withdraws the build.
pub(crate) fn build(
    remote: &Remote,
    source: &Source,
    revision: &Revision,
    request: RevisionRequest,
    requester: &crate::socket::UnixStream,
    started: impl Fn(&std::sync::Arc<std::sync::Mutex<Child>>),
    pass: impl FnMut(&Message) -> bool,
) -> Result<(), String> {
    let project = push(remote, source, revision, requester, &started)?;
    let mut child = serve(remote)?;
    if let Err(reason) = send(
        &mut child,
        &Request::BuildRevision(RevisionRequest { project, ..request }),
    ) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!(
            "{} ({}): {reason}{}",
            remote.name,
            remote.ssh,
            diagnostics(child.stderr.take().expect("piped"))
        ));
    }
    forward(remote, child, started, pass)
}

/// Every exit, including a malformed line or a failed read, retires the
/// session and preserves the reason instead of hiding it as an early EOF.
fn forward(
    remote: &Remote,
    mut child: Child,
    started: impl Fn(&std::sync::Arc<std::sync::Mutex<Child>>),
    mut pass: impl FnMut(&Message) -> bool,
) -> Result<(), String> {
    let stdout = child.stdout.take().expect("piped");
    let child = std::sync::Arc::new(std::sync::Mutex::new(child));
    started(&child);
    let result = (|| {
        for line in BufReader::new(stdout).lines() {
            let line = line.map_err(|error| format!("reading SSH output: {error}"))?;
            let message = serde_json::from_str::<Message>(&line).map_err(|error| {
                format!(
                    "invalid build message: {error}: {}",
                    line.chars().take(512).collect::<String>()
                )
            })?;
            let message = match message {
                Message::Started { revision, slot } => Message::Started {
                    revision,
                    slot: format!("{}:{slot}", remote.name),
                },
                other => other,
            };
            if !pass(&message) || message.is_final() {
                return Ok(());
            }
        }
        Err("SSH output ended before the build's final message".to_owned())
    })();
    let mut child = child
        .lock()
        .expect("no thread panics holding the SSH child");
    let exited = child.try_wait();
    let _ = child.kill();
    let _ = child.wait();
    result.map_err(|reason| {
        let status = match exited {
            Ok(Some(status)) => format!("SSH {status}"),
            Ok(None) => "SSH was still running when its output ended".into(),
            Err(error) => format!("could not read SSH exit status: {error}"),
        };
        let diagnostics = diagnostics(child.stderr.take().expect("piped"));
        format!(
            "{} ({}): {reason}; {status}{diagnostics}",
            remote.name, remote.ssh
        )
    })
}

/// SSH has been retired. Read available diagnostics without waiting for an
/// unrelated descendant that might still hold stderr open.
fn diagnostics(mut stderr: std::process::ChildStderr) -> String {
    use std::os::fd::AsRawFd as _;
    let fd = stderr.as_raw_fd();
    // SAFETY: stderr owns the descriptor through the complete read. Preserve
    // its other flags and make the diagnostic read nonblocking.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return format!(
            "; could not read SSH stderr: {}",
            std::io::Error::last_os_error()
        );
    }
    let mut bytes = Vec::new();
    let mut buffer = [0; 4097];
    while bytes.len() < buffer.len() {
        let room = buffer.len() - bytes.len();
        match stderr.read(&mut buffer[..room]) {
            Ok(0) => break,
            Ok(count) => bytes.extend_from_slice(&buffer[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => return format!("; could not read SSH stderr: {error}"),
        }
    }
    let truncated = bytes.len() > 4096;
    bytes.truncate(4096);
    let text = String::from_utf8_lossy(&bytes);
    let said = text.trim();
    let suffix = if truncated {
        " [SSH diagnostics exceeded 4 KiB]"
    } else {
        ""
    };
    if said.is_empty() {
        String::new()
    } else {
        format!("; SSH stderr: {said}{suffix}")
    }
}

#[cfg(test)]
mod stream_end_to_end {
    use super::*;

    fn stream(script: &str, exited: bool) -> (Result<(), String>, Vec<Message>) {
        let mut child = Command::new("python3")
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = rustix::process::Pid::from_raw(child.id().try_into().unwrap()).unwrap();
        // Small pipe contents fit before we read; waiting makes the fixture's
        // exit status deterministic, independent of EOF/reaping scheduling.
        if exited {
            child.wait().unwrap();
        }
        let remote = Remote {
            name: "fixture".into(),
            ssh: "test-host".into(),
            os: "linux".into(),
            command: "unused".into(),
        };
        let mut messages = Vec::new();
        let result = forward(
            &remote,
            child,
            |_| {},
            |message| {
                messages.push(message.clone());
                true
            },
        );
        assert!(matches!(
            rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::NOHANG),
            Err(rustix::io::Errno::CHILD)
        ));
        (result, messages)
    }

    #[test]
    fn a_windows_host_is_pushed_to_through_a_command_its_shell_keeps_whole() {
        let remote = |os: &str| Remote {
            name: "pc".into(),
            ssh: "me@pc".into(),
            os: os.into(),
            command: "buildd serve".into(),
        };
        assert_eq!(
            destination(&remote("linux"), "ssh", Path::new("/home/me/mirror")),
            "me@pc:/home/me/mirror"
        );
        assert_eq!(
            destination(
                &remote("windows"),
                "ssh -o BatchMode=yes",
                Path::new(r"C:\Users\my name\mirror")
            ),
            "ext::ssh -o BatchMode=yes me@pc git receive-pack \"C:/Users/my% name/mirror\""
        );
    }

    #[test]
    fn early_exit_retains_ssh_status_and_diagnostics() {
        let (result, messages) = stream(
            "import sys\nprint('{\"type\":\"queued\",\"revision\":\"abc\"}')\nsys.stderr.write('channel fixture closed\\n')\nsys.exit(7)",
            true,
        );
        assert_eq!(messages.len(), 1);
        let error = result.unwrap_err();
        assert!(error.contains("final message"), "{error}");
        assert!(error.contains("exit status: 7"), "{error}");
        assert!(error.contains("channel fixture closed"), "{error}");
    }

    #[test]
    fn malformed_and_invalid_utf8_streams_preserve_the_failure() {
        let (result, _) = stream("print('not a build message')", true);
        assert!(result.unwrap_err().contains("invalid build message"));
        let (result, _) = stream("import sys\nsys.stdout.buffer.write(b'\\xff\\n')", true);
        assert!(result.unwrap_err().contains("reading SSH output"));
        let (result, _) = stream("print('{\"type\":\"rejected\",\"reason\":\"busy\"}')", true);
        assert_eq!(result, Ok(()), "a final rejection is a complete stream");
    }

    #[test]
    fn malformed_stream_retires_the_still_running_session() {
        let (result, _) = stream(
            "import sys\nprint('not a build message', flush=True)\nsys.stdin.read()",
            false,
        );
        let error = result.unwrap_err();
        assert!(error.contains("invalid build message"), "{error}");
        assert!(error.contains("SSH was still running"), "{error}");
    }
}

#[cfg(test)]
mod cache_end_to_end {
    use super::*;
    use crate::cache::{Operation, Refusal, Response};
    use crate::client::CacheError;

    // A fixture-owned subprocess supplies the same stdin/stdout service
    // protocol as the SSH session. No SSH configuration or live host changes.
    fn fixture(reply: &str) -> Child {
        let script = format!(
            "import json, sys\n\
             request = json.loads(sys.stdin.readline())\n\
             assert request == {{'type':'cache', 'host':None, 'operation':{{'operation':'capabilities'}}}}\n\
             {reply}\n"
        );
        Command::new("python3")
            .args(["-c", &script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn ask(reply: &str) -> Result<Response, CacheError> {
        let child = fixture(reply);
        let pid = rustix::process::Pid::from_raw(child.id().try_into().unwrap()).unwrap();
        let (_requester, socket) = crate::socket::UnixStream::pair().unwrap();
        let response = cache_request(
            child,
            Operation::Capabilities,
            &socket,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
            4096,
        );
        assert!(
            matches!(
                rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::NOHANG),
                Err(rustix::io::Errno::CHILD)
            ),
            "the completed fixture session has already been reaped"
        );
        response
    }

    #[test]
    fn cache_session_decodes_bounded_replies_and_reaps_all_outcomes() {
        assert_eq!(
            ask("print('{\"Ok\":{\"type\":\"refused\",\"reason\":\"busy\"}}', flush=True)"),
            Ok(Response::Refused {
                reason: Refusal::Busy
            })
        );
        assert_eq!(
            ask(
                "print('{\"type\":\"rejected\",\"reason\":\"unsupported cache protocol\"}', flush=True)"
            ),
            Err(CacheError::Rejected("unsupported cache protocol".into()))
        );
        assert!(matches!(ask("pass"), Err(CacheError::Transport(_))));
        // The fixture descendant holds stderr until the session's stdin closes.
        // Waiting for stderr EOF here would prevent that very close forever.
        assert!(matches!(
            ask(
                "import os\npid = os.fork()\nif pid == 0:\n os.close(1)\n sys.stdin.read()\n os._exit(0)"
            ),
            Err(CacheError::Transport(_))
        ));
        assert!(matches!(
            ask("sys.stderr.write('fixture transport denied'); sys.stderr.flush()"),
            Err(CacheError::Transport(reason)) if reason.ends_with("fixture transport denied")
        ));
        assert!(matches!(
            ask("print('{}', flush=True)"),
            Err(CacheError::InvalidResponse(_))
        ));
        assert_eq!(
            ask("sys.stdout.write('x' * 8192); sys.stdout.flush()"),
            Err(CacheError::InvalidResponse(
                "answer exceeds 4096 bytes".into()
            ))
        );
    }

    // The fixture signals readiness and request progress over a separate
    // socket. Neither startup timing nor sleeps decide the stalled boundary.
    fn event_fixture(body: &str) -> (Child, crate::socket::UnixStream) {
        let directory = crate::snapshot::tests::TempDir::new();
        let path = directory.0.join("events");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let script = format!(
            "import json, signal, socket, sys\n\
             event = socket.socket(socket.AF_UNIX)\n\
             event.connect(sys.argv[1])\n\
             event.sendall(b'R')\n{body}\n"
        );
        let child = Command::new("python3")
            .args(["-c", &script])
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut event, _) = listener.accept().unwrap();
        event
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let mut ready = [0];
        event.read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"R");
        (child, event)
    }

    fn reaped(pid: rustix::process::Pid) {
        assert!(
            matches!(
                rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::NOHANG),
                Err(rustix::io::Errno::CHILD)
            ),
            "the cache session has been reaped"
        );
    }

    #[test]
    fn cache_deadline_covers_partial_replies_and_stalled_sessions() {
        for body in [
            "json.loads(sys.stdin.readline()); event.sendall(b'A'); signal.pause()",
            r#"json.loads(sys.stdin.readline()); sys.stdout.write('{"Ok":'); sys.stdout.flush(); event.sendall(b'A'); signal.pause()"#,
        ] {
            let (child, mut event) = event_fixture(body);
            let pid = rustix::process::Pid::from_raw(child.id().try_into().unwrap()).unwrap();
            let (_requester, socket) = crate::socket::UnixStream::pair().unwrap();
            let response = cache_request(
                child,
                Operation::Capabilities,
                &socket,
                std::time::Instant::now() + std::time::Duration::from_millis(50),
                4096,
            );
            let mut accepted = [0];
            event.read_exact(&mut accepted).unwrap();
            assert_eq!(&accepted, b"A");
            assert!(
                matches!(response, Err(CacheError::Transport(reason)) if reason.contains("deadline"))
            );
            reaped(pid);
        }
    }

    #[test]
    fn cache_deadline_covers_a_partially_written_request() {
        let (child, mut event) =
            event_fixture("sys.stdin.buffer.read(1); event.sendall(b'A'); signal.pause()");
        let pid = rustix::process::Pid::from_raw(child.id().try_into().unwrap()).unwrap();
        let (_requester, socket) = crate::socket::UnixStream::pair().unwrap();
        let response = cache_request(
            child,
            Operation::Preview {
                owner: crate::cache::Owner {
                    host: "fixture".into(),
                    incarnation: "fixture".into(),
                },
                inventory: "x".repeat(512 * 1024),
                items: Vec::new(),
            },
            &socket,
            std::time::Instant::now() + std::time::Duration::from_millis(100),
            4096,
        );
        let mut accepted = [0];
        event.read_exact(&mut accepted).unwrap();
        assert_eq!(
            &accepted, b"A",
            "the session received bytes before its input pipe stalled"
        );
        assert!(
            matches!(response, Err(CacheError::Transport(reason)) if reason.contains("deadline"))
        );
        reaped(pid);
    }

    #[test]
    fn requester_disconnect_retires_an_in_flight_session() {
        let (child, mut event) =
            event_fixture("json.loads(sys.stdin.readline()); event.sendall(b'A'); signal.pause()");
        let pid = rustix::process::Pid::from_raw(child.id().try_into().unwrap()).unwrap();
        let (requester, socket) = crate::socket::UnixStream::pair().unwrap();
        let (result, received) = crossbeam_channel::bounded(1);
        let worker = std::thread::spawn(move || {
            result
                .send(cache_request(
                    child,
                    Operation::Capabilities,
                    &socket,
                    std::time::Instant::now() + std::time::Duration::from_secs(10),
                    4096,
                ))
                .unwrap();
        });
        let mut accepted = [0];
        event.read_exact(&mut accepted).unwrap();
        assert_eq!(&accepted, b"A");
        drop(requester);
        let response = received
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        worker.join().unwrap();
        assert!(
            matches!(response, Err(CacheError::Transport(reason)) if reason.contains("requester disconnected"))
        );
        reaped(pid);
    }

    #[test]
    fn stderr_pressure_is_drained_with_bounded_diagnostics() {
        assert!(matches!(ask(
            "sys.stderr.write('x' * (1024 * 1024)); sys.stderr.flush()"
        ), Err(CacheError::Transport(reason)) if reason.ends_with("[SSH diagnostics exceeded 4 KiB]") && reason.len() < 4300));
    }

    #[test]
    fn failed_cache_write_still_reaps_its_session() {
        let mut child = Command::new("python3")
            .args([
                "-c",
                "import os, sys; os.close(0); print('closed', flush=True)",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = rustix::process::Pid::from_raw(child.id().try_into().unwrap()).unwrap();
        let mut event = [0; 7];
        child
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut event)
            .unwrap();
        assert_eq!(&event, b"closed\n");
        let (_requester, socket) = crate::socket::UnixStream::pair().unwrap();
        assert!(matches!(
            cache_request(child, Operation::Capabilities, &socket,
                std::time::Instant::now() + std::time::Duration::from_secs(2), 4096),
            Err(CacheError::Transport(reason)) if reason.starts_with("could not send the request:")
        ));
        assert!(matches!(
            rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::NOHANG),
            Err(rustix::io::Errno::CHILD)
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::tests::{TempDir, git, repository};

    /// The objects in the repository at `directory`, loose and packed.
    fn objects(directory: &Path) -> u64 {
        git(directory, &["count-objects", "-v"])
            .lines()
            .filter_map(|line| {
                let (name, value) = line.split_once(": ")?;
                matches!(name, "count" | "in-pack").then(|| value.parse::<u64>().unwrap())
            })
            .sum()
    }

    #[test]
    fn a_push_sends_only_what_changed_since_the_last() {
        let repository = repository();
        for directory in 0..10 {
            std::fs::create_dir(repository.0.join(format!("d{directory}"))).unwrap();
            for file in 0..30 {
                std::fs::write(
                    repository.0.join(format!("d{directory}/{file}.txt")),
                    format!("{directory} {file}\n"),
                )
                .unwrap();
            }
        }
        git(&repository.0, &["add", "--all"]);
        git(&repository.0, &["commit", "-q", "-m", "files"]);
        let mirror = TempDir::new();
        git(&mirror.0, &["init", "-q", "--bare"]);
        let scratch = TempDir::new();
        let source = crate::snapshot::resolve(&repository.0).unwrap();
        let source_git = || {
            let mut command = git::command(&source.repository);
            command.arg("--git-dir").arg(&source.repository);
            command
        };
        let destination = mirror.0.to_str().unwrap();

        let first = source.snapshot(&scratch.0).unwrap();
        push_snapshot(source_git, &source, &first, destination).unwrap();
        let after_first = objects(&mirror.0);
        assert!(after_first > 300, "the first push sends every file");

        std::fs::write(repository.0.join("d3/7.txt"), "changed\n").unwrap();
        let second = source.snapshot(&scratch.0).unwrap();
        push_snapshot(source_git, &source, &second, destination).unwrap();
        // The changed file, its directory, the root tree and the commit.
        assert_eq!(objects(&mirror.0) - after_first, 4);
        git(
            &mirror.0,
            &["cat-file", "-e", &format!("{second}^{{tree}}")],
        );

        // Pushing a tree again is no error.
        push_snapshot(source_git, &source, &second, destination).unwrap();
    }
}
