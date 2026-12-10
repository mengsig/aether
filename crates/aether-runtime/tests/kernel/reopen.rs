//! 1.5.4: an explicit wake reopens a completed agent on a new task.
use super::*;
use aether_core::delegation::{DelegationPolicy, WorkerChoice};
use aether_core::task::{Task, TaskStatus};

const CHILD_MODEL: &str = "anthropic/claude-sonnet-5-5";

/// A parent on another provider than its child, so each side's scripted
/// replies are its own whatever order their turns run in.
fn parent_spec() -> CreateAgentSpec {
    let mut parent = spec("idle");
    parent.objective = None;
    parent.model = Some(ModelRef::parse("openai/gpt-6.1-sol").expect("parent model"));
    let config = parent.config.as_mut().expect("config");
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

async fn only_child(h: &Harness, parent: AgentId) -> Agent {
    let children = || {
        h.store
            .agents(&AgentFilter {
                parent: Some(parent),
                ..Default::default()
            })
            .expect("agents")
    };
    h.wait_for("the delegated child", || !children().is_empty())
        .await;
    let mut found = children();
    assert_eq!(found.len(), 1, "one child: {found:?}");
    found.pop().expect("child")
}

fn owned_tasks(h: &Harness, owner: AgentId) -> Vec<Task> {
    let mut tasks = h
        .store
        .tasks(&TaskFilter {
            owner: Some(owner),
            ..Default::default()
        })
        .expect("tasks");
    tasks.sort_by_key(|task| task.created_at);
    tasks
}

fn all_completed(h: &Harness, owner: AgentId, count: usize) -> bool {
    let tasks = owned_tasks(h, owner);
    tasks.len() == count
        && tasks
            .iter()
            .all(|task| task.status.kind() == TaskStatusKind::Completed)
}

/// R2: the parent wakes its completed child with a message, which reopens it
/// on a new task; the first result stands, and the follow-up's result reaches
/// the parent.
#[tokio::test]
async fn a_parent_reopens_its_completed_child_and_hears_the_new_result() {
    let h = harness(Vec::new()).await;
    h.client.push_for(
        "openai",
        ScriptedClient::tool_call(
            "delegate",
            json!({"model": CHILD_MODEL, "effort": "low", "role": "worker",
                   "objective": "write the report", "wait": true}),
        ),
    );
    h.client.push_for("openai", ScriptedClient::text("Got v1."));
    h.client.push_for(
        "anthropic",
        ScriptedClient::tool_call("complete_task", json!({"summary": "report v1"})),
    );
    let (parent, _) = h
        .runtime
        .create_agent(parent_spec(), Actor::user())
        .expect("create");
    h.runtime
        .send_message(parent.id, vec![ContentBlock::text("start")], Actor::user())
        .expect("send");
    let child = only_child(&h, parent.id).await;
    h.wait_for("every first-round turn ran", || h.client.remaining() == 0)
        .await;
    h.wait_for("the first task completed", || {
        all_completed(&h, child.id, 1)
    })
    .await;
    h.wait_until(parent.id, |s| s.kind() == AgentStatusKind::Waiting)
        .await;

    h.client.push_for(
        "anthropic",
        ScriptedClient::tool_call("complete_task", json!({"summary": "report v2"})),
    );
    h.client
        .push_for("openai", ScriptedClient::text("Both versions are in."));
    let woken = h
        .runtime
        .wake_agent_with(
            child.id,
            Actor::agent(parent.id),
            Some("add a chart".into()),
        )
        .expect("reopened");
    let follow_up = woken.task.expect("a new task");

    h.wait_for("every scripted turn ran", || h.client.remaining() == 0)
        .await;
    h.wait_for("the follow-up completed", || all_completed(&h, child.id, 2))
        .await;
    h.wait_until(parent.id, |s| s.kind() == AgentStatusKind::Waiting)
        .await;
    let tasks = owned_tasks(&h, child.id);
    let TaskStatus::Completed { result: first } = &tasks[0].status else {
        unreachable!()
    };
    assert_eq!(first.summary, "report v1", "the first result stands");
    assert_eq!(tasks[1].id, follow_up);
    assert_eq!(tasks[1].objective, "add a chart");
    assert_eq!(tasks[1].creator, Actor::agent(parent.id));
    let TaskStatus::Completed { result: second } = &tasks[1].status else {
        unreachable!()
    };
    assert_eq!(second.summary, "report v2");
    let stored = h.store.agent(child.id).expect("agent").expect("exists");
    assert_eq!(stored.current_task, Some(follow_up));
    assert_eq!(stored.status.kind(), AgentStatusKind::Completed);

    let saw = format!("{:?}", h.client.requests().last().expect("request"));
    assert!(
        saw.contains(&format!("Task {follow_up} completed: report v2")),
        "the follow-up's result reached the parent: {saw}"
    );
}
