//! Reading the startup log a daemon writes beside its socket.
//!
//! The log is shared: the socket lock holder truncates it when it starts, and
//! spawners only read it. A spawner therefore remembers what the log held
//! before its start and treats only what differs afterwards as fresh.

use std::fs::File;
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::{FileExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use serde::Deserialize;

use crate::ClientError;

const PROGRESS_PREFIX: &str = "AETHER_STARTUP_V1 ";
const ERROR_PREFIX: &str = "AETHER_STARTUP_ERROR_V1 ";
/// How much of the old end of the log is kept to recognise it later.
const SNAPSHOT_BYTES: u64 = 256;

/// One progress record of a starting daemon.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct StartupProgress {
    pub timestamp_ms: i64,
    pub pid: u32,
    pub phase: String,
    pub done: Option<u64>,
    pub total: Option<u64>,
}

impl StartupProgress {
    /// Whether `other` reports the same step, ignoring a heartbeat's new time.
    pub(crate) fn same_step(&self, other: &Self) -> bool {
        self.pid == other.pid
            && self.phase == other.phase
            && self.done == other.done
            && self.total == other.total
    }
}

#[derive(Deserialize)]
struct ErrorRecord {
    pid: u32,
    error: String,
}

/// An error a daemon left: `pid` is known for structured records only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartupError {
    pub pid: Option<u32>,
    pub text: String,
}

/// What a start wrote after the snapshot was taken.
#[derive(Debug, Default)]
pub(crate) struct FreshLog {
    pub latest_progress: Option<StartupProgress>,
    pub errors: Vec<StartupError>,
}

impl FreshLog {
    pub(crate) fn competing_failure(&self, pid: u32) -> Option<ClientError> {
        let error = self
            .errors
            .iter()
            .rev()
            .find(|error| error.pid == Some(pid));
        if error.is_none() && pid_alive(pid) {
            return None;
        }
        let reason = error.map_or("the process exited", |error| error.text.as_str());
        Some(ClientError::DaemonStartup(format!(
            "aetherd (PID {pid}) stopped before it listened: {reason}"
        )))
    }
}

/// The end of the log as it was before a start, to tell later writes from it.
#[derive(Debug, Default)]
pub(crate) struct LogSnapshot {
    len: u64,
    tail: Vec<u8>,
}

impl LogSnapshot {
    /// A missing log is an empty one; anything unreadable is an error.
    pub(crate) fn capture(path: &Path) -> std::io::Result<Self> {
        let (file, len) = match open_regular(path) {
            Ok(opened) => opened,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        let keep = len.min(SNAPSHOT_BYTES);
        let mut tail = vec![0; keep as usize];
        match file.read_exact_at(&mut tail, len - keep) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(Self::default()),
            Err(e) => return Err(e),
        }
        Ok(Self { len, tail })
    }

    /// Where fresh bytes begin: after the old content when it is still there
    /// unchanged, else at 0 because the log was truncated and rewritten.
    fn fresh_start(&self, file: &File, len: u64) -> std::io::Result<u64> {
        if self.len == 0 || len < self.len {
            return Ok(0);
        }
        let mut now = vec![0; self.tail.len()];
        file.read_exact_at(&mut now, self.len - self.tail.len() as u64)?;
        Ok(if now == self.tail { self.len } else { 0 })
    }
}

/// Open `path` as a regular file this user owns, without blocking or
/// following links. Returns the file and its length.
pub(crate) fn open_regular(path: &Path) -> std::io::Result<(File, u64)> {
    // A late replacement must not block before its descriptor can be validated.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() > 1 {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "the daemon startup log must be a regular file without multiple hard links",
        ));
    }
    if metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "the daemon startup log is not owned by the current user",
        ));
    }
    Ok((file, metadata.len()))
}

/// The fresh text of the log, at most its last `limit` bytes and only whole
/// lines. A missing log has none.
pub(crate) fn read_fresh_text(
    path: &Path,
    snapshot: &LogSnapshot,
    limit: u64,
) -> std::io::Result<String> {
    debug_assert!(limit > 0);
    let (mut file, len) = match open_regular(path) {
        Ok(opened) => opened,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(e),
    };
    let fresh = snapshot.fresh_start(&file, len)?;
    let begin = fresh.max(len.saturating_sub(limit));
    file.seek(SeekFrom::Start(begin))?;
    let mut bytes = Vec::with_capacity((len - begin) as usize);
    file.take(len - begin).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if begin == fresh {
        return Ok(text);
    }
    // The cut fell inside a line; its start is not a record.
    Ok(text
        .split_once('\n')
        .map_or(String::new(), |(_, rest)| rest.to_owned()))
}

/// Sort fresh log text into the latest progress record and the errors.
pub(crate) fn parse_fresh(text: &str) -> FreshLog {
    let mut fresh = FreshLog::default();
    for record in text.split_inclusive('\n') {
        let complete = record.ends_with('\n');
        let line = record.trim_end();
        if let Some(json) = line.strip_prefix(PROGRESS_PREFIX) {
            if complete && let Ok(progress) = serde_json::from_str::<StartupProgress>(json) {
                fresh.latest_progress = Some(progress);
            }
        } else if let Some(json) = line.strip_prefix(ERROR_PREFIX) {
            if complete && let Ok(record) = serde_json::from_str::<ErrorRecord>(json) {
                fresh.errors.push(StartupError {
                    pid: Some(record.pid),
                    text: record.error,
                });
            }
        } else if !line.is_empty() {
            fresh.errors.push(StartupError {
                pid: None,
                text: line.to_owned(),
            });
        }
    }
    fresh
}

/// The error lines to quote for the daemon `pid`: its own structured errors
/// when it left any, otherwise legacy plain text.
pub(crate) fn errors_for(errors: &[StartupError], pid: u32) -> String {
    let pid = if errors.iter().any(|error| error.pid == Some(pid)) {
        Some(pid)
    } else {
        None
    };
    errors
        .iter()
        .filter(|error| error.pid == pid)
        .map(|e| e.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether process `pid` exists and is not an unreaped zombie.
pub(crate) fn pid_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    if is_zombie(pid) {
        return false;
    }
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    match rustix::process::test_kill_process(pid) {
        Ok(()) => true,
        Err(e) => e == rustix::io::Errno::PERM,
    }
}

/// Linux only: a zombie still answers `kill(pid, 0)` but is not running.
#[cfg(target_os = "linux")]
fn is_zombie(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // The state letter follows the last `)`, as the command name may hold one.
    stat.rsplit_once(") ")
        .is_some_and(|(_, rest)| rest.starts_with('Z'))
}
