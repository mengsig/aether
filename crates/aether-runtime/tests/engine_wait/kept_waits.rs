//! What an interrupted wait keeps: only the look that ended it decides, and
//! a part met before the turn moved the cursor stays met.
use std::collections::BTreeSet;

use super::background::{hold, one_turn_slot, reply_of};
use super::*;

const KEPT: &str = "this turn's end returns you to your wait";

/// Sets `flag` once the engine loop logs that an ended native wait queues.
struct QueueLog(Arc<AtomicBool>);

impl std::io::Write for QueueLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let line = String::from_utf8_lossy(bytes);
        if line.contains("still queued for a turn slot after a native wait") {
            self.0.store(true, Ordering::SeqCst);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// An agent's message ends a `wait_for` while another agent holds the only
/// slot; a trigger arriving while it queues does not make it kept.
#[tokio::test]
async fn an_urgent_item_after_an_ordinary_wake_keeps_no_wait() {
    let queued = Arc::new(AtomicBool::new(false));
    let flag = queued.clone();
    let logs = tracing_subscriber::fmt()
        .with_writer(move || QueueLog(flag.clone()))
        .finish();
    let _logs = tracing::subscriber::set_default(logs);
    let script = Script {
        background: Some("build".into()),
        ..Default::default()
    };
    let mut h = harness_configured(Duration::from_millis(100), script, |config| {
        one_turn_slot(config);
        config.resource_wait_timeout = Duration::from_millis(50);
    })
    .await;
    let agent = start_coordinator(&h);
    let turn = turn_of(&mut h, agent).await;
    let (sender, bystander) = (idle_agent(&h), idle_agent(&h));
    let pending = hold(&h, &turn, "wait_for", json!({"message_from": sender})).await;
    let other = start_coordinator(&h);
    let _busy = turn_of(&mut h, other).await;
    let fyi = vec![ContentBlock::text("FYI")];
    h.runtime
        .send_message(agent, fyi, Actor::agent(bystander))
        .unwrap();
    let ended = async {
        while !queued.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), ended)
        .await
        .expect("the FYI ended the wait, which queues for the slot");
    assert!(!pending.is_finished(), "the reply waits for the slot");

    let urgent = json!({"v": 1});
    h.runtime
        .trigger_agent(agent, "ci".into(), urgent, Actor::user())
        .unwrap();
    h.runtime
        .cancel_agent(other, Some("free the slot".into()), Actor::user())
        .unwrap();
    let reply = reply_of(pending).await;
    assert!(!reply.contains(KEPT), "{reply}");
    assert!(
        reply.contains("call wait_for with message_from again"),
        "{reply}"
    );
    h.runtime.shutdown().await;
}

/// Two waits merged into one on both senders; the first answers before a
/// trigger wakes the agent. The wait parked again is on the second alone.
#[tokio::test]
async fn a_kept_wait_parks_again_on_its_unmet_part_only() {
    let mut h = harness(Duration::from_secs(10)).await;
    let agent = start_coordinator(&h);
    let turn = turn_of(&mut h, agent).await;
    let (first, second) = (idle_agent(&h), idle_agent(&h));
    let (_, is_error) = call(&h, &turn, "wait_for", json!({"message_from": first})).await;
    assert!(!is_error);
    let (_, is_error) = raw_call(&h, &turn, "wait_for", json!({"message_from": second})).await;
    assert!(!is_error);
    turn.end.send(()).ok();
    let parked = wait_for_park(&h, agent).await;
    let both = condition_of(&parked.status).message_senders();
    assert_eq!(both, BTreeSet::from([first, second]), "merged");

    let answer = vec![ContentBlock::text("first answered")];
    h.runtime
        .send_message(agent, answer, Actor::agent(first))
        .unwrap();
    let urgent = json!({"v": 1});
    h.runtime
        .trigger_agent(agent, "ci".into(), urgent, Actor::user())
        .unwrap();
    let woken = turn_of(&mut h, agent).await;
    assert!(woken.prompt.contains("first answered"), "{}", woken.prompt);
    woken.end.send(()).ok();
    let parked = wait_for_park(&h, agent).await;
    let rest = condition_of(&parked.status).message_senders();
    assert_eq!(rest, BTreeSet::from([second]), "{:?}", parked.status);
    h.runtime.shutdown().await;
}
