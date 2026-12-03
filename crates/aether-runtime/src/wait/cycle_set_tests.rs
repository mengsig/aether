//! Wait cycles judged over every wait at once: a wait on any of several stuck
//! agents, a `wait_for` a running job ends, and waits that cannot be read.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aether_core::agent::{Agent, AgentStatus, WaitCondition, WaitOracle};
use aether_core::id::{AgentId, TaskId};

use super::cycle_tests::{
    agent_with_task, cycle_events, family, live, message, park, pass, resumed, runtime, status,
    wake_notes,
};
use super::cycles::{
    closed_by, detect, detect_with, publish_native_for_test, senders_after, unmet_part,
};
use super::{NativeEntry, Wakes};
use crate::{Runtime, RuntimeError, scheduler};

const KINDS: [&str; 3] = ["any", "at_least(1)", "all"];

/// A parent and two children, each child with an open task of its own.
struct Trio {
    parent: Agent,
    children: [(Agent, TaskId); 2],
}

fn trio(runtime: &Runtime) -> Trio {
    let (parent, _) = agent_with_task(runtime, None);
    let children = [
        agent_with_task(runtime, Some(parent.id)),
        agent_with_task(runtime, Some(parent.id)),
    ];
    Trio { parent, children }
}

/// The parent's wait on its children's tasks, needing `kind` of them.
fn on_children(kind: &str, trio: &Trio) -> WaitCondition {
    let of = trio
        .children
        .iter()
        .map(|(_, task)| WaitCondition::Task { id: *task })
        .collect();
    match kind {
        "any" => WaitCondition::Any { of },
        "at_least(1)" => WaitCondition::AtLeast { n: 1, of },
        "all" => WaitCondition::All { of },
        other => unreachable!("no such wait: {other}"),
    }
}

fn asks_parent(trio: &Trio) -> WaitCondition {
    WaitCondition::MessageFrom {
        agent: trio.parent.id,
    }
}

#[tokio::test]
async fn a_parent_waiting_on_either_child_while_both_wait_on_it_is_woken() {
    for kind in KINDS {
        let (runtime, _dir) = runtime().await;
        let trio = trio(&runtime);
        park(&runtime, trio.parent.id, on_children(kind, &trio));
        for (child, _) in &trio.children {
            park(&runtime, child.id, asks_parent(&trio));
        }

        scheduler::tick(&runtime).expect("tick");

        let notes = wake_notes(&runtime, trio.parent.id);
        assert_eq!(notes.len(), 1, "{kind}: {notes:?}");
        assert!(notes[0].starts_with("Wait cycle:"), "{kind}: {}", notes[0]);
        for (child, task) in &trio.children {
            let parent = trio.parent.id;
            let waits_on = format!("{parent} waits on task {task} of {}", child.id);
            let asks = format!("{} waits for a message from {parent}", child.id);
            assert!(notes[0].contains(&waits_on), "{kind}: {}", notes[0]);
            assert!(notes[0].contains(&asks), "{kind}: {}", notes[0]);
            // Its question now reaches the parent, so its wait can end.
            let waiting = AgentStatus::Waiting {
                condition: asks_parent(&trio),
            };
            assert_eq!(status(&runtime, child.id), waiting, "{kind}");
        }
        assert_eq!(resumed(&runtime, trio.parent.id), ["wait cycle"], "{kind}");
    }
}

#[tokio::test]
async fn a_wait_on_either_child_while_both_wait_on_the_parent_is_refused() {
    for kind in KINDS {
        let (runtime, _dir) = runtime().await;
        let trio = trio(&runtime);
        for (child, _) in &trio.children {
            park(&runtime, child.id, asks_parent(&trio));
        }

        let refusal = closed_by(&runtime, &trio.parent, &on_children(kind, &trio), false)
            .expect("check")
            .unwrap_or_else(|| panic!("{kind}: the wait closes a cycle"));
        let (chain, asked) = refusal
            .split_once(". Do first what ")
            .unwrap_or_else(|| panic!("{kind}: {refusal}"));
        assert!(asked.contains(" wait for from you"), "{kind}: {refusal}");
        for (child, task) in &trio.children {
            let waits_on = format!("{} waits on task {task} of {}", trio.parent.id, child.id);
            assert!(chain.contains(&waits_on), "{kind}: {refusal}");
            assert!(asked.contains(&child.id.to_string()), "{kind}: {refusal}");
        }
    }
}

#[tokio::test]
async fn a_wait_a_free_child_can_end_is_no_cycle_unless_it_needs_both() {
    for kind in KINDS {
        let (runtime, _dir) = runtime().await;
        let trio = trio(&runtime);
        let condition = on_children(kind, &trio);
        let [(asking, _), (free, _)] = &trio.children;
        park(&runtime, trio.parent.id, condition.clone());
        // Only one child waits on the parent; the other can still finish.
        park(&runtime, asking.id, asks_parent(&trio));

        let found = pass(&runtime);
        let refused = closed_by(&runtime, &trio.parent, &condition, false).expect("check");
        if kind != "all" {
            assert!(found.is_empty(), "{kind}: {found:?}");
            assert_eq!(refused, None, "{kind}");
            continue;
        }
        let notice = found
            .get(&trio.parent.id)
            .expect("all needs the asking child");
        assert!(notice.contains(&asking.id.to_string()), "{notice}");
        assert!(!notice.contains(&free.id.to_string()), "{notice}");
        assert!(refused.is_some_and(|r| !r.contains(&free.id.to_string())));
    }
}

/// Register an engine-held `wait_for` of `agent`, as the bridge does.
fn hold_wait_for(runtime: &Runtime, agent: AgentId, condition: WaitCondition, jobs: bool) -> u64 {
    let entry = NativeEntry {
        condition,
        inbox_cursor: 0,
        wakes: Wakes::OnAnyItem,
        jobs_running: jobs,
    };
    runtime.native_waits.lock().register(agent, entry)
}

#[tokio::test]
async fn a_wait_for_a_running_job_ends_is_no_cycle() {
    let (runtime, _dir) = runtime().await;
    let (parent, child, child_task) = family(&runtime);
    let awaiting = WaitCondition::Task { id: child_task };
    park(
        &runtime,
        child.id,
        WaitCondition::MessageFrom { agent: parent.id },
    );
    // A build of its turn runs: its end ends the wait.
    let building = hold_wait_for(&runtime, parent.id, awaiting.clone(), true);

    let found = pass(&runtime);
    assert!(found.is_empty(), "{found:?}");
    assert_eq!(
        runtime.native_waits.lock().notice(parent.id, building),
        None
    );
    assert_eq!(cycle_events(&runtime, parent.id), 0);
    let check = closed_by(&runtime, &parent, &awaiting, true).expect("check");
    assert_eq!(check, None, "a wait beside a running job is never refused");

    // With no job left, the same wait is stuck.
    runtime.native_waits.lock().remove(parent.id, building);
    let idle = hold_wait_for(&runtime, parent.id, awaiting.clone(), false);
    pass(&runtime);
    let notice = runtime.native_waits.lock().notice(parent.id, idle);
    let notice = notice.expect("the cycle's notice");
    assert!(notice.contains(&format!("{} waits on task {child_task}", parent.id)));
    let check = closed_by(&runtime, &parent, &awaiting, false).expect("check");
    assert!(check.is_some(), "no job ends it now");
}

#[tokio::test]
async fn a_wait_on_a_child_whose_job_ends_its_wait_is_not_refused() {
    let (runtime, _dir) = runtime().await;
    let (parent, child, child_task) = family(&runtime);
    let awaiting = WaitCondition::Task { id: child_task };
    let asks = WaitCondition::MessageFrom { agent: parent.id };
    let building = hold_wait_for(&runtime, child.id, asks.clone(), true);

    let check = closed_by(&runtime, &parent, &awaiting, false).expect("check");
    assert_eq!(check, None, "the child's running job ends its wait");

    runtime.native_waits.lock().remove(child.id, building);
    hold_wait_for(&runtime, child.id, asks, false);
    let check = closed_by(&runtime, &parent, &awaiting, false).expect("check");
    assert!(
        check.is_some(),
        "with its job done, the child holds on the parent"
    );
}

/// A runtime over a store file the test can also write to directly.
async fn runtime_on_file() -> (Arc<Runtime>, PathBuf, [tempfile::TempDir; 2]) {
    let data = tempfile::tempdir().expect("data dir");
    let path = data.path().join("aether.db");
    let store = Arc::new(aether_store::SqliteStore::open(&path).expect("store"));
    let config = tempfile::tempdir().expect("config dir");
    let (runtime, config) = crate::test_runtime_on(store, config, |_| {}).await;
    // Each test runs the passes it means to; the background loop would race it.
    runtime.shutdown.cancel();
    (runtime, path, [data, config])
}

/// Make `agent`'s one inbox row unreadable, as a torn write would.
fn corrupt_inbox(path: &Path, agent: AgentId) {
    let conn = rusqlite::Connection::open(path).expect("raw store");
    let sql = "UPDATE inbox SET body = '{\"truncated\":' WHERE agent_id = ?1";
    let rows = conn.execute(sql, [agent.to_string()]).expect("corrupt");
    assert_eq!(rows, 1, "one row corrupted");
}

/// Make `task`'s row unreadable, as a torn write would.
fn corrupt_task(path: &Path, task: TaskId) {
    let conn = rusqlite::Connection::open(path).expect("raw store");
    let sql = "UPDATE tasks SET body = '{\"truncated\":' WHERE id = ?1";
    let rows = conn.execute(sql, [task.to_string()]).expect("corrupt");
    assert_eq!(rows, 1, "one row corrupted");
}

/// Whether a wait is met, asked to rearm it, fails on a row it cannot read
/// where the oracle would answer "not yet".
#[tokio::test]
async fn a_wait_whose_task_cannot_be_read_is_never_judged_unmet() {
    let (runtime, path, _dirs) = runtime_on_file().await;
    let (parent, _, child_task) = family(&runtime);
    let awaiting = WaitCondition::Task { id: child_task };
    let reads = (parent.id, parent.inbox_cursor);
    assert!(
        unmet_part(&runtime, reads, &awaiting)
            .expect("readable")
            .is_some()
    );

    corrupt_task(&path, child_task);
    let oracle = super::RuntimeOracle {
        runtime: &runtime,
        agent: parent.id,
        inbox_cursor: parent.inbox_cursor,
    };
    assert!(
        !awaiting.is_satisfied(&oracle),
        "the oracle guesses not yet"
    );
    let failed = unmet_part(&runtime, reads, &awaiting).expect_err("the read fails");
    assert!(!failed.to_string().is_empty());
}

/// Which awaited senders wrote, read for a wait's reply, fails on a row it
/// cannot read where the oracle would answer "nobody".
#[tokio::test]
async fn who_wrote_is_never_read_as_nobody_from_an_unreadable_row() {
    let (runtime, path, _dirs) = runtime_on_file().await;
    let (parent, child, _) = family(&runtime);
    message(&runtime, parent.id, child.id, "done");
    let heard = senders_after(&runtime, parent.id, parent.inbox_cursor).expect("readable");
    assert_eq!(heard, BTreeSet::from([child.id]));

    corrupt_inbox(&path, parent.id);
    let oracle = super::RuntimeOracle {
        runtime: &runtime,
        agent: parent.id,
        inbox_cursor: parent.inbox_cursor,
    };
    assert!(
        !oracle.has_unconsumed_message_from(child.id),
        "the oracle guesses"
    );
    senders_after(&runtime, parent.id, parent.inbox_cursor).expect_err("the read fails");
}

/// Queue a cycle notice event for `agent` whose first commit failed.
fn queue_failed_event(runtime: &Runtime, agent: AgentId) {
    let serial = hold_wait_for(runtime, agent, WaitCondition::Inbox, false);
    let down = |_| Err(RuntimeError::Internal("store is down".into()));
    let failed = publish_native_for_test(&runtime.native_waits, agent, serial, down);
    failed.expect_err("the first commit fails");
    assert_eq!(cycle_events(runtime, agent), 0);
}

/// A parent waiting on its child's task while the child waits for it.
fn parked_cycle(runtime: &Runtime) -> (Agent, TaskId) {
    let (parent, child, child_task) = family(runtime);
    park(runtime, parent.id, WaitCondition::Task { id: child_task });
    let asks = WaitCondition::MessageFrom { agent: parent.id };
    park(runtime, child.id, asks);
    (parent, child_task)
}

/// Another run's cycle, through a lead whose unread message cannot be read.
/// Returns the lead, its helper and its sibling, and the lead's wait.
fn unreadable_cycle(runtime: &Runtime, path: &Path) -> ([Agent; 3], WaitCondition) {
    let (lead, helper, helper_task) = family(runtime);
    let (sibling, _) = agent_with_task(runtime, Some(lead.id));
    let lead_waits = WaitCondition::Task { id: helper_task };
    park(runtime, lead.id, lead_waits.clone());
    let helper_asks = WaitCondition::MessageFrom { agent: lead.id };
    park(runtime, helper.id, helper_asks);
    message(runtime, lead.id, sibling.id, "an aside");
    corrupt_inbox(path, lead.id);
    ([lead, helper, sibling], lead_waits)
}

#[tokio::test]
async fn an_unreadable_wait_holds_back_only_the_cycles_through_it() {
    let (runtime, path, _dirs) = runtime_on_file().await;
    let (parent, child_task) = parked_cycle(&runtime);
    let ([lead, helper, sibling], lead_waits) = unreadable_cycle(&runtime, &path);
    queue_failed_event(&runtime, sibling.id);

    let found = detect(&runtime, &live(&runtime));
    let error = found.failed.expect("the unreadable wait is reported");
    assert!(error.to_string().contains(&lead.id.to_string()), "{error}");
    let woken: Vec<_> = found.notices.keys().collect();
    assert_eq!(woken, [&parent.id], "the readable cycle only");
    assert_eq!(
        cycle_events(&runtime, sibling.id),
        1,
        "the queued event commits"
    );

    // A wait_for reads only its own dependencies.
    let awaiting = WaitCondition::Task { id: child_task };
    let check = closed_by(&runtime, &parent, &awaiting, false).expect("check");
    assert!(check.is_some(), "another run's bad row does not fail it");
    closed_by(&runtime, &lead, &lead_waits, false).expect_err("its own bad row fails it");

    scheduler::tick(&runtime).expect_err("the unreadable wait is the tick's error");
    let problems = runtime.problems().expect("problems");
    let reported =
        |p: &String| p.contains("detect wait cycles") && p.contains(&lead.id.to_string());
    assert!(problems.iter().any(reported), "{problems:?}");
    assert_eq!(resumed(&runtime, parent.id), ["wait cycle"]);
    assert!(resumed(&runtime, helper.id).is_empty(), "nothing guessed");
    assert_eq!(cycle_events(&runtime, sibling.id), 1, "committed once");
}

#[tokio::test]
async fn a_failed_commit_hides_neither_the_unreadable_wait_nor_the_parked_notices() {
    let (runtime, path, _dirs) = runtime_on_file().await;
    let (parent, _) = parked_cycle(&runtime);
    let ([lead, _, sibling], _) = unreadable_cycle(&runtime, &path);
    queue_failed_event(&runtime, sibling.id);

    let down = |_| Err(RuntimeError::Internal("store is down".into()));
    let found = detect_with(&runtime, &live(&runtime), down);
    let woken: Vec<_> = found.notices.keys().collect();
    assert_eq!(woken, [&parent.id], "the parked notice still holds");
    let error = found.failed.expect("both failures").to_string();
    assert!(error.contains(&lead.id.to_string()), "{error}");
    assert!(error.contains("store is down"), "{error}");
    assert_eq!(
        cycle_events(&runtime, sibling.id),
        0,
        "requeued, not dropped"
    );

    let found = detect(&runtime, &live(&runtime));
    let error = found.failed.expect("the bad row stays").to_string();
    assert!(!error.contains("store is down"), "{error}");
    assert_eq!(
        cycle_events(&runtime, sibling.id),
        1,
        "committed by the next pass"
    );
}

/// Over a daemon restart a parked wait's notice survives, committed with its
/// wake, while a native notice event still queued is lost, as its turn is.
#[tokio::test]
async fn a_restart_keeps_a_parked_notice_and_loses_a_queued_native_event() {
    let (runtime, path, _dirs) = runtime_on_file().await;
    let (parent, _) = parked_cycle(&runtime);
    let (holder, _) = agent_with_task(&runtime, None);
    scheduler::tick(&runtime).expect("tick");
    assert_eq!(resumed(&runtime, parent.id), ["wait cycle"]);
    queue_failed_event(&runtime, holder.id);
    runtime.shutdown().await;
    drop(runtime);

    let store = Arc::new(aether_store::SqliteStore::open(&path).expect("reopen"));
    let config = tempfile::tempdir().expect("config dir");
    let (restarted, _config) = crate::test_runtime_on(store, config, |_| {}).await;
    restarted.shutdown.cancel();
    assert_eq!(resumed(&restarted, parent.id), ["wait cycle"], "committed");
    let found = detect(&restarted, &live(&restarted));
    assert!(found.failed.is_none(), "{:?}", found.failed);
    assert_eq!(
        cycle_events(&restarted, holder.id),
        0,
        "the queued event is lost"
    );
}

/// Even with a message to classify, a met branch adds no dependency.
#[tokio::test]
async fn urgency_ignores_tasks_in_a_satisfied_alternative() {
    let (runtime, path, _dirs) = runtime_on_file().await;
    let (parent, child, child_task) = family(&runtime);
    let (grandchild, grandchild_task) = agent_with_task(&runtime, Some(child.id));
    let passed = WaitCondition::Deadline {
        at: aether_core::time::now() - chrono::Duration::seconds(1),
    };
    let met = WaitCondition::Any {
        of: vec![
            passed,
            WaitCondition::Task {
                id: grandchild_task,
            },
        ],
    };
    let asks = WaitCondition::MessageFrom { agent: parent.id };
    park(
        &runtime,
        child.id,
        WaitCondition::All {
            of: vec![met, asks],
        },
    );
    let grandchild_waits = WaitCondition::MessageFrom { agent: child.id };
    park(&runtime, grandchild.id, grandchild_waits.clone());
    let (sibling, sibling_task) = agent_with_task(&runtime, Some(parent.id));
    message(&runtime, child.id, sibling.id, "an ordinary message");
    message(&runtime, grandchild.id, parent.id, "an aside");
    let awaiting = WaitCondition::Task { id: child_task };
    let before = closed_by(&runtime, &parent, &awaiting, false).expect("readable");
    assert!(before.is_some(), "the sibling's message is not urgent");

    corrupt_inbox(&path, grandchild.id);
    corrupt_task(&path, grandchild_task);
    assert!(matches!(
        status(&runtime, grandchild.id),
        AgentStatus::Waiting { .. }
    ));

    let check = closed_by(&runtime, &parent, &awaiting, false).expect("never read");
    assert_eq!(check, before, "the met branch cannot change the cycle");
    let refused = check.expect("the cycle with the child");
    assert!(refused.contains(&child.id.to_string()), "{refused}");
    let can_finish = WaitCondition::any_task([child_task, sibling_task]);
    let allowed = closed_by(&runtime, &parent, &can_finish, false).expect("valid wait");
    assert!(allowed.is_none(), "the sibling can act independently");
    closed_by(&runtime, &grandchild, &grandchild_waits, false)
        .expect_err("the grandchild's row is unreadable");
}

/// Register a held `delegate` of `agent` on `condition` that reads its inbox
/// after `cursor`, as the bridge does.
fn hold_delegate(runtime: &Runtime, agent: AgentId, condition: WaitCondition, cursor: u64) -> u64 {
    let entry = NativeEntry {
        condition,
        inbox_cursor: cursor,
        wakes: Wakes::Urgently,
        jobs_running: false,
    };
    runtime.native_waits.lock().register(agent, entry)
}

#[tokio::test]
async fn a_held_wait_is_judged_on_the_items_its_engine_loop_reads() {
    let (runtime, _dir) = runtime().await;
    let (parent, child, child_task) = family(&runtime);
    park(
        &runtime,
        child.id,
        WaitCondition::MessageFrom { agent: parent.id },
    );
    let registered = runtime
        .store
        .agent(parent.id)
        .expect("read")
        .expect("parent");
    let awaiting = WaitCondition::Task { id: child_task };
    let serial = hold_delegate(&runtime, parent.id, awaiting, registered.inbox_cursor);
    // A person's message, which reaches a waiting agent at once.
    let said = vec![aether_core::model::ContentBlock::text("left half first")];
    runtime
        .send_message(parent.id, said, crate::Actor::user())
        .expect("send");

    assert!(pass(&runtime).is_empty());
    assert_eq!(runtime.native_waits.lock().notice(parent.id, serial), None);

    // Its engine loop already handed that message over: it is no news.
    let handed = runtime.store.inbox_last_seq(parent.id).expect("inbox");
    assert!(handed > registered.inbox_cursor);
    runtime
        .native_waits
        .lock()
        .hears_after(parent.id, serial, handed);
    pass(&runtime);
    let notice = runtime.native_waits.lock().notice(parent.id, serial);
    let notice = notice.expect("the cycle it is held in");
    assert!(notice.contains(&format!("{} waits on task {child_task}", parent.id)));
}
