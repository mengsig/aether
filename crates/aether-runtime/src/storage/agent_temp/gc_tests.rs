use crate::Runtime;
use aether_core::{
    agent::{Agent, AgentConfig, AgentStats, AgentStatus, Role, Scope},
    id::{AgentId, RunId},
    model::ModelRef,
};
use aether_store::{Commit, Mutation};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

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
    runtime.shutdown.cancel();
    tokio::task::yield_now().await;
    (runtime, config)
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
    let report = restarted.storage_gc(false).unwrap();
    assert_eq!(report["agent_temp"]["entries"][0]["action"], "removed");
    assert!(!leaf.exists());
    assert!(restarted.pending_temp_cleanup().unwrap().is_none());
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
