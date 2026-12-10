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
    let err = runtime
        .wake_agent(other.id, Actor::user())
        .expect_err("a cancelled agent is not woken");
    assert!(
        err.to_string().contains("only a failed or completed agent"),
        "{err}"
    );
}

fn upsert(runtime: &Runtime, agent: Agent) {
    runtime
        .apply(Commit::new().mutate(Mutation::UpsertAgent(agent)))
        .unwrap();
}

/// An explicit wake comes from the parent or a person; a peer's message
/// still reopens a completed agent, but a peer's bare wake does not.
#[tokio::test]
async fn a_peer_reopens_a_completed_agent_by_message_but_does_not_wake_it() {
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
    let sent = runtime
        .send_message_reopening(
            child.id,
            vec![ContentBlock::text("one more chart")],
            Actor::agent(peer.id),
        )
        .expect("a peer's message reopens");
    assert!(sent.reopened);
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

/// A person or an agent in reach may reopen a child whose parent ended;
/// nobody reopens or creates one while its parent's task settled but the parent runs.
#[tokio::test]
async fn a_person_reopens_under_an_ended_parent_but_not_a_finishing_one() {
    let (runtime, _dir) = runtime().await;
    let parent = create(&runtime, None);
    let child = create(&runtime, Some(parent.id));
    let sibling = create(&runtime, Some(parent.id));
    end(&runtime, child.id, completed(), 1);
    end(&runtime, sibling.id, completed(), 1);

    let mut finishing = runtime.store.agent(parent.id).unwrap().unwrap();
    let mut task = runtime
        .store
        .task(finishing.current_task.unwrap())
        .unwrap()
        .unwrap();
    task.transition(TaskStatus::Active, now()).unwrap();
    task.transition(
        TaskStatus::Completed {
            result: TaskResult::summary("done"),
        },
        now(),
    )
    .unwrap();
    runtime
        .apply(Commit::new().mutate(Mutation::UpsertTask(task)))
        .unwrap();
    let err = runtime
        .wake_agent(child.id, Actor::user())
        .expect_err("the parent is finishing");
    assert!(err.to_string().contains("is finishing its task"), "{err}");
    let spec = CreateAgentSpec {
        objective: Some("one more".into()),
        parent: Some(parent.id),
        config: Some(aether_core::agent::AgentConfig {
            effort: Some(aether_core::model::Effort::Low),
            ..Default::default()
        }),
        ..Default::default()
    };
    let err = runtime
        .create_agent(spec, Actor::agent(parent.id))
        .expect_err("no new child of a finishing parent");
    assert!(err.to_string().contains("is finishing its task"), "{err}");

    finishing.status = completed();
    upsert(&runtime, finishing);
    let woken = runtime
        .wake_agent(child.id, Actor::user())
        .expect("a person reopens under an ended parent");
    assert_eq!(woken.status.kind(), AgentStatusKind::Ready);
    let sent = runtime
        .send_message_reopening(
            sibling.id,
            vec![ContentBlock::text("one more chart")],
            Actor::agent(child.id),
        )
        .expect("an agent in reach reopens under an ended parent");
    assert!(sent.reopened);
}

/// A subtree pause stamps live agents only: a child reopened under an ended
/// parent falls under the pause of its nearest live ancestor.
#[tokio::test]
async fn a_reopened_child_inherits_a_pause_through_an_ended_parent() {
    let (runtime, _dir) = runtime().await;
    let root = create(&runtime, None);
    let parent = create(&runtime, Some(root.id));
    let child = create(&runtime, Some(parent.id));
    end(&runtime, child.id, completed(), 1);
    end(&runtime, parent.id, completed(), 1);
    runtime
        .pause_agent(root.id, true, Actor::user())
        .expect("pause");
    let ended = runtime.store.agent(parent.id).unwrap().unwrap();
    assert_eq!(ended.paused_via, None, "the ended parent is not stamped");
    let woken = runtime
        .wake_agent(child.id, Actor::user())
        .expect("reopened");
    assert!(woken.paused, "the root's subtree pause holds it");
    assert_eq!(woken.paused_via, Some(root.id));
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

/// What it handed to an ancestor would stop at its next end: refused while
/// any of it runs, allowed once it stopped.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_wake_is_refused_while_processes_it_handed_up_still_run() {
    let (runtime, _dir) = runtime().await;
    let parent = create(&runtime, None);
    let child = create(&runtime, Some(parent.id));
    end(&runtime, child.id, completed(), 1);
    runtime.handed_to.lock().insert(child.id, parent.id);
    let mut kept = std::process::Command::new("sleep")
        .arg("30")
        .env(aether_core::agent::PROCESS_AGENT_ENV, child.id.to_string())
        .env(aether_core::agent::PROCESS_KEEP_ENV, "1")
        .spawn()
        .expect("kept sleep");
    let mut process = std::process::Command::new("sleep")
        .arg("30")
        .env(aether_core::agent::PROCESS_AGENT_ENV, child.id.to_string())
        .spawn()
        .expect("sleep");
    let err = runtime
        .wake_agent(child.id, Actor::user())
        .expect_err("its handed process still runs");
    process.kill().expect("kill");
    process.wait().expect("reaped");
    let text = err.to_string();
    assert!(text.contains(&process.id().to_string()), "{text}");
    assert!(text.contains(&parent.id.to_string()), "{text}");
    assert!(
        !text.contains(&kept.id().to_string()),
        "a kept process never stops: {text}"
    );
    let woken = runtime.wake_agent(child.id, Actor::user());
    kept.kill().expect("kill kept");
    kept.wait().expect("reaped kept");
    woken.expect("only a kept process runs now");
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
    let err = runtime
        .send_message(child.id, vec![ContentBlock::text("more")], Actor::user())
        .expect_err("a message is held to the same bounds");
    assert!(err.to_string().contains("network"), "{err}");
    assert_eq!(runtime.store.agent(child.id).unwrap().unwrap(), before);
}

/// An agent that handed processes up after the scan before the hold is
/// refused as winding down, never reopened unchecked.
#[tokio::test]
async fn a_hand_up_after_the_process_scan_refuses_the_reopen() {
    let (runtime, _dir) = runtime().await;
    let parent = create(&runtime, None);
    let child = create(&runtime, Some(parent.id));
    end(&runtime, child.id, completed(), 1);
    let row = runtime.store.agent(child.id).unwrap().unwrap();
    let unscanned = super::HandedScan::default();
    runtime
        .refuse_handed_processes(&row, &unscanned)
        .expect("nothing handed up");
    runtime.handed_to.lock().insert(child.id, parent.id);
    let err = runtime
        .refuse_handed_processes(&row, &unscanned)
        .expect_err("handed up since the scan");
    assert!(err.to_string().contains("winding down"), "{err}");
    let scanned = runtime.scan_handed_processes(child.id).expect("scan");
    assert!(scanned.looked && scanned.pids.is_empty(), "{scanned:?}");
    runtime
        .refuse_handed_processes(&row, &scanned)
        .expect("scanned, and nothing of it runs");
}

/// A subtree pause rooted at a parent that then ended still holds that
/// parent's live children, so a worker reopened under it falls under it too
/// and a subtree resume of the ended root lifts it with its sibling.
#[tokio::test]
async fn a_reopened_child_falls_under_a_pause_rooted_at_its_ended_parent() {
    let (runtime, _dir) = runtime().await;
    let root = create(&runtime, None);
    let parent = create(&runtime, Some(root.id));
    let child = create(&runtime, Some(parent.id));
    let sibling = create(&runtime, Some(parent.id));
    end(&runtime, child.id, completed(), 1);
    runtime
        .pause_agent(parent.id, true, Actor::user())
        .expect("pause the parent's subtree");
    // The parent's in-flight turn ends it while its subtree is paused.
    end(&runtime, parent.id, failed(), 0);
    let held = runtime.store.agent(sibling.id).unwrap().unwrap();
    assert_eq!(
        held.paused_via,
        Some(parent.id),
        "the pause holds the sibling"
    );

    let woken = runtime
        .wake_agent(child.id, Actor::user())
        .expect("reopened under the ended parent");
    assert!(woken.paused, "held like its sibling");
    assert_eq!(woken.paused_via, Some(parent.id));
    let lifted = runtime
        .resume_agent(parent.id, true, Actor::user())
        .expect("a subtree resume of the ended root");
    let lifted: Vec<AgentId> = lifted.iter().map(|agent| agent.id).collect();
    assert!(
        lifted.contains(&child.id) && lifted.contains(&sibling.id),
        "{lifted:?}"
    );
    let row = runtime.store.agent(child.id).unwrap().unwrap();
    assert!(!row.paused && row.paused_via.is_none());
}

/// root > parent > {completed child, live sibling}; the parent's subtree is
/// paused, then the parent fails. Returns (root, child, sibling).
fn ended_pause_root(runtime: &Runtime) -> (AgentId, AgentId, AgentId) {
    let root = create(runtime, None);
    let parent = create(runtime, Some(root.id));
    let child = create(runtime, Some(parent.id));
    let sibling = create(runtime, Some(parent.id));
    end(runtime, child.id, completed(), 1);
    runtime
        .pause_agent(parent.id, true, Actor::user())
        .expect("pause the parent's subtree");
    end(runtime, parent.id, failed(), 0);
    let held = runtime.store.agent(sibling.id).unwrap().unwrap();
    assert_eq!(held.paused_via, Some(parent.id));
    (root.id, child.id, sibling.id)
}

/// A resume or a newer pause from above the ended root supersedes its stamp:
/// the reopened child follows what now holds its live sibling.
#[tokio::test]
async fn a_resume_or_pause_from_above_overrides_an_ended_parents_pause() {
    let (runtime, _dir) = runtime().await;
    let (root, child, sibling) = ended_pause_root(&runtime);
    runtime
        .resume_agent(root, true, Actor::user())
        .expect("resume the whole tree");
    assert!(!runtime.store.agent(sibling).unwrap().unwrap().paused);
    let woken = runtime.wake_agent(child, Actor::user()).expect("reopened");
    assert!(!woken.paused && woken.paused_via.is_none(), "{woken:?}");

    let (runtime, _dir) = self::runtime().await;
    let (root, child, sibling) = ended_pause_root(&runtime);
    runtime
        .pause_agent(root, true, Actor::user())
        .expect("pause the whole tree");
    let held = runtime.store.agent(sibling).unwrap().unwrap();
    assert_eq!(held.paused_via, Some(root));
    let woken = runtime.wake_agent(child, Actor::user()).expect("reopened");
    assert!(woken.paused);
    assert_eq!(woken.paused_via, Some(root), "held like its sibling");
}
