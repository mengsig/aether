use super::*;

struct Fixture {
    runtime: std::sync::Arc<Runtime>,
    conn: rusqlite::Connection,
    dir: tempfile::TempDir,
    _config: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let config = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(aether_store::SqliteStore::open(&path).unwrap());
        let (runtime, config) = crate::test_runtime_on(store, config, |config| {
            config.max_concurrent_turns = 0;
        })
        .await;
        let conn = rusqlite::Connection::open(&path).unwrap();
        aether_store::register_sql_functions(&conn).unwrap();
        Self {
            runtime,
            conn,
            dir,
            _config: config,
        }
    }

    fn hide_row(&self, agent: AgentId) -> String {
        let body = self
            .conn
            .query_row(
                "SELECT body FROM agents WHERE id=?1",
                [agent.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        self.set_body(agent, "{");
        assert!(self.runtime.store.agent(agent).is_err());
        body
    }

    fn set_body(&self, agent: AgentId, body: &str) {
        let changed = self
            .conn
            .execute(
                "UPDATE agents SET body=?1 WHERE id=?2",
                [body.to_owned(), agent.to_string()],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.runtime.shutdown.cancel();
    }
}

#[tokio::test]
async fn an_unreadable_ancestor_defers_the_handoff_until_it_can_be_read() {
    let fixture = Fixture::new().await;
    let runtime = &fixture.runtime;
    let parent = idle_agent(runtime, None).await;
    let child = idle_agent(runtime, Some(parent)).await;
    let parent_body = fixture.hide_row(parent);

    let pending = end_pending(runtime, child, completed());
    assert_eq!(
        runtime.disposition(first(child)),
        Some(Disposition::Deferred)
    );
    runtime.reap_ended_agent(pending);
    assert!(runtime.awaiting_reap.lock().contains(&first(child)));

    fixture.set_body(parent, &parent_body);
    Revival::OperatorWake.wake(runtime, child, parent);
    assert_eq!(
        runtime.current_holder(first(child)),
        Holder::Live(first(parent))
    );
    assert_eq!(stored(runtime), handed([(child, parent)]));
}

#[tokio::test]
async fn an_unreadable_worker_keeps_cleanup_pending_until_its_jobs_are_handed_up() {
    let fixture = Fixture::new().await;
    let runtime = &fixture.runtime;
    let parent = idle_agent(runtime, None).await;
    let child = idle_agent(runtime, Some(parent)).await;
    let jobs = runtime.tools.background().unwrap();
    let job = jobs
        .start(child, "sleep 30", &tool_context(child, fixture.dir.path()))
        .unwrap();
    let pending = end_pending(runtime, child, completed());
    let child_body = fixture.hide_row(child);

    runtime.reap_ended_agent(pending);
    assert!(runtime.awaiting_reap.lock().contains(&first(child)));
    assert_eq!(jobs.list(child).unwrap()[0].id, job.id);
    fixture.set_body(child, &child_body);
    Revival::OperatorWake.wake(runtime, child, parent);
    assert!(jobs.list(child).unwrap().is_empty());
    assert!(
        jobs.list(parent)
            .unwrap()
            .iter()
            .any(|status| status.id == job.id && status.running)
    );

    end_and_reap(runtime, child, failed());
    assert!(
        jobs.list(parent)
            .unwrap()
            .iter()
            .any(|status| status.id == job.id && status.running)
    );
    assert_eq!(jobs.stop_agent(parent).await, 1);
}

#[tokio::test]
async fn waking_a_failed_holder_retries_its_stop_after_a_failed_write() {
    let fixture = Fixture::new().await;
    let runtime = &fixture.runtime;
    let parent = idle_agent(runtime, None).await;
    let child = idle_agent(runtime, Some(parent)).await;
    end_and_reap(runtime, child, completed());
    fixture
        .conn
        .execute_batch(
            "CREATE TRIGGER fail_process_stop BEFORE UPDATE OF value ON meta
         WHEN NEW.key LIKE 'process_hand_up/%' AND NEW.value = 'stopped'
         BEGIN SELECT RAISE(ABORT, 'injected process stop failure'); END;",
        )
        .unwrap();

    end_and_reap(runtime, parent, failed());
    assert!(runtime.awaiting_reap.lock().contains(&first(parent)));
    assert_eq!(stored(runtime), handed([(child, parent)]));
    fixture
        .conn
        .execute_batch("DROP TRIGGER fail_process_stop;")
        .unwrap();

    let woken = runtime.wake_agent(parent, Actor::user()).unwrap();
    assert_eq!(woken.process_owner(), first(parent));
    assert!(!runtime.awaiting_reap.lock().contains(&first(parent)));
    assert_eq!(
        runtime.disposition(first(child)),
        Some(Disposition::Stopped)
    );
    assert_eq!(runtime.current_holder(first(child)), Holder::Nobody);
}

#[tokio::test]
async fn cancelled_cleanup_retries_after_an_unreadable_handed_up_child() {
    let fixture = Fixture::new().await;
    let runtime = &fixture.runtime;
    let parent = idle_agent(runtime, None).await;
    let child = idle_agent(runtime, Some(parent)).await;
    end_and_reap(runtime, child, completed());
    let body = fixture.hide_row(child);
    let jobs = runtime.tools.background().unwrap();
    let job = jobs
        .start(
            parent,
            "sleep 30",
            &tool_context(parent, fixture.dir.path()),
        )
        .unwrap();
    runtime.resources.quarantine(
        parent,
        vec![aether_core::tool::ResourceKey("port/8000".into())],
    );
    let pending = end_pending(runtime, parent, AgentStatus::Cancelled { reason: None });
    assert!(runtime.resources.quarantined_keys(parent).is_empty());
    runtime.reap_ended_agent(pending);
    assert!(runtime.awaiting_reap.lock().contains(&first(parent)));
    assert!(
        jobs.list(parent)
            .unwrap()
            .iter()
            .any(|status| status.id == job.id && status.running)
    );

    fixture.set_body(child, &body);
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        while runtime.awaiting_reap.lock().contains(&first(parent)) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("terminal cleanup retries without a wake");
    assert!(jobs.list(parent).unwrap().is_empty());
    assert_eq!(
        runtime.disposition(first(child)),
        Some(Disposition::Stopped)
    );
}

#[tokio::test]
async fn a_skipped_parents_wake_does_not_take_a_deferred_handoff() {
    let fixture = Fixture::new().await;
    let runtime = &fixture.runtime;
    let grandparent = idle_agent(runtime, None).await;
    let parent = idle_agent(runtime, Some(grandparent)).await;
    let child = idle_agent(runtime, Some(parent)).await;
    end_and_reap(runtime, parent, failed());
    let body = fixture.hide_row(parent);
    let pending = end_pending(runtime, child, completed());
    assert_eq!(
        runtime.disposition(first(child)),
        Some(Disposition::Deferred)
    );

    fixture.set_body(parent, &body);
    runtime.wake_agent(parent, Actor::user()).unwrap();
    runtime.reap_ended_agent(pending);
    assert_eq!(
        runtime.disposition(first(child)),
        Some(Disposition::HandedTo(first(grandparent)))
    );
    assert_eq!(
        runtime.current_holder(first(child)),
        Holder::Live(first(grandparent))
    );
}
