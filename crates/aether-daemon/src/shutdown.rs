use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use aether_runtime::Runtime;
use aether_store::SqliteStore;
use tokio::task::JoinSet;

use crate::instance_lock::InstanceLock;

const RUNTIME_DEADLINE: Duration = Duration::from_secs(30);
const DRAIN_DEADLINE: Duration = Duration::from_secs(3);
const STORE_DEADLINE: Duration = Duration::from_secs(2);
const CLEANUP_DEADLINE: Duration = Duration::from_secs(2);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StoreOutcome {
    Synced,
    CheckpointDeferred,
    Skipped,
    OwnersTimedOut,
}

/// A timed-out phase keeps these until it actually finishes.
#[derive(Clone)]
pub(crate) struct Locks {
    _store: Arc<InstanceLock>,
    _socket: Arc<InstanceLock>,
    _socket_alias: Option<Arc<tempfile::TempDir>>,
}

impl Locks {
    pub(crate) fn new(
        store: Arc<InstanceLock>,
        socket: Arc<InstanceLock>,
        socket_alias: Option<tempfile::TempDir>,
    ) -> Self {
        Self {
            _store: store,
            _socket: socket,
            _socket_alias: socket_alias.map(Arc::new),
        }
    }
}

pub(crate) async fn services(
    runtime: Arc<Runtime>,
    connections: JoinSet<()>,
    locks: Locks,
) -> (bool, bool) {
    let stopped = self::runtime(runtime, locks.clone()).await;
    let drained = self::connections(connections, locks).await;
    (stopped, drained)
}

async fn phase(
    name: &'static str,
    deadline: Duration,
    work: impl Future<Output = bool> + Send + 'static,
) -> bool {
    assert!(!name.is_empty());
    assert!(!deadline.is_zero());
    let task = tokio::spawn(work);
    match tokio::time::timeout(deadline, task).await {
        Ok(Ok(clean)) => clean,
        Ok(Err(error)) => {
            tracing::error!(phase = name, %error, "shutdown phase failed");
            false
        }
        Err(_) => {
            tracing::warn!(
                phase = name,
                ?deadline,
                "shutdown phase exceeded its deadline"
            );
            false
        }
    }
}

pub(crate) async fn runtime(runtime: Arc<Runtime>, locks: Locks) -> bool {
    phase(
        "runtime and agent processes",
        RUNTIME_DEADLINE,
        async move {
            let _locks = locks;
            let outcome = runtime.shutdown().await;
            if !outcome.surviving_agent_processes.is_empty() {
                tracing::warn!(pids = ?outcome.surviving_agent_processes, "agent processes survived shutdown");
                return false;
            }
            true
        },
    )
    .await
}

pub(crate) async fn connections(mut connections: JoinSet<()>, locks: Locks) -> bool {
    phase("connections", DRAIN_DEADLINE, async move {
        let _locks = locks;
        while let Some(result) = connections.join_next().await {
            if let Err(error) = result {
                tracing::error!(%error, "connection task failed");
            }
        }
        true
    })
    .await
}

pub(crate) async fn store(
    store: Arc<SqliteStore>,
    checkpoint: bool,
    locks: Locks,
) -> anyhow::Result<StoreOutcome> {
    if !checkpoint {
        tracing::warn!("skipping final WAL sync because an earlier shutdown phase did not finish");
    }
    store_with(store, checkpoint, STORE_DEADLINE, locks, |store| {
        store.sync()
    })
    .await
}

async fn store_with(
    store: Arc<SqliteStore>,
    checkpoint: bool,
    deadline: Duration,
    guard: impl Send + 'static,
    sync: impl FnOnce(&SqliteStore) -> aether_store::Result<bool> + Send + 'static,
) -> anyhow::Result<StoreOutcome> {
    assert!(!deadline.is_zero());
    let (quiesced, ready) = tokio::sync::oneshot::channel();
    let (start, proceed) = std::sync::mpsc::channel();
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("final-store-sync".into())
        .spawn(move || {
            let _guard = guard;
            // Store owners may still be reading or committing after their phase timed out.
            while Arc::strong_count(&store) > 1 {
                std::thread::sleep(Duration::from_millis(50));
            }
            if quiesced.send(()).is_err() {
                drop(store);
                return;
            }
            let result = if proceed.recv().unwrap_or(false) {
                sync(&store).map(Some)
            } else {
                Ok(None)
            };
            drop(store);
            match send.send(result) {
                Err(Err(error)) => {
                    tracing::error!(%error, "final store sync failed after its deadline");
                }
                Err(Ok(Some(false))) => {
                    tracing::warn!("final WAL sync left frames for a reader; they stay in the WAL");
                }
                _ => {}
            }
        })?;
    match tokio::time::timeout(deadline, ready).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return Err(anyhow::Error::new(error).context("store shutdown thread")),
        Err(_) => {
            tracing::warn!(
                phase = "store readers and writers",
                ?deadline,
                "shutdown phase exceeded its deadline; committed data remains in the WAL"
            );
            return Ok(StoreOutcome::OwnersTimedOut);
        }
    }
    start
        .send(checkpoint)
        .map_err(|error| anyhow::anyhow!("starting final store sync: {error}"))?;
    store_result(receive, deadline, checkpoint).await
}

async fn store_result(
    receive: tokio::sync::oneshot::Receiver<aether_store::Result<Option<bool>>>,
    deadline: Duration,
    checkpoint: bool,
) -> anyhow::Result<StoreOutcome> {
    match tokio::time::timeout(deadline, receive).await {
        Ok(Ok(Ok(Some(true)))) => Ok(StoreOutcome::Synced),
        Ok(Ok(Ok(Some(false)))) => {
            tracing::warn!("final WAL sync left frames for a reader; they stay in the WAL");
            Ok(StoreOutcome::CheckpointDeferred)
        }
        Ok(Ok(Ok(None))) => Ok(StoreOutcome::Skipped),
        Ok(Ok(Err(error))) => Err(anyhow::Error::new(error).context("final store sync")),
        Ok(Err(error)) => Err(anyhow::Error::new(error).context("final store sync thread")),
        Err(_) if checkpoint => {
            tracing::warn!(
                phase = "final store sync",
                ?deadline,
                "shutdown phase exceeded its deadline; committed data remains in the WAL"
            );
            Ok(StoreOutcome::CheckpointDeferred)
        }
        Err(error) => Err(anyhow::Error::new(error).context(format!(
            "closing the store without a checkpoint exceeded its {deadline:?} deadline"
        ))),
    }
}

pub(crate) struct Cleanup {
    pub socket: std::path::PathBuf,
    pub socket_published: Option<std::fs::Metadata>,
    pub pid_path: std::path::PathBuf,
    pub pid_published: Option<std::fs::File>,
    pub bridge: Option<crate::bridge::Bridge>,
    pub store_path: std::path::PathBuf,
    pub clear_crash_marker: bool,
    pub checkpoint_deferred: bool,
    /// What the phases before cleanup left unfinished.
    pub problems: Vec<String>,
}

/// Stands in the provisional record until the pid file is gone.
const PID_FILE_PENDING: &str = "the daemon's pid file was not removed";

impl Cleanup {
    /// The pid file goes last, after an unclean provisional record, so a
    /// stop arriving during cleanup still learns which daemon to wait for,
    /// and a final record that cannot be written leaves the stop unclean.
    fn run(self) -> anyhow::Result<()> {
        let socket = self.socket_published.map_or(Ok(()), |identity| {
            crate::remove_daemon_file(&self.socket, &identity)
        });
        let bridge = self.bridge.map_or(Ok(()), crate::bridge::Bridge::remove);
        if self.clear_crash_marker {
            crate::crash::end_run(&self.store_path);
        }
        let mut problems = self.problems;
        let result = socket.and(bridge);
        if let Err(error) = &result {
            problems.push(format!(
                "removing the daemon's socket or bridge failed: {error:#}"
            ));
        }
        let (pid_path, pid_published) = (self.pid_path, self.pid_published);
        let remove_pid_file = || {
            pid_published.map_or(Ok(()), |file| {
                file.metadata()
                    .map_err(anyhow::Error::new)
                    .and_then(|identity| crate::remove_daemon_file(&pid_path, &identity))
            })
        };
        let pid = record_around_pid_removal(
            &self.socket,
            problems,
            remove_pid_file,
            |socket, problems| {
                crate::stop_record::write(socket, problems, self.checkpoint_deferred)
            },
        );
        result.and(pid)
    }
}

/// Record the stop unclean, remove the pid file, then record how it went:
/// a final `write` that fails leaves the unclean provisional record.
fn record_around_pid_removal(
    socket: &std::path::Path,
    mut problems: Vec<String>,
    remove_pid_file: impl FnOnce() -> anyhow::Result<()>,
    mut write: impl FnMut(&std::path::Path, Vec<String>) -> std::io::Result<()>,
) -> anyhow::Result<()> {
    let mut provisional = problems.clone();
    provisional.push(PID_FILE_PENDING.into());
    record_stop(socket, provisional, &mut write);
    let pid = remove_pid_file();
    if let Err(error) = &pid {
        problems.push(format!("removing the daemon's pid file failed: {error:#}"));
    }
    record_stop(socket, problems, &mut write);
    pid
}

/// While the locks are still held: `aether stop` reads it once they go.
fn record_stop(
    socket: &std::path::Path,
    problems: Vec<String>,
    write: &mut impl FnMut(&std::path::Path, Vec<String>) -> std::io::Result<()>,
) {
    if let Err(error) = write(socket, problems) {
        tracing::error!(%error, "cannot record how the daemon stopped; `aether stop` will report it as unclean");
    }
}

pub(crate) async fn cleanup(cleanup: Cleanup, locks: Locks) -> anyhow::Result<()> {
    cleanup_with(locks, CLEANUP_DEADLINE, || cleanup.run()).await
}

async fn cleanup_with(
    guard: impl Send + 'static,
    deadline: Duration,
    cleanup: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
) -> anyhow::Result<()> {
    assert!(!deadline.is_zero());
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("daemon-cleanup".into())
        .spawn(move || {
            let _guard = guard;
            if let Err(Err(error)) = send.send(cleanup()) {
                tracing::error!(%error, "daemon cleanup failed after its deadline");
            }
        })?;
    match tokio::time::timeout(deadline, receive).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(anyhow::Error::new(error).context("daemon cleanup thread")),
        Err(error) => Err(anyhow::Error::new(error)
            .context(format!("daemon cleanup exceeded its {deadline:?} deadline"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aether_core::event::{Actor, EventDraft, EventKind};
    use aether_store::{Commit, EventFilter, Store};
    use std::io::Write;

    struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct OnDrop(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for OnDrop {
        fn drop(&mut self) {
            if let Some(done) = self.0.take() {
                let _ = done.send(());
            }
        }
    }

    #[tokio::test]
    async fn an_active_store_owner_prevents_the_final_checkpoint() {
        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || Log(writer.clone()))
            .finish();
        let _subscriber = tracing::subscriber::set_default(subscriber);
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let reader = store.clone();
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sync_called = called.clone();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let outcome = store_with(
            store,
            true,
            Duration::from_millis(100),
            OnDrop(Some(done_tx)),
            move |_| {
                sync_called.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(true)
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome, StoreOutcome::OwnersTimedOut);
        let log = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert!(
            log.contains("store readers and writers") && log.contains("exceeded its deadline"),
            "{log}"
        );
        drop(reader);
        tokio::time::timeout(Duration::from_secs(3), done_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn stalled_final_sync_times_out_and_committed_rows_survive() {
        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || Log(writer.clone()))
            .finish();
        let _subscriber = tracing::subscriber::set_default(subscriber);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let store = Arc::new(SqliteStore::open(&path).unwrap());
        store
            .commit(Commit::new().event(EventDraft::new(
                Actor::System,
                EventKind::Custom {
                    name: "before-stop".into(),
                    payload: serde_json::Value::Null,
                },
            )))
            .unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
        let stopping = tokio::spawn(store_with(
            store,
            true,
            Duration::from_millis(100),
            OnDrop(Some(finished_tx)),
            move |store| {
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
                store.sync()
            },
        ));
        tokio::time::timeout(Duration::from_secs(3), started_rx)
            .await
            .unwrap()
            .unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(3), stopping)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(outcome, StoreOutcome::CheckpointDeferred);
        let log = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert!(
            log.contains("final store sync") && log.contains("exceeded its deadline"),
            "{log}"
        );
        let reopened = SqliteStore::open(&path).unwrap();
        let events = reopened.events(0, 100, &EventFilter::default()).unwrap();
        assert!(events.iter().any(
            |event| matches!(&event.kind, EventKind::Custom { name, .. } if name == "before-stop")
        ));
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), finished_rx)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn timed_out_phase_returns_without_cancelling_its_work() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
        let stopping = tokio::spawn(phase(
            "test phase",
            Duration::from_millis(100),
            async move {
                started_tx.send(()).unwrap();
                release_rx.await.unwrap();
                finished_tx.send(()).unwrap();
                true
            },
        ));
        tokio::time::timeout(Duration::from_secs(3), started_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !tokio::time::timeout(Duration::from_secs(3), stopping)
                .await
                .unwrap()
                .unwrap()
        );
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), finished_rx)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_stalled_cleanup_returns_a_timeout_error() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let result = cleanup_with(
            OnDrop(Some(done_tx)),
            Duration::from_millis(100),
            move || Ok(release_rx.recv_timeout(Duration::from_secs(3))?),
        )
        .await;
        let error = result.unwrap_err();
        assert!(error.is::<tokio::time::error::Elapsed>(), "{error:#}");
        assert!(error.to_string().contains("daemon cleanup"));
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), done_rx)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn timing_out_while_closing_without_a_checkpoint_is_an_error() {
        let (send, receive) = tokio::sync::oneshot::channel();
        let error = store_result(receive, Duration::from_millis(100), false)
            .await
            .unwrap_err();
        assert!(error.is::<tokio::time::error::Elapsed>(), "{error:#}");
        assert!(error.to_string().contains("without a checkpoint"));
        assert!(send.is_closed());
    }

    fn cleanup_in(dir: &std::path::Path, pid_published: Option<std::fs::File>) -> Cleanup {
        Cleanup {
            socket: dir.join("aetherd.sock"),
            socket_published: None,
            pid_path: dir.join("aetherd.pid"),
            pid_published,
            bridge: None,
            store_path: dir.join("store"),
            clear_crash_marker: false,
            checkpoint_deferred: false,
            problems: Vec::new(),
        }
    }

    #[test]
    fn cleanup_records_a_clean_stop_once_its_pid_file_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("aetherd.pid");
        let file = std::fs::File::create(&pid_path).unwrap();
        cleanup_in(dir.path(), Some(file)).run().unwrap();
        assert!(!pid_path.exists(), "the pid file is removed");
        let socket = dir.path().join("aetherd.sock");
        let record = crate::stop_record::read(&socket, std::process::id()).unwrap();
        assert!(record.unwrap().clean, "the provisional record is replaced");
    }

    #[test]
    fn cleanup_that_cannot_remove_its_pid_file_records_an_unclean_stop() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("aetherd.pid");
        let file = std::fs::File::create(&pid_path).unwrap();
        std::fs::remove_file(&pid_path).unwrap();
        std::fs::write(&pid_path, b"another daemon").unwrap();
        assert!(cleanup_in(dir.path(), Some(file)).run().is_err());
        assert!(pid_path.exists(), "a replaced pid file is left intact");
        let socket = dir.path().join("aetherd.sock");
        let record = crate::stop_record::read(&socket, std::process::id()).unwrap();
        let record = record.unwrap();
        assert!(!record.clean, "{record:?}");
        assert!(
            record
                .problems
                .iter()
                .any(|problem| problem.contains("pid file")),
            "{record:?}"
        );
    }

    #[test]
    fn a_final_record_that_cannot_be_written_leaves_the_stop_unclean() {
        for pid_removal_fails in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("aetherd.sock");
            let mut writes = 0;
            let write = |socket: &std::path::Path, problems: Vec<String>| {
                writes += 1;
                if writes > 1 {
                    return Err(std::io::Error::other("disk full"));
                }
                crate::stop_record::write(socket, problems, false)
            };
            let remove = || {
                anyhow::ensure!(!pid_removal_fails, "pid file replaced");
                Ok(())
            };
            let removed = record_around_pid_removal(&socket, Vec::new(), remove, write);
            assert_eq!(removed.is_err(), pid_removal_fails);
            assert_eq!(writes, 2, "provisional and final");
            let record = crate::stop_record::read(&socket, std::process::id()).unwrap();
            let record = record.unwrap();
            assert!(!record.clean, "{record:?}");
            assert_eq!(record.problems, vec![PID_FILE_PENDING.to_string()]);
        }
    }
}
