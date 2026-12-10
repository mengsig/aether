use super::may_reopen;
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

async fn runtime() -> (Arc<Runtime>, tempfile::TempDir) {
    let (runtime, dir) = crate::test_runtime(|_| {}).await;
    // No turns run: each test reads exactly what a wake committed.
    runtime.shutdown().await;
    (runtime, dir)
}

fn create(runtime: &Runtime, parent: Option<AgentId>) -> Agent {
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

/// Ends `id` and its task as `status`, `days_ago`, with a native session.
fn end(runtime: &Runtime, id: AgentId, status: AgentStatus, days_ago: i64) {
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
    runtime
        .apply(
            Commit::new()
                .mutate(Mutation::UpsertTask(task))
                .mutate(Mutation::UpsertAgent(agent)),
        )
        .unwrap();
}

fn completed() -> AgentStatus {
    AgentStatus::Completed {
        summary: Some("report v1".into()),
    }
}

fn failed() -> AgentStatus {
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

#[tokio::test]
async fn who_may_reopen_depends_on_how_the_agent_ended() {
    let (runtime, _dir) = runtime().await;
    let parent = create(&runtime, None);
    let mut child = create(&runtime, Some(parent.id));
    let stranger = Actor::agent(AgentId::new());
    let mother = Actor::agent(parent.id);
    child.status = failed();
    assert!(may_reopen(&child, &Actor::user()));
    assert!(may_reopen(&child, &mother));
    assert!(
        !may_reopen(&child, &stranger),
        "a peer does not wake a failure"
    );
    assert!(!may_reopen(&child, &Actor::System));
    child.status = completed();
    assert!(may_reopen(&child, &stranger), "anyone in reach reopens");
    assert!(may_reopen(&child, &mother));
    assert!(!may_reopen(&child, &Actor::Scheduler));
    child.status = AgentStatus::Cancelled { reason: None };
    assert!(!may_reopen(&child, &Actor::user()), "a cancel is final");
}

/// R2: a message reopens a completed agent on a new task that reports to
/// the old task's creator; the old result is untouched.
#[tokio::test]
async fn a_message_reopens_a_completed_child_on_a_task_its_parent_hears() {
    let (runtime, _dir) = runtime().await;
    let parent = create(&runtime, None);
    let child = create(&runtime, Some(parent.id));
    let old = child.current_task.unwrap();
    end(&runtime, child.id, completed(), 1);

    let sent = runtime
        .send_message_reopening(
            child.id,
            vec![ContentBlock::text("add a chart")],
            Actor::user(),
        )
        .expect("reopened");
    assert!(sent.reopened);
    let new = sent.task.expect("a new task");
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
    let told = wake_notes(&runtime, parent.id)
        .pop()
        .expect("the parent hears");
    assert!(
        told.contains(&format!("{} was reopened on task {new}", child.id)),
        "{told}"
    );
}

/// R1: the parent's message wakes a failed child, which keeps its failure.
#[tokio::test]
async fn a_parents_message_wakes_its_failed_child_and_a_peers_does_not() {
    let (runtime, _dir) = runtime().await;
    let parent = create(&runtime, None);
    let child = create(&runtime, Some(parent.id));
    let peer = create(&runtime, Some(parent.id));
    let old = child.current_task.unwrap();
    end(&runtime, child.id, failed(), 1);

    let refused = runtime
        .send_message_reopening(
            child.id,
            vec![ContentBlock::text("retry")],
            Actor::agent(peer.id),
        )
        .expect_err("a peer does not wake a failure");
    assert!(
        refused.to_string().contains("only its parent or a person"),
        "{refused}"
    );
    let sent = runtime
        .send_message_reopening(
            child.id,
            vec![ContentBlock::text("retry on the other disk")],
            Actor::agent(parent.id),
        )
        .expect("woken");
    let new = sent.task.expect("a new task");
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
}
