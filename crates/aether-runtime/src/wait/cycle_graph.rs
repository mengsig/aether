//! Which waits cannot end, judged over every wait at once, and the cycles
//! among them. Pure: the reads that feed it are [`super::cycles`]'.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use aether_core::agent::WaitCondition;
use aether_core::id::{AgentId, TaskId};

/// One wait as the graph sees it.
#[derive(Debug)]
pub(super) struct Node {
    pub id: AgentId,
    pub condition: WaitCondition,
    /// The open awaited tasks, by owner.
    pub owned: BTreeMap<AgentId, BTreeSet<TaskId>>,
    /// Agents whose message is in the inbox the wait reads.
    pub heard: BTreeSet<AgentId>,
    /// It ends at the next look anyway, whatever the others do.
    pub free: bool,
}

impl Node {
    /// The agents this wait may need to act first: the owners of its open
    /// tasks and the senders it has not heard from yet.
    pub(super) fn partners(&self) -> BTreeSet<AgentId> {
        let mut out: BTreeSet<AgentId> = self.owned.keys().copied().collect();
        let unheard = self.condition.message_senders();
        out.extend(unheard.into_iter().filter(|s| !self.heard.contains(s)));
        out.remove(&self.id);
        out
    }

    /// Whether the wait could end with every agent outside `stuck` acting.
    fn can_end(&self, stuck: &BTreeSet<AgentId>) -> bool {
        let held = |agent: &AgentId| *agent != self.id && stuck.contains(agent);
        let blocked = |leaf: &WaitCondition| match leaf {
            WaitCondition::Task { id } => self
                .owned
                .iter()
                .any(|(owner, tasks)| held(owner) && tasks.contains(id)),
            WaitCondition::MessageFrom { agent } => held(agent) && !self.heard.contains(agent),
            _ => false,
        };
        self.condition.could_end_without(&blocked)
    }
}

/// For each agent, the indexes of the nodes that name it as a partner.
fn referrers(nodes: &[Node]) -> HashMap<AgentId, Vec<usize>> {
    let mut out: HashMap<AgentId, Vec<usize>> = HashMap::new();
    for (at, node) in nodes.iter().enumerate() {
        for partner in node.partners() {
            out.entry(partner).or_default().push(at);
        }
    }
    out
}

/// The waits that cannot end: each needs an agent of the set to act first.
/// Judged over the whole set, so a wait on any one of several stuck agents is
/// stuck too, and a wait some agent outside the set can end frees the waits
/// that hold on it. A wait is checked again only when one it names is freed.
pub(super) fn stuck(nodes: &[Node]) -> BTreeSet<AgentId> {
    debug_assert_eq!(
        nodes
            .iter()
            .map(|node| node.id)
            .collect::<BTreeSet<_>>()
            .len(),
        nodes.len(),
        "one wait per agent"
    );
    let mut stuck: BTreeSet<AgentId> = nodes.iter().filter(|n| !n.free).map(|n| n.id).collect();
    let referrers = referrers(nodes);
    let mut queue: VecDeque<usize> = (0..nodes.len()).collect();
    while let Some(at) = queue.pop_front() {
        let node = &nodes[at];
        if !stuck.contains(&node.id) || !node.can_end(&stuck) {
            continue;
        }
        stuck.remove(&node.id);
        let holders = referrers.get(&node.id).into_iter().flatten();
        queue.extend(holders.filter(|&&holder| stuck.contains(&nodes[holder].id)));
    }
    debug_assert!(
        nodes
            .iter()
            .filter(|node| stuck.contains(&node.id))
            .all(|node| !node.free && !node.can_end(&stuck)),
        "no stuck wait can end while the rest hold"
    );
    stuck
}

/// One edge of a cycle: `waiter` cannot go on without `on`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Link {
    pub waiter: AgentId,
    pub on: AgentId,
    pub task: Option<TaskId>,
}

impl Link {
    fn describe(&self) -> String {
        match self.task {
            Some(task) => format!("{} waits on task {task} of {}", self.waiter, self.on),
            None => format!("{} waits for a message from {}", self.waiter, self.on),
        }
    }
}

pub(super) type Edges = BTreeMap<AgentId, Vec<Link>>;

/// The edges between stuck waits: from each to every stuck agent it names.
pub(super) fn links(nodes: &[Node], stuck: &BTreeSet<AgentId>) -> Edges {
    let mut edges = BTreeMap::new();
    for node in nodes.iter().filter(|node| stuck.contains(&node.id)) {
        let out: Vec<Link> = node
            .partners()
            .into_iter()
            .filter(|on| stuck.contains(on))
            .map(|on| Link {
                waiter: node.id,
                on,
                task: node.owned.get(&on).and_then(|tasks| tasks.first().copied()),
            })
            .collect();
        edges.insert(node.id, out);
    }
    debug_assert!(edges.keys().all(|id| stuck.contains(id)));
    debug_assert!(
        edges
            .values()
            .flatten()
            .all(|l| l.waiter != l.on && edges.contains_key(&l.on)),
        "every edge joins two stuck waits"
    );
    edges
}

/// A path of links from `start` back to it whose first link is one of `first`.
pub(super) fn cycle_via(start: AgentId, first: &[Link], edges: &Edges) -> Option<Vec<Link>> {
    debug_assert!(first.iter().all(|link| link.waiter == start));
    let mut seen = BTreeSet::from([start]);
    let mut path: Vec<&Link> = Vec::new();
    let mut stack = vec![first.iter()];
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

/// The notice for every waiter a cycle wakes, naming every link of every
/// cycle that wakes it, so a wait on several stuck agents hears of them all.
pub(super) fn notices(edges: &Edges) -> HashMap<AgentId, String> {
    let mut named: BTreeMap<AgentId, Vec<Link>> = BTreeMap::new();
    for (start, first) in edges {
        let Some(cycle) = cycle_via(*start, first, edges) else {
            continue;
        };
        debug_assert!(cycle.len() >= 2, "a wait on oneself is refused: {cycle:?}");
        for waiter in woken(&cycle) {
            merge(named.entry(waiter).or_default(), &cycle);
        }
    }
    debug_assert!(named.keys().all(|id| edges.contains_key(id)));
    named
        .into_iter()
        .map(|(me, links)| (me, cycle_notice(&links, me)))
        .collect()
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

/// The refusal for `caller`'s wait when it closes a cycle through one of the
/// agents `below` it, naming every such cycle; `None` when it closes none.
pub(super) fn refusal(caller: AgentId, below: &BTreeSet<AgentId>, edges: &Edges) -> Option<String> {
    let mut links = Vec::new();
    let mut asked = Vec::new();
    for first in edges.get(&caller)?.iter().filter(|l| below.contains(&l.on)) {
        let Some(cycle) = cycle_via(caller, std::slice::from_ref(first), edges) else {
            continue;
        };
        debug_assert_eq!(cycle[0], *first, "the path starts at the caller's link");
        merge(&mut links, &cycle);
        asked.push(first.on.to_string());
    }
    if asked.is_empty() {
        return None;
    }
    let waits = if asked.len() == 1 { "waits" } else { "wait" };
    Some(format!(
        "This wait would never end: {}. Do first what {} {waits} for from you \
         (send_message the answer, or cancel the work you wait on); then wait for something \
         that can happen.",
        chain(&links),
        asked.join(", ")
    ))
}

fn merge(into: &mut Vec<Link>, cycle: &[Link]) {
    for link in cycle {
        if !into.contains(link) {
            into.push(link.clone());
        }
    }
}

fn chain(links: &[Link]) -> String {
    links
        .iter()
        .map(Link::describe)
        .collect::<Vec<_>>()
        .join("; ")
}

fn cycle_notice(links: &[Link], me: AgentId) -> String {
    format!(
        "Wait cycle: {}. None of these waits can end while the others hold, so Aether \
         ended yours ({me}). Break the cycle: do what the others wait for from you \
         (send_message the answer, or finish or fail your task), or cancel the work you \
         wait on; wait again only for something that can now happen.",
        chain(links)
    )
}
