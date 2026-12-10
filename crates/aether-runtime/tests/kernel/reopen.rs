//! 1.5.4: reopening finished agents, completing with live children, a child's
//! message reaching any parent wait, and the flagged text-only end.
use super::*;
use aether_core::inbox::InboxKind;
use aether_core::task::{Task, TaskStatus};

pub(super) async fn only_child(h: &Harness, parent: AgentId) -> Agent {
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

pub(super) fn owned_tasks(h: &Harness, owner: AgentId) -> Vec<Task> {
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

fn resumed_reasons(h: &Harness, id: AgentId) -> Vec<String> {
    h.store
        .events(0, 10_000, &EventFilter::for_agent(id))
        .expect("events")
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::AgentResumed { reason, .. } => Some(reason),
            _ => None,
        })
        .collect()
}

pub(super) fn tool_errors(h: &Harness, id: AgentId) -> Vec<String> {
    h.store
        .events(0, 10_000, &EventFilter::for_agent(id))
        .expect("events")
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ToolFailed { error, .. } => Some(error),
            EventKind::ToolSucceeded { outcome, .. } if outcome.is_error => Some(outcome.content),
            _ => None,
        })
        .collect()
}

/// R2: a parent's message reopens its completed child on a new task; the
/// first result stands, and the follow-up's result reaches the parent.
#[tokio::test]
async fn a_parent_reopens_its_completed_child_and_hears_the_new_result() {
    let h = harness(vec![
        ScriptedClient::tool_call(
            "delegate",
            json!({"model": "anthropic/claude-sonnet-5-5", "effort": "low", "role": "worker",
                   "objective": "write the report", "wait": true}),
        ),
        ScriptedClient::tool_call("complete_task", json!({"summary": "report v1"})),
    ])
    .await;
    let child_turn = h.client.hold_response_at(2);
    let (parent, _) = h
        .runtime
        .create_agent(idle_spec(), Actor::user())
        .expect("create");
    h.runtime
        .send_message(parent.id, vec![ContentBlock::text("start")], Actor::user())
        .expect("send");
    let child = only_child(&h, parent.id).await;
    h.client.push(ScriptedClient::tool_calls(
        &[
            (
                "send_message",
                json!({"to": child.id, "content": "add a chart"}),
            ),
            ("wait_for", json!({})),
        ],
        None,
    ));
    h.client.push(ScriptedClient::tool_call(
        "complete_task",
        json!({"summary": "report v2"}),
    ));
    h.client.push(ScriptedClient::text("Both versions are in."));
    child_turn.cancel();

    h.wait_for("every scripted turn ran", || h.client.remaining() == 0)
        .await;
    h.wait_for("the follow-up completed", || {
        owned_tasks(&h, child.id).len() == 2
            && owned_tasks(&h, child.id)
                .iter()
                .all(|task| task.status.kind() == TaskStatusKind::Completed)
    })
    .await;
    h.wait_until(parent.id, |s| s.kind() == AgentStatusKind::Waiting)
        .await;
    let tasks = owned_tasks(&h, child.id);
    let TaskStatus::Completed { result: first } = &tasks[0].status else {
        unreachable!()
    };
    assert_eq!(first.summary, "report v1", "the first result stands");
    assert_eq!(tasks[1].objective, "add a chart");
    assert_eq!(tasks[1].creator, Actor::agent(parent.id));
    let TaskStatus::Completed { result: second } = &tasks[1].status else {
        unreachable!()
    };
    assert_eq!(second.summary, "report v2");
    let stored = h.store.agent(child.id).expect("agent").expect("exists");
    assert_eq!(stored.current_task, Some(tasks[1].id));
    assert_eq!(stored.status.kind(), AgentStatusKind::Completed);

    let saw = format!("{:?}", h.client.requests().last().expect("request"));
    assert!(
        saw.contains(&format!("it reopened {} on task {}", child.id, tasks[1].id)),
        "the parent was told the new task: {saw}"
    );
    assert!(
        saw.contains(&format!("Task {} completed: report v2", tasks[1].id)),
        "the follow-up's result reached the parent: {saw}"
    );
}

/// R5: a child's message wakes a parent waiting on another child's task;
/// before 1.5.4 only the awaited task's owner was heard.
#[tokio::test]
async fn a_childs_message_wakes_a_parent_waiting_on_a_sibling() {
    let worker = |objective: &str, wait: bool| {
        json!({"model": "anthropic/claude-sonnet-5-5", "effort": "low", "role": "worker",
               "objective": objective, "wait": wait})
    };
    let h = harness(vec![
        ScriptedClient::tool_calls(
            &[
                ("delegate", worker("draft the schema", false)),
                ("delegate", worker("build the store layer", true)),
            ],
            None,
        ),
        ScriptedClient::tool_call("wait_for", json!({"timeout_seconds": 3600})),
        ScriptedClient::tool_call("wait_for", json!({"timeout_seconds": 3600})),
        ScriptedClient::text("Noted; still waiting on the store layer."),
    ])
    .await;
    let (parent, _) = h
        .runtime
        .create_agent(spec("build the app"), Actor::user())
        .expect("create");
    let parked = h
        .wait_until(parent.id, |s| matches!(s, AgentStatus::Waiting { .. }))
        .await;
    let AgentStatus::Waiting { condition } = parked.clone() else {
        unreachable!()
    };
    let awaited = condition.task_ids();
    assert_eq!(awaited.len(), 1, "{condition:?}");
    h.wait_for("both children parked", || h.client.remaining() == 1)
        .await;
    let children = h
        .store
        .agents(&AgentFilter {
            parent: Some(parent.id),
            ..Default::default()
        })
        .expect("agents");
    assert_eq!(children.len(), 2);
    let sibling = children
        .iter()
        .find(|child| {
            child
                .current_task
                .is_some_and(|task| !awaited.contains(&task))
        })
        .expect("the child whose task is not awaited");
    h.runtime
        .send_message(
            parent.id,
            vec![ContentBlock::text("the schema is half done")],
            Actor::agent(sibling.id),
        )
        .expect("send");

    h.wait_for("the parent answered", || h.client.remaining() == 0)
        .await;
    let woke = format!("message from your child {}", sibling.id);
    assert!(resumed_reasons(&h, parent.id).contains(&woke));
    let restored = h
        .wait_until(parent.id, |s| matches!(s, AgentStatus::Waiting { .. }))
        .await;
    assert_eq!(restored, parked, "the interrupted wait is restored");
}

/// R4: complete_task is refused while a child lives, naming it; with
/// cancel_children the child is cancelled and the task completes.
#[tokio::test]
async fn complete_task_waits_for_live_children_unless_it_cancels_them() {
    let h = harness(vec![ScriptedClient::tool_calls(
        &[
            (
                "delegate",
                json!({"model": "anthropic/claude-sonnet-5-5", "effort": "low",
                       "role": "worker", "objective": "index", "wait": false}),
            ),
            ("complete_task", json!({"summary": "done early"})),
            (
                "complete_task",
                json!({"summary": "done", "cancel_children": true}),
            ),
        ],
        None,
    )])
    .await;
    let child_turn = h.client.hold_response_at(2);
    let (parent, task) = h
        .runtime
        .create_agent(spec("split the work"), Actor::user())
        .expect("create");
    let child = only_child(&h, parent.id).await;
    h.wait_until(parent.id, |s| s.kind() == AgentStatusKind::Completed)
        .await;
    child_turn.cancel();
    let errors = tool_errors(&h, parent.id);
    assert!(
        errors.iter().any(|e| e.contains(&format!(
            "complete_task refused: live children {}",
            child.id
        ))),
        "{errors:?}"
    );
    h.wait_until(child.id, |s| s.kind() == AgentStatusKind::Cancelled)
        .await;
    let task = h
        .store
        .task(task.expect("task").id)
        .expect("task")
        .expect("exists");
    let TaskStatus::Completed { result } = task.status else {
        panic!("{:?}", task.status)
    };
    assert_eq!(result.summary, "done");
}

/// R4: fail_task is never held back by a live child.
#[tokio::test]
async fn fail_task_still_ends_a_parent_with_a_live_child() {
    let h = harness(vec![ScriptedClient::tool_calls(
        &[
            (
                "delegate",
                json!({"model": "anthropic/claude-sonnet-5-5", "effort": "low",
                       "role": "worker", "objective": "index", "wait": false}),
            ),
            ("fail_task", json!({"error": "the repository is gone"})),
        ],
        None,
    )])
    .await;
    let child_turn = h.client.hold_response_at(2);
    let (parent, task) = h
        .runtime
        .create_agent(spec("split the work"), Actor::user())
        .expect("create");
    only_child(&h, parent.id).await;
    h.wait_until(parent.id, |s| s.kind() == AgentStatusKind::Failed)
        .await;
    child_turn.cancel();
    let task = h
        .store
        .task(task.expect("task").id)
        .expect("task")
        .expect("exists");
    assert_eq!(task.status.kind(), TaskStatusKind::Failed);
    assert!(tool_errors(&h, parent.id).is_empty());
}

/// R6: a child whose turns end in text completes flagged, and its parent is
/// told who ended that way and with what words.
#[tokio::test]
async fn a_text_only_end_completes_flagged_and_tells_the_parent() {
    let h = harness(vec![
        ScriptedClient::tool_call(
            "delegate",
            json!({"model": "anthropic/claude-sonnet-5-5", "effort": "low", "role": "worker",
                   "objective": "count the files", "wait": true}),
        ),
        ScriptedClient::text("Counting."),
        ScriptedClient::text("There are 42 files."),
        ScriptedClient::tool_call("complete_task", json!({"summary": "42 files"})),
    ])
    .await;
    let (parent, _) = h
        .runtime
        .create_agent(spec("survey the repository"), Actor::user())
        .expect("create");
    let child = only_child(&h, parent.id).await;
    h.wait_until(parent.id, |s| s.kind() == AgentStatusKind::Completed)
        .await;
    let tasks = owned_tasks(&h, child.id);
    assert_eq!(tasks.len(), 1);
    let TaskStatus::Completed { result } = &tasks[0].status else {
        panic!("{:?}", tasks[0].status)
    };
    assert!(result.ended_without_completion);
    assert_eq!(result.summary, "There are 42 files.");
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
        .expect("the parent's report");
    assert_eq!(told.0, tasks[0].id);
    assert_eq!(told.2, Some(child.id));
    assert!(told.1.ended_without_completion);
    let saw = format!("{:?}", h.client.requests().last().expect("request"));
    assert!(
        saw.contains(&format!("ended without complete_task (agent {})", child.id)),
        "{saw}"
    );
}
