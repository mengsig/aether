//! A held wait that something urgent ended early: the agent that only
//! replies to it returns to the wait when its turn ends.
use super::background::{held_call, job_harness, only_child, reply_of};
use super::*;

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
        woken.contains("halfway through")
            && woken.contains("this turn's end returns you to your wait for"),
        "{woken}"
    );
    let child_task = task_of(&woken);
    let events = turn.events.upgrade().unwrap();
    let acknowledged = EngineEvent::ToolResult {
        tool_use_id: "held".into(),
        content: woken,
        is_error: false,
    };
    events.send(acknowledged).await.unwrap();
    let built = EngineEvent::BackgroundTask {
        id: "build".into(),
        running: false,
    };
    events.send(built).await.unwrap();
    let _ = turn.end.send(());

    let parked = wait_for_park(&h, parent).await;
    let awaited = WaitCondition::Task { id: child_task };
    assert!(
        condition_contains(condition_of(&parked.status), &awaited),
        "the parent waits on its child again: {:?}",
        parked.status
    );
    assert!(
        !h.store
            .task(child_task)
            .unwrap()
            .unwrap()
            .status
            .is_terminal()
    );
    h.runtime.shutdown().await;
}
