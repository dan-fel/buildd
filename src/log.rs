//! The daemon's log: a line for each thing worth a person's attention, each
//! starting with the local time, so a log read hours later says when.

use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

/// How large `daemon.log` grows before it moves aside to `daemon.log.1`.
pub const LOG_FILE_LIMIT: u64 = 20 << 20;

static LOG_FILE: OnceLock<Mutex<PathBuf>> = OnceLock::new();

/// Directs [`log!`] lines to `path`, rotating it to `path.1` once it reaches
/// [`LOG_FILE_LIMIT`]. Unset in foreground runs and tests, which write to
/// standard error.
pub fn to_file(path: PathBuf) {
    let _ = LOG_FILE.set(Mutex::new(path));
}

/// Moves `path` aside to `path.1` when it is at or above `limit` bytes.
pub fn rotate_if_full(path: &Path, limit: u64) -> std::io::Result<()> {
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() >= limit) {
        let backup = backup_path(path);
        std::fs::rename(path, backup)?;
    }
    Ok(())
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".1");
    PathBuf::from(name)
}

fn append_rotated(path: &Path, limit: u64, line: &str) -> std::io::Result<()> {
    rotate_if_full(path, limit)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(line.as_bytes())
}

/// Writes a line to the daemon's log, its standard error.
macro_rules! log {
    ($($argument:tt)*) => {
        $crate::log::write(format_args!($($argument)*))
    };
}
pub(crate) use log;

pub(crate) fn write(message: fmt::Arguments<'_>) {
    let line = format!("{} buildd: {message}\n", local_time(SystemTime::now()));
    if let Some(lock) = LOG_FILE.get()
        && let Ok(path) = lock.lock()
        && append_rotated(&path, LOG_FILE_LIMIT, &line).is_ok()
    {
        return;
    }
    eprint!("{line}");
}

/// `at` in the local time zone, as `2026-10-06 12:34:56`.
#[cfg(unix)]
pub fn local_time(at: SystemTime) -> String {
    let seconds = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("the clock is past 1970")
        .as_secs();
    let time = libc::time_t::try_from(seconds).expect("seconds since 1970 fit time_t");
    // SAFETY: `tm` holds integers and a pointer, for which zeroes are valid.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call.
    let converted = unsafe { libc::localtime_r(&raw const time, &raw mut tm) };
    assert!(
        !converted.is_null(),
        "a time after 1970 has a local calendar date"
    );
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// A point in time as local calendar time, as `local_time` on other systems.
#[cfg(windows)]
#[must_use]
pub fn local_time(at: SystemTime) -> String {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

    /// Seconds from the Windows epoch, 1601, to 1970.
    const EPOCH: u64 = 11_644_473_600;
    let seconds = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("the clock is past 1970")
        .as_secs();
    let ticks = (seconds + EPOCH) * 10_000_000;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the two halves of the time"
    )]
    let time = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    // SAFETY: the structure holds integers, for which zeroes are valid.
    let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is valid for the call; null names the system's
    // current time zone.
    let converted = unsafe {
        FileTimeToSystemTime(&raw const time, &raw mut utc) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &raw const utc, &raw mut local)
                != 0
    };
    assert!(converted, "a time after 1970 has a local calendar date");
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond
    )
}

/// A byte count in GiB for logs and status displays.
#[must_use]
#[expect(clippy::cast_precision_loss, reason = "a size in GiB for people")]
pub fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / f64::from(1 << 30))
}

/// Like [`gib`], rounded up: an amount someone must provide is never shown
/// as less than it is.
#[must_use]
#[expect(clippy::cast_precision_loss, reason = "a size in GiB for people")]
pub fn gib_up(bytes: u64) -> String {
    format!(
        "{:.1} GiB",
        (bytes as f64 / f64::from(1 << 30) * 10.0).ceil() / 10.0
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_times_are_calendar_dates_and_clock_times() {
        let text = local_time(SystemTime::now());
        let bytes = text.as_bytes();
        assert_eq!(bytes.len(), 19, "{text}");
        for (index, byte) in bytes.iter().enumerate() {
            match index {
                4 | 7 => assert_eq!(*byte, b'-', "{text}"),
                10 => assert_eq!(*byte, b' ', "{text}"),
                13 | 16 => assert_eq!(*byte, b':', "{text}"),
                _ => assert!(byte.is_ascii_digit(), "{text}"),
            }
        }
    }

    #[test]
    fn daemon_log_rotates_once_it_reaches_the_limit() {
        let dir = crate::snapshot::tests::TempDir::new();
        let path = dir.0.join("daemon.log");
        append_rotated(&path, 16, "first line 12345\n").unwrap();
        assert!(!backup_path(&path).exists());
        append_rotated(&path, 16, "second\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(backup_path(&path)).unwrap(),
            "first line 12345\n"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second\n");
    }
}
