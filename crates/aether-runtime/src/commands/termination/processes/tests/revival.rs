//! A completed agent woken in place is a new run. What the completed run
//! handed up stays with the run that took it, through the woken run's own
//! end and through a daemon restart.

use super::*;
use aether_core::model::ContentBlock;
use aether_core::task::{TaskResult, TaskStatus, TaskStatusKind};

/// End `agent` as the runtime does: the terminal commit, then its reap.
fn end_pending(runtime: &Runtime, agent: AgentId, status: AgentStatus) -> PendingReap {
    if matches!(status, AgentStatus::Completed { .. }) {
        let mut row = runtime.store.agent(agent).unwrap().unwrap();
        if row.status != AgentStatus::Ready {
            row.transition(AgentStatus::Ready, now()).unwrap();
        }
        row.transition(AgentStatus::Running, now()).unwrap();
        runtime
            .apply(Commit::new().mutate(Mutation::UpsertAgent(row)))
            .unwrap();
    }
    let hold = runtime.hold();
    let row = runtime.store.agent(agent).unwrap().unwrap();
    let mut commit = Commit::new();
    let pending = runtime
        .terminate_agent(&hold, &mut commit, row, status, Actor::System)
        .unwrap();
    runtime.apply_held(hold, commit).unwrap();
    pending
}

fn end_and_reap(runtime: &Runtime, agent: AgentId, status: AgentStatus) {
    let pending = end_pending(runtime, agent, status);
    runtime.reap_ended_agent(pending);
}

fn failed() -> AgentStatus {
    AgentStatus::Failed { error: "x".into() }
}

fn run_of(runtime: &Runtime, agent: AgentId) -> ProcessOwner {
    runtime.store.agent(agent).unwrap().unwrap().process_owner()
}

/// The hand-ups the store records, as a starting daemon reads them.
fn stored(runtime: &Runtime) -> HashMap<ProcessOwner, ProcessOwner> {
    Runtime::stored_dispositions(runtime.store.as_ref())
        .unwrap()
        .into_iter()
        .filter_map(|(from, disposition)| match disposition {
            Disposition::HandedTo(to) => Some((from, to)),
            Disposition::Stopped | Disposition::Deferred => None,
        })
        .collect()
}

fn create_task_child(runtime: &Runtime, parent: AgentId) -> (AgentId, aether_core::task::Task) {
    create_task_child_for(runtime, parent, parent)
}

fn create_task_child_for(
    runtime: &Runtime,
    parent: AgentId,
    creator: AgentId,
) -> (AgentId, aether_core::task::Task) {
    let (child, task) = runtime
        .create_agent(
            crate::CreateAgentSpec {
                role: "worker".into(),
                parent: Some(parent),
                objective: Some("serve the fixtures".into()),
                config: Some(aether_core::agent::AgentConfig {
                    effort: Some(aether_core::model::Effort::Low),
                    ..Default::default()
                }),
                start: false,
                ..Default::default()
            },
            Actor::agent(creator),
        )
        .unwrap();
    (child.id, task.expect("a worker's task"))
}

fn complete_task_child(
    runtime: &Runtime,
    child: AgentId,
    mut task: aether_core::task::Task,
    implicit: bool,
) -> (aether_core::id::TaskId, PendingReap) {
    if task.status.kind() == TaskStatusKind::Queued {
        task.transition(TaskStatus::Assigned, now()).unwrap();
    }
    task.transition(TaskStatus::Active, now()).unwrap();
    let task_id = task.id;
    let result = TaskResult {
        ended_without_completion: implicit,
        ..TaskResult::summary("Serving on port 8000.")
    };
    task.transition(TaskStatus::Completed { result }, now())
        .unwrap();
    runtime
        .apply(Commit::new().mutate(Mutation::UpsertTask(task)))
        .unwrap();
    let pending = end_pending(runtime, child, completed());
    (task_id, pending)
}

/// How a completed worker is woken: by the operator, or by its parent's message.
#[derive(Debug, Clone, Copy)]
enum Revival {
    OperatorWake,
    ParentMessage,
}

impl Revival {
    fn wake(self, runtime: &Runtime, child: AgentId, parent: AgentId) {
        match self {
            Self::OperatorWake => {
                runtime.wake_agent(child, Actor::user()).expect("woken");
            }
            Self::ParentMessage => {
                let text = vec![ContentBlock::text("Is the server still up?")];
                runtime
                    .send_message(child, text, Actor::agent(parent))
                    .expect("the parent's message wakes it");
            }
        }
        assert_eq!(run_of(runtime, child), ProcessOwner::new(child, 1));
    }
}

/// The woken run owns nothing of the completed run's: its end forgets no
/// hand-up, and the ancestor that took them stops them with its own end.
#[tokio::test]
async fn a_woken_run_does_not_own_what_its_completed_run_handed_up() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let root = idle_agent(&runtime, None).await;
    let parent = idle_agent(&runtime, Some(root)).await;
    let child = idle_agent(&runtime, Some(parent)).await;
    end_and_reap(&runtime, child, completed());
    let handed_up = handed([(child, parent)]);
    assert_eq!(runtime.recorded_hand_ups(), handed_up);
    assert_eq!(stored(&runtime), handed_up, "the store records it too");

    runtime.wake_agent(child, Actor::user()).expect("woken");
    let woken = ProcessOwner::new(child, 1);
    assert_eq!(run_of(&runtime, child), woken);
    assert!(runtime.holds(woken).unwrap() && !runtime.holds(first(child)).unwrap());
    assert_eq!(runtime.owned_runs(woken), vec![woken]);
    assert_eq!(
        runtime.owned_runs(first(parent)),
        firsts([parent, child]),
        "the parent still holds the completed run's"
    );
    assert_eq!(
        runtime.current_holder(first(child)),
        Holder::Live(first(parent))
    );

    end_and_reap(&runtime, child, failed());
    assert_eq!(
        runtime.recorded_hand_ups(),
        handed_up,
        "the woken run's end takes nothing of the completed run's"
    );
    end_and_reap(&runtime, parent, failed());
    assert!(
        runtime.recorded_hand_ups().is_empty(),
        "the parent's stop did"
    );
    assert!(stored(&runtime).is_empty(), "and the store forgot it");
}

/// A woken run that completes again hands up as itself: both of the agent's
/// runs are then held, each by the ancestor that took it.
#[tokio::test]
async fn each_run_of_an_agent_hands_up_on_its_own() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let root = idle_agent(&runtime, None).await;
    let parent = idle_agent(&runtime, Some(root)).await;
    let child = idle_agent(&runtime, Some(parent)).await;
    end_and_reap(&runtime, child, completed());
    end_and_reap(&runtime, parent, completed());
    runtime.wake_agent(parent, Actor::user()).expect("woken");
    runtime.wake_agent(child, Actor::user()).expect("woken");
    end_and_reap(&runtime, child, completed());

    let (woken_parent, woken_child) = (ProcessOwner::new(parent, 1), ProcessOwner::new(child, 1));
    let expected = HashMap::from([
        (first(child), first(parent)),
        (first(parent), first(root)),
        (woken_child, woken_parent),
    ]);
    assert_eq!(runtime.recorded_hand_ups(), expected);
    assert_eq!(stored(&runtime), expected);
    assert_eq!(
        runtime.owned_runs(woken_parent),
        vec![woken_parent, woken_child],
        "the woken parent holds only what was handed to that run"
    );
    let mut roots = runtime.owned_runs(first(root));
    roots.sort_unstable();
    let mut expected_roots = firsts([root, parent, child]);
    expected_roots.sort_unstable();
    assert_eq!(roots, expected_roots);
}

#[tokio::test]
async fn an_immediate_wake_settles_the_completed_runs_handoff() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let parent = idle_agent(&runtime, None).await;
    let child = idle_agent(&runtime, Some(parent)).await;
    let pending = end_pending(&runtime, child, completed());
    assert!(runtime.awaiting_reap.lock().contains(&first(child)));
    assert_eq!(stored(&runtime), handed([(child, parent)]));

    runtime.wake_agent(child, Actor::user()).expect("woken");
    runtime.reap_ended_agent(pending);
    assert_eq!(run_of(&runtime, child), ProcessOwner::new(child, 1));
    assert!(!runtime.awaiting_reap.lock().contains(&first(child)));
    assert_eq!(stored(&runtime), handed([(child, parent)]));
}

#[tokio::test]
async fn parent_and_creator_each_can_revive_an_implicitly_completed_worker() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let parent = idle_agent(&runtime, None).await;
    let creator = idle_agent(&runtime, None).await;
    let stranger = idle_agent(&runtime, None).await;
    for sender in [parent, creator] {
        let (worker, task) = create_task_child_for(&runtime, parent, creator);
        assert_eq!(task.creator, Actor::agent(creator));
        assert_eq!(
            runtime.store.agent(worker).unwrap().unwrap().parent,
            Some(parent)
        );
        let (task, pending) = complete_task_child(&runtime, worker, task, true);
        for outsider in [Actor::user(), Actor::agent(stranger)] {
            assert!(
                runtime.send_message(worker, follow_up(), outsider).is_err(),
                "an unrelated sender cannot resume the worker"
            );
            assert_eq!(run_of(&runtime, worker), first(worker));
        }
        let message = runtime
            .send_message(worker, follow_up(), Actor::agent(sender))
            .unwrap();
        runtime.reap_ended_agent(pending);
        assert_eq!(run_of(&runtime, worker), ProcessOwner::new(worker, 1));
        assert_eq!(
            runtime.store.agent(worker).unwrap().unwrap().current_task,
            None
        );
        let inbox = runtime.store.inbox(worker, 0).unwrap();
        assert!(matches!(
            &inbox[inbox.len() - 2].kind,
            aether_core::inbox::InboxKind::Wake { .. }
        ));
        assert!(
            matches!(&inbox[inbox.len() - 1].kind, aether_core::inbox::InboxKind::Message { message_id, from, .. } if *message_id == message && *from == Actor::agent(sender))
        );
        assert!(
            runtime
                .store
                .task(task)
                .unwrap()
                .unwrap()
                .result()
                .unwrap()
                .ended_without_completion
        );
    }

    let (worker, task) = create_task_child_for(&runtime, parent, creator);
    let (task, pending) = complete_task_child(&runtime, worker, task, false);
    for sender in [parent, creator] {
        assert!(
            runtime
                .send_message(worker, follow_up(), Actor::agent(sender))
                .is_err()
        );
        assert_eq!(run_of(&runtime, worker), first(worker));
    }
    Revival::OperatorWake.wake(&runtime, worker, parent);
    runtime.reap_ended_agent(pending);
    assert!(
        !runtime
            .store
            .task(task)
            .unwrap()
            .unwrap()
            .result()
            .unwrap()
            .ended_without_completion
    );
}

fn follow_up() -> Vec<ContentBlock> {
    vec![ContentBlock::text("Check the server again.")]
}

/// An end prepared from a row read before the agent was woken past a
/// completion is refused: it would end the wrong run.
#[tokio::test]
async fn an_end_prepared_for_an_earlier_run_is_refused() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let agent = idle_agent(&runtime, None).await;
    end_and_reap(&runtime, agent, completed());
    let mut stale = runtime.store.agent(agent).unwrap().unwrap();
    runtime.wake_agent(agent, Actor::user()).expect("woken");
    stale.status = AgentStatus::Ready;

    let hold = runtime.hold();
    let mut commit = Commit::new();
    let refused = runtime.terminate_agent(&hold, &mut commit, stale, failed(), Actor::System);
    assert!(refused.is_err_and(|error| error.to_string().contains("read it again")));
    assert!(commit.is_empty(), "nothing was prepared");
    drop(hold);
    assert_eq!(run_of(&runtime, agent), ProcessOwner::new(agent, 1));
}

/// A run its agent was woken past is over for good, whatever the agent does
/// next, while the run it is in now is the agent's own.
#[tokio::test]
async fn a_run_woken_past_stays_over_for_a_sweep() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let agent = idle_agent(&runtime, None).await;
    end_and_reap(&runtime, agent, completed());
    let completed_run = first(agent);
    let ends = runtime.current_ends(&[completed_run]);
    runtime.wake_agent(agent, Actor::user()).expect("woken");
    let woken = ProcessOwner::new(agent, 1);

    assert!(runtime.still_in_end(completed_run, ends.get(&completed_run)));
    assert!(runtime.run_ended(completed_run) && !runtime.run_ended(woken));
    assert!(runtime.ended_here(completed_run) && !runtime.ended_here(woken));
    assert_eq!(
        runtime.job_agents(&[completed_run, woken]).unwrap(),
        vec![agent]
    );
    assert_eq!(
        runtime.unheld_runs(&[completed_run, woken]),
        vec![completed_run],
        "a completed root's run is held by nobody; the woken run is its own"
    );
    assert_eq!(
        runtime.holder(ProcessOwner::new(agent, 2)).unwrap(),
        Holder::Unknown,
        "a run the store has not seen proves no holder"
    );
}

/// A restart reads the hand-ups back, so each run is held as before it. The
/// ancestry alone would hand the child's first run to its woken parent.
#[tokio::test]
async fn a_restart_reads_back_who_holds_each_completed_run() {
    let store = std::sync::Arc::new(aether_store::SqliteStore::open_in_memory().unwrap());
    let config = tempfile::tempdir().unwrap();
    let (before, config) = crate::test_runtime_on(store.clone(), config, |_| {}).await;
    before.shutdown.cancel();
    let root = idle_agent(&before, None).await;
    let parent = idle_agent(&before, Some(root)).await;
    let child = idle_agent(&before, Some(parent)).await;
    end_and_reap(&before, child, completed());
    end_and_reap(&before, parent, completed());
    before.wake_agent(parent, Actor::user()).expect("woken");
    let recorded = before.recorded_hand_ups();
    assert_eq!(recorded, handed([(child, parent), (parent, root)]));
    drop(before);

    let (after, _config) = crate::test_runtime_on(store, config, |_| {}).await;
    after.shutdown.cancel();
    assert_eq!(after.recorded_hand_ups(), recorded);
    let woken_parent = ProcessOwner::new(parent, 1);
    assert_eq!(run_of(&after, parent), woken_parent);
    assert_eq!(
        after.current_holder(first(child)),
        Holder::Live(first(root))
    );
    let mut found = vec![first(child), first(parent), woken_parent, first(root)];
    found.sort_unstable();
    assert!(after.unheld_runs(&found).is_empty(), "every run is held");
    assert_eq!(after.owned_runs(woken_parent), vec![woken_parent]);
    assert_eq!(after.recorded_hand_ups(), recorded, "nothing re-derived");
}

/// A holder that failed while the daemon died, before its reap, held what
/// was handed to it: the start stops that, past a live ancestor above it,
/// and forgets the hand-up.
#[tokio::test]
async fn a_start_stops_what_a_holder_that_failed_unreaped_held() {
    let store = std::sync::Arc::new(aether_store::SqliteStore::open_in_memory().unwrap());
    let config = tempfile::tempdir().unwrap();
    let (before, config) = crate::test_runtime_on(store.clone(), config, |_| {}).await;
    before.shutdown.cancel();
    let root = idle_agent(&before, None).await;
    let parent = idle_agent(&before, Some(root)).await;
    let child = idle_agent(&before, Some(parent)).await;
    end_and_reap(&before, child, completed());
    // The daemon dies between the parent's terminal commit and its reap.
    let _pending = end_pending(&before, parent, failed());
    assert_eq!(stored(&before), handed([(child, parent)]));
    drop(before);

    let (after, _config) = crate::test_runtime_on(store, config, |_| {}).await;
    after.shutdown.cancel();
    assert_eq!(after.disposition(first(child)), Some(Disposition::Stopped));
    assert!(stored(&after).is_empty());
    after.wake_agent(parent, Actor::user()).expect("woken");
    assert_eq!(after.current_holder(first(child)), Holder::Nobody);
}

/// Damaged records prevent startup from guessing ownership.
#[tokio::test]
async fn an_unreadable_hand_up_record_is_refused() {
    let (runtime, _config) = crate::test_runtime(|_| {}).await;
    runtime.shutdown.cancel();
    let (from, to) = (AgentId::new(), AgentId::new());
    let set = |key: String, value: String| {
        runtime
            .apply(Commit::new().mutate(Mutation::SetMeta { key, value }))
            .unwrap();
    };
    let prefix = hand_ups::HAND_UP_META_PREFIX;
    set(format!("{prefix}{from}/3"), to.to_string());
    set(format!("{prefix}nobody"), to.to_string());
    set(format!("{prefix}{to}"), "nobody".into());
    set(format!("{prefix}{to}/1"), to.to_string());

    let result = Runtime::stored_dispositions(runtime.store.as_ref());
    assert!(result.is_err_and(|error| {
        error
            .to_string()
            .contains("invalid process ownership record")
    }));
}

#[cfg(target_os = "linux")]
mod processes;

mod failures;

#[cfg(target_os = "linux")]
mod crash_journal;
