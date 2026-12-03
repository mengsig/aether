use super::*;
use aether_core::time::now;
use aether_store::Mutation;

mod revival;

async fn idle_agent(runtime: &Runtime, parent: Option<AgentId>) -> AgentId {
    let (agent, _) = runtime
        .create_agent(
            crate::CreateAgentSpec {
                role: "worker".into(),
                parent,
                config: Some(aether_core::agent::AgentConfig {
                    effort: Some(aether_core::model::Effort::Low),
                    ..Default::default()
                }),
                start: false,
                ..Default::default()
            },
            Actor::user(),
        )
        .unwrap();
    agent.id
}

/// Move an idle agent to `status`, through a turn when only a turn can end so.
fn end(runtime: &Runtime, agent: AgentId, status: AgentStatus) {
    let mut row = runtime.store.agent(agent).unwrap().unwrap();
    if matches!(status, AgentStatus::Completed { .. }) {
        row.transition(AgentStatus::Ready, now()).unwrap();
        row.transition(AgentStatus::Running, now()).unwrap();
    }
    row.transition(status, now()).unwrap();
    runtime
        .apply(Commit::new().mutate(Mutation::UpsertAgent(row)))
        .unwrap();
}

fn completed() -> AgentStatus {
    AgentStatus::Completed { summary: None }
}

/// The first run of `agent`: the only one of an agent never woken past a completion.
fn first(agent: AgentId) -> ProcessOwner {
    ProcessOwner::first(agent)
}

fn firsts<const N: usize>(agents: [AgentId; N]) -> Vec<ProcessOwner> {
    agents.into_iter().map(first).collect()
}

/// Record that the first run of each `from` handed up to the first run of its `to`.
fn hand_up<const N: usize>(runtime: &Runtime, hand_ups: [(AgentId, AgentId); N]) {
    let mut dispositions = runtime.process_dispositions.lock();
    for (from, to) in hand_ups {
        dispositions.insert(first(from), Disposition::HandedTo(first(to)));
    }
}

fn handed<const N: usize>(
    hand_ups: [(AgentId, AgentId); N],
) -> HashMap<ProcessOwner, ProcessOwner> {
    hand_ups
        .into_iter()
        .map(|(from, to)| (first(from), first(to)))
        .collect()
}

/// An end owns the reaped agents that handed up to it, directly or through
/// other reaped ones; not a live one, nor what a live one holds.
#[tokio::test]
async fn an_end_owns_what_reaped_agents_handed_to_it() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let root = idle_agent(&runtime, None).await;
    let child = idle_agent(&runtime, Some(root)).await;
    let done = idle_agent(&runtime, Some(child)).await;
    let live = idle_agent(&runtime, Some(child)).await;
    let under_live = idle_agent(&runtime, Some(live)).await;
    let under_done = idle_agent(&runtime, Some(done)).await;
    let stopped = idle_agent(&runtime, Some(child)).await;
    end(&runtime, done, completed());
    end(&runtime, under_live, completed());
    end(&runtime, under_done, completed());
    end(&runtime, stopped, AgentStatus::Failed { error: "x".into() });
    end(&runtime, child, AgentStatus::Failed { error: "x".into() });
    hand_up(
        &runtime,
        [(done, child), (under_live, live), (under_done, done)],
    );

    let _hold = runtime.hold();
    let owned = runtime.owned_runs(first(child));
    assert_eq!(
        owned,
        firsts([child, done, under_done]),
        "a stopped agent handed nothing"
    );
    assert_eq!(runtime.owned_runs(first(live)), firsts([live, under_live]));
}

/// A failed agent woken after a child handed up past it does not take that
/// child's processes, and the ancestor that took them keeps them meanwhile.
#[tokio::test]
async fn a_hand_up_stays_with_its_owner_when_a_skipped_agent_wakes() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let grandparent = idle_agent(&runtime, None).await;
    let parent = idle_agent(&runtime, Some(grandparent)).await;
    let child = idle_agent(&runtime, Some(parent)).await;
    end(&runtime, parent, AgentStatus::Failed { error: "x".into() });
    end(&runtime, child, completed());
    let hold = runtime.hold();
    assert_eq!(
        runtime.handed_up_to(&hold, first(child)),
        Some(first(grandparent))
    );
    hand_up(&runtime, [(child, grandparent)]);
    drop(hold);

    end(&runtime, parent, AgentStatus::Ready);
    let _hold = runtime.hold();
    assert_eq!(runtime.owned_runs(first(parent)), firsts([parent]));
    assert_eq!(
        runtime.owned_runs(first(grandparent)),
        firsts([grandparent, child]),
        "past the live parent"
    );
}

/// A completed agent hands up to its nearest live ancestor, past ended ones;
/// one that failed, or has none live, hands up nothing.
#[tokio::test]
async fn only_a_completed_agent_with_a_live_ancestor_hands_up() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let root = idle_agent(&runtime, None).await;
    let middle = idle_agent(&runtime, Some(root)).await;
    let leaf = idle_agent(&runtime, Some(middle)).await;
    let failed = idle_agent(&runtime, Some(root)).await;
    end(&runtime, middle, completed());
    end(&runtime, leaf, completed());
    end(&runtime, failed, AgentStatus::Failed { error: "x".into() });
    let hold = runtime.hold();

    assert_eq!(
        runtime.handed_up_to(&hold, first(leaf)),
        Some(first(root)),
        "past the ended parent"
    );
    assert_eq!(
        runtime.handed_up_to(&hold, first(middle)),
        Some(first(root))
    );
    assert_eq!(
        runtime.handed_up_to(&hold, first(failed)),
        None,
        "a failure stops its own"
    );

    drop(hold);
    end(&runtime, root, completed());
    let hold = runtime.hold();
    assert_eq!(
        runtime.handed_up_to(&hold, first(leaf)),
        None,
        "no live ancestor is left"
    );
    assert_eq!(
        runtime.handed_up_to(&hold, first(root)),
        None,
        "a root has no one to hand to"
    );
}

/// An ended agent whose reap is still to come keeps what is handed to it:
/// its own reap decides, so a sweep never takes what it already handed on.
#[tokio::test]
async fn an_ancestor_awaiting_its_reap_still_owns_what_is_handed_up() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let grandparent = idle_agent(&runtime, None).await;
    let parent = idle_agent(&runtime, Some(grandparent)).await;
    let child = idle_agent(&runtime, Some(parent)).await;
    end(&runtime, parent, AgentStatus::Failed { error: "x".into() });
    end(&runtime, child, completed());

    let hold = runtime.hold();
    runtime
        .awaiting_reap
        .lock()
        .extend([first(parent), first(child)]);
    assert_eq!(
        runtime.handed_up_to(&hold, first(child)),
        Some(first(parent)),
        "the failed parent's reap is to come"
    );
    hand_up(&runtime, [(child, parent)]);
    assert_eq!(
        runtime.owned_runs(first(parent)),
        firsts([parent]),
        "a child whose reap is to come is not swept"
    );

    runtime.awaiting_reap.lock().remove(&first(child));
    assert_eq!(runtime.owned_runs(first(parent)), firsts([parent, child]));
    runtime.awaiting_reap.lock().remove(&first(parent));
    assert_eq!(
        runtime.handed_up_to(&hold, first(child)),
        Some(first(grandparent)),
        "past the parent once it is reaped"
    );
    runtime.awaiting_reap.lock().insert(first(parent));
    drop(hold);
    assert_eq!(
        runtime.settle_owner(first(parent)),
        None,
        "the owner's own reap reports it"
    );
}

/// What reaches an owner that has since been reaped went on with its own
/// hand-up, past every reaped hop; to no one once a stop took it.
#[tokio::test]
async fn a_late_hand_up_settles_with_the_live_owner_it_would_have_reached() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let root = idle_agent(&runtime, None).await;
    let upper = idle_agent(&runtime, Some(root)).await;
    let middle = idle_agent(&runtime, Some(upper)).await;
    assert_eq!(runtime.settle_owner(first(middle)), Some(first(middle)));

    end(&runtime, middle, completed());
    end(&runtime, upper, completed());
    hand_up(&runtime, [(middle, upper), (upper, root)]);
    assert_eq!(
        runtime.settle_owner(first(middle)),
        Some(first(root)),
        "past two reaped owners"
    );

    end(&runtime, root, AgentStatus::Cancelled { reason: None });
    assert_eq!(
        runtime.settle_owner(first(middle)),
        None,
        "the root holds nothing"
    );
    runtime.process_dispositions.lock().remove(&first(upper));
    assert_eq!(runtime.settle_owner(first(middle)), None, "a stop took it");
}

/// A start after a crash sweeps an ended agent no live agent holds; a live
/// one keeps its own, a completed one's stay with its nearest live ancestor,
/// recorded as holding them, and an agent this store never ran is left alone.
#[tokio::test]
async fn a_daemon_sweep_takes_only_what_no_live_agent_holds() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let root = idle_agent(&runtime, None).await;
    let middle = idle_agent(&runtime, Some(root)).await;
    let leaf = idle_agent(&runtime, Some(middle)).await;
    let failed = idle_agent(&runtime, Some(root)).await;
    let done_root = idle_agent(&runtime, None).await;
    let under_done = idle_agent(&runtime, Some(done_root)).await;
    for agent in [middle, leaf, done_root, under_done] {
        end(&runtime, agent, completed());
    }
    end(&runtime, failed, AgentStatus::Failed { error: "x".into() });
    let mut found = vec![
        root,
        middle,
        leaf,
        failed,
        done_root,
        under_done,
        AgentId::new(),
    ];
    found.sort_unstable();
    let found: Vec<ProcessOwner> = found.into_iter().map(first).collect();

    let mut expected = firsts([failed, done_root, under_done]);
    expected.sort_unstable();
    assert_eq!(runtime.unheld_runs(&found), expected);
    let recorded = runtime.recorded_hand_ups();
    assert_eq!(
        recorded,
        handed([(middle, root), (leaf, root)]),
        "past the completed middle"
    );
}

/// A start after a crash cannot tell whether a parent that failed, before or
/// after its child completed, held what the child left, so it leaves it with
/// the live grandparent rather than stop what that agent may still hold.
#[tokio::test]
async fn a_daemon_sweep_spares_what_a_failed_parent_may_not_have_held() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let grandparent = idle_agent(&runtime, None).await;
    let parent = idle_agent(&runtime, Some(grandparent)).await;
    let before = idle_agent(&runtime, Some(parent)).await;
    let after = idle_agent(&runtime, Some(parent)).await;
    let pause = || std::thread::sleep(std::time::Duration::from_millis(5));
    end(&runtime, before, completed());
    pause();
    end(&runtime, parent, AgentStatus::Failed { error: "x".into() });
    pause();
    end(&runtime, after, completed());
    let mut found = firsts([parent, before, after]);
    found.sort_unstable();

    assert_eq!(runtime.unheld_runs(&found), firsts([parent]));
    assert_eq!(
        runtime.recorded_hand_ups(),
        handed([(before, grandparent), (after, grandparent)]),
        "past the failed parent, whenever it failed"
    );
}

/// A detached process tagged with `agent`, as one its engine left would be.
#[cfg(target_os = "linux")]
fn tagged_leftover(agent: AgentId) -> std::process::Child {
    std::process::Command::new("setsid")
        .args(["sleep", "30"])
        .env(aether_core::agent::PROCESS_AGENT_ENV, agent.to_string())
        .stdin(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

#[cfg(target_os = "linux")]
async fn processes_visible(runs: &[ProcessOwner], processes: &[std::process::Child]) -> bool {
    for _ in 0..100 {
        let found = aether_engine::reap::live_processes(runs).await;
        if processes
            .iter()
            .all(|child| found.iter().any(|p| p.pid == child.id()))
        {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    false
}

#[cfg(target_os = "linux")]
fn collect_alive(processes: &mut [std::process::Child]) -> Vec<bool> {
    processes
        .iter_mut()
        .map(|child| {
            let alive = child.try_wait().unwrap().is_none();
            if alive {
                child.kill().unwrap();
            }
            child.wait().unwrap();
            alive
        })
        .collect()
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shutdown_reaps_live_and_handed_up_processes_but_spares_foreign_and_kept() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    let (foreign_runtime, _foreign_config) = crate::test_runtime(|_| {}).await;
    let live = idle_agent(&runtime, None).await;
    let child = idle_agent(&runtime, Some(live)).await;
    let imported = idle_agent(&runtime, None).await;
    let foreign = idle_agent(&foreign_runtime, None).await;
    end(&runtime, child, completed());
    let mut row = runtime.store.agent(imported).unwrap().unwrap();
    row.status = AgentStatus::Imported {
        was: aether_core::agent::AgentStatusKind::Completed,
    };
    runtime
        .apply(Commit::new().mutate(Mutation::UpsertAgent(row)))
        .unwrap();

    let mut processes = vec![
        tagged_leftover(live),
        tagged_leftover(child),
        tagged_leftover(imported),
        tagged_leftover(foreign),
        std::process::Command::new("setsid")
            .args(["sleep", "30"])
            .env(aether_core::agent::PROCESS_AGENT_ENV, live.to_string())
            .env("AETHER_KEEP_PROCESS", "1")
            .spawn()
            .unwrap(),
    ];
    let ready = processes_visible(&firsts([live, child, imported, foreign]), &processes[..4]).await;
    let outcome =
        tokio::time::timeout(std::time::Duration::from_secs(10), runtime.shutdown()).await;
    let alive = collect_alive(&mut processes);
    let outcome = outcome.expect("shutdown finishes after reaping the agents");
    assert!(ready, "the tagged processes became visible before shutdown");
    assert_eq!(alive, [false, false, true, true, true]);
    assert!(outcome.surviving_agent_processes.is_empty());
}

/// Hold a spawn in the engine gate for a second, then wake `agent` from it:
/// a sweep that reaches its first round meanwhile waits for the spawn.
#[cfg(target_os = "linux")]
fn wake_from_a_held_spawn(runtime: &Runtime, agent: AgentId) -> std::thread::JoinHandle<bool> {
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (gate, store) = (runtime.engine_spawns.clone(), runtime.store.clone());
    let spawning = std::thread::spawn(move || {
        gate.spawn(
            || false,
            || {
                started_tx.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_secs(1));
                let mut row = store.agent(agent).unwrap().unwrap();
                row.transition(AgentStatus::Ready, now()).unwrap();
                store
                    .commit(Commit::new().mutate(Mutation::UpsertAgent(row)))
                    .unwrap();
            },
        )
        .is_ok()
    });
    started_rx.recv().unwrap();
    spawning
}

/// Whether `child` still runs; it is killed and reaped either way.
#[cfg(target_os = "linux")]
fn still_running(mut child: std::process::Child) -> bool {
    let alive = child.try_wait().unwrap().is_none();
    child.kill().unwrap();
    child.wait().unwrap();
    alive
}

/// A daemon sweep holds the spawn gates through each round, so a wake that
/// lands while the round waits for them spares the woken agent's processes.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_daemon_sweep_spares_an_agent_woken_before_its_round() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let agent = idle_agent(&runtime, None).await;
    end(&runtime, agent, AgentStatus::Failed { error: "x".into() });
    let leftover = tagged_leftover(agent);
    let waking = wake_from_a_held_spawn(&runtime, agent);

    runtime.reap_unheld_agent_processes().await;
    assert!(waking.join().unwrap(), "the held spawn ran");
    assert!(
        still_running(leftover),
        "the agent woken before the round keeps its server"
    );
}

/// A completed child swept for want of a live ancestor is spared once that
/// ancestor wakes before the round, and is recorded as handed up to it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_daemon_sweep_spares_a_child_whose_ancestor_wakes_before_its_round() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let parent = idle_agent(&runtime, None).await;
    let child = idle_agent(&runtime, Some(parent)).await;
    end(&runtime, child, completed());
    end(&runtime, parent, AgentStatus::Failed { error: "x".into() });
    let leftover = tagged_leftover(child);
    let waking = wake_from_a_held_spawn(&runtime, parent);

    runtime.reap_unheld_agent_processes().await;
    assert!(waking.join().unwrap(), "the held spawn ran");
    assert!(
        still_running(leftover),
        "the woken parent holds its child's server"
    );
    assert_eq!(
        runtime.disposition(first(child)),
        Some(Disposition::HandedTo(first(parent)))
    );
}

/// A parent woken before the round spares its child, but if it fails again
/// before the sweep records the hand-up, the sweep goes back for the child.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_daemon_sweep_takes_a_childs_server_back_from_an_ancestor_that_ended_again() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let parent = idle_agent(&runtime, None).await;
    let child = idle_agent(&runtime, Some(parent)).await;
    end(&runtime, child, completed());
    end(&runtime, parent, AgentStatus::Failed { error: "x".into() });
    let mut leftover = tagged_leftover(child);
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let owner = runtime.clone();
    let waking = std::thread::spawn(move || {
        let set = |status: AgentStatus| {
            let mut row = owner.store.agent(parent).unwrap().unwrap();
            row.transition(status, now()).unwrap();
            owner
                .store
                .commit(Commit::new().mutate(Mutation::UpsertAgent(row)))
                .unwrap();
        };
        let hold = owner
            .engine_spawns
            .spawn(
                || false,
                || {
                    started_tx.send(()).unwrap();
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    set(AgentStatus::Ready);
                    // Kept past the round, so the sweep records nothing before the end below.
                    owner.hold()
                },
            )
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        set(AgentStatus::Failed {
            error: "again".into(),
        });
        drop(hold);
    });
    started_rx.recv().unwrap();

    runtime.reap_unheld_agent_processes().await;
    waking.join().unwrap();
    let stopped = (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(50));
        leftover.try_wait().unwrap().is_some()
    });
    if !stopped {
        leftover.kill().unwrap();
        leftover.wait().unwrap();
    }
    assert!(stopped, "no live agent holds the child's server any more");
    assert!(
        runtime.recorded_hand_ups().is_empty(),
        "no hand-up outlived its holder"
    );
}

/// What a daemon sweep makes of a completed child under a root, once `sql`
/// has changed its completed parent's row: the unheld agents and hand-ups.
async fn sweep_after_parent_row(
    sql: &str,
) -> (Vec<ProcessOwner>, HashMap<ProcessOwner, ProcessOwner>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let runtime = Runtime::start_with_engines(
        crate::RuntimeConfig {
            max_concurrent_turns: 0,
            default_model: Some(aether_core::model::ModelRef::new(
                "anthropic",
                "claude-sonnet-5-5",
            )),
            ..Default::default()
        },
        std::sync::Arc::new(aether_store::SqliteStore::open(&path).unwrap()),
        std::sync::Arc::new(aether_model::Models::load(Some(dir.path().into())).unwrap()),
        std::sync::Arc::new(aether_tools::ToolRegistry::with_builtins()),
        None,
        Default::default(),
    )
    .await
    .unwrap();
    runtime.shutdown.cancel();
    let root = idle_agent(&runtime, None).await;
    let parent = idle_agent(&runtime, Some(root)).await;
    let child = idle_agent(&runtime, Some(parent)).await;
    end(&runtime, child, completed());
    end(&runtime, parent, completed());
    let conn = rusqlite::Connection::open(&path).unwrap();
    aether_store::register_sql_functions(&conn).unwrap();
    let changed = conn.execute(sql, [parent.to_string()]).unwrap();
    assert_eq!(changed, 1, "the parent's row changed");

    let unheld = runtime.unheld_runs(&[first(child)]);
    let handed = runtime.recorded_hand_ups();
    (unheld, handed)
}

/// An ancestry that cannot be read does not show that no one holds a completed
/// child's processes, so a daemon sweep spares them and records no owner.
#[tokio::test]
async fn a_daemon_sweep_spares_a_child_whose_ancestry_is_unreadable() {
    let (unheld, handed) = sweep_after_parent_row("UPDATE agents SET body='{' WHERE id=?1").await;
    assert!(unheld.is_empty(), "spared");
    assert!(handed.is_empty(), "no owner is known");
}

/// An agent gone from the store since it was found has no ancestry to read.
#[tokio::test]
async fn an_agent_gone_from_the_store_has_no_known_holder() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    assert_eq!(
        runtime.holder(first(AgentId::new())).unwrap(),
        Holder::Unknown
    );
    let hold = runtime.hold();
    assert_eq!(
        runtime.handed_up_to(&hold, first(AgentId::new())),
        None,
        "an end with no known owner stops what it left"
    );
}

/// A parent gone from the store may have led to a live ancestor, so a daemon
/// sweep spares the completed child under it.
#[tokio::test]
async fn a_daemon_sweep_spares_a_child_whose_parent_is_gone() {
    let (unheld, handed) = sweep_after_parent_row("DELETE FROM agents WHERE id=?1").await;
    assert!(unheld.is_empty(), "spared");
    assert!(handed.is_empty(), "no owner is known");
}

/// A sweep is for one end: an agent woken since, or ended again, is spared,
/// as what that later end left is its own to stop or hand up.
#[tokio::test]
async fn a_sweep_spares_an_agent_that_ended_again_since() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let parent = idle_agent(&runtime, None).await;
    let agent = idle_agent(&runtime, Some(parent)).await;
    end(&runtime, agent, AgentStatus::Failed { error: "x".into() });
    let agent_id = agent;
    let agent = first(agent_id);
    let ends = runtime.current_ends(&[agent]);
    assert!(runtime.still_in_end(agent, ends.get(&agent)));

    end(&runtime, agent_id, AgentStatus::Ready);
    assert!(!runtime.still_in_end(agent, ends.get(&agent)), "woken");
    end(&runtime, agent_id, AgentStatus::Running);
    end(
        &runtime,
        agent_id,
        AgentStatus::Failed { error: "y".into() },
    );
    assert!(
        !runtime.still_in_end(agent, ends.get(&agent)),
        "ended again"
    );
    assert!(
        !runtime.still_in_end(agent, None),
        "an unread end spares it"
    );
}

struct NoSink;

#[async_trait::async_trait]
impl aether_tools::ArtifactSink for NoSink {
    async fn store(
        &self,
        _kind: aether_core::artifact::ArtifactKind,
        _name: &str,
        _summary: &str,
        _content_type: Option<&str>,
        _bytes: Vec<u8>,
        _agent: AgentId,
        _task: Option<aether_core::id::TaskId>,
    ) -> std::result::Result<aether_core::artifact::Artifact, aether_tools::ToolError> {
        Err(aether_tools::ToolError::Internal("no sink".into()))
    }
}

fn tool_context(agent: AgentId, cwd: &std::path::Path) -> aether_tools::ToolContext {
    aether_tools::ToolContext {
        agent_id: agent,
        generation: 0,
        task_id: None,
        instance_id: "test-instance".into(),
        scope: aether_core::agent::Scope::default(),
        cwd: cwd.to_path_buf(),
        artifacts: std::sync::Arc::new(NoSink),
        env: Default::default(),
        hidden_env: Vec::new().into(),
        temp_dir: None,
        build_env: Vec::new(),
    }
}

/// An agent woken between its terminal commit and its reap keeps what it
/// runs: the reap decides under the commit hold, which a wake also takes.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_woken_before_its_reap_keeps_its_jobs() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let dir = tempfile::tempdir().unwrap();
    let agent = idle_agent(&runtime, None).await;
    let jobs = runtime.tools.background().expect("the shell jobs").clone();
    let job = jobs
        .start(agent, "sleep 30", &tool_context(agent, dir.path()))
        .unwrap();
    end(&runtime, agent, AgentStatus::Failed { error: "x".into() });
    end(&runtime, agent, AgentStatus::Ready);

    runtime.awaiting_reap.lock().insert(first(agent));
    runtime.reap_ended_agent(PendingReap(Some(first(agent))));

    let held = jobs.list(agent).unwrap();
    assert!(
        held.iter()
            .any(|status| status.id == job.id && status.running),
        "{held:?}"
    );
    assert_eq!(jobs.stop_agent(agent).await, 1);
}

#[test]
fn the_message_names_each_job_and_process_and_the_rest_by_pid() {
    let processes: Vec<AgentProcess> = (2..=(HANDED_UP_LISTED as u32 + 3))
        .map(|pid| AgentProcess {
            pid,
            command: format!("server {pid}"),
        })
        .collect();
    let jobs = vec![("prc_1".to_owned(), "npm run dev".to_owned())];
    let text = hand_up_message(AgentId::new(), &processes, &jobs);
    assert!(text.contains("- prc_1: npm run dev"), "{text}");
    assert!(text.contains("- 2: server 2"), "{text}");
    assert!(
        !text.contains(&format!("server {}", HANDED_UP_LISTED as u32 + 2)),
        "{text}"
    );
    let last = HANDED_UP_LISTED as u32 + 3;
    assert!(
        text.ends_with(&format!("- and 2 more, by pid: {} {last}", last - 1)),
        "{text}"
    );
}
