//! The pause history of a set of runs, read to tell which subtree pause or
//! resume last covered a finished agent. Positions are event sequence
//! numbers, which no later archive or restore moves.

use std::collections::HashMap;

use aether_core::agent::Agent;
use aether_core::event::{Event, EventKind};
use aether_core::id::AgentId;
use aether_core::time::Timestamp;

/// The event types the history needs, besides the pauses and resumes.
pub(super) const TYPES: [&str; 6] = [
    "agent.created",
    "agent.completed",
    "agent.failed",
    "agent.cancelled",
    "agent.paused",
    "agent.resumed",
];

/// The last subtree pause or resume rooted at one agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Command {
    seq: u64,
    at: Timestamp,
    root: AgentId,
    pause: bool,
    /// The history cannot tell it from a plain pause of the root: it is
    /// taken as a subtree pause, so what it may have held stays held.
    pub(super) doubtful: bool,
}

impl Command {
    /// The pause it leaves on every agent below its root.
    pub(super) fn via(&self) -> Option<AgentId> {
        self.pause.then_some(self.root)
    }
}

pub(super) struct PauseLog<'a> {
    agents: HashMap<AgentId, &'a Agent>,
    children: HashMap<AgentId, Vec<AgentId>>,
    created: HashMap<AgentId, u64>,
    /// Each agent's own pauses and resumes, oldest first.
    stamps: HashMap<AgentId, Vec<&'a Event>>,
    /// Each agent's ends, and the wakes that undid them, oldest first.
    lives: HashMap<AgentId, Vec<&'a Event>>,
    /// The events a subtree command left below its root, by that root.
    reached: HashMap<AgentId, Vec<&'a Event>>,
    commands: HashMap<AgentId, Command>,
}

impl<'a> PauseLog<'a> {
    pub(super) fn new(agents: &'a [Agent], events: &'a [Event]) -> Self {
        assert!(
            events.windows(2).all(|pair| pair[0].seq < pair[1].seq),
            "the history is read oldest first"
        );
        let mut log = Self {
            agents: agents.iter().map(|a| (a.id, a)).collect(),
            children: HashMap::new(),
            created: HashMap::new(),
            stamps: HashMap::new(),
            lives: HashMap::new(),
            reached: HashMap::new(),
            commands: HashMap::new(),
        };
        for agent in agents {
            if let Some(parent) = agent.parent {
                log.children.entry(parent).or_default().push(agent.id);
            }
        }
        for event in events {
            log.index(event);
        }
        log.commands = log.last_commands();
        log
    }

    fn index(&mut self, event: &'a Event) {
        let Some(agent) = event.agent_id else {
            return;
        };
        match &event.kind {
            EventKind::AgentCreated { .. } => {
                self.created.insert(agent, event.seq);
            }
            EventKind::AgentCompleted { .. }
            | EventKind::AgentFailed { .. }
            | EventKind::AgentCancelled { .. } => self.lives.entry(agent).or_default().push(event),
            EventKind::AgentResumed { reason, .. } if reason.starts_with("woken by ") => {
                self.lives.entry(agent).or_default().push(event);
                self.stamps.entry(agent).or_default().push(event);
            }
            EventKind::AgentPaused { via } | EventKind::AgentResumed { via, .. } => {
                if let Some(root) = via {
                    self.reached.entry(*root).or_default().push(event);
                }
                self.stamps.entry(agent).or_default().push(event);
            }
            _ => {}
        }
    }

    /// The last subtree pause or resume over `agent` since it last changed
    /// its own stamp, or `None` when its row already holds the pause over it.
    pub(super) fn command_over(&self, agent: &Agent) -> Option<Command> {
        debug_assert!(
            agent.status.is_terminal(),
            "only a finished agent was passed by"
        );
        let own = self.stamps.get(&agent.id).and_then(|s| s.last());
        let created = self.created.get(&agent.id).copied();
        let floor = own.map_or(0, |e| e.seq).max(created.unwrap_or(0));
        ancestors(&self.agents, agent)
            .into_iter()
            .filter_map(|above| self.commands.get(&above))
            .filter(|command| command.seq > floor)
            // With no creation event, only commands after its row was made.
            .filter(|command| created.is_some() || command.at >= agent.created_at)
            .max_by_key(|command| command.seq)
            .copied()
    }
}

impl PauseLog<'_> {
    fn last_commands(&self) -> HashMap<AgentId, Command> {
        let mut commands = HashMap::new();
        for &root in self.agents.keys() {
            let reached = self.reached.get(&root).and_then(|events| events.last());
            let below = reached.map(|event| Command {
                seq: event.seq,
                at: event.at,
                root,
                pause: matches!(event.kind, EventKind::AgentPaused { .. }),
                doubtful: false,
            });
            let latest = below
                .into_iter()
                .chain(self.own_command(root))
                .max_by_key(|c| c.seq);
            if let Some(command) = latest {
                commands.insert(root, command);
            }
        }
        commands
    }

    /// The newest of the root's own pauses and resumes that was a subtree
    /// command, whether or not it moved anything below.
    fn own_command(&self, root: AgentId) -> Option<Command> {
        let stamps = self.stamps.get(&root)?;
        let newest = stamps.last().map(|e| e.seq);
        stamps.iter().rev().find_map(|event| {
            let pause = match &event.kind {
                EventKind::AgentPaused { via: None } => true,
                EventKind::AgentResumed { reason, via: None } if operator_resume(reason) => false,
                _ => return None,
            };
            let command = |doubtful| Command {
                seq: event.seq,
                at: event.at,
                root,
                pause,
                doubtful,
            };
            if self.accompanied(root, event.seq) {
                return Some(command(false));
            }
            if !pause {
                // Only a subtree resume takes a finished root.
                return (!self.live_at(root, event)).then(|| command(false));
            }
            if newest == Some(event.seq) {
                let row = self.agents.get(&root)?;
                return (row.paused_via == Some(root)).then(|| command(false));
            }
            self.held_nothing(root, event).then(|| command(true))
        })
    }

    /// A subtree command that moved an agent below its root left an event
    /// next to the root's own, in the same commit.
    fn accompanied(&self, root: AgentId, seq: u64) -> bool {
        let Some(reached) = self.reached.get(&root) else {
            return false;
        };
        [seq.saturating_sub(1), seq + 1]
            .iter()
            .any(|near| reached.binary_search_by_key(near, |e| e.seq).is_ok())
    }

    /// No live agent below `root` that a subtree pause would have moved:
    /// the root's pause may have been one, and holds below it.
    fn held_nothing(&self, root: AgentId, event: &Event) -> bool {
        let mut pending = self.children.get(&root).cloned().unwrap_or_default();
        let mut visited = 0;
        while let Some(id) = pending.pop() {
            visited += 1;
            assert!(
                visited <= self.agents.len(),
                "agent {root} has a cycle below it"
            );
            if self.live_at(id, event) && !self.paused_via_at(id, root, event.seq) {
                return false;
            }
            pending.extend(self.children.get(&id).into_iter().flatten());
        }
        true
    }

    fn live_at(&self, agent: AgentId, event: &Event) -> bool {
        let Some(row) = self.agents.get(&agent) else {
            return false;
        };
        let born = match self.created.get(&agent) {
            Some(&seq) => seq < event.seq,
            None => row.created_at <= event.at,
        };
        if !born {
            return false;
        }
        let Some(lives) = self.lives.get(&agent) else {
            // No end in the history: the row's own end time is all there is.
            let ended = row.status_since.unwrap_or(row.updated_at);
            return !(row.status.is_terminal() && ended <= event.at);
        };
        let before = lives.iter().rev().find(|e| e.seq < event.seq);
        before.is_none_or(|e| matches!(e.kind, EventKind::AgentResumed { .. }))
    }

    fn paused_via_at(&self, agent: AgentId, root: AgentId, seq: u64) -> bool {
        let stamps = self.stamps.get(&agent).into_iter().flatten();
        let last = stamps.take_while(|e| e.seq < seq).last();
        last.is_some_and(|e| matches!(e.kind, EventKind::AgentPaused { via: Some(v) } if v == root))
    }
}

/// An operator's resume: an unpause, or a lifted exhaustion block.
fn operator_resume(reason: &str) -> bool {
    reason == "unpaused by operator" || reason == "resumed by operator"
}

/// `agent`'s ancestors, nearest first, ending at the first with no row.
pub(super) fn ancestors(agents: &HashMap<AgentId, &Agent>, agent: &Agent) -> Vec<AgentId> {
    let mut found = Vec::new();
    let mut next = agent.parent;
    while let Some(id) = next {
        assert!(
            found.len() <= agents.len(),
            "agent {} has a cycle among its ancestors",
            agent.id
        );
        found.push(id);
        next = agents.get(&id).and_then(|a| a.parent);
    }
    found
}
