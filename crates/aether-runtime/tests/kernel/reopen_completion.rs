//! 1.5.4 review fixes: how a parent with live children ends its task, and
//! who hears a text-only end.
use super::reopen::{only_child, owned_tasks, tool_errors};
use super::*;
use aether_core::delegation::{DelegationPolicy, WorkerChoice};
use aether_core::inbox::InboxKind;
use aether_core::task::TaskStatus;

const CHILD_MODEL: &str = "anthropic/claude-sonnet-5-5";

/// A parent on another provider than its children, so each side's scripted
/// replies are its own whatever order their turns run in.
fn parent_spec(objective: Option<&str>, long_lived: bool) -> CreateAgentSpec {
    let mut parent = spec(objective.unwrap_or("idle"));
    parent.objective = objective.map(str::to_owned);
    parent.model = Some(ModelRef::parse("openai/gpt-6.1-sol").expect("parent model"));
    let config = parent.config.as_mut().expect("config");
    config.long_lived = long_lived;
    config.delegation_policy = Some(DelegationPolicy {
        workers: vec![WorkerChoice {
            model: Some(ModelRef::parse(CHILD_MODEL).expect("child model")),
            tier: None,
            effort: None,
        }],
        ..Default::default()
    });
    parent
}

fn delegate_without_waiting() -> (&'static str, serde_json::Value) {
    (
        "delegate",
        json!({"model": CHILD_MODEL, "effort": "low", "role": "worker",
               "objective": "index", "wait": false}),
    )
}

/// The child parks for an hour, live for the whole test.
fn park_the_child(h: &Harness) {
    h.client.push_for(
        "anthropic",
        ScriptedClient::tool_call("wait_for", json!({"timeout_seconds": 3600})),
    );
}

fn saw(h: &Harness, needle: &str) -> bool {
    h.client
        .requests()
        .iter()
        .any(|request| format!("{request:?}").contains(needle))
}

fn task_result(h: &Harness, task: aether_core::id::TaskId) -> aether_core::task::TaskResult {
    let task = h.store.task(task).expect("task").expect("exists");
    let TaskStatus::Completed { result } = task.status else {
        panic!("{:?}", task.status)
    };
    result
}

/// A text-only end while a child lives is told once that the text reached
/// no child; it then completes as any text-only end, instead of parking.
#[tokio::test]
async fn a_text_only_end_with_a_live_child_is_noticed_once_then_completes() {
    let h = harness(vec![]).await;
    park_the_child(&h);
    h.client.push_for(
        "openai",
        ScriptedClient::tool_calls(&[delegate_without_waiting()], None),
    );
    for text in ["Delegated the indexing.", "The index is underway."] {
        h.client.push_for("openai", ScriptedClient::text(text));
    }
    let (parent, task) = h
        .runtime
        .create_agent(parent_spec(Some("split the work"), false), Actor::user())
        .expect("create");
    let child = only_child(&h, parent.id).await;
    h.wait_until(parent.id, |s| s.kind() == AgentStatusKind::Completed)
        .await;
    assert!(saw(
        &h,
        &format!(
            "your children {} are live; your text reached none of them",
            child.id
        )
    ));
    let result = task_result(&h, task.expect("task").id);
    assert!(result.ended_without_completion);
    assert_eq!(result.summary, "The index is underway.");
    assert!(
        !saw(&h, "is still active. Call `complete_task`"),
        "the children notice is the only nudge"
    );
}

/// A long-lived parent is not exempt: its complete_task is refused while a
/// child lives, and cancel_children cancels the child and completes.
#[tokio::test]
async fn a_long_lived_parent_completes_over_a_live_child_only_by_cancelling_it() {
    let h = harness(vec![]).await;
    park_the_child(&h);
    h.client.push_for(
        "openai",
        ScriptedClient::tool_calls(
            &[
                delegate_without_waiting(),
                ("complete_task", json!({"summary": "done early"})),
                (
                    "complete_task",
                    json!({"summary": "done", "cancel_children": true}),
                ),
            ],
            None,
        ),
    );
    h.client
        .push_for("openai", ScriptedClient::text("Waiting for more."));
    let (parent, task) = h
        .runtime
        .create_agent(parent_spec(Some("split the work"), true), Actor::user())
        .expect("create");
    let child = only_child(&h, parent.id).await;
    h.wait_until(child.id, |s| s.kind() == AgentStatusKind::Cancelled)
        .await;
    let errors = tool_errors(&h, parent.id);
    assert!(
        errors.iter().any(|e| e.contains(&format!(
            "complete_task refused: live children {}",
            child.id
        ))),
        "{errors:?}"
    );
    h.wait_for("the task completed", || {
        h.store
            .task(task.as_ref().expect("task").id)
            .expect("task")
            .is_some_and(|t| t.status.kind() == TaskStatusKind::Completed)
    })
    .await;
    assert_eq!(task_result(&h, task.expect("task").id).summary, "done");
}

/// A complete_task refused for another reason (no task) cancels nothing,
/// even with cancel_children.
#[tokio::test]
async fn a_refused_completion_leaves_the_children_running() {
    let h = harness(vec![]).await;
    park_the_child(&h);
    h.client.push_for(
        "openai",
        ScriptedClient::tool_calls(
            &[
                delegate_without_waiting(),
                (
                    "complete_task",
                    json!({"summary": "done", "cancel_children": true}),
                ),
            ],
            None,
        ),
    );
    h.client
        .push_for("openai", ScriptedClient::text("Nothing to complete."));
    let (parent, _) = h
        .runtime
        .create_agent(parent_spec(None, true), Actor::user())
        .expect("create");
    h.runtime
        .send_message(parent.id, vec![ContentBlock::text("start")], Actor::user())
        .expect("send");
    let child = only_child(&h, parent.id).await;
    h.wait_for("complete_task found no task", || {
        h.store
            .events(0, 10_000, &EventFilter::for_agent(parent.id))
            .expect("events")
            .into_iter()
            .any(|e| {
                matches!(e.kind, EventKind::ToolSucceeded { outcome, .. }
                if outcome.structured.as_ref().is_some_and(|s| s["task_less"] == true))
            })
    })
    .await;
    h.wait_until(child.id, |s| matches!(s, AgentStatus::Waiting { .. }))
        .await;
    h.wait_until(parent.id, |s| matches!(s, AgentStatus::Waiting { .. }))
        .await;
    let errors = tool_errors(&h, parent.id);
    assert!(
        errors.iter().all(|e| !e.contains("live children")),
        "{errors:?}"
    );
    let child = h.store.agent(child.id).expect("agent").expect("exists");
    assert!(!child.status.is_terminal(), "{:?}", child.status);
}

/// Text on the last allowed turn completes the task at once: no nudge
/// asks for a turn the agent no longer has.
#[tokio::test]
async fn a_text_only_end_on_the_last_turn_completes_without_a_nudge() {
    let h = harness(vec![ScriptedClient::text("All 42 files are indexed.")]).await;
    let mut one_turn = spec("index the files");
    one_turn.config.as_mut().expect("config").max_turns = Some(1);
    let (agent, task) = h
        .runtime
        .create_agent(one_turn, Actor::user())
        .expect("create");
    h.wait_until(agent.id, |s| s.kind() == AgentStatusKind::Completed)
        .await;
    assert_eq!(h.client.requests().len(), 1, "no nudge turn");
    let result = task_result(&h, task.expect("task").id);
    assert!(result.ended_without_completion);
    assert_eq!(result.summary, "All 42 files are indexed.");
}

/// A person gave the child its task, so the creator is the person; the live
/// parent hears of the text-only end too.
#[tokio::test]
async fn a_parent_hears_a_text_only_end_of_a_task_a_person_gave_its_child() {
    let h = harness(vec![
        ScriptedClient::text("Counting."),
        ScriptedClient::text("There are 42 files."),
        ScriptedClient::text("Noted."),
    ])
    .await;
    let (parent, _) = h
        .runtime
        .create_agent(idle_spec(), Actor::user())
        .expect("parent");
    let mut child = spec("count the files");
    child.parent = Some(parent.id);
    let (child, _) = h.runtime.create_agent(child, Actor::user()).expect("child");
    h.wait_until(child.id, |s| s.kind() == AgentStatusKind::Completed)
        .await;
    let tasks = owned_tasks(&h, child.id);
    assert_eq!(tasks[0].creator, Actor::user());
    let told = h
        .store
        .inbox(parent.id, 0)
        .expect("inbox")
        .into_iter()
        .find_map(|item| match item.kind {
            InboxKind::TaskCompleted {
                task,
                result,
                agent,
            } => Some((task, result, agent)),
            _ => None,
        })
        .expect("the parent heard");
    assert_eq!(told.0, tasks[0].id);
    assert_eq!(told.2, Some(child.id));
    assert!(told.1.ended_without_completion);
}
