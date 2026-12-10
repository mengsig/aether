use super::may_wake;
use crate::commands::CreateAgentSpec;
use crate::{Runtime, RuntimeError};
use aether_core::agent::{Agent, AgentStatus, AgentStatusKind};
use aether_core::event::Actor;
use aether_core::id::AgentId;
use aether_core::inbox::InboxKind;
use aether_core::model::ContentBlock;
use aether_core::task::{TaskResult, TaskStatus, TaskStatusKind};
use aether_core::time::now;
use aether_store::{Commit, Mutation};
use std::sync::Arc;

pub(super) async fn runtime() -> (Arc<Runtime>, tempfile::TempDir) {
    let (runtime, dir) = crate::test_runtime(|_| {}).await;
    // No turns run: each test reads exactly what a wake committed.
    runtime.shutdown().await;
    (runtime, dir)
}

pub(super) fn create(runtime: &Runtime, parent: Option<AgentId>) -> Agent {
    let by = parent.map_or_else(Actor::user, Actor::agent);
    let (agent, task) = runtime
        .create_agent(
            CreateAgentSpec {
                objective: Some("write the report".into()),
                parent,
                start: true,
                config: Some(aether_core::agent::AgentConfig {
                    effort: Some(aether_core::model::Effort::Low),
                    ..Default::default()
                }),
                ..Default::default()
            },
            by,
        )
        .expect("agent");
    assert!(task.is_some());
    agent
}

/// Ends `id` and its task as `status`, `days_ago`, with a native session,
/// keeping its stamp as an end here does.
pub(super) fn end(runtime: &Runtime, id: AgentId, status: AgentStatus, days_ago: i64) {
    let mut agent = runtime.store.agent(id).unwrap().unwrap();
    let mut task = runtime
        .store
        .task(agent.current_task.unwrap())
        .unwrap()
        .unwrap();
    let at = now() - chrono::Duration::days(days_ago);
    task.transition(TaskStatus::Active, at).unwrap();
    let ended = match &status {
        AgentStatus::Failed { error } => TaskStatus::Failed {
            error: error.clone(),
            structured: None,
        },
        _ => TaskStatus::Completed {
            result: TaskResult::summary("report v1"),
        },
    };
    task.transition(ended, at).unwrap();
    agent.status = status;
    agent.status_since = Some(at);
    agent.updated_at = at;
    agent.engine_session = Some("native-session".into());
    let mut commit = Commit::new().mutate(Mutation::UpsertTask(task));
    if super::ended_quietly(&agent) {
        runtime.keep_stamps(&mut commit, &[id]).unwrap();
    }
    runtime
        .apply(commit.mutate(Mutation::UpsertAgent(agent)))
        .unwrap();
}

pub(super) fn completed() -> AgentStatus {
    AgentStatus::Completed {
        summary: Some("report v1".into()),
    }
}

pub(super) fn failed() -> AgentStatus {
    AgentStatus::Failed {
        error: "the disk filled".into(),
    }
}

fn wake_notes(runtime: &Runtime, id: AgentId) -> Vec<String> {
    let items = runtime.store.inbox(id, 0).unwrap();
    items
        .into_iter()
        .filter_map(|item| match item.kind {
            InboxKind::Wake { reason } => Some(reason),
            _ => None,
        })
        .collect()
}

fn fold_requests(runtime: &Runtime, id: AgentId) -> Vec<aether_core::event::CompactionTrigger> {
    let filter = aether_store::EventFilter::for_agent(id);
    let events = runtime.store.events(0, 10_000, &filter).unwrap();
    assert!(!events.is_empty(), "the agent has a history");
    events
        .into_iter()
        .filter_map(|event| match event.kind {
            aether_core::event::EventKind::CompactionRequested { trigger } => Some(trigger),
            _ => None,
        })
        .collect()
}

/// Only a person or the parent wakes an ended agent explicitly.
#[tokio::test]
async fn only_a_person_or_the_parent_may_wake() {
    let (runtime, _dir) = runtime().await;
    let parent = create(&runtime, None);
    let mut child = create(&runtime, Some(parent.id));
    let stranger = Actor::agent(AgentId::new());
    let mother = Actor::agent(parent.id);
    for status in [failed(), completed()] {
        child.status = status;
        assert!(may_wake(&child, &Actor::user()));
        assert!(may_wake(&child, &mother));
        assert!(!may_wake(&child, &stranger), "a peer does not wake it");
        assert!(!may_wake(&child, &Actor::System));
        assert!(!may_wake(&child, &Actor::Scheduler));
    }
}

/// R2: a wake with a message reopens a completed agent on a new task that
/// reports to the old task's creator; the old result is untouched.
#[tokio::test]
async fn a_wake_reopens_a_completed_child_on_a_task_its_parent_hears() {
    let (runtime, _dir) = runtime().await;
    let parent = create(&runtime, None);
    let child = create(&runtime, Some(parent.id));
    let old = child.current_task.unwrap();
    end(&runtime, child.id, completed(), 1);

    let woken = runtime
        .wake_agent_with(child.id, Actor::user(), Some("add a chart".into()))
        .expect("reopened");
    let new = woken.task.expect("a new task");
    assert_eq!(woken.agent.generation, child.generation + 1, "its next run");
    assert_ne!(new, old);
    let stored = runtime.store.agent(child.id).unwrap().unwrap();
    assert_eq!(stored.status.kind(), AgentStatusKind::Ready);
    assert_eq!(stored.current_task, Some(new));
    assert_eq!(stored.engine_session.as_deref(), Some("native-session"));
    let task = runtime.store.task(new).unwrap().unwrap();
    assert_eq!(task.objective, "add a chart");
    assert_eq!(task.creator, Actor::agent(parent.id));
    assert_eq!(task.status.kind(), TaskStatusKind::Assigned);
    let TaskStatus::Completed { result } = runtime.store.task(old).unwrap().unwrap().status else {
        panic!("the first task is no longer completed")
    };
    assert_eq!(result.summary, "report v1");
    let note = wake_notes(&runtime, child.id).pop().expect("a note");
    assert!(
        note.contains(&format!("after task {old} completed on task {new}")),
        "{note}"
    );
    assert!(!note.contains("resume window"), "{note}");
    assert!(
        fold_requests(&runtime, child.id).is_empty(),
        "a session kept needs no fold"
    );
    let told = wake_notes(&runtime, parent.id)
        .pop()
        .expect("the parent hears");
    assert!(
        told.contains(&format!("{} was reopened on task {new}", child.id)),
        "{told}"
    );
}

/// R1: the parent wakes a failed child, which keeps its failure; a peer may not.
#[tokio::test]
async fn a_parent_wakes_its_failed_child_and_a_peer_does_not() {
    let (runtime, _dir) = runtime().await;
    let parent = create(&runtime, None);
    let child = create(&runtime, Some(parent.id));
    let peer = create(&runtime, Some(parent.id));
    let old = child.current_task.unwrap();
    end(&runtime, child.id, failed(), 1);

    let refused = runtime
        .wake_agent_with(child.id, Actor::agent(peer.id), Some("retry".into()))
        .expect_err("a peer does not wake a failure");
    assert!(
        refused.to_string().contains("only its parent or a person"),
        "{refused}"
    );
    let woken = runtime
        .wake_agent_with(
            child.id,
            Actor::agent(parent.id),
            Some("retry on the other disk".into()),
        )
        .expect("woken");
    let new = woken.task.expect("a new task");
    assert_eq!(
        runtime.store.task(old).unwrap().unwrap().status.kind(),
        TaskStatusKind::Failed
    );
    let note = wake_notes(&runtime, child.id).pop().expect("a note");
    assert!(
        note.starts_with("Your previous turn failed: the disk filled."),
        "{note}"
    );
    assert!(
        note.contains(&format!("Your parent {} woke you on task {new}", parent.id)),
        "{note}"
    );
    assert!(
        wake_notes(&runtime, parent.id).is_empty(),
        "the parent that asked is not told what it did"
    );
}

/// R3: past the resume window the native session is dropped and the agent
/// is told it starts again from its checkpoint, with its last summary.
#[tokio::test]
async fn a_wake_past_the_resume_window_starts_a_new_session_and_says_so() {
    let (runtime, _dir) = runtime().await;
    let agent = create(&runtime, None);
    end(&runtime, agent.id, completed(), 40);

    let woken = runtime
        .wake_agent_with(agent.id, Actor::user(), Some("add a chart".into()))
        .expect("woken");
    assert_eq!(woken.agent.engine_session, None);
    assert_eq!(woken.agent.engine_sent, None);
    let note = wake_notes(&runtime, agent.id).pop().expect("a note");
    assert!(
        note.contains("You ended 40 days ago, past the 30-day resume window"),
        "{note}"
    );
    assert!(note.contains("Your last summary: report v1"), "{note}");
    assert_eq!(
        fold_requests(&runtime, agent.id),
        vec![aether_core::event::CompactionTrigger::Handoff {
            from: agent.model.clone(),
            to: agent.model.clone(),
            session: Some("native-session".into()),
        }],
        "the dropped session's history is folded before the new one starts"
    );
    let messages = runtime.store.inbox(agent.id, 0).unwrap();
    assert!(
        messages
            .iter()
            .any(|item| matches!(&item.kind, InboxKind::Message { .. })),
        "the wake's message is delivered with it"
    );
}

/// Wake races: a pending cancellation, a live agent, a missing (expired)
/// one and a cancelled one are refused, and nothing is written.
#[tokio::test]
async fn a_wake_racing_a_cancellation_or_expiry_is_refused_loudly() {
    let (runtime, _dir) = runtime().await;
    let agent = create(&runtime, None);
    let err = runtime
        .wake_agent(agent.id, Actor::user())
        .expect_err("a live agent is not woken");
    assert!(
        err.to_string().contains("only a failed or completed agent"),
        "{err}"
    );
    end(&runtime, agent.id, completed(), 1);
    crate::cancellation::request(&runtime, agent.id, None, Actor::user()).unwrap();
    let before = runtime.store.agent(agent.id).unwrap().unwrap();
    let err = runtime
        .wake_agent(agent.id, Actor::user())
        .expect_err("a pending cancellation wins");
    assert!(err.to_string().contains("cancel"), "{err}");
    assert_eq!(runtime.store.agent(agent.id).unwrap().unwrap(), before);
    let gone = runtime
        .wake_agent(AgentId::new(), Actor::user())
        .expect_err("an expired agent is gone");
    assert!(matches!(gone, RuntimeError::NotFound(_)), "{gone}");

    let other = create(&runtime, None);
    runtime
        .cancel_agent(other.id, None, Actor::user())
        .expect("cancel");
    let err = runtime
        .send_message(other.id, vec![ContentBlock::text("back?")], Actor::user())
        .expect_err("a cancelled agent stays cancelled");
    assert!(err.to_string().contains("cancelled"), "{err}");
    let err = runtime
        .wake_agent(other.id, Actor::user())
        .expect_err("a cancelled agent is not woken");
    assert!(
        err.to_string().contains("only a failed or completed agent"),
        "{err}"
    );
}

pub(super) fn upsert(runtime: &Runtime, agent: Agent) {
    runtime
        .apply(Commit::new().mutate(Mutation::UpsertAgent(agent)))
        .unwrap();
}

/// An explicit wake comes from the parent or a person, never a peer.
#[tokio::test]
async fn a_peers_wake_of_a_completed_agent_is_refused() {
    let (runtime, _dir) = runtime().await;
    let parent = create(&runtime, None);
    let child = create(&runtime, Some(parent.id));
    let peer = create(&runtime, Some(parent.id));
    end(&runtime, child.id, completed(), 1);
    let before = runtime.store.agent(child.id).unwrap().unwrap();
    let err = runtime
        .wake_agent(child.id, Actor::agent(peer.id))
        .expect_err("a peer's wake is refused");
    assert!(
        err.to_string().contains("only its parent or a person"),
        "{err}"
    );
    assert_eq!(runtime.store.agent(child.id).unwrap().unwrap(), before);
}

/// A bare wake of a failed agent opens no task, as in 1.5.3; with a message
/// the message is the new task, and a taskless agent's task reports to the waker.
#[tokio::test]
async fn a_failed_agent_gets_a_new_task_only_when_woken_with_a_message() {
    let (runtime, _dir) = runtime().await;
    let agent = create(&runtime, None);
    end(&runtime, agent.id, failed(), 1);
    let woken = runtime
        .wake_agent_with(agent.id, Actor::user(), None)
        .expect("woken");
    assert_eq!(woken.task, None, "a bare wake opens no task");
    assert_eq!(
        woken.agent.current_task, None,
        "its failed task's slot is free"
    );
    assert_eq!(woken.agent.status.kind(), AgentStatusKind::Ready);

    let taskless = create(&runtime, None);
    end(&runtime, taskless.id, failed(), 1);
    let mut stored = runtime.store.agent(taskless.id).unwrap().unwrap();
    stored.current_task = None;
    upsert(&runtime, stored);
    let woken = runtime
        .wake_agent_with(taskless.id, Actor::user(), Some("retry the import".into()))
        .expect("woken");
    let task = runtime
        .store
        .task(woken.task.expect("the message opens a task"))
        .unwrap()
        .unwrap();
    assert_eq!(task.objective, "retry the import");
    assert_eq!(task.creator, Actor::user());
    assert_eq!(woken.agent.current_task, Some(task.id));
}

/// A reopened child is held by a subtree pause over its parent and counts
/// toward the parent's `max_parallel`, as a new child would.
#[tokio::test]
async fn a_reopened_child_keeps_its_parents_pause_and_parallel_limit() {
    let (runtime, _dir) = runtime().await;
    let parent = create(&runtime, None);
    let child = create(&runtime, Some(parent.id));
    end(&runtime, child.id, completed(), 1);
    runtime
        .pause_agent(parent.id, true, Actor::user())
        .expect("pause");
    let woken = runtime
        .wake_agent(child.id, Actor::user())
        .expect("reopened");
    assert!(woken.paused, "the subtree pause holds it");
    assert_eq!(woken.paused_via, Some(parent.id));

    let busy = create(&runtime, Some(parent.id));
    let done = create(&runtime, Some(parent.id));
    end(&runtime, done.id, completed(), 1);
    let mut limited = runtime.store.agent(parent.id).unwrap().unwrap();
    limited.config.delegation_policy = Some(aether_core::delegation::DelegationPolicy {
        max_parallel: Some(2),
        ..Default::default()
    });
    upsert(&runtime, limited);
    assert!(
        !runtime
            .store
            .agent(busy.id)
            .unwrap()
            .unwrap()
            .status
            .is_terminal()
    );
    let err = runtime
        .wake_agent(done.id, Actor::user())
        .expect_err("the parent is at its limit");
    assert_eq!(
        runtime.store.agent(done.id).unwrap().unwrap().status.kind(),
        AgentStatusKind::Completed,
        "{err}"
    );
}

/// A person or the parent may reopen a child whose parent ended.
#[tokio::test]
async fn a_child_is_reopened_under_an_ended_parent() {
    let (runtime, _dir) = runtime().await;
    let parent = create(&runtime, None);
    let child = create(&runtime, Some(parent.id));
    let sibling = create(&runtime, Some(parent.id));
    end(&runtime, child.id, completed(), 1);
    end(&runtime, sibling.id, completed(), 1);
    end(&runtime, parent.id, completed(), 1);

    let woken = runtime
        .wake_agent(child.id, Actor::user())
        .expect("a person reopens under an ended parent");
    assert_eq!(woken.status.kind(), AgentStatusKind::Ready);
    let woken = runtime
        .wake_agent(sibling.id, Actor::agent(parent.id))
        .expect("its ended parent reopens it");
    assert_eq!(woken.status.kind(), AgentStatusKind::Ready);
}

/// The cold-start note quotes at most `NOTE_QUOTE_CHARS` of the last summary.
#[tokio::test]
async fn a_cold_start_note_quotes_a_bounded_summary() {
    let (runtime, _dir) = runtime().await;
    let agent = create(&runtime, None);
    let long = "chart ".repeat(2_000);
    end(
        &runtime,
        agent.id,
        AgentStatus::Completed {
            summary: Some(long.clone()),
        },
        40,
    );
    runtime.wake_agent(agent.id, Actor::user()).expect("woken");
    let note = wake_notes(&runtime, agent.id).pop().expect("a note");
    assert!(note.contains("Your last summary: chart chart"), "{note}");
    assert!(note.len() < 2 * super::NOTE_QUOTE_CHARS, "{}", note.len());
}

/// A completed worker that reached a limit can be raised before reopening.
#[tokio::test]
async fn a_completed_agent_accepts_an_update() {
    let (runtime, _dir) = runtime().await;
    let agent = create(&runtime, None);
    end(&runtime, agent.id, completed(), 1);
    let updated = runtime
        .update_agent(
            agent.id,
            crate::commands::AgentUpdate {
                max_turns: Some(80),
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("a completed agent is updated");
    assert_eq!(updated.config.max_turns, Some(80));
    assert_eq!(updated.status.kind(), AgentStatusKind::Completed);
}

fn wake_key(key: &str, agent: AgentId, message: &str) -> aether_core::idempotency::Submission {
    let fields = serde_json::json!({"cmd": "wake", "agent": agent, "message": message});
    aether_core::idempotency::Submission::new(key, &fields).expect("submission")
}

fn owned_tasks(runtime: &Runtime, agent: AgentId) -> usize {
    let tasks = runtime
        .store
        .tasks(&aether_store::TaskFilter {
            owner: Some(agent),
            ..Default::default()
        })
        .unwrap();
    assert!(tasks.iter().all(|task| task.owner == Some(agent)));
    tasks.len()
}

/// A keyed wake retried after the woken work ended returns the first wake
/// and opens no second task; the same key with other words is refused.
#[tokio::test]
async fn a_keyed_wake_retried_after_the_work_ended_converges_on_the_first() {
    let (runtime, _dir) = runtime().await;
    let agent = create(&runtime, None);
    end(&runtime, agent.id, completed(), 1);
    let key = wake_key("wake-1", agent.id, "chart it");
    let first = runtime
        .wake_agent_keyed(
            agent.id,
            Actor::user(),
            Some("chart it".into()),
            Some(key.clone()),
        )
        .expect("woken");
    let task = first.task.expect("a new task");
    end(&runtime, agent.id, completed(), 0);
    assert_eq!(owned_tasks(&runtime, agent.id), 2);

    let retry = runtime
        .wake_agent_keyed(agent.id, Actor::user(), Some("chart it".into()), Some(key))
        .expect("the retry converges");
    assert_eq!(retry.task, Some(task));
    assert_eq!(retry.agent.id, agent.id);
    assert_eq!(owned_tasks(&runtime, agent.id), 2, "no second task");
    let row = runtime.store.agent(agent.id).unwrap().unwrap();
    assert_eq!(
        row.status.kind(),
        AgentStatusKind::Completed,
        "not woken again"
    );

    let other = wake_key("wake-1", agent.id, "something else");
    let err = runtime
        .wake_agent_keyed(
            agent.id,
            Actor::user(),
            Some("something else".into()),
            Some(other),
        )
        .expect_err("a different request under the same key");
    assert!(
        err.to_string()
            .contains("a different request needs a new key"),
        "{err}"
    );
    assert_eq!(owned_tasks(&runtime, agent.id), 2);
}

/// Neither an imported nor a cancelled agent is woken, and neither panics.
#[tokio::test]
async fn an_imported_agent_is_refused_a_wake_without_a_panic() {
    let (runtime, _dir) = runtime().await;
    let agent = create(&runtime, None);
    let mut row = runtime.store.agent(agent.id).unwrap().unwrap();
    row.status = AgentStatus::Imported {
        was: AgentStatusKind::Completed,
    };
    upsert(&runtime, row.clone());
    let err = runtime
        .wake_agent_with(agent.id, Actor::user(), Some("again".into()))
        .expect_err("an imported record is not woken");
    assert!(
        err.to_string().contains("only a failed or completed agent"),
        "{err}"
    );
    let err = runtime
        .send_message(agent.id, vec![ContentBlock::text("back?")], Actor::user())
        .expect_err("nor reopened by a message");
    assert!(err.to_string().contains("imported"), "{err}");
    assert_eq!(runtime.store.agent(agent.id).unwrap().unwrap(), row);
}

/// Under an ended parent the reopened child still nests in every ancestor up
/// to the nearest live one, though that one narrowed after the parent ended.
#[tokio::test]
async fn a_reopen_under_an_ended_parent_stays_inside_a_narrowed_live_ancestor() {
    let (runtime, _dir) = runtime().await;
    let root = create(&runtime, None);
    let parent = create(&runtime, Some(root.id));
    let child = create(&runtime, Some(parent.id));
    end(&runtime, child.id, completed(), 1);
    end(&runtime, parent.id, completed(), 1);
    let mut narrowed = runtime.store.agent(root.id).unwrap().unwrap();
    assert_eq!(
        narrowed.scope.network,
        aether_core::agent::NetworkPolicy::Allowed
    );
    narrowed.scope.network = aether_core::agent::NetworkPolicy::Denied;
    upsert(&runtime, narrowed);

    let before = runtime.store.agent(child.id).unwrap().unwrap();
    let err = runtime
        .wake_agent(child.id, Actor::user())
        .expect_err("wider than the live root");
    let text = err.to_string();
    assert!(
        text.contains(&root.id.to_string()) && text.contains("network"),
        "{text}"
    );
    assert_eq!(runtime.store.agent(child.id).unwrap().unwrap(), before);
}
