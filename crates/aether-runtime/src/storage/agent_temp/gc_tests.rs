use super::{PENDING_TEMP_CLEANUP, PendingTempCleanup};
use crate::Runtime;
use aether_core::{
    agent::{Agent, AgentConfig, AgentStats, AgentStatus, Role, Scope},
    agent_temp::MARKER,
    id::{AgentId, RunId},
    model::ModelRef,
};
use aether_store::{Commit, Mutation};
use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread::JoinHandle,
    time::{Duration, SystemTime},
};

const TEST_WAIT: Duration = Duration::from_secs(3);

struct Fixture {
    runtime: Arc<Runtime>,
    root: PathBuf,
    _temp: tempfile::TempDir,
    _config: tempfile::TempDir,
}
impl Fixture {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root =
            aether_core::agent_temp::prepare_root(&temp.path().join("t"), "gc-test").unwrap();
        let (runtime, config) = open_test_runtime(temp.path(), &root).await;
        Self {
            runtime,
            root,
            _temp: temp,
            _config: config,
        }
    }
    fn owner(&self, status: AgentStatus) -> Agent {
        Agent {
            id: AgentId::new(),
            parent: None,
            role: Role::new("worker"),
            name: "log owner".into(),
            scope: Scope::default(),
            model: ModelRef::new("mock", "test"),
            fallbacks: vec![],
            status,
            paused: false,
            paused_via: None,
            current_task: None,
            archived: false,
            inbox_cursor: 0,
            checkpoint: None,
            engine_session: None,
            engine_usage: None,
            engine_sent: None,
            status_since: Some(SystemTime::now().into()),
            resume_wait: None,
            restarted_from: None,
            restarted_as: None,
            generation: 0,
            engine_alive: false,
            last_event_at: None,
            config: AgentConfig::default(),
            stats: AgentStats::default(),
            run: RunId::new(),
            created_at: SystemTime::now().into(),
            updated_at: SystemTime::now().into(),
        }
    }
    fn leaf(&self, agent: &Agent) -> PathBuf {
        self.runtime
            .apply(Commit::new().mutate(Mutation::UpsertAgent(agent.clone())))
            .unwrap();
        let path = aether_core::agent_temp::leaf_path(&self.root, agent.id);
        aether_core::agent_temp::ensure_agent_leaf(&path, agent.id, "gc-test").unwrap();
        path
    }
    fn gc(&self, dry_run: bool) -> serde_json::Value {
        self.runtime.gc_agent_temp(&self.root, dry_run).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.runtime.shutdown.cancel();
    }
}

async fn open_test_runtime(temp: &Path, root: &Path) -> (Arc<Runtime>, tempfile::TempDir) {
    assert!(temp.is_dir());
    assert!(root.starts_with(fs::canonicalize(temp).unwrap()));
    let store = Arc::new(aether_store::SqliteStore::open(temp.join("test.sqlite")).unwrap());
    let config = tempfile::tempdir().unwrap();
    let (runtime, config) = crate::test_runtime_on(store, config, |config| {
        config.instance_id = "gc-test".into();
        config.agent_temp_root = Some(root.to_owned());
    })
    .await;
    tokio::time::timeout(TEST_WAIT, async {
        while runtime.storage_last_run.lock().is_none() || runtime.storage_gc_lock.is_locked() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("startup storage GC must finish before the test starts");
    assert!(!runtime.shutdown.is_cancelled());
    (runtime, config)
}

struct BatchPause {
    when: Box<dyn Fn() -> bool>,
    reached: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

thread_local! {
    static BATCH_PAUSE: RefCell<Option<BatchPause>> = const { RefCell::new(None) };
}

pub(super) fn pause_at_batch_boundary() {
    let pause = BATCH_PAUSE.with_borrow_mut(|pause| {
        if pause.as_ref().is_some_and(|barrier| (barrier.when)()) {
            pause.take()
        } else {
            None
        }
    });
    if let Some(pause) = pause {
        pause.reached.send(()).unwrap();
        pause.resume.recv_timeout(TEST_WAIT).unwrap();
    }
}

struct PausedSweep {
    resume: mpsc::Sender<()>,
    done: mpsc::Receiver<crate::Result<serde_json::Value>>,
    worker: JoinHandle<()>,
}

impl PausedSweep {
    fn start(f: &Fixture, dry_run: bool, when: impl Fn() -> bool + Send + 'static) -> Self {
        let (reached, at_boundary) = mpsc::channel();
        let (resume, proceed) = mpsc::channel();
        let (send, done) = mpsc::channel();
        let runtime = f.runtime.clone();
        let worker = std::thread::spawn(move || {
            assert!(BATCH_PAUSE.take().is_none());
            BATCH_PAUSE.set(Some(BatchPause {
                when: Box::new(when),
                reached,
                resume: proceed,
            }));
            let report = runtime.storage_gc(dry_run);
            assert!(
                BATCH_PAUSE.take().is_none(),
                "sweep must reach the boundary"
            );
            send.send(report).unwrap();
        });
        at_boundary.recv_timeout(TEST_WAIT).unwrap();
        Self {
            resume,
            done,
            worker,
        }
    }

    fn finish(self) -> serde_json::Value {
        self.resume.send(()).unwrap();
        let report = self.done.recv_timeout(TEST_WAIT).unwrap();
        self.worker.join().unwrap();
        report.unwrap()
    }
}

#[tokio::test]
async fn live_and_failed_resumable_owners_are_kept_but_final_owners_are_removed() {
    let f = Fixture::new().await;
    let live = f.leaf(&f.owner(AgentStatus::Ready));
    let failed = f.leaf(&f.owner(AgentStatus::Failed {
        error: "retry me".into(),
    }));
    let terminal = f.leaf(&f.owner(AgentStatus::Completed { summary: None }));
    let cancelled = f.leaf(&f.owner(AgentStatus::Cancelled {
        reason: Some("done".into()),
    }));
    let mut restarted = f.owner(AgentStatus::Failed {
        error: "replaced".into(),
    });
    restarted.restarted_as = Some(AgentId::new());
    let replaced = f.leaf(&restarted);
    fs::create_dir(terminal.join("nested")).unwrap();
    fs::write(terminal.join("nested/scratch"), b"disposable").unwrap();
    let preview = f.gc(true);
    assert_eq!(
        preview["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["action"] == "would_remove")
            .count(),
        3
    );
    assert!(terminal.exists() && replaced.exists());
    f.gc(false);
    assert!(live.is_dir() && failed.is_dir());
    assert!(!terminal.exists() && !cancelled.exists() && !replaced.exists());
}

#[tokio::test]
async fn new_engine_turn_admission_before_the_gc_gate_keeps_the_leaf() {
    let f = Fixture::new().await;
    let owner = f.owner(AgentStatus::Completed { summary: None });
    let leaf = f.leaf(&owner);
    let sched = f.runtime.sched.lock();
    let runtime = f.runtime.clone();
    let root = f.root.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let gc = std::thread::spawn(move || {
        done_tx.send(runtime.gc_agent_temp(&root, false)).unwrap();
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !f.runtime.commit_gate_held() && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert!(
        f.runtime.commit_gate_held(),
        "GC must reach admission gate within two seconds"
    );
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    f.runtime.engine_turns.lock().insert(
        owner.id,
        crate::turn_engine::EngineTurnHandle {
            token: "test".into(),
            tx,
        },
    );
    drop(sched);
    let report = done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("GC must finish in seconds")
        .unwrap();
    gc.join().unwrap();
    assert_eq!(report["entries"][0]["action"], "kept");
    assert!(leaf.is_dir());
    f.runtime.engine_turns.lock().remove(&owner.id);
    f.gc(false);
    assert!(!leaf.exists());
}

#[tokio::test]
async fn storage_gc_previews_and_removes_more_than_ten_thousand_entries() {
    let f = Fixture::new().await;
    let leaf = f.leaf(&f.owner(AgentStatus::Completed { summary: None }));
    write_scratch(&leaf, 10_001);
    let preview = f.runtime.storage_gc(true).unwrap();
    assert_eq!(
        preview["agent_temp"]["entries"][0]["action"],
        "would_remove"
    );
    assert_eq!(fs::read_dir(&leaf).unwrap().count(), 10_002);
    assert!(f.runtime.pending_temp_cleanup().unwrap().is_none());

    let cleanup = f.runtime.storage_gc(false).unwrap();
    assert_eq!(cleanup["agent_temp"]["entries"][0]["action"], "removed");
    assert!(!leaf.exists());
    assert!(f.runtime.pending_temp_cleanup().unwrap().is_none());
}

#[tokio::test]
async fn expiry_between_batches_keeps_the_claim_and_rechecks_admission() {
    let f = Fixture::new().await;
    let owner = f.owner(AgentStatus::Completed { summary: None });
    let leaf = f.leaf(&owner);
    write_scratch(&leaf, 1024);
    let mut cleanup = start_partial_cleanup(&f, owner.id, &leaf);
    let remaining = fs::read_dir(&leaf).unwrap().count();
    expire_in_seconds(&f, owner.run);
    assert!(f.runtime.store.agent(owner.id).unwrap().is_none());

    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    f.runtime.engine_turns.lock().insert(
        owner.id,
        crate::turn_engine::EngineTurnHandle {
            token: "test".into(),
            tx,
        },
    );
    assert_eq!(
        f.runtime
            .temp_cleanup_batch(owner.id, &mut cleanup, false)
            .unwrap(),
        Some(super::ADMISSION_REFUSED)
    );
    assert_eq!(fs::read_dir(&leaf).unwrap().count(), remaining);
    f.runtime.engine_turns.lock().remove(&owner.id);
    assert_eq!(
        f.runtime
            .temp_cleanup_batch(owner.id, &mut cleanup, false)
            .unwrap(),
        None
    );
    assert!(fs::read_dir(&leaf).unwrap().count() < remaining);

    drop(cleanup);
    assert!(f.runtime.pending_temp_cleanup().unwrap().is_some());
    let (restarted, _config) = open_test_runtime(f._temp.path(), &f.root).await;
    assert!(restarted.store.agent(owner.id).unwrap().is_none());
    let report = restarted.storage_last_run.lock().take().unwrap();
    assert_eq!(report["agent_temp"]["entries"][0]["action"], "removed");
    assert!(!leaf.exists());
    assert!(restarted.pending_temp_cleanup().unwrap().is_none());
    restarted.shutdown.cancel();
}

#[tokio::test]
async fn a_symlink_swapped_in_between_batches_is_never_followed() {
    let f = Fixture::new().await;
    let owner = f.owner(AgentStatus::Completed { summary: None });
    let leaf = f.leaf(&owner);
    let nested = leaf.join("nested");
    fs::create_dir(&nested).unwrap();
    write_scratch(&nested, 1024);
    let mut cleanup = start_partial_cleanup(&f, owner.id, &nested);
    let outside = f._temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("sentinel"), b"keep").unwrap();
    let moved = f._temp.path().join("moved");
    fs::rename(&nested, &moved).unwrap();
    let remaining = fs::read_dir(&moved).unwrap().count();
    std::os::unix::fs::symlink(&outside, &nested).unwrap();

    let error = f
        .runtime
        .temp_cleanup_batch(owner.id, &mut cleanup, false)
        .unwrap_err();
    assert!(
        error.to_string().contains("directory identity changed"),
        "{error}"
    );
    assert_eq!(fs::read_dir(&moved).unwrap().count(), remaining);
    drop(cleanup);

    assert_eq!(f.gc(false)["entries"][0]["action"], "removed");
    assert!(!leaf.exists());
    assert_eq!(fs::read(outside.join("sentinel")).unwrap(), b"keep");
    assert_eq!(fs::read_dir(&moved).unwrap().count(), remaining);
}

#[tokio::test]
async fn an_expired_owner_receipt_cannot_authorize_a_replacement_leaf() {
    let f = Fixture::new().await;
    let owner = f.owner(AgentStatus::Completed { summary: None });
    let leaf = f.leaf(&owner);
    write_scratch(&leaf, 1024);
    drop(start_partial_cleanup(&f, owner.id, &leaf));
    expire_in_seconds(&f, owner.run);
    let moved = f._temp.path().join("moved");
    fs::rename(&leaf, &moved).unwrap();
    aether_core::agent_temp::ensure_agent_leaf(&leaf, owner.id, "gc-test").unwrap();
    fs::write(leaf.join("replacement"), b"keep").unwrap();

    assert_eq!(
        f.gc(false)["entries"][0]["reason"],
        "directory identity changed"
    );
    assert_eq!(fs::read(leaf.join("replacement")).unwrap(), b"keep");
    assert!(moved.is_dir());
    assert!(f.runtime.pending_temp_cleanup().unwrap().is_none());
}

#[tokio::test]
async fn shutdown_pauses_a_large_leaf_and_releases_the_storage_sweep() {
    let f = Fixture::new().await;
    let owner = f.owner(AgentStatus::Completed { summary: None });
    let leaf = f.leaf(&owner);
    write_scratch(&leaf, 1024);
    let watched = leaf.clone();
    let sweep = PausedSweep::start(&f, false, move || {
        fs::read_dir(&watched).unwrap().count() < 1025
    });
    let remaining = fs::read_dir(&leaf).unwrap().count();
    assert!((2..1025).contains(&remaining));
    assert!(f.runtime.storage_gc_lock.is_locked());
    assert!(!f.runtime.commit_gate_held());
    assert_eq!(
        f.runtime.pending_temp_cleanup().unwrap().unwrap().agent,
        owner.id
    );

    let runtime = f.runtime.clone();
    let shutdown = tokio::spawn(async move { runtime.shutdown().await });
    tokio::time::timeout(TEST_WAIT, f.runtime.shutdown.cancelled())
        .await
        .expect("runtime must signal shutdown in seconds");
    let report = sweep.finish();
    let stopped = tokio::time::timeout(TEST_WAIT, shutdown)
        .await
        .expect("shutdown must finish in seconds")
        .unwrap();
    assert!(stopped.surviving_agent_processes.is_empty());
    assert_eq!(report["agent_temp"]["entries"][0]["action"], "kept");
    assert_eq!(
        report["agent_temp"]["entries"][0]["reason"],
        "cleanup paused for shutdown"
    );
    assert_eq!(report["agent_temp"]["truncated"], true);
    assert!(!f.runtime.storage_gc_lock.is_locked());
    assert_eq!(fs::read_dir(&leaf).unwrap().count(), remaining);
    assert!(f.runtime.pending_temp_cleanup().unwrap().is_some());
}

#[tokio::test]
async fn preview_tolerates_a_concurrent_sweep_finishing_the_leaf() {
    let f = Fixture::new().await;
    let leaf = f.leaf(&f.owner(AgentStatus::Completed { summary: None }));
    write_scratch(&leaf, 1024);
    let preview = PausedSweep::start(&f, true, || true);
    assert!(leaf.is_dir());
    assert!(f.runtime.pending_temp_cleanup().unwrap().is_none());

    let cleanup = f.runtime.storage_gc(false).unwrap();
    assert_eq!(cleanup["agent_temp"]["entries"][0]["action"], "removed");
    assert!(!leaf.exists());
    let report = preview.finish();
    assert_eq!(report["agent_temp"]["entries"][0]["action"], "kept");
    assert_eq!(report["agent_temp"]["entries"][0]["reason"], "missing");
    assert!(f.runtime.pending_temp_cleanup().unwrap().is_none());
}

#[tokio::test]
async fn a_missing_or_replaced_root_preserves_an_expired_owners_receipt() {
    let f = Fixture::new().await;
    let owner = f.owner(AgentStatus::Completed { summary: None });
    let leaf = f.leaf(&owner);
    write_scratch(&leaf, 1024);
    drop(start_partial_cleanup(&f, owner.id, &leaf));
    expire_in_seconds(&f, owner.run);
    let receipt = f.runtime.store.meta(PENDING_TEMP_CLEANUP).unwrap().unwrap();
    let moved = f._temp.path().join("original-root");
    fs::rename(&f.root, &moved).unwrap();

    assert!(f.runtime.storage_gc(false).is_err());
    assert_eq!(
        f.runtime.store.meta(PENDING_TEMP_CLEANUP).unwrap(),
        Some(receipt.clone())
    );
    aether_core::agent_temp::prepare_root(&f.root, "gc-test").unwrap();
    fs::write(f.root.join("sentinel"), b"keep").unwrap();
    let error = f.runtime.storage_gc(false).unwrap_err();
    assert!(
        error.to_string().contains("temp root identity changed"),
        "{error}"
    );
    assert_eq!(
        f.runtime.store.meta(PENDING_TEMP_CLEANUP).unwrap(),
        Some(receipt)
    );
    assert_eq!(fs::read(f.root.join("sentinel")).unwrap(), b"keep");

    fs::rename(&f.root, f._temp.path().join("replacement-root")).unwrap();
    fs::rename(&moved, &f.root).unwrap();
    assert!(leaf.is_dir());
    assert_eq!(f.gc(false)["entries"][0]["action"], "removed");
    assert!(!leaf.exists());
    assert!(f.runtime.pending_temp_cleanup().unwrap().is_none());
}

#[tokio::test]
async fn a_markerless_receipt_reports_leftover_scratch_then_recovers_when_empty() {
    let f = Fixture::new().await;
    let owner = f.owner(AgentStatus::Completed { summary: None });
    let leaf = f.leaf(&owner);
    save_markerless_receipt(&f, &owner, &leaf);
    let scratch = leaf.join("keep");
    fs::write(&scratch, b"keep").unwrap();

    for dry_run in [true, false] {
        let error = f.runtime.storage_gc(dry_run).unwrap_err().to_string();
        assert!(error.contains(leaf.to_str().unwrap()), "{error}");
        assert!(error.contains("ownership marker"), "{error}");
        assert!(error.contains("move the remaining contents"), "{error}");
        assert_eq!(fs::read(&scratch).unwrap(), b"keep");
        assert!(f.runtime.pending_temp_cleanup().unwrap().is_some());
    }

    fs::rename(&scratch, f._temp.path().join("saved-scratch")).unwrap();
    assert_eq!(f.gc(true)["entries"][0]["action"], "would_remove");
    assert!(leaf.is_dir());
    assert!(f.runtime.pending_temp_cleanup().unwrap().is_some());
    assert_eq!(f.gc(false)["entries"][0]["action"], "removed");
    assert!(!leaf.exists());
    assert!(f.runtime.pending_temp_cleanup().unwrap().is_none());
}

#[tokio::test]
async fn a_receipt_from_another_instance_cannot_remove_a_markerless_leaf() {
    let f = Fixture::new().await;
    let owner = f.owner(AgentStatus::Completed { summary: None });
    let leaf = f.leaf(&owner);
    let mut receipt = save_markerless_receipt(&f, &owner, &leaf);
    receipt.instance = "other-instance".into();
    f.runtime
        .apply(Commit::new().mutate(Mutation::SetMeta {
            key: PENDING_TEMP_CLEANUP.into(),
            value: serde_json::to_string(&receipt).unwrap(),
        }))
        .unwrap();

    let preview = f.gc(true);
    assert_eq!(preview["entries"][0]["reason"], "foreign instance");
    assert_eq!(
        f.runtime.pending_temp_cleanup().unwrap().unwrap().instance,
        receipt.instance
    );
    let cleanup = f.gc(false);
    assert_eq!(cleanup["entries"][0]["reason"], "foreign instance");
    assert_eq!(cleanup["entries"][0]["action"], "kept");
    assert!(leaf.is_dir());
    assert!(f.runtime.pending_temp_cleanup().unwrap().is_none());
}

fn save_markerless_receipt(f: &Fixture, owner: &Agent, leaf: &Path) -> PendingTempCleanup {
    assert_eq!(fs::read_dir(leaf).unwrap().count(), 1);
    assert!(matches!(
        f.runtime
            .begin_temp_cleanup(&f.root, owner.id, None, false)
            .unwrap(),
        super::CleanupClaim::Owned(_)
    ));
    expire_in_seconds(f, owner.run);
    assert!(f.runtime.store.agent(owner.id).unwrap().is_none());
    fs::remove_file(leaf.join(MARKER)).unwrap();
    f.runtime.pending_temp_cleanup().unwrap().unwrap()
}

fn write_scratch(dir: &Path, count: usize) {
    assert!(dir.is_dir());
    assert!(count > 0);
    for i in 0..count {
        fs::write(dir.join(i.to_string()), b"scratch").unwrap();
    }
}

fn start_partial_cleanup(
    f: &Fixture,
    agent: AgentId,
    dir: &Path,
) -> aether_core::agent_temp::LeafCleanup {
    use aether_core::agent_temp::CleanupClaim;

    let initial = fs::read_dir(dir).unwrap().count();
    assert!(initial >= 1024);
    assert!(f.runtime.pending_temp_cleanup().unwrap().is_none());
    let CleanupClaim::Owned(mut cleanup) = f
        .runtime
        .begin_temp_cleanup(&f.root, agent, None, false)
        .unwrap()
    else {
        panic!("the owner must be admitted");
    };
    for _ in 0..initial + 16 {
        assert_eq!(
            f.runtime
                .temp_cleanup_batch(agent, &mut cleanup, false)
                .unwrap(),
            None
        );
        let remaining = fs::read_dir(dir).unwrap().count();
        if remaining < initial {
            assert!(remaining > 0, "the first removal batch must leave scratch");
            return *cleanup;
        }
    }
    panic!("cleanup did not start removing files");
}

fn expire_in_seconds(f: &Fixture, run: RunId) {
    let runtime = f.runtime.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let expiry = std::thread::spawn(move || {
        let cutoff = aether_core::time::now() + chrono::Duration::minutes(1);
        done_tx
            .send(runtime.expire_run_history(run, cutoff))
            .unwrap();
    });
    let result = done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("history expiry must acquire the gates between batches")
        .unwrap();
    assert!(
        matches!(result, aether_store::RunExpiry::Expired { .. }),
        "{result:?}"
    );
    expiry.join().unwrap();
}
