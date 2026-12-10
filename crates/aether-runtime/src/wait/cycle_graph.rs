//! Which waits cannot end, judged over every wait at once, and the cycles
//! among them. Pure: the reads that feed it are [`super::cycles`]'.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use aether_core::agent::WaitCondition;
use aether_core::id::{AgentId, TaskId};
use aether_core::time::Timestamp;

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
    /// When the wait was read: a deadline before it has passed.
    pub now: Timestamp,
}

/// A stuck agent a wait holds on, and the awaited task of its that holds
/// it; `None` for a message it has not sent.
type Hold = (AgentId, Option<TaskId>);

impl Node {
    /// The agents this wait may need to act first: those holding it were every
    /// other agent it names stuck. A part met anyway names nobody.
    pub(super) fn partners(&self) -> BTreeSet<AgentId> {
        let mut named: BTreeSet<AgentId> = self.owned.keys().copied().collect();
        named.extend(self.condition.message_senders());
        named.remove(&self.id);
        let holds = self.held_by(&self.condition, &named).unwrap_or_default();
        let out: BTreeSet<AgentId> = holds.into_iter().map(|(on, _)| on).collect();
        debug_assert!(out.is_subset(&named), "a partner is named by the wait");
        debug_assert!(
            out.iter()
                .all(|on| !self.heard.contains(on) || self.owned.contains_key(on)),
            "a sender already heard holds only through a task"
        );
        out
    }

    /// Whether the wait could end with every agent outside `stuck` acting.
    fn can_end(&self, stuck: &BTreeSet<AgentId>) -> bool {
        self.held_by(&self.condition, stuck).is_none()
    }

    /// The stuck agents holding `condition`, `None` when it can still end. A
    /// deadline to come is a timeout a cycle ends early, but a gate under `All`.
    fn held_by(
        &self,
        condition: &WaitCondition,
        stuck: &BTreeSet<AgentId>,
    ) -> Option<BTreeSet<Hold>> {
        let held = |agent: &AgentId| *agent != self.id && stuck.contains(agent);
        match condition {
            WaitCondition::Task { id } => self
                .owned
                .iter()
                .find(|(owner, tasks)| held(owner) && tasks.contains(id))
                .map(|(owner, _)| BTreeSet::from([(*owner, Some(*id))])),
            WaitCondition::MessageFrom { agent } => (held(agent) && !self.heard.contains(agent))
                .then(|| BTreeSet::from([(*agent, None)])),
            WaitCondition::Deadline { at } => (*at > self.now).then(BTreeSet::new),
            WaitCondition::Any { of } => self.held_unless(1, of, stuck, false),
            WaitCondition::All { of } => self.held_unless(of.len(), of, stuck, true),
            WaitCondition::AtLeast { n, of } => self.held_unless(*n, of, stuck, false),
            WaitCondition::Inbox | WaitCondition::Approval { .. } => None,
        }
    }

    /// `None` when at least `n` of `of` can still end, else what holds the
    /// parts that cannot. A deadline to come only delays a part of `gates`.
    fn held_unless(
        &self,
        n: usize,
        of: &[WaitCondition],
        stuck: &BTreeSet<AgentId>,
        gates: bool,
    ) -> Option<BTreeSet<Hold>> {
        let mut able = 0;
        let mut holds = BTreeSet::new();
        for part in of {
            let gate = gates && matches!(part, WaitCondition::Deadline { .. });
            match if gate {
                None
            } else {
                self.held_by(part, stuck)
            } {
                None => able += 1,
                Some(by) => holds.extend(by),
            }
        }
        debug_assert!(able <= of.len());
        debug_assert!(
            holds
                .iter()
                .all(|(on, _)| *on != self.id && stuck.contains(on))
        );
        (able < n).then_some(holds)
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

/// The waits that cannot end, judged over the whole set: each needs one of the
/// set to act first. A wait is checked again only when one it names is freed.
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

/// The edges between stuck waits: from each to the stuck agents that hold
/// it, never to one named only by a part that can still end.
pub(super) fn links(nodes: &[Node], stuck: &BTreeSet<AgentId>) -> Edges {
    let mut edges = BTreeMap::new();
    for node in nodes.iter().filter(|node| stuck.contains(&node.id)) {
        let holds = node.held_by(&node.condition, stuck);
        debug_assert!(holds.is_some(), "a stuck wait is held: {node:?}");
        let out: Vec<Link> = holds
            .unwrap_or_default()
            .into_iter()
            .map(|(on, task)| Link {
                waiter: node.id,
                on,
                task,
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

/// The rings among stuck waits: each strongly connected set of two or more.
/// A link lies on some cycle exactly when both its ends share a ring.
fn rings(edges: &Edges) -> Vec<BTreeSet<AgentId>> {
    let mut reversed: BTreeMap<AgentId, Vec<AgentId>> = BTreeMap::new();
    for link in edges.values().flatten() {
        reversed.entry(link.on).or_default().push(link.waiter);
    }
    let mut placed = BTreeSet::new();
    let mut rings = Vec::new();
    // Kosaraju: walking back from each latest-finished agent finds its ring.
    for root in finish_order(edges).into_iter().rev() {
        if !placed.insert(root) {
            continue;
        }
        let mut ring = BTreeSet::from([root]);
        let mut stack = vec![root];
        while let Some(at) = stack.pop() {
            for &from in reversed.get(&at).into_iter().flatten() {
                debug_assert!(edges.contains_key(&from), "a link's waiter is stuck");
                if placed.insert(from) {
                    ring.insert(from);
                    stack.push(from);
                }
            }
        }
        if ring.len() > 1 {
            rings.push(ring);
        }
    }
    debug_assert_eq!(placed.len(), edges.len(), "every stuck wait is placed once");
    rings
}

/// Every agent of `edges` in the order a depth-first walk finishes it.
fn finish_order(edges: &Edges) -> Vec<AgentId> {
    let mut seen = BTreeSet::new();
    let mut order = Vec::with_capacity(edges.len());
    for (&root, links) in edges {
        if !seen.insert(root) {
            continue;
        }
        let mut stack = vec![(root, links.iter())];
        while let Some((at, next)) = stack.last_mut() {
            let (at, step) = (*at, next.next().map(|link| link.on));
            match step {
                Some(on) if seen.insert(on) => {
                    debug_assert!(edges.contains_key(&on), "a link ends at a stuck wait");
                    stack.push((on, edges.get(&on).map(|l| l.iter()).unwrap_or_default()));
                }
                Some(_) => {}
                None => {
                    order.push(at);
                    stack.pop();
                }
            }
        }
    }
    debug_assert_eq!(order.len(), seen.len(), "each agent finishes once");
    order
}

/// The links of `edges` inside `ring`, those of `first` first.
fn ring_links(edges: &Edges, ring: &BTreeSet<AgentId>, first: AgentId) -> Vec<Link> {
    debug_assert!(ring.contains(&first));
    let mut links: Vec<Link> = ring
        .iter()
        .flat_map(|id| edges.get(id).into_iter().flatten())
        .filter(|link| ring.contains(&link.on))
        .cloned()
        .collect();
    links.sort_by_key(|link| link.waiter != first);
    debug_assert!(
        links.len() >= ring.len(),
        "each member of a ring waits on it"
    );
    links
}

/// The notice for every waiter a ring wakes, naming every link inside it, so
/// a wait on several stuck agents hears of every cycle through them.
pub(super) fn notices(edges: &Edges) -> HashMap<AgentId, String> {
    let mut out = HashMap::new();
    for ring in rings(edges) {
        for waiter in woken(edges, &ring) {
            let links = ring_links(edges, &ring, waiter);
            out.insert(waiter, cycle_notice(&links, waiter));
        }
    }
    debug_assert!(out.keys().all(|id| edges.contains_key(id)));
    out
}

/// Who a ring wakes: its task waiters and those on a cycle of message waits
/// alone. Any other message wait stays, since its sender now hears of it.
fn woken(edges: &Edges, ring: &BTreeSet<AgentId>) -> BTreeSet<AgentId> {
    let inside = |link: &&Link| ring.contains(&link.on);
    let mut woken = BTreeSet::new();
    let mut messages = Edges::new();
    for id in ring {
        let links = edges.get(id).into_iter().flatten().filter(inside);
        let (on_tasks, on_messages): (Vec<&Link>, Vec<&Link>) =
            links.partition(|link| link.task.is_some());
        if !on_tasks.is_empty() {
            woken.insert(*id);
        }
        messages.insert(*id, on_messages.into_iter().cloned().collect());
    }
    woken.extend(rings(&messages).into_iter().flatten());
    debug_assert!(!woken.is_empty(), "every ring wakes someone");
    debug_assert!(woken.is_subset(ring));
    woken
}

/// The refusal for `caller`'s wait when it closes a cycle through one of the
/// agents `below` it, naming every link of its ring; `None` when it closes none.
pub(super) fn refusal(caller: AgentId, below: &BTreeSet<AgentId>, edges: &Edges) -> Option<String> {
    let ring = rings(edges)
        .into_iter()
        .find(|ring| ring.contains(&caller))?;
    let mut asked = Vec::new();
    for link in edges.get(&caller)?.iter() {
        let on = link.on.to_string();
        if below.contains(&link.on) && ring.contains(&link.on) && !asked.contains(&on) {
            asked.push(on);
        }
    }
    if asked.is_empty() {
        return None;
    }
    let links = ring_links(edges, &ring, caller);
    debug_assert_eq!(links[0].waiter, caller, "the chain starts at the caller");
    let waits = if asked.len() == 1 { "waits" } else { "wait" };
    Some(format!(
        "This wait would never end: {}. Do first what {} {waits} for from you \
         (send_message the answer, or cancel the work you wait on); then wait for something \
         that can happen.",
        chain(&links),
        asked.join(", ")
    ))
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
