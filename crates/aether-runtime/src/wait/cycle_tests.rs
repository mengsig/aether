//! Wait cycles between a parent and its child: found, refused and woken.
use std::sync::Arc;

use aether_core::agent::{Agent, AgentStatus, WaitCondition};
use aether_core::event::EventKind;
use aether_core::model::ContentBlock;
use aether_store::{Commit, EventFilter, Mutation};

use super::cycles::{closed_by, detect};
use super::*;
use crate::commands::CreateAgentSpec;
use crate::{Runtime, scheduler};

async fn runtime() -> (Arc<Runtime>, tempfile::TempDir) {
    let (runtime, dir) = crate::test_runtime(|_| {}).await;
    // Each test runs the passes it means to; the background loop would race it.
    runtime.shutdown.cancel();
    (runtime, dir)
}

fn agent_with_task(runtime: &Runtime, parent: Option<AgentId>) -> (Agent, TaskId) {
    let by = parent.map_or_else(Actor::user, Actor::agent);
    let spec = CreateAgentSpec {
        role: "worker".into(),
        parent,
        objective: Some("work".into()),
        start: false,
        config: Some(aether_core::agent::AgentConfig {
            effort: Some(aether_core::model::Effort::Low),
            ..Default::default()
        }),
        ..Default::default()
    };
    let (agent, task) = runtime.create_agent(spec, by).expect("agent");
    let task = task.expect("task");
    assert_eq!(task.owner, Some(agent.id), "the agent owns its task");
    assert!(!task.status.is_terminal());
    (agent, task.id)
}

/// A parent and its child, each with an open task of its own.
fn family(runtime: &Runtime) -> (Agent, Agent, TaskId) {
    let (parent, _) = agent_with_task(runtime, None);
    let (child, child_task) = agent_with_task(runtime, Some(parent.id));
    (parent, child, child_task)
}

fn park(runtime: &Runtime, id: AgentId, condition: WaitCondition) {
    let mut agent = runtime.store.agent(id).expect("read").expect("agent");
    agent.status = AgentStatus::Waiting { condition };
    runtime
        .store
        .commit(Commit::new().mutate(Mutation::UpsertAgent(agent)))
        .expect("park");
}

fn message(runtime: &Runtime, to: AgentId, from: AgentId, text: &str) {
    runtime
        .send_message(to, vec![ContentBlock::text(text)], Actor::agent(from))
        .expect("send");
}

fn wake_notes(runtime: &Runtime, id: AgentId) -> Vec<String> {
    let items = runtime.store.inbox(id, 0).expect("inbox");
    items
        .into_iter()
        .filter_map(|item| match item.kind {
            InboxKind::Wake { reason } => Some(reason),
            _ => None,
        })
        .collect()
}

fn resumed(runtime: &Runtime, id: AgentId) -> Vec<String> {
    let events = runtime
        .store
        .events(0, 10_000, &EventFilter::for_agent(id))
        .expect("events");
    events
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::AgentResumed { reason, .. } => Some(reason),
            _ => None,
        })
        .collect()
}

fn live(runtime: &Runtime) -> Vec<Agent> {
    runtime
        .store
        .agents(&aether_store::AgentFilter {
            live_only: true,
            ..Default::default()
        })
        .expect("agents")
}

#[tokio::test]
async fn a_two_agent_wait_cycle_wakes_both_saying_who_waits_on_whom() {
    let (runtime, _dir) = runtime().await;
    let (parent, child, child_task) = family(&runtime);
    park(&runtime, parent.id, WaitCondition::Task { id: child_task });
    park(
        &runtime,
        child.id,
        WaitCondition::MessageFrom { agent: parent.id },
    );

    scheduler::tick(&runtime).expect("tick");

    let parent_waits = format!("{} waits on task {child_task} of {}", parent.id, child.id);
    let child_waits = format!("{} waits for a message from {}", child.id, parent.id);
    for id in [parent.id, child.id] {
        let notes = wake_notes(&runtime, id);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].starts_with("Wait cycle:"), "{}", notes[0]);
        assert!(notes[0].contains(&parent_waits), "{}", notes[0]);
        assert!(notes[0].contains(&child_waits), "{}", notes[0]);
        assert_eq!(resumed(&runtime, id), ["wait cycle"]);
    }
}

#[tokio::test]
async fn a_wait_the_other_side_can_end_is_no_cycle() {
    let (runtime, _dir) = runtime().await;
    let (parent, child, child_task) = family(&runtime);
    park(&runtime, parent.id, WaitCondition::Task { id: child_task });
    // A bare inbox wait ends on anyone's message, so it holds nobody.
    park(&runtime, child.id, WaitCondition::Inbox);
    assert!(
        detect(&runtime, &live(&runtime))
            .expect("detect")
            .is_empty()
    );

    // The parent's answer is already there: the child wakes on its own.
    park(
        &runtime,
        child.id,
        WaitCondition::MessageFrom { agent: parent.id },
    );
    message(&runtime, child.id, parent.id, "use sqlite");
    assert!(
        detect(&runtime, &live(&runtime))
            .expect("detect")
            .is_empty()
    );
}

#[tokio::test]
async fn a_childs_message_reaches_a_parent_waiting_on_its_task() {
    let (runtime, _dir) = runtime().await;
    let (parent, child, child_task) = family(&runtime);
    let awaiting = WaitCondition::Task { id: child_task };
    park(&runtime, parent.id, awaiting.clone());
    message(&runtime, parent.id, child.id, "halfway there");
    let parent = runtime
        .store
        .agent(parent.id)
        .expect("read")
        .expect("agent");

    let reason = scheduler::urgent_inbox(&runtime, &parent, Some(&awaiting)).expect("urgent");
    assert_eq!(
        reason.as_deref(),
        Some(format!("message from {}, whose task you are waiting on", child.id).as_str())
    );
    let unrelated = WaitCondition::Inbox;
    assert!(
        scheduler::urgent_inbox(&runtime, &parent, Some(&unrelated))
            .expect("urgent")
            .is_none(),
        "a wait on no task of the child still defers its report"
    );

    scheduler::tick(&runtime).expect("tick");
    assert_eq!(
        resumed(&runtime, parent.id),
        [format!(
            "message from {}, whose task you are waiting on",
            child.id
        )]
    );
    let woken = runtime
        .store
        .agent(parent.id)
        .expect("read")
        .expect("agent");
    assert_eq!(
        woken.resume_wait,
        Some(awaiting),
        "the wait resumes after the turn"
    );
}

#[tokio::test]
async fn a_wait_that_would_close_a_cycle_is_refused_until_it_would_not() {
    let (runtime, _dir) = runtime().await;
    let (parent, child, child_task) = family(&runtime);
    park(&runtime, parent.id, WaitCondition::Task { id: child_task });
    let ask = WaitCondition::MessageFrom { agent: parent.id };

    let refusal = closed_by(&runtime, &child, &ask)
        .expect("check")
        .expect("the child's wait closes a cycle");
    assert!(
        refusal.starts_with("This wait would never end:"),
        "{refusal}"
    );
    assert!(refusal.contains(&format!(
        "{} waits for a message from {}",
        child.id, parent.id
    )));
    assert!(refusal.contains(&format!("{} waits on task {child_task}", parent.id)));

    // Asked first, the parent is reached at once, so the wait can end.
    message(&runtime, parent.id, child.id, "sqlite or postgres?");
    assert_eq!(closed_by(&runtime, &child, &ask).expect("check"), None);
}

#[tokio::test]
async fn a_native_wait_in_a_cycle_gets_its_notice_once() {
    let (runtime, _dir) = runtime().await;
    let (parent, child, child_task) = family(&runtime);
    park(&runtime, parent.id, WaitCondition::Task { id: child_task });
    let entry = NativeEntry {
        condition: WaitCondition::MessageFrom { agent: parent.id },
        inbox_cursor: 0,
        wakes: Wakes::OnAnyItem,
    };
    let serial = runtime.native_waits.lock().register(child.id, entry);

    let parked = detect(&runtime, &live(&runtime)).expect("detect");
    assert_eq!(parked.keys().copied().collect::<Vec<_>>(), [parent.id]);
    let notice = runtime.native_waits.lock().notice(child.id, serial);
    let notice = notice.expect("the native waiter's notice");
    assert!(notice.contains(&format!(
        "{} waits for a message from {}",
        child.id, parent.id
    )));

    detect(&runtime, &live(&runtime)).expect("detect again");
    let reported = runtime
        .store
        .events(0, 10_000, &EventFilter::for_agent(child.id))
        .expect("events")
        .into_iter()
        .filter(|event| {
            matches!(&event.kind, EventKind::Custom { name, .. } if name == "scheduler.wait_cycle")
        })
        .count();
    assert_eq!(reported, 1, "one event per notice, not one per pass");

    runtime.native_waits.lock().remove(child.id, serial);
    assert_eq!(runtime.native_waits.lock().notice(child.id, serial), None);
}
