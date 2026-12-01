//! Wait cycles: agents that each wait on another's task or message, in a ring
//! no wait in it can leave. A scheduler pass ends every wait in such a ring
//! with a notice naming who waits on whom; `wait_for` refuses to close one.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use aether_core::agent::{Agent, AgentStatus, WaitCondition};
use aether_core::event::{EventDraft, EventKind};
use aether_core::id::RunId;

use super::*;
use crate::{Result, Runtime};

/// How a wait ends early, besides its own condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wakes {
    /// A parked agent, or an engine-held `delegate`: on an urgent inbox item.
    Urgently,
    /// An engine-held `wait_for`: on any inbox item.
    OnAnyItem,
}

/// One wait an engine holds inside its live turn.
#[derive(Debug, Clone)]
pub(crate) struct NativeEntry {
    pub condition: WaitCondition,
    pub inbox_cursor: u64,
    pub wakes: Wakes,
}

/// The native waits by agent, each under the serial it was registered with,
/// and the cycle notices found for them.
#[derive(Debug, Default)]
pub(crate) struct NativeWaits {
    serial: u64,
    waits: HashMap<AgentId, (u64, NativeEntry)>,
    notices: HashMap<AgentId, (u64, String)>,
}

impl NativeWaits {
    pub(crate) fn register(&mut self, agent: AgentId, entry: NativeEntry) -> u64 {
        debug_assert!(
            !self.waits.contains_key(&agent),
            "one native wait per agent"
        );
        self.serial += 1;
        self.waits.insert(agent, (self.serial, entry));
        self.serial
    }

    /// Forget the wait registered as `serial`, never a later one.
    pub(crate) fn remove(&mut self, agent: AgentId, serial: u64) {
        if self.waits.get(&agent).is_some_and(|(s, _)| *s == serial) {
            self.waits.remove(&agent);
        }
        if self.notices.get(&agent).is_some_and(|(s, _)| *s == serial) {
            self.notices.remove(&agent);
        }
        debug_assert!(self.waits.get(&agent).is_none_or(|(s, _)| *s != serial));
    }

    /// The senders `agent`'s native wait expects a message from.
    pub(crate) fn senders(&self, agent: AgentId) -> BTreeSet<AgentId> {
        self.waits
            .get(&agent)
            .map(|(_, entry)| entry.condition.message_senders())
            .unwrap_or_default()
    }

    /// The cycle notice that ends the wait registered as `serial`.
    pub(crate) fn notice(&self, agent: AgentId, serial: u64) -> Option<String> {
        self.notices
            .get(&agent)
            .filter(|(s, _)| *s == serial)
            .map(|(_, notice)| notice.clone())
    }

    /// Record a notice for the current wait; true when it is news.
    fn note(&mut self, agent: AgentId, notice: &str) -> bool {
        let Some((serial, _)) = self.waits.get(&agent) else {
            return false;
        };
        let fresh = self.notices.get(&agent).is_none_or(|(s, _)| s != serial);
        if fresh {
            self.notices.insert(agent, (*serial, notice.to_owned()));
        }
        fresh
    }
}

/// An agent in a wait: its record with the cursor the wait reads from.
#[derive(Debug, Clone)]
struct Waiter {
    agent: Agent,
    condition: WaitCondition,
    wakes: Wakes,
}

/// A waiter's open dependence on another agent.
#[derive(Debug, Default)]
struct Dependence {
    tasks: BTreeSet<TaskId>,
    message: bool,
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

/// The notices for every wait that is part of a cycle, by agent. Native waits
/// get theirs through [`NativeWaits::notice`]; a new one is committed as an
/// event, which also wakes the engine loop holding it.
pub(crate) fn detect(runtime: &Runtime, live: &[Agent]) -> Result<HashMap<AgentId, String>> {
    let mut waiters: Vec<Waiter> = live.iter().filter_map(parked_waiter).collect();
    let native = native_waiters(runtime, live);
    let native_ids: BTreeMap<AgentId, RunId> =
        native.iter().map(|w| (w.agent.id, w.agent.run)).collect();
    waiters.extend(native);
    if waiters.len() < 2 {
        return Ok(HashMap::new());
    }
    let edges = links(runtime, &waiters)?;
    let mut notices = HashMap::new();
    for start in edges.keys() {
        if notices.contains_key(start) {
            continue;
        }
        let Some(cycle) = cycle_through(*start, &edges) else {
            continue;
        };
        debug_assert!(cycle.len() >= 2, "a wait on oneself is refused: {cycle:?}");
        for link in &cycle {
            notices.insert(link.waiter, cycle_notice(&cycle, link.waiter));
        }
    }
    report_native(runtime, &native_ids, &mut notices)?;
    debug_assert!(notices.keys().all(|id| !native_ids.contains_key(id)));
    Ok(notices)
}

/// The cycle a new wait of `caller` on `condition` would close with the waits
/// others hold now, as a refusal.
pub(crate) fn closed_by(
    runtime: &Runtime,
    caller: &Agent,
    condition: &WaitCondition,
) -> Result<Option<String>> {
    if !names_others(condition) {
        return Ok(None);
    }
    let live = runtime.store.agents(&aether_store::AgentFilter {
        live_only: true,
        ..Default::default()
    })?;
    let mut waiters: Vec<Waiter> = live
        .iter()
        .filter(|agent| agent.id != caller.id)
        .filter_map(parked_waiter)
        .collect();
    waiters.extend(
        native_waiters(runtime, &live)
            .into_iter()
            .filter(|w| w.agent.id != caller.id),
    );
    if waiters.is_empty() {
        return Ok(None);
    }
    waiters.push(Waiter {
        agent: caller.clone(),
        condition: condition.clone(),
        wakes: Wakes::Urgently,
    });
    let edges = links(runtime, &waiters)?;
    let Some(cycle) = cycle_through(caller.id, &edges) else {
        return Ok(None);
    };
    debug_assert_eq!(cycle.first().map(|l| l.waiter), Some(caller.id));
    Ok(Some(format!(
        "This wait would never end: {}. Do first what the others wait for from you \
         (send_message the answer, or finish or fail your task), or cancel the work you \
         wait on; then wait for something that can happen.",
        chain(&cycle)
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
    })
}

fn native_waiters(runtime: &Runtime, live: &[Agent]) -> Vec<Waiter> {
    let waits = runtime.native_waits.lock();
    live.iter()
        .filter_map(|agent| {
            let (_, entry) = waits
                .waits
                .get(&agent.id)
                .filter(|(_, e)| names_others(&e.condition))?;
            let mut agent = agent.clone();
            agent.inbox_cursor = entry.inbox_cursor;
            Some(Waiter {
                agent,
                condition: entry.condition.clone(),
                wakes: entry.wakes,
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
        if !wakes_now(runtime, waiter)? {
            stuck.push(waiter);
        }
    }
    let ids: BTreeSet<AgentId> = stuck.iter().map(|w| w.agent.id).collect();
    let mut edges = BTreeMap::new();
    for waiter in stuck {
        let mut out = Vec::new();
        for (on, dependence) in dependences(runtime, waiter)? {
            if !ids.contains(&on) || on == waiter.agent.id {
                continue;
            }
            let blocked = |leaf: &WaitCondition| match leaf {
                WaitCondition::Task { id } => dependence.tasks.contains(id),
                WaitCondition::MessageFrom { agent } => dependence.message && *agent == on,
                _ => false,
            };
            if !waiter.condition.could_end_without(&blocked) {
                let task = dependence.tasks.first().copied();
                out.push(Link {
                    waiter: waiter.agent.id,
                    on,
                    task,
                });
            }
        }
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

/// Whether the wait ends at the next look anyway: met, or reached by its inbox.
fn wakes_now(runtime: &Runtime, waiter: &Waiter) -> Result<bool> {
    let oracle = RuntimeOracle {
        runtime,
        agent: waiter.agent.id,
        inbox_cursor: waiter.agent.inbox_cursor,
    };
    if waiter.condition.is_satisfied(&oracle) {
        return Ok(true);
    }
    Ok(match waiter.wakes {
        Wakes::OnAnyItem => oracle.has_unconsumed_inbox(),
        Wakes::Urgently => {
            crate::scheduler::urgent_inbox(runtime, &waiter.agent, Some(&waiter.condition))?
                .is_some()
        }
    })
}

/// The agents a waiter waits on, through an open task they own or a message
/// it has not received from them.
fn dependences(runtime: &Runtime, waiter: &Waiter) -> Result<BTreeMap<AgentId, Dependence>> {
    let mut out: BTreeMap<AgentId, Dependence> = BTreeMap::new();
    for id in waiter.condition.task_ids() {
        let Some(task) = runtime.store.task(id)? else {
            continue;
        };
        if task.status.is_terminal() {
            continue;
        }
        if let Some(owner) = task.owner {
            out.entry(owner).or_default().tasks.insert(id);
        }
    }
    let oracle = StoreOracle {
        store: runtime.store.as_ref(),
        agent: waiter.agent.id,
        inbox_cursor: waiter.agent.inbox_cursor,
    };
    for sender in waiter.condition.message_senders() {
        if !oracle.has_unconsumed_message_from(sender) {
            out.entry(sender).or_default().message = true;
        }
    }
    Ok(out)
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

/// Hand native members their notices and commit each new one as an event.
fn report_native(
    runtime: &Runtime,
    native_ids: &BTreeMap<AgentId, RunId>,
    notices: &mut HashMap<AgentId, String>,
) -> Result<()> {
    let mut commit = aether_store::Commit::new();
    let mut fresh = 0;
    {
        let mut waits = runtime.native_waits.lock();
        for (agent, run) in native_ids {
            let Some(notice) = notices.remove(agent) else {
                continue;
            };
            if !waits.note(*agent, &notice) {
                continue;
            }
            fresh += 1;
            commit.push_event(
                EventDraft::new(
                    Actor::Scheduler,
                    EventKind::Custom {
                        name: "scheduler.wait_cycle".into(),
                        payload: serde_json::json!({ "notice": notice }),
                    },
                )
                .agent(*agent)
                .run(*run),
            );
        }
    }
    if fresh > 0 {
        runtime.apply(commit)?;
    }
    Ok(())
}
