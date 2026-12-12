//! How a daemon's stop ended, written beside its socket at the end of
//! its shutdown, before it releases its locks, so `aether stop` can tell a
//! clean stop from one that left agent processes or a phase unfinished.
//! Each daemon writes its own file, named by its pid, so a replacement that
//! starts on the same socket never touches the record of the one it replaced.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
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
    /// All required shutdown work finished and no agent process survived.
    pub clean: bool,
    /// The final checkpoint could not confirm that all WAL frames were copied.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checkpoint_deferred: bool,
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
pub(crate) fn write(
    socket: &Path,
    problems: Vec<String>,
    checkpoint_deferred: bool,
) -> std::io::Result<()> {
    let record = StopRecord {
        pid: std::process::id(),
        clean: problems.is_empty(),
        checkpoint_deferred,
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
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A FIFO must not block before the open descriptor can be checked.
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("opening {}", path.display()));
        }
    };
    let metadata = file
        .metadata()
        .with_context(|| format!("checking the stop record {}", path.display()))?;
    anyhow::ensure!(
        metadata.is_file(),
        "stop record {} must be a regular file",
        path.display()
    );
    anyhow::ensure!(
        metadata.len() <= MAX_RECORD_BYTES,
        "{} is too large to be a stop record",
        path.display()
    );
    let mut bytes = Vec::new();
    // Read one extra byte to detect a file that grew after the size check.
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading the stop record {}", path.display()))?;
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

/// Remove the record of `pid`. `aether stop` leaves records in place, so
/// every caller waiting on the same daemon reads its result.
pub(crate) fn remove(socket: &Path, pid: u32) -> std::io::Result<()> {
    match std::fs::remove_file(path_for(socket, pid)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// At startup: drop a record this pid inherited from an earlier daemon,
/// and verified records old enough that no stop still waits on them.
pub(crate) fn clear_stale(socket: &Path) -> std::io::Result<()> {
    remove(socket, std::process::id())?;
    let Some(dir) = socket.parent() else {
        return Ok(());
    };
    let prefix = prefix(socket);
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let Some(pid) = record_pid(&prefix, &entry.file_name().to_string_lossy()) else {
            continue;
        };
        let age = entry.metadata()?.modified()?.elapsed().unwrap_or_default();
        // Only a file that parses as this pid's record is ours to delete.
        if age > STALE_AFTER && matches!(read(socket, pid), Ok(Some(_))) {
            remove(socket, pid)?;
        }
    }
    Ok(())
}

/// The pid in a record's file name `<prefix><pid>.json`, if it is one.
fn record_pid(prefix: &str, name: &str) -> Option<u32> {
    let digits = name.strip_prefix(prefix)?.strip_suffix(".json")?;
    let pid: u32 = digits.parse().ok().filter(|pid| *pid > 0)?;
    // Only the canonical name, so the file checked is the file removed.
    (pid.to_string() == digits).then_some(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_rejected_without_waiting_for_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("aetherd.sock");
        let pid = std::process::id();
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            path_for(&socket, pid),
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .unwrap();
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let reader = std::thread::spawn(move || send.send(read(&socket, pid)));
        let error = receive
            .recv_timeout(Duration::from_secs(2))
            .expect("reading a FIFO must return even with no writer")
            .unwrap_err();
        reader.join().unwrap().unwrap();
        assert!(error.to_string().contains("regular file"), "{error:#}");
    }

    #[test]
    fn a_stop_record_may_reach_but_not_exceed_the_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("aetherd.sock");
        let pid = std::process::id();
        let path = path_for(&socket, pid);
        let mut bytes = format!(r#"{{"pid":{pid},"clean":true,"problems":[]}}"#).into_bytes();
        bytes.resize(MAX_RECORD_BYTES as usize, b' ');
        std::fs::write(&path, &bytes).unwrap();
        let record = read(&socket, pid).unwrap().unwrap();
        assert!(record.clean);
        assert!(!record.checkpoint_deferred, "old records omit the field");

        bytes.push(b' ');
        std::fs::write(&path, &bytes).unwrap();
        let error = read(&socket, pid).unwrap_err();
        assert!(error.to_string().contains("too large"), "{error:#}");
    }

    #[test]
    fn a_record_round_trips_beside_its_socket_under_its_pid() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("aetherd.sock");
        let pid = std::process::id();
        assert_eq!(read(&socket, pid).unwrap(), None);
        write(&socket, vec!["runtime and agent processes".into()], false).unwrap();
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
        write(&socket, Vec::new(), true).unwrap();
        let record = read(&socket, pid).unwrap().unwrap();
        assert!(record.clean && record.checkpoint_deferred, "{record:?}");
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
        let alias = dir.path().join(format!("aetherd.sock.stop.0{other}.json"));
        std::fs::write(&alias, b"{}").unwrap();
        let old = std::time::SystemTime::now() - STALE_AFTER - Duration::from_secs(60);
        let file = std::fs::File::options().write(true).open(&alias).unwrap();
        file.set_modified(old).unwrap();
        write(&socket, Vec::new(), false).unwrap();
        clear_stale(&socket).unwrap();
        assert_eq!(read(&socket, std::process::id()).unwrap(), None);
        assert!(alias.exists(), "a stale alias is not a record");
        assert!(
            read(&socket, other).unwrap().is_some(),
            "a replacement keeps it"
        );
    }

    #[test]
    fn startup_deletes_only_stale_files_that_are_stop_records() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("aetherd.sock");
        let old = std::time::SystemTime::now() - STALE_AFTER - Duration::from_secs(60);
        let stale = std::process::id() + 1;
        std::fs::write(
            path_for(&socket, stale),
            format!(r#"{{"pid":{stale},"clean":true,"problems":[]}}"#),
        )
        .unwrap();
        let unrelated = [
            dir.path().join("aetherd.sock.stop.backup.json"),
            dir.path()
                .join(format!("aetherd.sock.stop.{}.json", stale + 1)),
        ];
        std::fs::write(&unrelated[0], b"{}").unwrap();
        std::fs::write(&unrelated[1], b"not a record").unwrap();
        for path in unrelated.iter().chain([&path_for(&socket, stale)]) {
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(old).unwrap();
        }
        clear_stale(&socket).unwrap();
        assert_eq!(read(&socket, stale).unwrap(), None, "a stale record goes");
        for path in &unrelated {
            assert!(path.exists(), "{} is not ours to delete", path.display());
        }
        assert_eq!(record_pid("a.stop.", "a.stop.12.json"), Some(12));
        assert_eq!(record_pid("a.stop.", "a.stop.+12.json"), None);
        assert_eq!(record_pid("a.stop.", "a.stop.012.json"), None);
    }
}
