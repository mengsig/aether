use std::fs::File;
use std::io::Write as _;
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use aether_protocol::paths::startup_log_path_for;
use aether_store::StoreOpenProgress;
use parking_lot::Mutex;

use crate::instance_lock::open_startup_log;

const HEARTBEAT: Duration = Duration::from_secs(5);

pub(crate) struct StartupProgress {
    writer: Option<ProgressWriter>,
}

struct ProgressWriter {
    log: Arc<Mutex<ProgressLog>>,
    heartbeat: Option<(mpsc::Sender<()>, thread::JoinHandle<()>)>,
}

struct ProgressLog {
    file: File,
    phase: &'static str,
    counts: Option<(u64, u64)>,
}

impl StartupProgress {
    /// The socket lock holder owns resets. Other daemons may append errors.
    pub(crate) fn start(socket: &Path) -> Self {
        let path = startup_log_path_for(socket);
        let writer = match ProgressWriter::start(&path, HEARTBEAT) {
            Ok(writer) => Some(writer),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "cannot start reporting daemon startup progress");
                None
            }
        };
        Self { writer }
    }

    pub(crate) fn phase(&self, phase: &'static str, counts: Option<(u64, u64)>) {
        debug_assert!(!phase.is_empty());
        debug_assert!(counts.is_none_or(|(done, total)| done <= total));
        if let Some(writer) = &self.writer {
            let mut log = writer.log.lock();
            let changed = log.phase != phase;
            log.phase = phase;
            log.counts = counts;
            if changed {
                log.report();
            }
        }
    }

    pub(crate) fn listening(&mut self) {
        self.phase("listening", None);
        drop(self.writer.take());
    }

    pub(crate) fn store(&self, progress: StoreOpenProgress) {
        use StoreOpenProgress::*;
        match progress {
            BackingUp => self.phase("backing_up", None),
            Compressing { done, total } => self.phase("compressing", Some((done, total))),
            Verifying { done, total } => self.phase("verifying", Some((done, total))),
            Migrating { from, to } => self.phase("migrating", Some((from.into(), to.into()))),
            Checking => self.phase("checking_store", None),
        }
    }
}

impl ProgressWriter {
    fn start(path: &Path, interval: Duration) -> anyhow::Result<Self> {
        debug_assert!(!interval.is_zero());
        debug_assert!(path.file_name().is_some());
        let file = open_startup_log(path)?;
        file.set_len(0)?;
        let mut log = ProgressLog {
            file,
            phase: "preflight",
            counts: None,
        };
        log.write()?;
        let log = Arc::new(Mutex::new(log));
        let periodic = log.clone();
        let (stop, stopped) = mpsc::channel();
        let heartbeat = thread::Builder::new()
            .name("startup-progress".into())
            .spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(interval) {
                    periodic.lock().report();
                }
            })?;
        Ok(Self {
            log,
            heartbeat: Some((stop, heartbeat)),
        })
    }
}

impl Drop for ProgressWriter {
    fn drop(&mut self) {
        let Some((stop, heartbeat)) = self.heartbeat.take() else {
            return;
        };
        if stop.send(()).is_err() {
            tracing::warn!("daemon startup progress heartbeat stopped early");
        }
        if heartbeat.join().is_err() {
            tracing::warn!("daemon startup progress heartbeat panicked");
        }
    }
}

impl ProgressLog {
    fn report(&mut self) {
        if let Err(error) = self.write() {
            tracing::warn!(%error, "cannot write daemon startup progress");
        }
    }

    fn write(&mut self) -> std::io::Result<()> {
        let (done, total) = self.counts.unzip();
        let json = serde_json::json!({
            "timestamp_ms": chrono::Utc::now().timestamp_millis(),
            "pid": std::process::id(),
            "phase": self.phase,
            "done": done,
            "total": total,
        });
        self.file
            .write_all(format!("AETHER_STARTUP_V1 {json}\n").as_bytes())
    }
}

/// Leave a diagnostic for the launcher even when startup fails before locking.
pub fn append_startup_failure(socket: &Path, error: &anyhow::Error) -> anyhow::Result<()> {
    const MAX_ERROR_BYTES: usize = 1024;
    let path = startup_log_path_for(socket);
    let mut log = open_startup_log(&path)?;
    let text = format!("{error:#}");
    // Keep the entire structured record within the launcher's bounded log read.
    let cut = (text.len().saturating_sub(MAX_ERROR_BYTES)..=text.len())
        .find(|&at| text.is_char_boundary(at))
        .unwrap_or(text.len());
    let ellipsis = if cut == 0 { "" } else { "…" };
    let json = serde_json::json!({
        "pid": std::process::id(),
        "error": format!("Error: {ellipsis}{}", &text[cut..]),
    });
    log.write_all(format!("\nAETHER_STARTUP_ERROR_V1 {json}\n").as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn long_multibyte_startup_failures_keep_the_cause_on_one_line() {
        let dir = tempfile::tempdir().expect("directory");
        let socket = dir.path().join("aetherd.sock");
        let error = anyhow::anyhow!("{}\nlast cause", "λ💥".repeat(600));
        append_startup_failure(&socket, &error).expect("log failure");

        let log = std::fs::read_to_string(startup_log_path_for(&socket)).expect("log");
        let (_, record) = log.trim().split_once(' ').expect("record prefix");
        let record: serde_json::Value = serde_json::from_str(record).expect("complete JSON");
        let text = record["error"].as_str().expect("error text");
        assert_eq!(record["pid"], std::process::id());
        assert!(text.starts_with("Error: …") && text.ends_with("\nlast cause"));
        assert_eq!(log.trim().lines().count(), 1);
        assert!(log.len() < 8 * 1024);
    }

    #[test]
    fn heartbeat_grows_the_log_during_a_long_phase_and_stops_at_listening() {
        let dir = tempfile::tempdir().expect("directory");
        let socket = dir.path().join("aetherd.sock");
        let log = startup_log_path_for(&socket);
        let interval = Duration::from_millis(20);
        let mut progress = StartupProgress {
            writer: Some(ProgressWriter::start(&log, interval).expect("start progress")),
        };
        progress.phase("compressing", Some((0, 256)));
        progress.phase("compressing", Some((128, 256)));

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let text = std::fs::read_to_string(&log).expect("read progress");
            if text.matches("\"done\":128").count() >= 2 {
                break;
            }
            assert!(Instant::now() < deadline, "no repeated heartbeat: {text}");
            thread::sleep(interval);
        }

        progress.listening();
        let finished = std::fs::read_to_string(&log).expect("read startup log");
        let last = finished.lines().last().expect("last line");
        let json = last.strip_prefix("AETHER_STARTUP_V1 ").expect("v1 prefix");
        let entry: serde_json::Value = serde_json::from_str(json).expect("v1 object");
        assert_eq!(entry["phase"], "listening");
        assert_eq!(entry["pid"], std::process::id());
        assert!(entry["timestamp_ms"].as_u64().is_some());
        assert!(entry["done"].is_null() && entry["total"].is_null());
        thread::sleep(interval * 3);
        assert_eq!(
            std::fs::read_to_string(log).expect("finished log"),
            finished
        );
    }
}
