//! unanswered turns scenarios and fixtures.
use super::*;
use aether_core::agent::WaitCondition;

/// A reply with no content at all: no text and no tool call.
fn empty_reply() -> aether_model::testing::ScriptedResponse {
    Ok(vec![
        StreamEvent::MessageStart {
            provider_message_id: Some("scripted".into()),
            model: Some("scripted".into()),
        },
        StreamEvent::Stop {
            reason: aether_core::model::StopReason::EndTurn,
        },
        StreamEvent::MessageStop,
    ])
}

fn last_request_mentions(h: &Harness, needle: &str) -> bool {
    h.client
        .requests()
        .last()
        .is_some_and(|r| r.messages.iter().any(|m| m.text().contains(needle)))
}

fn coordinating_worker(h: &Harness, objective: &str) -> (Agent, TaskId) {
    let reply = h.client.hold_next_response();
    let (agent, task) = h
        .runtime
        .create_agent(spec(objective), Actor::user())
        .expect("worker");
    let (child, child_task) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                parent: Some(agent.id),
                config: Some(AgentConfig {
                    effort: Some(aether_core::model::Effort::Low),
                    ..Default::default()
                }),
                start: true,
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("live idle child");
    assert!(!child.status.is_terminal());
    assert!(child_task.is_none());
    reply.cancel();
    (agent, task.expect("assigned task").id)
}

#[tokio::test]
async fn an_api_prose_answer_with_an_empty_inbox_completes_in_one_turn() {
    for max_turns in [None, Some(1)] {
        let h = harness(vec![ScriptedClient::text("Here is the result.")]).await;
        let mut worker = spec("investigate the flake");
        worker.config.as_mut().expect("worker config").max_turns = max_turns;
        let (agent, task) = h
            .runtime
            .create_agent(worker, Actor::user())
            .expect("create");
        let status = h.wait_until(agent.id, |s| s.is_terminal()).await;
        assert_eq!(
            status,
            AgentStatus::Completed {
                summary: Some("Here is the result.".into())
            }
        );
        let task = h.store.task(task.expect("task").id).unwrap().unwrap();
        assert!(task.result().expect("completed").ended_without_completion);
        assert_eq!(h.client.requests().len(), 1);
        let invocations = h.store.invocations_for_agent(agent.id).unwrap();
        let [reply] = invocations.as_slice() else {
            panic!("expected one recorded response, got {}", invocations.len());
        };
        let usage = h.store.agent(agent.id).unwrap().unwrap().stats.usage;
        assert_eq!(usage, reply.usage);
        assert!(usage.input_tokens > 0 && usage.output_tokens > 0 && usage.cost_usd > 0.0);
        assert!(h.store.inbox(agent.id, 0).unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_live_long_lived_update_keeps_the_worker_open_after_first_prose() {
    let h = harness(vec![
        ScriptedClient::text("I inspected the build."),
        ScriptedClient::text("I can keep helping."),
        ScriptedClient::text("The release build is green."),
    ])
    .await;
    let release = h.client.hold_next_response().drop_guard();
    let (agent, task) = h
        .runtime
        .create_agent(spec("inspect the build"), Actor::user())
        .expect("start worker");
    let id = agent.id;
    let task = task.expect("assigned task").id;
    tokio::time::timeout(
        Duration::from_secs(5),
        h.wait_for("first model request", || h.client.requests().len() == 1),
    )
    .await
    .expect("first response is pending");
    #[cfg(target_os = "linux")]
    let process = super::background_tools::Sibling::tagged(id);
    let updated = h
        .runtime
        .update_agent(
            id,
            AgentUpdate {
                long_lived: Some(true),
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("live update accepted");
    assert!(updated.config.long_lived && !agent.config.long_lived);
    drop(release);

    assert_long_lived_reminder(&h, id).await;
    confirm_operator_follow_up(&h, id).await;
    assert_eq!(
        h.store.task(task).unwrap().unwrap().status.kind(),
        TaskStatusKind::Active
    );
    #[cfg(target_os = "linux")]
    assert!(process.alive(), "the worker's tagged process survived");
}

async fn assert_long_lived_reminder(h: &Harness, id: AgentId) {
    let status = tokio::time::timeout(
        Duration::from_secs(5),
        h.wait_until(id, |s| {
            s.is_terminal() || s.kind() == AgentStatusKind::Waiting
        }),
    )
    .await
    .expect("prose settled");
    assert_eq!(
        status,
        AgentStatus::Waiting {
            condition: WaitCondition::Inbox
        }
    );
    assert!(last_request_mentions(h, "you have not completed it"));
    assert!(!last_request_mentions(
        h,
        "records your final answer as the result"
    ));
    assert_eq!(h.client.requests().len(), 2);
}

async fn confirm_operator_follow_up(h: &Harness, id: AgentId) {
    let message = "Check the release build.";
    h.runtime
        .send_message(id, vec![ContentBlock::text(message)], Actor::user())
        .expect("follow-up accepted");
    tokio::time::timeout(
        Duration::from_secs(5),
        h.wait_for("the operator's message got a reply", || {
            let agent = h.store.agent(id).unwrap().unwrap();
            agent.stats.turns == 3 && agent.status.kind() == AgentStatusKind::Waiting
        }),
    )
    .await
    .expect("follow-up turn ended");
    assert_eq!(h.client.requests().len(), 3);
    assert!(last_request_mentions(h, message));
}

#[tokio::test]
async fn a_one_shot_worker_answers_a_steer_accepted_during_its_first_prose_reply() {
    let h = harness(vec![
        ScriptedClient::text("I inspected the build."),
        ScriptedClient::text("The release build is green."),
    ])
    .await;
    let release = h.client.hold_next_response().drop_guard();
    let (agent, task) = h
        .runtime
        .create_agent(spec("inspect the build"), Actor::user())
        .expect("start worker");
    tokio::time::timeout(
        Duration::from_secs(5),
        h.wait_for("first request built", || !h.client.requests().is_empty()),
    )
    .await
    .expect("first request");
    let steer = "check the release build specifically";
    assert!(!last_request_mentions(&h, steer));
    h.runtime
        .send_message(agent.id, vec![ContentBlock::text(steer)], Actor::user())
        .expect("steer accepted");
    drop(release);

    let status = tokio::time::timeout(
        Duration::from_secs(5),
        h.wait_until(agent.id, |s| s.is_terminal()),
    )
    .await
    .expect("worker settled");
    assert_eq!(
        status,
        AgentStatus::Completed {
            summary: Some("The release build is green.".into())
        }
    );
    assert!(last_request_mentions(&h, steer));
    assert_eq!(h.client.requests().len(), 2);
    let task = h
        .store
        .task(task.expect("assigned task").id)
        .unwrap()
        .unwrap();
    assert_eq!(
        task.result().unwrap().summary,
        "The release build is green."
    );
    let settled = h.store.agent(agent.id).unwrap().unwrap();
    assert!(
        h.store
            .inbox(agent.id, settled.inbox_cursor)
            .unwrap()
            .is_empty()
    );
}

/// Nudged once, a worker's next turn said nothing. An empty reply is no answer:
/// the worker is woken again and closes the task with its own summary.
#[tokio::test]
async fn an_empty_reply_after_the_nudge_does_not_complete_the_task() {
    let h = harness(vec![
        ScriptedClient::text("I looked into it."),
        empty_reply(),
        ScriptedClient::tool_call("complete_task", json!({"summary": "the real summary"})),
    ])
    .await;
    let (agent, task) = coordinating_worker(&h, "investigate the flake");
    let status = h.wait_until(agent.id, |s| s.is_terminal()).await;
    assert_eq!(
        status,
        AgentStatus::Completed {
            summary: Some("the real summary".into())
        }
    );
    let task = h.store.task(task).expect("task").expect("exists");
    assert_eq!(
        task.result().map(|r| r.summary.as_str()),
        Some("the real summary"),
        "the empty turn did not close the task first"
    );
    assert!(
        last_request_mentions(&h, "ended without an answer"),
        "the worker was told its turn said nothing"
    );
    assert_eq!(h.client.remaining(), 0);
}

/// Silent turns are bounded like failed ones: a run as long as the failure limit
/// fails the task, never completes it, and a real answer restarts the count.
#[tokio::test]
async fn silent_turns_in_a_row_fail_the_task_instead_of_completing_it() {
    let h = harness_configured(
        vec![
            empty_reply(),
            empty_reply(),
            ScriptedClient::text("Progress so far."),
            empty_reply(),
            empty_reply(),
            empty_reply(),
        ],
        |_| {},
        |c| c.max_consecutive_failures = 3,
    )
    .await;
    let (agent, task) = coordinating_worker(&h, "investigate the flake");
    let status = h.wait_until(agent.id, |s| s.is_terminal()).await;
    let AgentStatus::Failed { error: reason } = &status else {
        panic!("a run of silent turns fails the agent: {status:?}");
    };
    assert!(reason.contains("3 turns in a row"), "{reason}");
    assert!(reason.contains("without an answer"), "{reason}");
    let task = h.store.task(task).expect("task").expect("exists");
    assert_eq!(task.status.kind(), TaskStatusKind::Failed);
    assert_eq!(
        h.client.remaining(),
        0,
        "the answer in between reset the count, so all six turns ran"
    );
}

/// The nudge a worker got on an earlier task does not count for the next one:
/// a first prose reply on the task a wake opens is nudged, not its result.
#[tokio::test]
async fn a_nudge_sent_before_a_wake_does_not_count_for_the_task_it_opens() {
    let h = harness(vec![
        ScriptedClient::text("I looked at the first task."),
        ScriptedClient::tool_call("fail_task", json!({"error": "the index is corrupt"})),
        ScriptedClient::text("Here is what I found on the second task."),
        ScriptedClient::tool_call("complete_task", json!({"summary": "second task done"})),
    ])
    .await;
    let (agent, first) = coordinating_worker(&h, "index the repository");
    h.wait_until(agent.id, |s| s.kind() == AgentStatusKind::Failed)
        .await;
    assert!(last_request_mentions(
        &h,
        &format!("Your task {first} is still active")
    ));

    let woken = h
        .runtime
        .wake_agent_with(
            agent.id,
            Actor::user(),
            Some("summarise the second finding".into()),
        )
        .expect("wake");
    let second = woken.task.expect("the wake opens a new task");
    let status = h.wait_until(agent.id, |s| s.is_terminal()).await;
    assert_eq!(
        status,
        AgentStatus::Completed {
            summary: Some("second task done".into())
        }
    );
    let second = h.store.task(second).expect("task").expect("exists");
    assert_eq!(
        second.result().map(|r| r.summary.as_str()),
        Some("second task done"),
        "the first prose reply on the new task was nudged, not taken as its result"
    );
    assert!(last_request_mentions(
        &h,
        &format!("Your task {} is still active", second.id)
    ));
    let first = h.store.task(first).expect("task").expect("exists");
    assert_eq!(first.status.kind(), TaskStatusKind::Failed);
    assert_ne!(first.id, second.id);
}

/// A bare wake opens no task; a task assigned after it is nudged afresh.
#[tokio::test]
async fn a_nudge_sent_for_an_earlier_task_does_not_count_for_the_next() {
    let h = harness(vec![
        ScriptedClient::text("I looked at the first task."),
        ScriptedClient::tool_call("fail_task", json!({"error": "the index is corrupt"})),
        ScriptedClient::text("Back, and waiting."),
        ScriptedClient::text("Here is what I found on the second task."),
        ScriptedClient::tool_call("complete_task", json!({"summary": "second task done"})),
    ])
    .await;
    let (agent, first) = coordinating_worker(&h, "index the repository");
    h.wait_until(agent.id, |s| s.kind() == AgentStatusKind::Failed)
        .await;
    h.runtime.wake_agent(agent.id, Actor::user()).expect("wake");
    h.wait_for("the woken agent took its wake turn", || {
        h.client.remaining() == 2
    })
    .await;
    h.wait_until(agent.id, |s| s.kind() == AgentStatusKind::Waiting)
        .await;

    let second = h
        .runtime
        .create_task(
            aether_runtime::CreateTaskSpec {
                objective: "summarise the second finding".into(),
                owner: Some(agent.id),
                parent_task: None,
                dependencies: Vec::new(),
                priority: Default::default(),
            },
            Actor::user(),
        )
        .expect("assign a second task");
    h.runtime
        .send_message(
            agent.id,
            vec![ContentBlock::text("please take the new task")],
            Actor::user(),
        )
        .expect("send");
    let status = h.wait_until(agent.id, |s| s.is_terminal()).await;
    assert_eq!(
        status,
        AgentStatus::Completed {
            summary: Some("second task done".into())
        }
    );
    let second = h.store.task(second.id).expect("task").expect("exists");
    assert_eq!(
        second.result().map(|r| r.summary.as_str()),
        Some("second task done"),
        "the first prose reply on the new task was nudged, not taken as its result"
    );
    assert!(last_request_mentions(
        &h,
        &format!("Your task {} is still active", second.id)
    ));
    assert_ne!(first, second.id);
}
