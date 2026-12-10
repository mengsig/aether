//! Wait cycles read from the store: a scheduler pass ends the waits a ring
//! holds, and `wait_for` refuses one closing a ring; see [`super::cycle_graph`].

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use aether_core::agent::{Agent, AgentStatus, WaitCondition};
use aether_core::event::{EventDraft, EventKind};
use aether_core::id::RunId;
use aether_core::inbox::InboxItem;
use aether_store::StoreError;

use super::cycle_graph::{self, Node};
use super::native_waits::{NativeEntry, NativeWaits, Wakes};
use super::*;
use crate::{Result, Runtime, RuntimeError};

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
    at: Timestamp,
    terminal: BTreeSet<TaskId>,
    resolved: BTreeSet<ApprovalId>,
    /// Open awaited tasks, by owner.
    owned: BTreeMap<AgentId, BTreeSet<TaskId>>,
    any_item: bool,
    senders: BTreeSet<AgentId>,
}

impl WaitOracle for Facts {
    fn task_is_terminal(&self, task: TaskId) -> bool {
        self.terminal.contains(&task)
    }

    fn approval_is_resolved(&self, approval: ApprovalId) -> bool {
        self.resolved.contains(&approval)
    }

    fn has_unconsumed_inbox(&self) -> bool {
        self.any_item
    }

    fn has_unconsumed_message_from(&self, agent: AgentId) -> bool {
        self.senders.contains(&agent)
    }

    fn now(&self) -> Timestamp {
        self.at
    }
}

/// What one scheduler pass found.
#[derive(Debug, Default)]
pub(crate) struct Detected {
    /// The notice ending each parked wait a cycle ends.
    pub notices: HashMap<AgentId, String>,
    /// Every failure of the pass: waits it could not read, left out as if
    /// able to act, and native notice events that did not commit.
    pub failed: Option<RuntimeError>,
}

/// The parked waits' notices for every cycle, and what failed. Engine-held
/// waits get theirs through [`NativeWaits::notice`] and a published event.
pub(crate) fn detect(runtime: &Runtime, live: &[Agent]) -> Detected {
    detect_with(runtime, live, |commit| runtime.apply(commit).map(|_| ()))
}

/// [`detect`] committing native notice events through `commit_events`.
pub(super) fn detect_with(
    runtime: &Runtime,
    live: &[Agent],
    commit_events: impl FnOnce(aether_store::Commit) -> Result<()>,
) -> Detected {
    let mut waiters: Vec<Waiter> = live.iter().filter_map(parked_waiter).collect();
    waiters.extend(native_waiters(runtime, live));
    // A held wait outlives its turn's parked status only in a race: the parked one counts.
    let mut seen = BTreeSet::new();
    waiters.retain(|waiter| seen.insert(waiter.agent.id));
    let (found, unreadable) = if waiters.len() < 2 {
        (HashMap::new(), None)
    } else {
        every_cycle(runtime, &waiters)
    };
    let (notices, unpublished) = settle(&runtime.native_waits, &waiters, found, commit_events);
    debug_assert!(notices.keys().all(|id| live.iter().any(|a| a.id == *id)));
    debug_assert!(
        notices.keys().all(|id| seen.contains(id)),
        "only waiters are woken"
    );
    Detected {
        notices,
        failed: joined(unreadable, unpublished.err()),
    }
}

/// One error carrying both failures of a pass, so neither hides the other.
fn joined(first: Option<RuntimeError>, second: Option<RuntimeError>) -> Option<RuntimeError> {
    match (first, second) {
        (Some(first), Some(second)) => {
            Some(RuntimeError::Internal(format!("{first}; and {second}")))
        }
        (first, second) => first.or(second),
    }
}

/// The notices of every cycle among `waiters`, and the error naming any wait
/// not read. Those count as able to act, so every cycle found is real.
fn every_cycle(
    runtime: &Runtime,
    waiters: &[Waiter],
) -> (HashMap<AgentId, String>, Option<RuntimeError>) {
    let mut nodes = Vec::with_capacity(waiters.len());
    let mut failed = Vec::new();
    for waiter in waiters {
        match node(runtime, waiter) {
            Ok(node) => nodes.push(node),
            Err(error) => failed.push((waiter.agent.id, error)),
        }
    }
    debug_assert_eq!(nodes.len() + failed.len(), waiters.len());
    let stuck = cycle_graph::stuck(&nodes);
    debug_assert!(failed.iter().all(|(id, _)| !stuck.contains(id)));
    let notices = cycle_graph::notices(&cycle_graph::links(&nodes, &stuck));
    (notices, unreadable(&failed))
}

/// The error naming each wait whose reads failed, kept visible as the pass's
/// failure while every other wait is still checked.
fn unreadable(failed: &[(AgentId, RuntimeError)]) -> Option<RuntimeError> {
    if failed.is_empty() {
        return None;
    }
    let reads: Vec<String> = failed
        .iter()
        .map(|(agent, error)| format!("{agent}: {error}"))
        .collect();
    debug_assert_eq!(reads.len(), failed.len());
    Some(RuntimeError::Internal(format!(
        "reading the waits of {} agent(s) failed ({}); the wait-cycle check left them out, \
         as if able to act, and checked every other wait",
        failed.len(),
        reads.join("; ")
    )))
}

/// Publish the native waits' notices among `found` and every event still
/// queued. The parked waits' notices hold whether or not that commits.
fn settle(
    waits: &parking_lot::Mutex<NativeWaits>,
    waiters: &[Waiter],
    mut found: HashMap<AgentId, String>,
    commit_events: impl FnOnce(aether_store::Commit) -> Result<()>,
) -> (HashMap<AgentId, String>, Result<()>) {
    let fresh: Vec<Fresh> = waiters
        .iter()
        .filter_map(|waiter| {
            let serial = waiter.serial?;
            let notice = found.remove(&waiter.agent.id)?;
            Some((waiter.agent.id, waiter.agent.run, serial, notice))
        })
        .collect();
    let published = publish_native(waits, fresh, commit_events);
    debug_assert!(
        waiters
            .iter()
            .all(|w| w.serial.is_none() || !found.contains_key(&w.agent.id))
    );
    (found, published)
}

/// The refusal for `caller`'s wait when it closes a cycle through an agent
/// below it, reading only its own dependencies; `jobs_running` ends it anyway.
pub(crate) fn closed_by(
    runtime: &Runtime,
    caller: &Agent,
    condition: &WaitCondition,
    jobs_running: bool,
) -> Result<Option<String>> {
    if jobs_running || !names_others(condition) || condition.involves_approval() {
        return Ok(None);
    }
    let start = Waiter {
        agent: caller.clone(),
        condition: condition.clone(),
        wakes: Wakes::Urgently,
        serial: None,
    };
    let nodes = reachable(runtime, start)?;
    debug_assert_eq!(nodes.first().map(|n| n.id), Some(caller.id));
    let stuck = cycle_graph::stuck(&nodes);
    if !stuck.contains(&caller.id) {
        return Ok(None);
    }
    let edges = cycle_graph::links(&nodes, &stuck);
    let mut below = BTreeSet::new();
    for link in edges.get(&caller.id).into_iter().flatten() {
        if runtime.store.is_descendant(caller.id, link.on)? {
            below.insert(link.on);
        }
    }
    Ok(cycle_graph::refusal(caller.id, &below, &edges))
}

/// The wait `start` and every wait it reaches through the agents named by
/// waits that cannot end at once, `start` first; nothing else is read.
fn reachable(runtime: &Runtime, start: Waiter) -> Result<Vec<Node>> {
    let mut seen = BTreeSet::from([start.agent.id]);
    let mut queue = VecDeque::from([start]);
    let mut nodes = Vec::new();
    while let Some(waiter) = queue.pop_front() {
        let node = node(runtime, &waiter)?;
        // A wait that ends anyway is never stuck, whatever its partners do.
        let partners = if node.free {
            BTreeSet::new()
        } else {
            node.partners()
        };
        for partner in partners {
            if seen.insert(partner)
                && let Some(next) = waiter_of(runtime, partner)?
            {
                queue.push_back(next);
            }
        }
        nodes.push(node);
    }
    debug_assert!(nodes.len() <= seen.len(), "each agent is read once");
    Ok(nodes)
}

/// `id`'s wait as a cycle sees it: its parked one, else the one its engine
/// holds, the same choice [`detect`] makes.
fn waiter_of(runtime: &Runtime, id: AgentId) -> Result<Option<Waiter>> {
    let held = runtime.native_waits.lock().of(id);
    let Some(agent) = runtime.store.agent(id)?.filter(Agent::is_live) else {
        return Ok(None);
    };
    debug_assert_eq!(agent.id, id);
    if let Some(parked) = parked_waiter(&agent) {
        return Ok(Some(parked));
    }
    Ok(held.and_then(|(serial, entry)| native_waiter(agent, serial, entry)))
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
        .filter_map(|(id, serial, entry)| native_waiter((*by_id.get(&id)?).clone(), serial, entry))
        .collect()
}

/// An engine-held wait that can be stuck, reading the inbox after the cursor
/// its engine loop last read from. One a running job of its turn ends is not.
fn native_waiter(mut agent: Agent, serial: u64, entry: NativeEntry) -> Option<Waiter> {
    if entry.jobs_running || !names_others(&entry.condition) {
        return None;
    }
    agent.inbox_cursor = entry.inbox_cursor;
    Some(Waiter {
        agent,
        condition: entry.condition,
        wakes: entry.wakes,
        serial: Some(serial),
    })
}

/// Only a wait on a task or a sender can wait on another agent: a bare inbox
/// wait or a timer is never part of a cycle.
fn names_others(condition: &WaitCondition) -> bool {
    !condition.task_ids().is_empty() || !condition.message_senders().is_empty()
}

/// The graph's view of `waiter`'s wait, read from the store.
fn node(runtime: &Runtime, waiter: &Waiter) -> Result<Node> {
    let facts = read_facts(
        runtime,
        (waiter.agent.id, waiter.agent.inbox_cursor),
        &waiter.condition,
    )?;
    let free = wakes_now(runtime, waiter, &facts)?;
    Ok(Node {
        id: waiter.agent.id,
        condition: waiter.condition.clone(),
        owned: facts.owned,
        heard: facts.senders,
        free,
        now: facts.at,
    })
}

/// What of `condition` is unmet for `agent` reading its inbox after `cursor`;
/// `None` once met. Unlike [`RuntimeOracle`], a failed read is an error.
pub(crate) fn unmet_part(
    runtime: &Runtime,
    (agent, cursor): (AgentId, u64),
    condition: &WaitCondition,
) -> Result<Option<WaitCondition>> {
    let facts = read_facts(runtime, (agent, cursor), condition)?;
    debug_assert!(
        facts.resolved.is_empty() || condition.involves_approval(),
        "only awaited approvals are read"
    );
    let unmet = condition.remaining(&facts);
    debug_assert_eq!(unmet.is_none(), condition.is_satisfied(&facts));
    Ok(unmet)
}

/// The awaited tasks' states and the inbox read after `cursor`, from the store.
fn read_facts(
    runtime: &Runtime,
    (agent, cursor): (AgentId, u64),
    condition: &WaitCondition,
) -> Result<Facts> {
    let resolved = resolved_approvals(runtime, condition)?;
    let items = runtime.store.inbox(agent, cursor)?;
    debug_assert!(
        items
            .iter()
            .all(|item| item.agent_id == agent && item.seq > cursor),
        "only this agent's items after the cursor"
    );
    let any_item = items
        .iter()
        .any(|item| !settlement_in_flight(runtime, &item.kind));
    let mut facts = Facts {
        at: now(),
        resolved,
        any_item,
        senders: senders_of(&items),
        ..Facts::default()
    };
    let Some(remaining) = condition.remaining(&facts) else {
        return Ok(facts);
    };
    let unread = read_tasks(runtime, &remaining, &mut facts);
    fail_on_needed(condition, &facts, unread)?;
    debug_assert!(
        facts
            .owned
            .values()
            .flatten()
            .all(|t| !facts.terminal.contains(t))
    );
    Ok(facts)
}

/// Reads each awaited task into `facts`, returning the reads that failed: a
/// task only a met part names is never needed, so its failure may not count.
fn read_tasks(
    runtime: &Runtime,
    condition: &WaitCondition,
    facts: &mut Facts,
) -> BTreeMap<TaskId, StoreError> {
    let mut unread = BTreeMap::new();
    for id in condition.task_ids() {
        let task = match runtime.store.task(id) {
            Ok(task) => task,
            Err(error) => {
                unread.insert(id, error);
                continue;
            }
        };
        // A missing task can never complete: as for the scheduler, it is met.
        let Some(task) = task else {
            facts.terminal.insert(id);
            continue;
        };
        debug_assert_eq!(task.id, id, "the store returned another task");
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
    unread
}

/// The first failed task read the wait's unmet part needs, as an error.
fn fail_on_needed(
    condition: &WaitCondition,
    facts: &Facts,
    mut unread: BTreeMap<TaskId, StoreError>,
) -> Result<()> {
    if unread.is_empty() {
        return Ok(());
    }
    debug_assert!(
        unread.keys().all(|id| !facts.terminal.contains(id)),
        "an unread task is neither met nor owned"
    );
    // An unread task counts as unfinished, so its part is never dropped as met.
    let needed = condition
        .remaining(facts)
        .map(|rest| rest.task_ids())
        .unwrap_or_default();
    match needed.iter().find_map(|id| unread.remove(id)) {
        Some(error) => Err(error.into()),
        None => Ok(()),
    }
}

/// The agents with a message in `agent`'s inbox after `cursor`. Unlike
/// [`RuntimeOracle`], a failed read is an error.
pub(crate) fn senders_after(
    runtime: &Runtime,
    agent: AgentId,
    cursor: u64,
) -> Result<BTreeSet<AgentId>> {
    let items = runtime.store.inbox(agent, cursor)?;
    debug_assert!(
        items
            .iter()
            .all(|item| item.agent_id == agent && item.seq > cursor),
        "only this agent's items after the cursor"
    );
    Ok(senders_of(&items))
}

fn senders_of(items: &[InboxItem]) -> BTreeSet<AgentId> {
    items
        .iter()
        .filter_map(|item| match &item.kind {
            InboxKind::Message {
                from: Actor::Agent { id },
                ..
            } => Some(*id),
            _ => None,
        })
        .collect()
}

/// The approvals `condition` waits on that are resolved, or gone and so
/// never pending again, as the scheduler reads them.
fn resolved_approvals(
    runtime: &Runtime,
    condition: &WaitCondition,
) -> Result<BTreeSet<ApprovalId>> {
    let mut awaited = BTreeSet::new();
    approvals_in(condition, &mut awaited);
    debug_assert_eq!(awaited.is_empty(), !condition.involves_approval());
    let mut resolved = BTreeSet::new();
    for id in awaited {
        let approval = runtime.store.approval(id)?;
        debug_assert!(
            approval.as_ref().is_none_or(|a| a.id == id),
            "the store returned another approval for {id}"
        );
        if approval.is_none_or(|a| matches!(a.status, ApprovalStatus::Resolved { .. })) {
            resolved.insert(id);
        }
    }
    Ok(resolved)
}

fn approvals_in(condition: &WaitCondition, out: &mut BTreeSet<ApprovalId>) {
    match condition {
        WaitCondition::Approval { id } => {
            out.insert(*id);
        }
        WaitCondition::Any { of }
        | WaitCondition::All { of }
        | WaitCondition::AtLeast { of, .. } => {
            of.iter().for_each(|part| approvals_in(part, out));
        }
        _ => {}
    }
}

/// Whether the wait ends at the next look anyway: met, or reached by its inbox.
fn wakes_now(runtime: &Runtime, waiter: &Waiter, facts: &Facts) -> Result<bool> {
    let Some(remaining) = waiter.condition.remaining(facts) else {
        return Ok(true);
    };
    Ok(match waiter.wakes {
        Wakes::OnAnyItem => facts.any_item,
        Wakes::Urgently => {
            crate::scheduler::urgent_inbox(runtime, &waiter.agent, Some(&remaining))?.is_some()
        }
    })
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
