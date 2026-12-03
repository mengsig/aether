use super::*;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

async fn start(dir: &Path) -> Arc<Runtime> {
    let path = dir.join("state.db");
    let store = Arc::new(aether_store::SqliteStore::open(&path).unwrap());
    let registry = aether_tools::ToolRegistry::with_builtins();
    let retained = Runtime::retained_background_origins(store.as_ref()).unwrap();
    registry
        .background()
        .unwrap()
        .recover_host_jobs_preserving(&path, |run| retained.contains(&run))
        .unwrap();
    Runtime::start_with_engines(
        crate::RuntimeConfig {
            max_concurrent_turns: 0,
            default_model: Some(aether_core::model::ModelRef::new(
                "anthropic",
                "claude-sonnet-5-5",
            )),
            ..Default::default()
        },
        store,
        Arc::new(aether_model::Models::load(Some(dir.into())).unwrap()),
        Arc::new(registry),
        None,
        Default::default(),
    )
    .await
    .unwrap()
}

async fn read_ready(path: &Path) -> String {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            match std::fs::read_to_string(path) {
                Ok(text) if !text.is_empty() => return text,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("cannot read {}: {error}", path.display()),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{} never appeared", path.display()))
}

fn alive(pid: u32) -> bool {
    assert!(pid > 1);
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| !stat.contains(") Z "))
}

#[tokio::test]
#[ignore = "subprocess for deferred_journal_job_survives_a_crash_before_the_handoff"]
async fn leave_deferred_journal_job() {
    let dir = std::path::PathBuf::from(std::env::var_os("AETHER_REVIVAL_CRASH_DIR").unwrap());
    let runtime = start(&dir).await;
    runtime.shutdown.cancel();
    let grandparent = idle_agent(&runtime, None).await;
    let parent = idle_agent(&runtime, Some(grandparent)).await;
    let child = idle_agent(&runtime, Some(parent)).await;
    let jobs = runtime.tools.background().unwrap();
    jobs.start(
        child,
        "echo $$ > pid.tmp && mv pid.tmp pid; exec sleep 60",
        &tool_context(child, &dir),
    )
    .unwrap();
    let pid: u32 = read_ready(&dir.join("pid")).await.trim().parse().unwrap();
    assert!(alive(pid));
    let conn = rusqlite::Connection::open(dir.join("state.db")).unwrap();
    aether_store::register_sql_functions(&conn).unwrap();
    let saved: String = conn
        .query_row(
            "SELECT body FROM agents WHERE id=?1",
            [parent.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let change = |body: &str| {
        let count = conn
            .execute(
                "UPDATE agents SET body=?1 WHERE id=?2",
                [body, &parent.to_string()],
            )
            .unwrap();
        assert_eq!(count, 1);
    };
    change("{");
    let _unreaped = end_pending(&runtime, child, completed());
    assert_eq!(
        runtime.disposition(first(child)),
        Some(Disposition::Deferred)
    );
    change(&saved);
    if std::env::var_os("AETHER_REVIVAL_FAIL_PARENT").is_some() {
        let _unreaped_parent = end_pending(&runtime, parent, failed());
        assert_eq!(
            runtime.disposition(first(child)),
            Some(Disposition::HandedTo(first(parent)))
        );
    }

    let message = serde_json::to_string(&(grandparent, parent, child, pid)).unwrap();
    std::fs::write(dir.join("ready.tmp"), message).unwrap();
    std::fs::rename(dir.join("ready.tmp"), dir.join("ready")).unwrap();
    tokio::time::sleep(Duration::from_secs(15)).await;
    panic!("the crash test never stopped its subprocess");
}

struct CleanupJournal(std::path::PathBuf);

impl Drop for CleanupJournal {
    fn drop(&mut self) {
        let jobs = aether_tools::background::BackgroundProcesses::new();
        if let Err(error) = jobs.recover_host_jobs(&self.0) {
            eprintln!("crash fixture cleanup: {error}");
        }
    }
}

async fn crash(dir: &Path, failing_parent: bool) -> (AgentId, AgentId, AgentId, u32) {
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .env_remove("AETHER_REVIVAL_FAIL_PARENT")
        .args([
            "--exact",
            "commands::termination::processes::tests::revival::crash_journal::leave_deferred_journal_job",
            "--ignored",
        ])
        .env("AETHER_REVIVAL_CRASH_DIR", dir)
        .kill_on_drop(true);
    if failing_parent {
        command.env("AETHER_REVIVAL_FAIL_PARENT", "1");
    }
    let mut daemon = command.spawn().unwrap();
    let ready = read_ready(&dir.join("ready")).await;
    let (grandparent, parent, child, pid) = serde_json::from_str(&ready).unwrap();
    daemon.kill().await.unwrap();
    assert!(alive(pid), "the crashed runtime left a live journaled job");
    (grandparent, parent, child, pid)
}

#[tokio::test]
async fn deferred_journal_job_survives_a_crash_before_the_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let _cleanup = CleanupJournal(dir.path().join("state.db"));
    let (_, parent, child, pid) = crash(dir.path(), false).await;
    let runtime = start(dir.path()).await;
    runtime.shutdown.cancel();
    assert_eq!(
        runtime.current_holder(first(child)),
        Holder::Live(first(parent))
    );
    assert_eq!(
        runtime
            .tools
            .background()
            .unwrap()
            .recovered_runs()
            .unwrap(),
        [first(child)]
    );
    assert!(
        alive(pid),
        "startup recovered the hand-off without stopping its job"
    );
    Revival::OperatorWake.wake(&runtime, child, parent);
    end_and_reap(&runtime, child, failed());
    assert!(alive(pid), "the revived worker never acquired the job");

    end_and_reap(&runtime, parent, failed());
    tokio::time::timeout(Duration::from_secs(6), async {
        while alive(pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the job stops with its holder");
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_deferred_journal_job_stops_with_its_failed_holder_after_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let _cleanup = CleanupJournal(dir.path().join("state.db"));
    let (grandparent, parent, child, pid) = crash(dir.path(), true).await;

    let runtime = start(dir.path()).await;
    runtime.shutdown.cancel();
    assert!(runtime.store.agent(grandparent).unwrap().unwrap().is_live());
    assert!(matches!(
        runtime.store.agent(parent).unwrap().unwrap().status,
        AgentStatus::Failed { .. }
    ));
    assert_eq!(
        runtime.disposition(first(child)),
        Some(Disposition::Stopped)
    );
    assert!(
        runtime
            .tools
            .background()
            .unwrap()
            .recovered_runs()
            .unwrap()
            .is_empty()
    );
    assert!(
        !alive(pid),
        "the job must stop with its holder while the grandparent lives"
    );
    runtime.shutdown().await;
}
