//! Wait cycles: agents that each wait on another's task or message, in a ring
//! no wait in it can leave. A scheduler pass ends the task waits in such a
//! ring with a notice naming who waits on whom; `wait_for` refuses an
//! ancestor's wait that would close one.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use aether_core::agent::{Agent, AgentStatus, WaitCondition};
use aether_core::event::{EventDraft, EventKind};
use aether_core::id::RunId;

use super::native_waits::{NativeWaits, Wakes};
use super::*;
use crate::{Result, Runtime};

/// An agent in a wait: its record with the cursor the wait reads from, and
/// for an engine-held wait the serial it was registered under.
#[derive(Debug, Clone)]
struct Waiter {
    agent: Agent,
    condition: WaitCondition,
    wakes: Wakes,
    serial: Option<u64>,
}

/// What one waiter's wait depends on, read once with every failure returned.
#[derive(Debug, Default)]
struct Facts {
    terminal: BTreeSet<TaskId>,
    /// Open awaited tasks, by owner.
    owned: BTreeMap<AgentId, BTreeSet<TaskId>>,
    any_item: bool,
    senders: BTreeSet<AgentId>,
}

impl WaitOracle for Facts {
    fn task_is_terminal(&self, task: TaskId) -> bool {
        self.terminal.contains(&task)
    }

    /// Approval waits are never cycle members; met, so no cycle is inferred.
    fn approval_is_resolved(&self, _: ApprovalId) -> bool {
        true
    }

    fn has_unconsumed_inbox(&self) -> bool {
        self.any_item
    }

    fn has_unconsumed_message_from(&self, agent: AgentId) -> bool {
        self.senders.contains(&agent)
    }

    fn now(&self) -> Timestamp {
        now()
    }
}

/// One edge of a cycle: `waiter` cannot go on without `on`.
#[derive(Debug, Clone)]
struct Link {
    waiter: AgentId,
    on: AgentId,
    task: Option<TaskId>,
}

impl Link {
    fn describe(&self) -> String {
        match self.task {
            Some(task) => format!("{} waits on task {task} of {}", self.waiter, self.on),
            None => format!("{} waits for a message from {}", self.waiter, self.on),
        }
    }
}

/// The notices for the parked waits a cycle ends, by agent. Engine-held waits
/// get theirs through [`NativeWaits::notice`], each published once as an event
/// that also wakes the engine loop holding it.
pub(crate) fn detect(runtime: &Runtime, live: &[Agent]) -> Result<HashMap<AgentId, String>> {
    let mut waiters: Vec<Waiter> = live.iter().filter_map(parked_waiter).collect();
    waiters.extend(native_waiters(runtime, live));
    let found = if waiters.len() < 2 {
        Ok(HashMap::new())
    } else {
        cycle_notices(runtime, &waiters)
    };
    let ended = settle(&runtime.native_waits, &waiters, found, |commit| {
        runtime.apply(commit).map(|_| ())
    })?;
    debug_assert!(ended.keys().all(|id| live.iter().any(|a| a.id == *id)));
    Ok(ended)
}

/// Publish the native waits' notices among `found` and every event still
/// queued, then return the parked waits' notices. Queued events are committed
/// even when the cycle reads failed, and that failure is still returned.
fn settle(
    waits: &parking_lot::Mutex<NativeWaits>,
    waiters: &[Waiter],
    found: Result<HashMap<AgentId, String>>,
    commit_events: impl FnOnce(aether_store::Commit) -> Result<()>,
) -> Result<HashMap<AgentId, String>> {
    let mut ended = match found {
        Ok(ended) => ended,
        Err(read) => {
            return match publish_native(waits, Vec::new(), commit_events) {
                Ok(()) => Err(read),
                Err(publish) => Err(crate::RuntimeError::Internal(format!(
                    "{read}; committing queued wait-cycle events also failed: {publish}"
                ))),
            };
        }
    };
    let fresh: Vec<Fresh> = waiters
        .iter()
        .filter_map(|waiter| {
            let serial = waiter.serial?;
            let notice = ended.remove(&waiter.agent.id)?;
            Some((waiter.agent.id, waiter.agent.run, serial, notice))
        })
        .collect();
    publish_native(waits, fresh, commit_events)?;
    debug_assert!(
        waiters
            .iter()
            .all(|w| w.serial.is_none() || !ended.contains_key(&w.agent.id))
    );
    Ok(ended)
}

/// The notice for every waiter a cycle among `waiters` wakes.
fn cycle_notices(runtime: &Runtime, waiters: &[Waiter]) -> Result<HashMap<AgentId, String>> {
    let edges = links(runtime, waiters)?;
    let mut ended: HashMap<AgentId, String> = HashMap::new();
    let mut in_cycle = BTreeSet::new();
    for start in edges.keys() {
        if in_cycle.contains(start) {
            continue;
        }
        let Some(cycle) = cycle_through(*start, &edges) else {
            continue;
        };
        debug_assert!(cycle.len() >= 2, "a wait on oneself is refused: {cycle:?}");
        in_cycle.extend(cycle.iter().map(|link| link.waiter));
        for waiter in woken(&cycle) {
            ended.insert(waiter, cycle_notice(&cycle, waiter));
        }
    }
    Ok(ended)
}

/// Who a cycle wakes: those waiting on a task, who can answer or cancel. A
/// wait for a message from one of them stays, since its sender now hears of
/// it. A cycle of message waits only wakes everyone in it.
fn woken(cycle: &[Link]) -> Vec<AgentId> {
    let on_tasks: Vec<AgentId> = cycle
        .iter()
        .filter(|link| link.task.is_some())
        .map(|link| link.waiter)
        .collect();
    let woken = if on_tasks.is_empty() {
        cycle.iter().map(|link| link.waiter).collect()
    } else {
        on_tasks
    };
    debug_assert!(!woken.is_empty(), "every cycle wakes someone");
    woken
}

/// The refusal for a wait of `caller` on `condition` that would close a cycle
/// with waits held now, on an agent below it. A wait on an ancestor is never
/// refused here: the next pass wakes the ancestor to answer instead.
pub(crate) fn closed_by(
    runtime: &Runtime,
    caller: &Agent,
    condition: &WaitCondition,
) -> Result<Option<String>> {
    if !names_others(condition) || condition.involves_approval() {
        return Ok(None);
    }
    let live = runtime.store.agents(&aether_store::AgentFilter {
        live_only: true,
        ..Default::default()
    })?;
    let mut waiters: Vec<Waiter> = live.iter().filter_map(parked_waiter).collect();
    waiters.extend(native_waiters(runtime, &live));
    waiters.retain(|w| w.agent.id != caller.id);
    if waiters.is_empty() {
        return Ok(None);
    }
    waiters.push(Waiter {
        agent: caller.clone(),
        condition: condition.clone(),
        wakes: Wakes::Urgently,
        serial: None,
    });
    let edges = links(runtime, &waiters)?;
    let Some(cycle) = cycle_through(caller.id, &edges) else {
        return Ok(None);
    };
    let first = &cycle[0];
    debug_assert_eq!(first.waiter, caller.id, "the path starts at the caller");
    if first.on == caller.id || !runtime.store.is_descendant(caller.id, first.on)? {
        return Ok(None);
    }
    Ok(Some(format!(
        "This wait would never end: {}. Do first what {} waits for from you \
         (send_message the answer, or cancel its work); then wait for something that can happen.",
        chain(&cycle),
        first.on
    )))
}

fn parked_waiter(agent: &Agent) -> Option<Waiter> {
    let AgentStatus::Waiting { condition } = &agent.status else {
        return None;
    };
    // A person's decision is never interrupted, and a paused agent wakes for nobody.
    if condition.involves_approval() || agent.paused || !names_others(condition) {
        return None;
    }
    Some(Waiter {
        agent: agent.clone(),
        condition: condition.clone(),
        wakes: Wakes::Urgently,
        serial: None,
    })
}

fn native_waiters(runtime: &Runtime, live: &[Agent]) -> Vec<Waiter> {
    let current = runtime.native_waits.lock().current();
    let by_id: HashMap<AgentId, &Agent> = live.iter().map(|agent| (agent.id, agent)).collect();
    current
        .into_iter()
        .filter(|(_, _, entry)| names_others(&entry.condition))
        .filter_map(|(id, serial, entry)| {
            let mut agent = (*by_id.get(&id)?).clone();
            agent.inbox_cursor = entry.inbox_cursor;
            Some(Waiter {
                agent,
                condition: entry.condition,
                wakes: entry.wakes,
                serial: Some(serial),
            })
        })
        .collect()
}

/// Only a wait on a task or a sender can wait on another agent: a bare inbox
/// wait or a timer is never part of a cycle.
fn names_others(condition: &WaitCondition) -> bool {
    !condition.task_ids().is_empty() || !condition.message_senders().is_empty()
}

/// The edges between waiters that cannot end their wait on their own now.
fn links(runtime: &Runtime, waiters: &[Waiter]) -> Result<BTreeMap<AgentId, Vec<Link>>> {
    let mut stuck = Vec::new();
    for waiter in waiters {
        let facts = read_facts(runtime, waiter)?;
        if !wakes_now(runtime, waiter, &facts)? {
            stuck.push((waiter, facts));
        }
    }
    let ids: BTreeSet<AgentId> = stuck.iter().map(|(w, _)| w.agent.id).collect();
    let mut edges = BTreeMap::new();
    for (waiter, facts) in &stuck {
        let out = waiter_links(waiter, facts, &ids);
        edges.insert(waiter.agent.id, out);
    }
    debug_assert!(
        edges.keys().all(|id| ids.contains(id)),
        "only stuck waiters have edges"
    );
    debug_assert!(
        edges
            .values()
            .flatten()
            .all(|l| l.waiter != l.on && ids.contains(&l.on)),
        "every edge joins two stuck waiters"
    );
    Ok(edges)
}

/// The stuck waiters among `ids` that `waiter`'s wait cannot end without.
fn waiter_links(waiter: &Waiter, facts: &Facts, ids: &BTreeSet<AgentId>) -> Vec<Link> {
    let awaited = waiter.condition.message_senders();
    let mut partners: BTreeSet<AgentId> = facts.owned.keys().copied().collect();
    partners.extend(awaited.iter().filter(|s| !facts.senders.contains(s)));
    let mut out = Vec::new();
    for on in partners {
        if on == waiter.agent.id || !ids.contains(&on) {
            continue;
        }
        let tasks = facts.owned.get(&on);
        let blocked = |leaf: &WaitCondition| match leaf {
            WaitCondition::Task { id } => tasks.is_some_and(|t| t.contains(id)),
            WaitCondition::MessageFrom { agent } => *agent == on && !facts.senders.contains(&on),
            _ => false,
        };
        if waiter.condition.could_end_without(&blocked) {
            continue;
        }
        let task = tasks.and_then(|t| t.first().copied());
        out.push(Link {
            waiter: waiter.agent.id,
            on,
            task,
        });
    }
    out
}

/// The awaited tasks' states and the inbox the wait reads, from the store.
fn read_facts(runtime: &Runtime, waiter: &Waiter) -> Result<Facts> {
    let mut facts = Facts::default();
    for id in waiter.condition.task_ids() {
        // A missing task can never complete: as for the scheduler, it is met.
        let Some(task) = runtime.store.task(id)? else {
            facts.terminal.insert(id);
            continue;
        };
        if task.status.is_terminal() {
            if !task_turn_running(runtime, id) {
                facts.terminal.insert(id);
            }
            continue;
        }
        if let Some(owner) = task.owner {
            facts.owned.entry(owner).or_default().insert(id);
        }
    }
    let items = runtime
        .store
        .inbox(waiter.agent.id, waiter.agent.inbox_cursor)?;
    facts.any_item = items
        .iter()
        .any(|item| !settlement_in_flight(runtime, &item.kind));
    facts.senders = items
        .iter()
        .filter_map(|item| match &item.kind {
            InboxKind::Message {
                from: Actor::Agent { id },
                ..
            } => Some(*id),
            _ => None,
        })
        .collect();
    debug_assert!(
        facts
            .owned
            .values()
            .flatten()
            .all(|t| !facts.terminal.contains(t))
    );
    Ok(facts)
}

/// Whether the wait ends at the next look anyway: met, or reached by its inbox.
fn wakes_now(runtime: &Runtime, waiter: &Waiter, facts: &Facts) -> Result<bool> {
    if waiter.condition.is_satisfied(facts) {
        return Ok(true);
    }
    Ok(match waiter.wakes {
        Wakes::OnAnyItem => facts.any_item,
        Wakes::Urgently => {
            crate::scheduler::urgent_inbox(runtime, &waiter.agent, Some(&waiter.condition))?
                .is_some()
        }
    })
}

/// A path of links from `start` back to it, if there is one.
fn cycle_through(start: AgentId, edges: &BTreeMap<AgentId, Vec<Link>>) -> Option<Vec<Link>> {
    let mut seen = BTreeSet::from([start]);
    let mut path: Vec<&Link> = Vec::new();
    let mut stack = vec![edges.get(&start)?.iter()];
    while let Some(frame) = stack.last_mut() {
        let Some(link) = frame.next() else {
            stack.pop();
            path.pop();
            continue;
        };
        if link.on == start {
            path.push(link);
            return Some(path.into_iter().cloned().collect());
        }
        if !seen.insert(link.on) {
            continue;
        }
        if let Some(next) = edges.get(&link.on) {
            path.push(link);
            stack.push(next.iter());
        }
        debug_assert_eq!(path.len() + 1, stack.len());
    }
    None
}

fn chain(cycle: &[Link]) -> String {
    cycle
        .iter()
        .map(Link::describe)
        .collect::<Vec<_>>()
        .join("; ")
}

fn cycle_notice(cycle: &[Link], me: AgentId) -> String {
    format!(
        "Wait cycle: {}. None of these waits can end while the others hold, so Aether \
         ended yours ({me}). Break the cycle: do what the others wait for from you \
         (send_message the answer, or finish or fail your task), or cancel the work you \
         wait on; wait again only for something that can now happen.",
        chain(cycle)
    )
}

/// A native wait's notice to publish: agent, run, serial, text.
type Fresh = (AgentId, RunId, u64, String);

/// Record each notice for its exact registration, so the engine loop finds it
/// at its next look, then commit the events of every notice not yet committed.
/// A failed commit requeues them for the next pass, even if their wait ended.
fn publish_native(
    waits: &parking_lot::Mutex<NativeWaits>,
    fresh: Vec<Fresh>,
    commit_events: impl FnOnce(aether_store::Commit) -> Result<()>,
) -> Result<()> {
    let pending = {
        let mut waits = waits.lock();
        for (agent, run, serial, notice) in fresh {
            // False for a wait noticed already or replaced since the snapshot.
            let _recorded = waits.note(agent, serial, run, &notice);
        }
        waits.take_outbox()
    };
    if pending.is_empty() {
        return Ok(());
    }
    let mut commit = aether_store::Commit::new();
    for item in &pending {
        let payload = serde_json::json!({ "notice": item.notice, "serial": item.serial });
        let kind = EventKind::Custom {
            name: "scheduler.wait_cycle".into(),
            payload,
        };
        let event = EventDraft::new(Actor::Scheduler, kind)
            .agent(item.agent)
            .run(item.run);
        commit.push_event(event);
    }
    debug_assert!(!commit.is_empty());
    // No lock is held here: the engine may read or end its wait meanwhile.
    let result = commit_events(commit);
    if result.is_err() {
        waits.lock().requeue(pending);
    }
    result
}

#[cfg(test)]
pub(super) fn publish_native_for_test(
    waits: &parking_lot::Mutex<NativeWaits>,
    agent: AgentId,
    serial: u64,
    commit_events: impl FnOnce(aether_store::Commit) -> Result<()>,
) -> Result<()> {
    let fresh = vec![(agent, RunId::new(), serial, "notice".to_owned())];
    publish_native(waits, fresh, commit_events)
}

#[cfg(test)]
pub(super) fn settle_for_test(
    waits: &parking_lot::Mutex<NativeWaits>,
    found: Result<HashMap<AgentId, String>>,
    commit_events: impl FnOnce(aether_store::Commit) -> Result<()>,
) -> Result<HashMap<AgentId, String>> {
    settle(waits, &[], found, commit_events)
}
