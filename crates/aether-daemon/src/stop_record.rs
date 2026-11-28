//! How the daemon's last stop ended, written beside its socket before it
//! releases its locks, so `aether stop` can tell a clean stop from one that
//! left agent processes behind or skipped a shutdown phase.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The most a record may hold; a larger file is not one of ours.
const MAX_RECORD_BYTES: u64 = 64 * 1024;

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

pub fn path_for(socket: &Path) -> PathBuf {
    let mut name = socket.file_name().unwrap_or_default().to_os_string();
    name.push(".stop.json");
    socket.with_file_name(name)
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
    aether_core::private_file::write(&path_for(socket), &bytes)
}

/// Remove a previous daemon's record, so a reused pid never inherits it.
pub(crate) fn clear(socket: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path_for(socket)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// The stop recorded beside `socket`, if any.
pub fn read(socket: &Path) -> anyhow::Result<Option<StopRecord>> {
    use anyhow::Context as _;
    let path = path_for(socket);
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
    let record = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing the stop record {}", path.display()))?;
    Ok(Some(record))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_round_trips_beside_its_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("aetherd.sock");
        assert_eq!(read(&socket).unwrap(), None);
        write(&socket, vec!["runtime and agent processes".into()]).unwrap();
        assert_eq!(path_for(&socket), dir.path().join("aetherd.sock.stop.json"));
        let record = read(&socket).unwrap().unwrap();
        assert_eq!(record.pid, std::process::id());
        assert!(!record.clean);
        write(&socket, Vec::new()).unwrap();
        assert!(read(&socket).unwrap().unwrap().clean);
        clear(&socket).unwrap();
        clear(&socket).unwrap();
        assert_eq!(
            read(&socket).unwrap(),
            None,
            "cleared, and clearing twice is fine"
        );
    }
}
