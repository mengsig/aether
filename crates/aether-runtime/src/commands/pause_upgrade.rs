//! The one-time upgrade of finished agents' pause stamps. Before 1.5.4 a
//! subtree pause or resume moved only live agents, so one that ran after an
//! agent ended passed it by; the events it left still say what it did.

use std::collections::HashMap;

use aether_core::agent::Agent;
use aether_core::event::{Event, EventKind};
use aether_core::id::AgentId;
use aether_store::{AgentFilter, Commit, EventFilter, Mutation};

use crate::{Result, Runtime};

/// Holds [`UPGRADED`] once finished agents' stamps follow the 1.5.4 rule.
pub(crate) const FINISHED_STAMPS_META: &str = "runtime.finished_pause_stamps";
pub(crate) const UPGRADED: &str = "1";
const PAGE: usize = 1000;

impl Runtime {
    /// Brings each completed or failed agent's pause stamp up to the subtree
    /// pauses and resumes that passed it by after it ended, once per database
    /// and before any wake reads it. Returns the agents it restamped.
    pub(crate) fn upgrade_finished_stamps(&self) -> Result<Vec<AgentId>> {
        let hold = self.hold();
        if self.store.meta(FINISHED_STAMPS_META)?.as_deref() == Some(UPGRADED) {
            return Ok(Vec::new());
        }
        let agents = self.store.agents(&AgentFilter::default())?;
        let events = pause_events(self)?;
        let log = PauseLog::new(&agents, &events);
        let mut commit = Commit::new();
        let mut restamped = Vec::new();
        for agent in agents.iter().filter(|a| super::reopen::ended_quietly(a)) {
            let Some(via) = log.stamp_after_end(agent) else {
                continue;
            };
            if via == agent.paused_via {
                continue;
            }
            let mut row = agent.clone();
            row.paused = via.is_some();
            row.paused_via = via;
            // `updated_at` stays: it may date the end the resume window reads.
            commit.push_mutation(Mutation::UpsertAgent(row));
            restamped.push(agent.id);
        }
        commit.push_mutation(Mutation::SetMeta {
            key: FINISHED_STAMPS_META.into(),
            value: UPGRADED.into(),
        });
        self.apply_held(hold, commit)?;
        if !restamped.is_empty() {
            tracing::info!(
                agents = restamped.len(),
                "brought finished agents' pause stamps up to date"
            );
        }
        Ok(restamped)
    }
}

/// Every `agent.paused` and `agent.resumed` event, oldest first.
fn pause_events(runtime: &Runtime) -> Result<Vec<Event>> {
    let filter = EventFilter {
        types: vec!["agent.paused".into(), "agent.resumed".into()],
        ..EventFilter::default()
    };
    let mut events: Vec<Event> = Vec::new();
    loop {
        let after = events.last().map_or(0, |e| e.seq);
        let page = runtime.store.events(after, PAGE, &filter)?;
        assert!(
            page.first().is_none_or(|e| e.seq > after),
            "an event page starts past the last one read"
        );
        let more = page.len() == PAGE;
        events.extend(page);
        if !more {
            return Ok(events);
        }
    }
}

/// The pause log, indexed to ask which subtree command over an agent ran
/// last after it ended.
struct PauseLog<'a> {
    agents: HashMap<AgentId, &'a Agent>,
    /// The events a subtree command left below its root, by that root.
    reached: HashMap<AgentId, Vec<&'a Event>>,
    /// The events on each agent itself, oldest first.
    own: HashMap<AgentId, Vec<&'a Event>>,
}

impl<'a> PauseLog<'a> {
    fn new(agents: &'a [Agent], events: &'a [Event]) -> Self {
        debug_assert!(
            events.windows(2).all(|pair| pair[0].seq < pair[1].seq),
            "the log is read oldest first"
        );
        let mut reached: HashMap<AgentId, Vec<&Event>> = HashMap::new();
        let mut own: HashMap<AgentId, Vec<&Event>> = HashMap::new();
        for event in events {
            if let Some(root) = via(event) {
                reached.entry(root).or_default().push(event);
            }
            if let Some(agent) = event.agent_id {
                own.entry(agent).or_default().push(event);
            }
        }
        let agents = agents.iter().map(|a| (a.id, a)).collect();
        Self {
            agents,
            reached,
            own,
        }
    }

    /// The stamp the last subtree pause or resume over `agent` after it ended
    /// leaves it, or `None` when none ran and the stamp it ended with stands.
    fn stamp_after_end(&self, agent: &Agent) -> Option<Option<AgentId>> {
        assert!(
            agent.status.is_terminal(),
            "only a finished agent was passed by"
        );
        let ended = agent.status_since.unwrap_or(agent.updated_at);
        // A resume rooted at the agent itself still reached it as the root.
        let mut candidates: Vec<(&Event, Option<AgentId>)> = self
            .own_events(agent.id)
            .filter(|e| unpaused_as_root(e))
            .map(|e| (e, None))
            .collect();
        for above in self.ancestors(agent) {
            let reached = self.reached.get(&above).into_iter().flatten();
            candidates.extend(reached.map(|e| (*e, paused(e).then_some(above))));
            if let Some(event) = self.subtree_pause_as_root(above) {
                candidates.push((event, Some(above)));
            }
        }
        candidates
            .into_iter()
            // A command in the same instant as the end could only have reached
            // the agent live, leaving the stamp its row holds.
            .filter(|(event, _)| event.at >= ended)
            .max_by_key(|(event, _)| event.seq)
            .map(|(_, via)| via)
    }

    /// A subtree pause that reached no live agent below `root` left only its
    /// event on `root`, which a plain pause leaves too: it is told apart while
    /// it is `root`'s last event and `root`'s own stamp still names it.
    fn subtree_pause_as_root(&self, root: AgentId) -> Option<&'a Event> {
        let row = self.agents.get(&root)?;
        let last = *self.own.get(&root)?.last()?;
        debug_assert_eq!(last.agent_id, Some(root));
        let paused_as_root = paused(last) && via(last).is_none();
        (paused_as_root && row.paused_via == Some(root)).then_some(last)
    }

    fn own_events(&self, agent: AgentId) -> impl Iterator<Item = &'a Event> + '_ {
        self.own.get(&agent).into_iter().flatten().copied()
    }

    /// `agent`'s ancestors, nearest first, as far as their rows remain.
    fn ancestors(&self, agent: &Agent) -> Vec<AgentId> {
        let mut found = Vec::new();
        let mut next = agent.parent;
        while let Some(id) = next {
            assert!(
                found.len() < self.agents.len(),
                "agent {} has a cycle among its ancestors",
                agent.id
            );
            found.push(id);
            next = self.agents.get(&id).and_then(|a| a.parent);
        }
        found
    }
}

/// The root of the subtree command that left `event` below it.
fn via(event: &Event) -> Option<AgentId> {
    match &event.kind {
        EventKind::AgentPaused { via } | EventKind::AgentResumed { via, .. } => *via,
        _ => None,
    }
}

fn paused(event: &Event) -> bool {
    matches!(event.kind, EventKind::AgentPaused { .. })
}

/// An unpause of the agent the event is on, as the root of its resume.
fn unpaused_as_root(event: &Event) -> bool {
    matches!(
        &event.kind,
        EventKind::AgentResumed { reason, via: None } if reason == "unpaused by operator"
    )
}
