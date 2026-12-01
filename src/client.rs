//! Talking to a running daemon.

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;

use crate::config;
pub use crate::socket::UnixStream;
use serde::de::DeserializeOwned;

use crate::protocol::{
    Activity, BuildRequest, Failures, Message, Plan, RemoteActivity, RemoteHealth, Request, Status,
    Waits,
};

/// Connects to the daemon of `home`.
///
/// # Errors
/// `NotFound` or `ConnectionRefused` when no daemon runs.
pub fn connect(home: &Path) -> std::io::Result<UnixStream> {
    let connected = UnixStream::connect(config::socket(home));
    // Winsock reports a socket nobody made as a network that is down.
    #[cfg(windows)]
    let connected = connected.map_err(|error| {
        const WSAENETDOWN: i32 = 10050;
        if error.raw_os_error() == Some(WSAENETDOWN) {
            std::io::Error::new(std::io::ErrorKind::NotFound, error)
        } else {
            error
        }
    });
    connected
}

/// Asks for `request` and passes each message to `on_message`. Returns the
/// last one, [`Message::Finished`] or [`Message::Rejected`]. Dropping the
/// connection before that withdraws the request.
///
/// # Errors
/// When the connection fails or the daemon breaks the protocol.
pub fn build(
    mut stream: UnixStream,
    request: BuildRequest,
    mut on_message: impl FnMut(&Message),
) -> Result<Message, String> {
    send(&mut stream, &Request::Build(request))?;
    for line in BufReader::new(stream).lines() {
        let line = line.map_err(|error| format!("lost the daemon: {error}"))?;
        let message = serde_json::from_str::<Message>(&line)
            .map_err(|error| format!("the daemon sent an invalid message: {error}"))?;
        on_message(&message);
        if message.is_final() {
            return Ok(message);
        }
    }
    Err("the daemon closed the connection before the build ended".into())
}

/// The daemon's slots and queue.
///
/// # Errors
/// When the connection fails or the daemon breaks the protocol.
pub fn status(stream: UnixStream) -> Result<Status, String> {
    ask(stream, &Request::Status)
}

/// Explain the current placement options without submitting a build.
/// The source snapshot is captured just as for [`build`]; no slot is reserved.
///
/// # Errors
/// When input or snapshotting fails, transport fails, or the daemon rejects
/// the planning request. Unavailable hosts remain in the returned plan.
pub fn plan(stream: UnixStream, request: BuildRequest) -> Result<Plan, String> {
    ask::<Result<Plan, String>>(stream, &Request::Plan(request))?
}

/// Configured build hosts and their current admission policy.
///
/// # Errors
/// When transport fails or the daemon rejects the request.
pub fn hosts(stream: UnixStream) -> Result<Vec<crate::protocol::Host>, String> {
    ask::<Result<_, String>>(stream, &Request::Hosts)?
}

/// Persistently enable or disable a destination for new placements.
///
/// # Errors
/// When the host is unknown, policy cannot be saved, or transport fails.
pub fn set_host(
    stream: UnixStream,
    name: String,
    enabled: bool,
) -> Result<Vec<crate::protocol::Host>, String> {
    ask::<Result<_, String>>(stream, &Request::SetHost { name, enabled })?
}

/// A cache request did not produce a service-issued response. None of these
/// errors establishes whether an earlier cleanup executed; only its exact
/// receipt can settle that question.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", content = "reason", rename_all = "snake_case")]
pub enum CacheError {
    Transport(String),
    /// Includes a daemon that does not understand cache requests. Preserve its
    /// rejection instead of treating it as malformed cache data.
    Rejected(String),
    InvalidResponse(String),
}

impl std::fmt::Display for CacheError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(reason) => write!(formatter, "cache transport failed: {reason}"),
            Self::Rejected(reason) => write!(formatter, "cache request rejected: {reason}"),
            Self::InvalidResponse(reason) => write!(formatter, "invalid cache response: {reason}"),
        }
    }
}

impl std::error::Error for CacheError {}

// The owner's bounded inventory is far smaller than this. Cap allocation
// before decoding an external daemon's answer, including rejection messages.
pub(crate) const MAX_CACHE_RESPONSE_BYTES: usize = 1024 * 1024;

/// Ask the cache owner; never retry a transport failure as a new cleanup.
/// Query the exact preview again to recover its receipt while it is live.
/// The caller owns the connection's read and write deadlines.
///
/// # Errors
/// A daemon rejection, transport failure or invalid response. A daemon that
/// lacks the cache protocol rejects the capability request; no inventory is
/// fabricated from its status or the filesystem.
pub fn cache(
    mut stream: UnixStream,
    host: Option<String>,
    operation: crate::cache::Operation,
) -> Result<crate::cache::Response, CacheError> {
    send(&mut stream, &Request::Cache { host, operation }).map_err(CacheError::Transport)?;
    read_cache_response(BufReader::new(stream), MAX_CACHE_RESPONSE_BYTES)
}

pub(crate) fn read_cache_response(
    reader: impl std::io::BufRead,
    limit: usize,
) -> Result<crate::cache::Response, CacheError> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_until(b'\n', &mut bytes)
        .map_err(|error| CacheError::Transport(error.to_string()))?;
    if bytes.len() > limit {
        return Err(CacheError::InvalidResponse(format!(
            "answer exceeds {limit} bytes"
        )));
    }
    if !bytes.ends_with(b"\n") {
        return Err(CacheError::Transport(
            "the daemon closed the connection before its answer ended".into(),
        ));
    }
    decode_cache_response(&bytes)
}

pub(crate) fn decode_cache_response(bytes: &[u8]) -> Result<crate::cache::Response, CacheError> {
    serde_json::from_slice::<Result<crate::cache::Response, CacheError>>(bytes).map_err(
        |error| {
            if let Ok(Message::Rejected { reason }) = serde_json::from_slice(bytes) {
                CacheError::Rejected(reason)
            } else {
                CacheError::InvalidResponse(error.to_string())
            }
        },
    )?
}

/// The daemon's slots and queue, its totals since it started, and its
/// recent events.
///
/// # Errors
/// When the connection fails or the daemon breaks the protocol.
pub fn activity(stream: UnixStream) -> Result<Activity, String> {
    ask(stream, &Request::Activity)
}

/// What each remote host's daemon does, or why it could not be asked.
///
/// # Errors
/// When the connection fails or the daemon breaks the protocol.
pub fn remotes(stream: UnixStream) -> Result<Vec<RemoteActivity>, String> {
    ask(stream, &Request::Remotes)
}

/// The builds that failed in the last `hours`, on the remote host for `os`
/// when that is not this machine's.
///
/// # Errors
/// When the connection fails, the daemon breaks the protocol, or no host
/// builds for `os` or it could not be asked.
pub fn failures(stream: UnixStream, hours: u64, os: Option<String>) -> Result<Failures, String> {
    ask::<Result<Failures, String>>(stream, &Request::Failures { hours, os })?
}

/// How long the builds clients asked this daemon for in the last `hours`
/// waited for their results.
///
/// # Errors
/// When the connection fails or the daemon breaks the protocol.
pub fn waits(stream: UnixStream, hours: u64) -> Result<Waits, String> {
    ask::<Waits>(stream, &Request::Waits { hours })
}

/// Cache, eviction, queue and reservation health of this host and every
/// enabled remote over the last `hours`.
///
/// # Errors
/// When the connection fails or the daemon breaks the protocol.
pub fn fleet_health(stream: UnixStream, hours: u64) -> Result<Vec<RemoteHealth>, String> {
    ask(stream, &Request::FleetHealth { hours })
}

/// Stops the daemon taking new builds (`drain`), or makes it take them again.
///
/// # Errors
/// When the connection fails or the daemon breaks the protocol.
pub fn drain(stream: UnixStream, drain: bool) -> Result<Status, String> {
    ask(stream, &Request::Drain { drain })
}

/// Sends `request` and reads its one-line answer.
fn ask<T: DeserializeOwned>(mut stream: UnixStream, request: &Request) -> Result<T, String> {
    send(&mut stream, request)?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|error| format!("lost the daemon: {error}"))?;
    if let Ok(Message::Rejected { reason }) = serde_json::from_str(&line) {
        return Err(reason);
    }
    serde_json::from_str(&line)
        .map_err(|error| format!("the daemon sent an invalid answer: {error}"))
}

fn send(stream: &mut UnixStream, request: &Request) -> Result<(), String> {
    let mut text = serde_json::to_string(request).expect("requests serialize");
    text.push('\n');
    stream
        .write_all(text.as_bytes())
        .map_err(|error| format!("could not send the request: {error}"))
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use crate::cache::{Refusal, Response};

    fn answer(bytes: &[u8], limit: usize) -> Result<Response, CacheError> {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(bytes).unwrap();
        drop(writer);
        read_cache_response(BufReader::new(reader), limit)
    }

    #[test]
    fn daemon_rejection_is_distinct_from_transport_and_invalid_data() {
        let rejection = b"{\"type\":\"rejected\",\"reason\":\"unknown request cache\"}\n";
        assert_eq!(
            answer(rejection, 4096),
            Err(CacheError::Rejected("unknown request cache".into()))
        );
        assert!(matches!(answer(b"", 4096), Err(CacheError::Transport(_))));
        assert!(matches!(
            answer(b"{\"type\":\"refused\"", 4096),
            Err(CacheError::Transport(_))
        ));
        for bytes in [b"{}\n".as_slice(), b"\xff\n", b"{\"type\":\"rejected\"}\n"] {
            assert!(matches!(
                answer(bytes, 4096),
                Err(CacheError::InvalidResponse(_))
            ));
        }
        assert_eq!(
            answer(
                b"{\"Ok\":{\"type\":\"refused\",\"reason\":\"busy\"}}\n",
                4096
            ),
            Ok(Response::Refused {
                reason: Refusal::Busy
            })
        );
    }

    #[test]
    fn forwarded_errors_keep_their_wire_types() {
        for error in [
            CacheError::Transport("lost remote after execute".into()),
            CacheError::Rejected("unsupported cache request".into()),
            CacheError::InvalidResponse("remote sent malformed data".into()),
        ] {
            let response: Result<Response, CacheError> = Err(error.clone());
            let mut bytes = serde_json::to_vec(&response).unwrap();
            bytes.push(b'\n');
            assert_eq!(answer(&bytes, 4096), Err(error));
        }
    }

    #[test]
    fn cache_answers_are_bounded_before_decoding() {
        let mut bytes = vec![b' '; 4096];
        bytes.push(b'\n');
        assert_eq!(
            answer(&bytes, 4096),
            Err(CacheError::InvalidResponse(
                "answer exceeds 4096 bytes".into()
            ))
        );
        let bytes = b"{\"Ok\":{\"type\":\"refused\",\"reason\":\"busy\"}}\n";
        assert!(answer(bytes, bytes.len()).is_ok());
        assert!(matches!(
            answer(bytes, bytes.len() - 1),
            Err(CacheError::InvalidResponse(_))
        ));
    }
}
