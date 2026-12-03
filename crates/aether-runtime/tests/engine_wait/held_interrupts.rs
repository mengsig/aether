//! A held wait that something urgent ended early: the agent that only
//! replies to it returns to the wait when its turn ends.
use super::background::{
    Pending, held_call, hold, job_harness, one_turn_slot, only_child, reply_of,
};
use super::steered_park::say_before_waiting;
use super::*;

const RESUMES: &str = "this turn's end returns you to your wait for";

/// A child's progress report releases its parent's held delegate. The parent
/// that only acknowledges it goes back to waiting on the child's task.
#[tokio::test]
async fn a_held_delegate_a_childs_report_interrupts_resumes_after_the_reply() {
    let request = json!({"model": "claude-code/haiku", "effort": "low", "role": "worker",
                         "objective": "first half", "wait": true});
    let (mut h, turn, held) = held_call(job_harness().await, "delegate", request).await;
    let parent = turn.agent;
    let child = only_child(&h, parent);
    let child_turn = turn_of(&mut h, child).await;
    let report = json!({"to": parent, "content": "halfway through"});
    let (sent, is_error) = call(&h, &child_turn, "send_message", report).await;
    assert!(!is_error, "{sent}");

    let woken = reply_of(held).await;
    let why = format!("Wait ended: message from {child}, whose task you are waiting on.");
    assert!(woken.starts_with(&why), "{woken}");
    assert!(
        woken.contains("halfway through") && woken.contains(RESUMES),
        "{woken}"
    );
    let child_task = task_of(&woken);
    acknowledge(&turn, woken).await;
    finish_build(&turn).await;
    let _ = turn.end.send(());

    assert_waits_on(&h, parent, child_task, true).await;
    let task = h.store.task(child_task).unwrap().unwrap();
    assert!(!task.status.is_terminal(), "{:?}", task.status);
    h.runtime.shutdown().await;
}

/// The job harness, its engine taking in each steered message at once.
async fn acking_job_harness(configure: fn(&mut RuntimeConfig)) -> Harness {
    let script = Script {
        background: Some("build".into()),
        input_gate: Some(Arc::new(tokio::sync::Semaphore::new(1_000))),
        ..Default::default()
    };
    harness_configured(Duration::from_millis(100), script, configure).await
}

/// A child of `parent` that has not started, and its open task.
fn unstarted_child(h: &Harness, parent: AgentId) -> (AgentId, TaskId) {
    let spec = CreateAgentSpec {
        parent: Some(parent),
        role: "worker".into(),
        objective: Some("left half".into()),
        config: Some(aether_core::agent::AgentConfig {
            effort: Some(aether_core::model::Effort::Low),
            ..Default::default()
        }),
        start: false,
        ..Default::default()
    };
    let (child, task) = h
        .runtime
        .create_agent(spec, Actor::agent(parent))
        .expect("child");
    (child.id, task.expect("the child's task").id)
}

/// A coordinator's `wait_for` on its child's task beside its running build.
async fn waiting_on_a_child(h: &mut Harness) -> (TurnStarted, TaskId, Pending) {
    let parent = start_coordinator(h);
    let turn = turn_of(h, parent).await;
    let (_, child_task) = unstarted_child(h, parent);
    let input = json!({"tasks": [child_task.to_string()]});
    let pending = hold(h, &turn, "wait_for", input).await;
    (turn, child_task, pending)
}

fn tell(h: &Harness, agent: AgentId, text: &str) {
    let content = vec![ContentBlock::text(text)];
    h.runtime
        .send_message(agent, content, Actor::user())
        .expect("a person's message");
}

/// The engine's result for the held call: its reply arrived.
async fn acknowledge(turn: &TurnStarted, reply: String) {
    let result = EngineEvent::ToolResult {
        tool_use_id: "held".into(),
        content: reply,
        is_error: false,
    };
    let events = turn.events.upgrade().expect("the turn is live");
    events.send(result).await.expect("the result");
}

pub(super) async fn finish_build(turn: &TurnStarted) {
    let built = EngineEvent::BackgroundTask {
        id: "build".into(),
        running: false,
    };
    let events = turn.events.upgrade().expect("the turn is live");
    events.send(built).await.expect("the build ends");
}

/// Every item in `agent`'s inbox was taken in, so none wakes it again.
async fn all_taken_in(h: &Harness, agent: AgentId) {
    let newest = h.store.inbox_last_seq(agent).expect("inbox");
    wait_until(h.store.as_ref(), agent, |a| a.inbox_cursor >= newest).await;
}

/// Once `agent` parks, whether its wait is on `task` again.
async fn assert_waits_on(h: &Harness, agent: AgentId, task: TaskId, again: bool) {
    let parked = wait_for_park(h, agent).await;
    let awaited = WaitCondition::Task { id: task };
    let condition = condition_of(&parked.status);
    assert_eq!(
        condition_contains(condition, &awaited),
        again,
        "{condition:?}"
    );
}

/// An external trigger ends a `wait_for` beside a running job and is steered
/// to the engine before the wait replies; the agent still waits again.
#[tokio::test]
async fn a_wait_for_a_steered_trigger_interrupts_resumes_after_the_reply() {
    let mut h = acking_job_harness(|_| {}).await;
    let (turn, child_task, pending) = waiting_on_a_child(&mut h).await;
    let parent = turn.agent;
    let payload = json!({"status": "red"});
    h.runtime
        .trigger_agent(parent, "ci".into(), payload, Actor::user())
        .expect("trigger");

    let woken = reply_of(pending).await;
    assert!(woken.contains(RESUMES), "{woken}");
    all_taken_in(&h, parent).await;
    acknowledge(&turn, woken).await;
    finish_build(&turn).await;
    let _ = turn.end.send(());

    assert_waits_on(&h, parent, child_task, true).await;
    h.runtime.shutdown().await;
}

/// A wait started after an interrupted one replaces it: once the new wait is
/// over, the turn's end does not go back to the first.
#[tokio::test]
async fn a_new_wait_replaces_the_wait_an_interruption_kept() {
    let mut h = acking_job_harness(|_| {}).await;
    let (turn, child_task, pending) = waiting_on_a_child(&mut h).await;
    let parent = turn.agent;
    tell(&h, parent, "left half first, please");
    let woken = reply_of(pending).await;
    assert!(woken.contains(RESUMES), "{woken}");
    all_taken_in(&h, parent).await;
    acknowledge(&turn, woken).await;
    say_before_waiting(&h, &turn, "Left half first, then.").await;

    let pause = hold(&h, &turn, "wait_for", json!({"timeout_seconds": 1})).await;
    let paused = reply_of(pause).await;
    assert!(
        paused.contains("deadline") && !paused.contains(RESUMES),
        "{paused}"
    );
    acknowledge(&turn, paused).await;
    finish_build(&turn).await;
    let _ = turn.end.send(());

    assert_waits_on(&h, parent, child_task, false).await;
    h.runtime.shutdown().await;
}

/// A `wait_for` its job ended is over, even when a person's message arrives
/// while its turn queues for a slot before replying.
#[tokio::test]
async fn a_wait_its_job_ended_is_not_kept_for_a_later_message() {
    let mut h = acking_job_harness(one_turn_slot).await;
    let (turn, child_task, pending) = waiting_on_a_child(&mut h).await;
    let parent = turn.agent;
    let other = start_coordinator(&h);
    let _other_turn = turn_of(&mut h, other).await;
    finish_build(&turn).await;
    // The job's end is handled first; the reply waits for the only slot.
    tokio::time::sleep(Duration::from_millis(500)).await;
    tell(&h, parent, "left half first, please");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!pending.is_finished(), "{:?}", pending.await);
    h.runtime
        .cancel_agent(other, Some("stop".into()), Actor::user())
        .expect("cancel");

    let ended = reply_of(pending).await;
    let why = "Wait ended: native background task build finished.";
    assert!(
        ended.starts_with(why) && !ended.contains(RESUMES),
        "{ended}"
    );
    all_taken_in(&h, parent).await;
    acknowledge(&turn, ended).await;
    let _ = turn.end.send(());

    assert_waits_on(&h, parent, child_task, false).await;
    h.runtime.shutdown().await;
}

/// An answer the turn took in while handling the interruption ends the kept
/// wait: the turn's end does not wait for that answer again.
#[tokio::test]
async fn an_answer_taken_in_after_an_interruption_ends_the_kept_wait() {
    let mut h = acking_job_harness(|_| {}).await;
    let parent = start_coordinator(&h);
    let turn = turn_of(&mut h, parent).await;
    let sender = idle_agent(&h);
    let pending = hold(&h, &turn, "wait_for", json!({"message_from": sender})).await;
    let payload = json!({"status": "red"});
    h.runtime
        .trigger_agent(parent, "ci".into(), payload, Actor::user())
        .expect("trigger");
    let woken = reply_of(pending).await;
    assert!(woken.contains(RESUMES), "{woken}");
    let unanswered = format!("No message from {sender} has arrived yet.");
    assert!(woken.contains(&unanswered), "{woken}");
    assert!(!woken.contains("call wait_for"), "one instruction: {woken}");
    all_taken_in(&h, parent).await;
    acknowledge(&turn, woken).await;

    let answer = vec![ContentBlock::text("left half done")];
    h.runtime
        .send_message(parent, answer, Actor::agent(sender))
        .expect("the answer");
    all_taken_in(&h, parent).await;
    finish_build(&turn).await;
    let _ = turn.end.send(());

    let parked = wait_for_park(&h, parent).await;
    let condition = condition_of(&parked.status);
    let answered = WaitCondition::MessageFrom { agent: sender };
    assert!(!condition_contains(condition, &answered), "{condition:?}");
    h.runtime.shutdown().await;
}

/// Write `agent`'s status as its own turn would; returns the one it had.
fn set_status(h: &Harness, agent: AgentId, status: AgentStatus) -> AgentStatus {
    let mut row = h.store.agent(agent).expect("read").expect("agent");
    let before = std::mem::replace(&mut row.status, status);
    h.store
        .commit(Commit::new().mutate(Mutation::UpsertAgent(row)))
        .expect("status");
    before
}

/// A child waiting on its parent's answer asks it, cutting the parent's held
/// delegate short. The asker stops waiting while the parent queues for the
/// only slot: the wait was still interrupted, so it is kept.
#[tokio::test]
async fn a_delegate_a_question_cut_short_is_kept_once_the_asker_stops_waiting() {
    let h = acking_job_harness(one_turn_slot).await;
    let request = json!({"model": "claude-code/haiku", "effort": "low", "role": "worker",
                         "objective": "first half", "wait": true});
    let (mut h, turn, pending) = held_call(h, "delegate", request).await;
    let parent = turn.agent;
    let child = only_child(&h, parent);
    let child_turn = turn_of(&mut h, child).await;
    let (asker, _) = unstarted_child(&h, parent);
    let asks = WaitCondition::MessageFrom { agent: parent };
    let idle = set_status(&h, asker, AgentStatus::Waiting { condition: asks });
    let question = vec![ContentBlock::text("which half is mine?")];
    h.runtime
        .send_message(parent, question, Actor::agent(asker))
        .expect("the question");
    // The question ends the wait; the reply waits for the child's slot.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!pending.is_finished(), "{:?}", pending.await);
    set_status(&h, asker, idle);
    let _frees_its_slot = hold(&h, &child_turn, "wait_for", json!({"timeout_seconds": 60})).await;

    let woken = reply_of(pending).await;
    let why = format!("Wait ended: question from {asker}");
    assert!(
        woken.starts_with(&why) && woken.contains(RESUMES),
        "{woken}"
    );
    let child_task = task_of(&woken);
    all_taken_in(&h, parent).await;
    acknowledge(&turn, woken).await;
    finish_build(&turn).await;
    let _ = turn.end.send(());
    assert_waits_on(&h, parent, child_task, true).await;
    h.runtime.shutdown().await;
}
