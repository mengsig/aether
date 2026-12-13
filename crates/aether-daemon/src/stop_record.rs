//! How a daemon's stop ended, written beside its socket at the end of
//! its shutdown, before it releases its locks, so `aether stop` can tell a
//! clean stop from one that left agent processes or a phase unfinished.
//! Each daemon writes its own file, named by its pid, so a replacement that
//! starts on the same socket never touches the record of the one it replaced.

use std::fs::{Metadata, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The most a record may hold; a larger file is not one of ours.
const MAX_RECORD_BYTES: u64 = 64 * 1024;
/// A record nobody read for this long has no stop waiting on it: `aether
/// stop` waits an hour at most.
const STALE_AFTER: Duration = Duration::from_secs(2 * 3600);
const DEFERRED_SUFFIX: &str = ".checkpoint-deferred-v1.json";

/// The original stop record, parsed strictly by released clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopRecord {
    /// The daemon process that stopped.
    pub pid: u32,
    /// All required shutdown work finished and no agent process survived.
    pub clean: bool,
    /// What was not clean; empty for a clean stop.
    pub problems: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeferredCheckpointV1 {
    pid: u32,
    stop_file: StopFileIdentity,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StopFileIdentity {
    device: u64,
    inode: u64,
    modified: (i64, i64),
}

impl From<&Metadata> for StopFileIdentity {
    fn from(file: &Metadata) -> Self {
        Self {
            device: file.dev(),
            inode: file.ino(),
            modified: (file.mtime(), file.mtime_nsec()),
        }
    }
}

/// `<socket>.stop.<pid>.json`, beside the socket.
pub fn path_for(socket: &Path, pid: u32) -> PathBuf {
    socket.with_file_name(format!("{}{pid}.json", prefix(socket)))
}

fn deferred_path(socket: &Path, pid: u32) -> PathBuf {
    socket.with_file_name(format!("{}{pid}{DEFERRED_SUFFIX}", prefix(socket)))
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
        problems,
    };
    assert!(record.pid > 0, "a daemon has a process id");
    let path = path_for(socket, record.pid);
    let bytes = record_bytes(&record)?;
    if checkpoint_deferred && record.clean {
        // Tie the detail to the staged record, even if a later daemon reuses the PID.
        return aether_core::private_file::write_before_publish(&path, &bytes, |file| {
            let detail = DeferredCheckpointV1 {
                pid: record.pid,
                stop_file: (&file.metadata()?).into(),
            };
            let bytes = record_bytes(&detail)?;
            aether_core::private_file::write(&deferred_path(socket, record.pid), &bytes)
        });
    }
    aether_core::private_file::write(&path, &bytes)
}

fn record_bytes(record: &impl Serialize) -> std::io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(record)?;
    assert!(
        bytes.len() as u64 <= MAX_RECORD_BYTES,
        "a stop record stays small"
    );
    Ok(bytes)
}

/// The stop the daemon with `pid` recorded beside `socket`, if any.
pub fn read(socket: &Path, pid: u32) -> anyhow::Result<Option<StopRecord>> {
    let path = path_for(socket, pid);
    let Some(record): Option<StopRecord> = read_record(&path)? else {
        return Ok(None);
    };
    check_pid(&path, record.pid, pid)?;
    Ok(Some(record))
}

/// Whether a clean stop left its final WAL checkpoint deferred.
pub fn checkpoint_deferred(socket: &Path, pid: u32) -> anyhow::Result<bool> {
    use anyhow::Context as _;
    let Some(detail) = read_deferral(socket, pid)? else {
        return Ok(false);
    };
    let path = path_for(socket, pid);
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) => Ok(metadata.is_file() && detail.stop_file == (&metadata).into()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("checking the stop record {}", path.display()))
        }
    }
}

fn read_deferral(socket: &Path, pid: u32) -> anyhow::Result<Option<DeferredCheckpointV1>> {
    let path = deferred_path(socket, pid);
    let Some(record): Option<DeferredCheckpointV1> = read_record(&path)? else {
        return Ok(None);
    };
    check_pid(&path, record.pid, pid)?;
    Ok(Some(record))
}

fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<Option<T>> {
    use anyhow::Context as _;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A FIFO must not block before the open descriptor can be checked.
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = match options.open(path) {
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
    serde_json::from_slice(&bytes)
        .map(Some)
        .with_context(|| format!("parsing the stop record {}", path.display()))
}

fn check_pid(path: &Path, recorded: u32, pid: u32) -> anyhow::Result<()> {
    anyhow::ensure!(
        recorded == pid,
        "{} names pid {recorded}, not {pid}",
        path.display()
    );
    Ok(())
}

/// Remove the records of `pid`. `aether stop` leaves records in place, so
/// every caller waiting on the same daemon reads its result.
fn remove(socket: &Path, pid: u32) -> std::io::Result<()> {
    let stop = remove_file(&path_for(socket, pid));
    let deferred = remove_file(&deferred_path(socket, pid));
    stop.and(deferred)
}

fn remove_file(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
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
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let deferred = name.ends_with(DEFERRED_SUFFIX);
        let suffix = if deferred { DEFERRED_SUFFIX } else { ".json" };
        let Some(pid) = record_pid(&prefix, name, suffix) else {
            continue;
        };
        let age = entry.metadata()?.modified()?.elapsed().unwrap_or_default();
        if age <= STALE_AFTER {
            continue;
        }
        // Only a file that parses as this pid's record is ours to delete.
        let owned = if deferred {
            matches!(read_deferral(socket, pid), Ok(Some(_)))
        } else {
            matches!(read(socket, pid), Ok(Some(_)))
        };
        if owned {
            remove_file(&entry.path())?;
        }
    }
    Ok(())
}

/// The pid in a record's file name `<prefix><pid><suffix>`.
fn record_pid(prefix: &str, name: &str, suffix: &str) -> Option<u32> {
    let digits = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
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
        assert!(!checkpoint_deferred(&socket, pid).unwrap());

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
        assert!(record.clean, "{record:?}");
        assert!(checkpoint_deferred(&socket, pid).unwrap());
        remove(&socket, pid).unwrap();
        remove(&socket, pid).unwrap();
        assert_eq!(
            read(&socket, pid).unwrap(),
            None,
            "removed, and removing twice is fine"
        );
        assert!(!checkpoint_deferred(&socket, pid).unwrap());
    }

    #[test]
    fn a_legacy_daemon_reusing_the_pid_does_not_inherit_deferral() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("aetherd.sock");
        let pid = std::process::id();
        write(&socket, Vec::new(), true).unwrap();
        assert!(checkpoint_deferred(&socket, pid).unwrap());

        // 1.5.5 replaces the original record and leaves the other file alone.
        let path = path_for(&socket, pid);
        aether_core::private_file::write(
            &path,
            format!(r#"{{"pid":{pid},"clean":true,"problems":[]}}"#).as_bytes(),
        )
        .unwrap();
        assert!(deferred_path(&socket, pid).exists());
        assert!(read(&socket, pid).unwrap().unwrap().clean);
        assert!(!checkpoint_deferred(&socket, pid).unwrap());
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
        write(&socket, Vec::new(), true).unwrap();
        clear_stale(&socket).unwrap();
        assert_eq!(read(&socket, std::process::id()).unwrap(), None);
        assert!(!checkpoint_deferred(&socket, std::process::id()).unwrap());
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
        let deferred = deferred_path(&socket, stale);
        let detail = DeferredCheckpointV1 {
            pid: stale,
            stop_file: (&std::fs::metadata(path_for(&socket, stale)).unwrap()).into(),
        };
        std::fs::write(&deferred, record_bytes(&detail).unwrap()).unwrap();
        for path in unrelated
            .iter()
            .chain([&path_for(&socket, stale), &deferred])
        {
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(old).unwrap();
        }
        clear_stale(&socket).unwrap();
        assert_eq!(read(&socket, stale).unwrap(), None, "a stale record goes");
        assert!(!deferred.exists(), "a stale deferral record goes");
        for path in &unrelated {
            assert!(path.exists(), "{} is not ours to delete", path.display());
        }
        assert_eq!(record_pid("a.stop.", "a.stop.12.json", ".json"), Some(12));
        assert_eq!(record_pid("a.stop.", "a.stop.+12.json", ".json"), None);
        assert_eq!(record_pid("a.stop.", "a.stop.012.json", ".json"), None);
    }
}
