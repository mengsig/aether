use super::*;
use aether_core::agent::{PROCESS_AGENT_ENV, PROCESS_GENERATION_ENV, PROCESS_KEEP_ENV};
use std::process::{Child, Command};
use std::time::Duration;

struct NativeProcess(Child);

impl NativeProcess {
    fn start(run: ProcessOwner) -> Self {
        let child = Command::new("setsid")
            .args(["sleep", "30"])
            .env(PROCESS_AGENT_ENV, run.agent.to_string())
            .env(PROCESS_GENERATION_ENV, run.generation.to_string())
            .env_remove(PROCESS_KEEP_ENV)
            .spawn()
            .unwrap();
        assert!(child.id() > 1);
        Self(child)
    }

    fn assert_alive(&mut self) {
        assert!(
            self.0.try_wait().unwrap().is_none(),
            "process {} was stopped by the wrong run",
            self.0.id()
        );
    }

    async fn assert_stopped(&mut self) {
        let pid = self.0.id();
        tokio::time::timeout(Duration::from_secs(6), async {
            while self.0.try_wait().unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("process {pid} was not stopped by its owner"));
    }
}

impl Drop for NativeProcess {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[tokio::test]
async fn a_revived_worker_stops_its_process_while_the_ancestor_keeps_the_first_runs_process() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let parent = idle_agent(&runtime, None).await;
    let child = idle_agent(&runtime, Some(parent)).await;
    let mut handed_up = NativeProcess::start(first(child));
    end_and_reap(&runtime, child, completed());
    Revival::OperatorWake.wake(&runtime, child, parent);
    let mut revived = NativeProcess::start(run_of(&runtime, child));
    handed_up.assert_alive();
    revived.assert_alive();

    end_and_reap(&runtime, child, failed());
    revived.assert_stopped().await;
    handed_up.assert_alive();
    end_and_reap(&runtime, parent, failed());
    handed_up.assert_stopped().await;
}

#[tokio::test]
async fn a_crash_during_overlapping_runs_preserves_the_original_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let config = tempfile::tempdir().unwrap();
    let store = || std::sync::Arc::new(aether_store::SqliteStore::open(&path).unwrap());
    let (before, config) = crate::test_runtime_on(store(), config, |_| {}).await;
    before.shutdown.cancel();
    let root = idle_agent(&before, None).await;
    let parent = idle_agent(&before, Some(root)).await;
    let (child, task) = create_task_child(&before, parent);
    let mut handed_up = NativeProcess::start(first(child));
    let (_, pending) = complete_task_child(&before, child, task, true);
    // The parent ends before the child settles its first run.
    end_and_reap(&before, parent, completed());
    before.wake_agent(parent, Actor::user()).unwrap();
    Revival::ParentMessage.wake(&before, child, parent);
    before.reap_ended_agent(pending);
    let mut revived = NativeProcess::start(run_of(&before, child));
    assert_eq!(
        before.current_holder(first(child)),
        Holder::Live(first(root))
    );
    drop(before);

    let (after, _config) = crate::test_runtime_on(store(), config, |_| {}).await;
    after.shutdown.cancel();
    assert_eq!(
        after.current_holder(first(child)),
        Holder::Live(first(root))
    );
    assert_eq!(run_of(&after, child), ProcessOwner::new(child, 1));
    handed_up.assert_alive();
    revived.assert_alive();

    end_and_reap(&after, child, completed());
    end_and_reap(&after, parent, failed());
    revived.assert_stopped().await;
    handed_up.assert_alive();
    end_and_reap(&after, root, failed());
    handed_up.assert_stopped().await;
}

#[tokio::test]
async fn a_worker_can_be_revived_after_its_handoff_is_recovered() {
    for revival in [Revival::OperatorWake, Revival::ParentMessage] {
        let store = std::sync::Arc::new(aether_store::SqliteStore::open_in_memory().unwrap());
        let config = tempfile::tempdir().unwrap();
        let (before, config) = crate::test_runtime_on(store.clone(), config, |_| {}).await;
        before.shutdown.cancel();
        let parent = idle_agent(&before, None).await;
        let (child, task) = create_task_child(&before, parent);
        let mut handed_up = NativeProcess::start(first(child));
        let _unreaped = complete_task_child(&before, child, task, true);
        assert_eq!(stored(&before), handed([(child, parent)]));
        drop(before);

        let (after, _config) = crate::test_runtime_on(store, config, |_| {}).await;
        after.shutdown.cancel();
        revival.wake(&after, child, parent);
        assert_eq!(
            after.current_holder(first(child)),
            Holder::Live(first(parent))
        );
        end_and_reap(&after, child, failed());
        handed_up.assert_alive();
        end_and_reap(&after, parent, failed());
        handed_up.assert_stopped().await;
    }
}

#[tokio::test]
async fn a_delayed_failure_sweep_spares_the_handed_up_process_after_two_wakes() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let parent = idle_agent(&runtime, None).await;
    let child = idle_agent(&runtime, Some(parent)).await;
    end(&runtime, child, failed());
    let first_run = first(child);
    let ends = runtime.current_ends(&[first_run]);
    let eligible = |run| runtime.still_stopping(run, ends.get(&run));
    assert!(
        eligible(first_run),
        "the failure originally authorized the sweep"
    );

    runtime.wake_agent(child, Actor::user()).unwrap();
    assert_eq!(run_of(&runtime, child), first_run);
    let mut process = NativeProcess::start(first_run);
    end_and_reap(&runtime, child, completed());
    Revival::OperatorWake.wake(&runtime, child, parent);
    assert_eq!(
        runtime.current_holder(first_run),
        Holder::Live(first(parent))
    );
    assert!(!eligible(first_run));
    let report = aether_engine::reap::reap_agents(
        &[first_run],
        Duration::ZERO,
        eligible,
        &runtime.spawn_gates(),
    )
    .await;
    assert!(report.is_empty(), "{report:?}");
    process.assert_alive();

    end_and_reap(&runtime, parent, failed());
    process.assert_stopped().await;
}
