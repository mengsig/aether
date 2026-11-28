//! How a daemon's stop ended, written beside its socket as the last step of
//! its shutdown, before it releases its locks, so `aether stop` can tell a
//! clean stop from one that left agent processes or a phase unfinished.
//! Each daemon writes its own file, named by its pid, so a replacement that
//! starts on the same socket never touches the record of the one it replaced.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The most a record may hold; a larger file is not one of ours.
const MAX_RECORD_BYTES: u64 = 64 * 1024;
/// A record nobody read for this long has no stop waiting on it: `aether
/// stop` waits an hour at most.
const STALE_AFTER: Duration = Duration::from_secs(2 * 3600);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopRecord {
    /// The daemon process that stopped.
    pub pid: u32,
    /// Every shutdown phase finished and no agent process survived.
    pub clean: bool,
    /// What was not clean; empty for a clean stop.
    pub problems: Vec<String>,
}

/// `<socket>.stop.<pid>.json`, beside the socket.
pub fn path_for(socket: &Path, pid: u32) -> PathBuf {
    socket.with_file_name(format!("{}{pid}.json", prefix(socket)))
}

fn prefix(socket: &Path) -> String {
    let name = socket.file_name();
    assert!(
        name.is_some(),
        "a socket path names a file: {}",
        socket.display()
    );
    format!("{}.stop.", name.unwrap_or_default().to_string_lossy())
}

/// Record this process's stop beside `socket`.
pub(crate) fn write(socket: &Path, problems: Vec<String>) -> std::io::Result<()> {
    let record = StopRecord {
        pid: std::process::id(),
        clean: problems.is_empty(),
        problems,
    };
    assert!(record.pid > 0, "a daemon has a process id");
    let bytes = serde_json::to_vec(&record)?;
    assert!(
        bytes.len() as u64 <= MAX_RECORD_BYTES,
        "a stop record stays small"
    );
    aether_core::private_file::write(&path_for(socket, record.pid), &bytes)
}

/// The stop the daemon with `pid` recorded beside `socket`, if any.
pub fn read(socket: &Path, pid: u32) -> anyhow::Result<Option<StopRecord>> {
    use anyhow::Context as _;
    let path = path_for(socket, pid);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", path.display()));
        }
    };
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_RECORD_BYTES,
        "{} is too large to be a stop record",
        path.display()
    );
    let record: StopRecord = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing the stop record {}", path.display()))?;
    anyhow::ensure!(
        record.pid == pid,
        "{} names pid {}, not {pid}",
        path.display(),
        record.pid
    );
    Ok(Some(record))
}

/// Remove the record of `pid` once its stop has been reported.
pub fn remove(socket: &Path, pid: u32) -> std::io::Result<()> {
    match std::fs::remove_file(path_for(socket, pid)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// At startup: drop a record this pid inherited from an earlier daemon,
/// and records old enough that no stop still waits on them.
pub(crate) fn clear_stale(socket: &Path) -> std::io::Result<()> {
    remove(socket, std::process::id())?;
    let Some(dir) = socket.parent() else {
        return Ok(());
    };
    let prefix = prefix(socket);
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(&prefix) || !name.ends_with(".json") {
            continue;
        }
        let age = entry.metadata()?.modified()?.elapsed().unwrap_or_default();
        if age > STALE_AFTER {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_round_trips_beside_its_socket_under_its_pid() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("aetherd.sock");
        let pid = std::process::id();
        assert_eq!(read(&socket, pid).unwrap(), None);
        write(&socket, vec!["runtime and agent processes".into()]).unwrap();
        assert_eq!(
            path_for(&socket, pid),
            dir.path().join(format!("aetherd.sock.stop.{pid}.json"))
        );
        let record = read(&socket, pid).unwrap().unwrap();
        assert_eq!(record.pid, pid);
        assert!(!record.clean);
        assert_eq!(
            read(&socket, pid + 1).unwrap(),
            None,
            "another pid's record"
        );
        write(&socket, Vec::new()).unwrap();
        assert!(read(&socket, pid).unwrap().unwrap().clean);
        remove(&socket, pid).unwrap();
        remove(&socket, pid).unwrap();
        assert_eq!(
            read(&socket, pid).unwrap(),
            None,
            "removed, and removing twice is fine"
        );
    }

    #[test]
    fn startup_clears_its_own_pid_and_keeps_a_fresh_record_of_another() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("aetherd.sock");
        let other = std::process::id() + 1;
        std::fs::write(
            path_for(&socket, other),
            format!(r#"{{"pid":{other},"clean":true,"problems":[]}}"#),
        )
        .unwrap();
        write(&socket, Vec::new()).unwrap();
        clear_stale(&socket).unwrap();
        assert_eq!(read(&socket, std::process::id()).unwrap(), None);
        assert!(
            read(&socket, other).unwrap().is_some(),
            "a replacement keeps it"
        );
    }
}
