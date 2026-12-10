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

fn status(runtime: &Runtime, id: AgentId) -> AgentStatus {
    runtime
        .store
        .agent(id)
        .expect("read")
        .expect("agent")
        .status
}

#[tokio::test]
async fn a_two_agent_wait_cycle_wakes_the_task_waiter_saying_who_waits_on_whom() {
    let (runtime, _dir) = runtime().await;
    let (parent, child, child_task) = family(&runtime);
    park(&runtime, parent.id, WaitCondition::Task { id: child_task });
    let ask = WaitCondition::MessageFrom { agent: parent.id };
    park(&runtime, child.id, ask.clone());

    scheduler::tick(&runtime).expect("tick");

    let notes = wake_notes(&runtime, parent.id);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].starts_with("Wait cycle:"), "{}", notes[0]);
    let parent_waits = format!("{} waits on task {child_task} of {}", parent.id, child.id);
    let child_waits = format!("{} waits for a message from {}", child.id, parent.id);
    assert!(notes[0].contains(&parent_waits), "{}", notes[0]);
    assert!(notes[0].contains(&child_waits), "{}", notes[0]);
    assert_eq!(resumed(&runtime, parent.id), ["wait cycle"]);
    // The child's question now reaches the parent, so its wait can end.
    assert!(wake_notes(&runtime, child.id).is_empty());
    assert_eq!(
        status(&runtime, child.id),
        AgentStatus::Waiting { condition: ask }
    );
}

#[tokio::test]
async fn a_cycle_of_message_waits_wakes_everyone_in_it() {
    let (runtime, _dir) = runtime().await;
    let (lead, _) = agent_with_task(&runtime, None);
    let (left, _) = agent_with_task(&runtime, Some(lead.id));
    let (right, _) = agent_with_task(&runtime, Some(lead.id));
    park(
        &runtime,
        left.id,
        WaitCondition::MessageFrom { agent: right.id },
    );
    park(
        &runtime,
        right.id,
        WaitCondition::MessageFrom { agent: left.id },
    );

    scheduler::tick(&runtime).expect("tick");

    for (me, other) in [(left.id, right.id), (right.id, left.id)] {
        let notes = wake_notes(&runtime, me);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains(&format!("{me} waits for a message from {other}")));
        assert_eq!(resumed(&runtime, me), ["wait cycle"]);
    }
}

#[tokio::test]
async fn a_failed_cycle_check_is_reported_and_retried() {
    let (runtime, _dir) = runtime().await;
    let (parent, child, child_task) = family(&runtime);
    park(&runtime, parent.id, WaitCondition::Task { id: child_task });
    park(
        &runtime,
        child.id,
        WaitCondition::MessageFrom { agent: parent.id },
    );
    runtime
        .sched
        .lock()
        .step_faults
        .insert("detect wait cycles", scheduler::StepFault::FailOnce);

    scheduler::tick(&runtime).expect_err("the failed check is the tick's error");
    let problems = runtime.problems().expect("problems");
    assert!(
        problems.iter().any(|p| p.contains("detect wait cycles")),
        "{problems:?}"
    );
    assert!(
        wake_notes(&runtime, parent.id).is_empty(),
        "nothing guessed"
    );

    scheduler::tick(&runtime).expect("tick");
    assert_eq!(resumed(&runtime, parent.id), ["wait cycle"]);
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
async fn only_the_ancestor_side_of_a_cycle_is_refused() {
    let (runtime, _dir) = runtime().await;
    let (parent, child, child_task) = family(&runtime);
    let awaiting = WaitCondition::Task { id: child_task };
    park(&runtime, parent.id, awaiting.clone());
    let ask = WaitCondition::MessageFrom { agent: parent.id };

    // The child may ask: the next pass wakes the parent to answer.
    assert_eq!(closed_by(&runtime, &child, &ask).expect("check"), None);
    park(&runtime, child.id, ask);

    let refusal = closed_by(&runtime, &parent, &awaiting)
        .expect("check")
        .expect("the parent's wait closes a cycle");
    assert!(
        refusal.starts_with("This wait would never end:"),
        "{refusal}"
    );
    assert!(refusal.contains(&format!("{} waits on task {child_task}", parent.id)));
    assert!(refusal.contains(&format!(
        "{} waits for a message from {}",
        child.id, parent.id
    )));

    // Answered first, the child's wait can end, so the parent may wait.
    message(&runtime, child.id, parent.id, "use sqlite");
    assert_eq!(
        closed_by(&runtime, &parent, &awaiting).expect("check"),
        None
    );
}

fn cycle_events(runtime: &Runtime, id: AgentId) -> usize {
    runtime
        .store
        .events(0, 10_000, &EventFilter::for_agent(id))
        .expect("events")
        .into_iter()
        .filter(|event| {
            matches!(&event.kind, EventKind::Custom { name, .. } if name == "scheduler.wait_cycle")
        })
        .count()
}

#[tokio::test]
async fn a_native_wait_in_a_cycle_gets_its_notice_once_per_registration() {
    let (runtime, _dir) = runtime().await;
    let (parent, child, child_task) = family(&runtime);
    park(
        &runtime,
        child.id,
        WaitCondition::MessageFrom { agent: parent.id },
    );
    let entry = NativeEntry {
        condition: WaitCondition::Task { id: child_task },
        inbox_cursor: 0,
        wakes: Wakes::Urgently,
    };
    let first = runtime
        .native_waits
        .lock()
        .register(parent.id, entry.clone());

    let parked = detect(&runtime, &live(&runtime)).expect("detect");
    assert!(parked.is_empty(), "the child keeps waiting: {parked:?}");
    let notice = runtime.native_waits.lock().notice(parent.id, first);
    let notice = notice.expect("the native waiter's notice");
    assert!(notice.contains(&format!("{} waits on task {child_task}", parent.id)));
    detect(&runtime, &live(&runtime)).expect("detect again");
    assert_eq!(cycle_events(&runtime, parent.id), 1, "one event per notice");

    // A notice for an ended wait never reaches the wait that replaced it.
    runtime.native_waits.lock().remove(parent.id, first);
    let second = runtime.native_waits.lock().register(parent.id, entry);
    assert_ne!(first, second);
    assert!(
        !runtime
            .native_waits
            .lock()
            .note(parent.id, first, parent.run, "stale")
    );
    assert_eq!(runtime.native_waits.lock().notice(parent.id, second), None);
    detect(&runtime, &live(&runtime)).expect("detect the new wait");
    assert!(
        runtime
            .native_waits
            .lock()
            .notice(parent.id, second)
            .is_some()
    );
    assert_eq!(cycle_events(&runtime, parent.id), 2);
}

fn cycle_event_serials(commit: &Commit) -> Vec<u64> {
    commit
        .events
        .iter()
        .filter_map(|draft| match &draft.kind {
            EventKind::Custom { name, payload } if name == "scheduler.wait_cycle" => {
                payload["serial"].as_u64()
            }
            _ => None,
        })
        .collect()
}

/// The engine may read the notice and end its wait while the event's commit
/// is failing; the event still commits on a later pass, exactly once.
#[test]
fn a_notice_whose_event_fails_to_commit_is_published_again() {
    let waits = parking_lot::Mutex::new(NativeWaits::default());
    let agent = AgentId::new();
    let entry = NativeEntry {
        condition: WaitCondition::Inbox,
        inbox_cursor: 0,
        wakes: Wakes::OnAnyItem,
    };
    let serial = waits.lock().register(agent, entry.clone());

    let failed = super::cycles::publish_native_for_test(&waits, agent, serial, |commit| {
        assert_eq!(cycle_event_serials(&commit), [serial]);
        // The engine loop looks meanwhile: it finds the notice and ends its wait.
        let seen = waits.lock().notice(agent, serial);
        assert!(
            seen.is_some(),
            "the notice is visible before its event commits"
        );
        waits.lock().remove(agent, serial);
        Err(crate::RuntimeError::Internal("store is down".into()))
    });
    assert!(failed.is_err(), "the commit failure is returned");

    let replaced = waits.lock().register(agent, entry);
    let mut retried = Vec::new();
    super::cycles::publish_native_for_test(&waits, agent, serial, |commit| {
        retried = cycle_event_serials(&commit);
        Ok(())
    })
    .expect("retry");
    assert_eq!(
        retried,
        [serial],
        "the ended wait's event, and no stale notice"
    );
    assert_eq!(waits.lock().notice(agent, replaced), None);

    super::cycles::publish_native_for_test(&waits, agent, serial, |_| {
        panic!("a committed event is never published again")
    })
    .expect("nothing left");
}

/// A queued event commits on the next pass even when that pass's cycle reads
/// fail, whose error is still returned, and it commits only once.
#[test]
fn a_queued_notice_event_commits_while_cycle_reads_fail() {
    let waits = parking_lot::Mutex::new(NativeWaits::default());
    let agent = AgentId::new();
    let entry = NativeEntry {
        condition: WaitCondition::Inbox,
        inbox_cursor: 0,
        wakes: Wakes::OnAnyItem,
    };
    let serial = waits.lock().register(agent, entry);
    let down = || Err(crate::RuntimeError::Internal("store is down".into()));
    super::cycles::publish_native_for_test(&waits, agent, serial, |_| down())
        .expect_err("the first commit fails");
    let read_failed = || Err(crate::RuntimeError::Internal("inbox read failed".into()));

    let mut committed = Vec::new();
    let error = super::cycles::settle_for_test(&waits, read_failed(), |commit| {
        committed = cycle_event_serials(&commit);
        Ok(())
    })
    .expect_err("the read failure is still returned");
    assert!(error.to_string().contains("inbox read failed"), "{error}");
    assert_eq!(committed, [serial], "the queued event committed anyway");

    let error = super::cycles::settle_for_test(&waits, read_failed(), |_| {
        panic!("a committed event is never published again")
    })
    .expect_err("still failing reads");
    assert!(error.to_string().contains("inbox read failed"), "{error}");
}
