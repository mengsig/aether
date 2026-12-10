//! A held wait in a wait cycle is judged on the inbox items its engine loop
//! reads: one already handed to the engine is no news to either.
use super::background::{hold, only_child};
use super::held_interrupts::finish_build;
use super::steered_park::say_before_waiting;
use super::*;

/// A coordinator whose engine was handed a person's message but takes in
/// nothing, with its `build` job running.
async fn handed_but_unread() -> (Harness, TurnStarted) {
    let script = Script {
        input_gate: Some(Arc::new(tokio::sync::Semaphore::new(0))),
        background: Some("build".into()),
        ..Default::default()
    };
    let mut h = harness_configured(Duration::from_millis(100), script, |_| {}).await;
    let parent = start_coordinator(&h);
    let turn = turn_of(&mut h, parent).await;
    let cursor = h.store.agent(parent).unwrap().unwrap().inbox_cursor;
    let said = vec![ContentBlock::text("left half first, please")];
    h.runtime
        .send_message(parent, said, Actor::user())
        .expect("a person's message");
    // Served by the drive loop, so the message was handed over first.
    let (reply, is_error) = raw_call(&h, &turn, "list_agents", json!({})).await;
    assert!(!is_error, "{reply}");
    let unread = h.store.agent(parent).unwrap().unwrap().inbox_cursor;
    assert_eq!(unread, cursor, "handed over, not taken in");
    say_before_waiting(&h, &turn, "Left half first, then.").await;
    (h, turn)
}

/// The parent's held delegate waits on a child that waits for the parent.
/// The message its engine already holds does not hide that cycle.
#[tokio::test]
async fn a_held_delegate_is_stuck_beside_a_message_its_engine_holds() {
    let (mut h, turn) = handed_but_unread().await;
    let parent = turn.agent;
    let request = json!({"model": "claude-code/haiku", "effort": "low", "role": "worker",
                         "objective": "left half", "wait": true});
    let pending = hold(&h, &turn, "delegate", request).await;
    let child = only_child(&h, parent);
    let child_turn = turn_of(&mut h, child).await;
    finish_build(&child_turn).await;
    let asks = json!({"message_from": parent.to_string()});
    let (parked, is_error) = call(&h, &child_turn, "wait_for", asks).await;
    assert!(!is_error, "{parked}");

    let ended = tokio::time::timeout(Duration::from_secs(10), pending)
        .await
        .expect("the cycle ends the held wait")
        .expect("the request task must not panic")
        .expect("the wait replies");
    let link = format!("{parent} waits on task");
    assert!(ended.0.contains(&link), "{}", ended.0);
    h.runtime.shutdown().await;
}
