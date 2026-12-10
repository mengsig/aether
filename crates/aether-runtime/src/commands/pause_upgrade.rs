//! The upgrade of finished agents' pause stamps. Before 1.5.4 a subtree pause
//! or resume moved only live agents, so one that ran after an agent ended
//! passed it by; the events it left still say what it did.

use std::collections::{BTreeSet, HashMap, HashSet};

use aether_core::agent::Agent;
use aether_core::event::Event;
use aether_core::id::{AgentId, RunId};
use aether_store::{AgentFilter, Commit, EventFilter, Mutation};

use super::pause_history::{PauseLog, TYPES, ancestors};
use crate::{Result, Runtime, RuntimeError};

/// Holds [`UPGRADED`] once every finished agent's stamp follows the 1.5.4
/// rule, or [`PENDING`] and the agents still waiting on unreadable rows.
pub(crate) const FINISHED_STAMPS_META: &str = "runtime.finished_pause_stamps";
pub(crate) const UPGRADED: &str = "1";
const PENDING: &str = "pending:";
const PAGE: usize = 1000;

enum Progress {
    NotRun,
    Pending(BTreeSet<AgentId>),
    Done,
}

impl Runtime {
    /// Brings each completed or failed agent's pause stamp up to the subtree
    /// pauses and resumes that passed it by, before any wake reads it. An
    /// agent whose row or ancestry is unreadable waits for a later start.
    pub(crate) fn upgrade_finished_stamps(&self) -> Result<Vec<AgentId>> {
        let hold = self.hold();
        let waiting = match self.stamp_progress()? {
            Progress::Done => return Ok(Vec::new()),
            Progress::NotRun => None,
            Progress::Pending(ids) => Some(ids),
        };
        let agents = self.store.agents(&AgentFilter::default())?;
        let index: HashMap<AgentId, &Agent> = agents.iter().map(|a| (a.id, a)).collect();
        let mut unresolved = self.unreadable_agents(&index, waiting.as_ref())?;
        let mut targets = Vec::new();
        for agent in agents.iter().filter(|a| super::reopen::ended_quietly(a)) {
            if waiting.as_ref().is_some_and(|ids| !ids.contains(&agent.id)) {
                continue;
            }
            let above = ancestors(&index, agent);
            if above.last().is_none_or(|top| index.contains_key(top)) {
                targets.push(agent);
            } else {
                // Commands over the ancestors past the missing row are unknown.
                unresolved.insert(agent.id);
            }
        }
        let events = run_events(self, family_runs(&index, &targets))?;
        let log = PauseLog::new(&agents, &events);
        let mut commit = Commit::new();
        let restamped = restamp(&log, &targets, &mut commit);
        commit.push_mutation(Mutation::SetMeta {
            key: FINISHED_STAMPS_META.into(),
            value: progress_value(&unresolved),
        });
        self.apply_held(hold, commit)?;
        if !restamped.is_empty() || !unresolved.is_empty() {
            tracing::info!(
                restamped = restamped.len(),
                waiting = unresolved.len(),
                "brought finished agents' pause stamps up to date"
            );
        }
        Ok(restamped)
    }

    /// Refuses to reopen an agent whose pause stamp the upgrade has not yet
    /// brought up to date: a stale one could let it run outside a pause.
    pub(crate) fn refuse_stale_stamp(&self, agent: &Agent) -> Result<()> {
        let id = agent.id;
        match self.stamp_progress()? {
            Progress::Done => Ok(()),
            Progress::Pending(ids) if !ids.contains(&id) => Ok(()),
            Progress::Pending(_) => Err(RuntimeError::Invalid(format!(
                "agent {id} is not woken: its pause stamp waits on agent records in quarantine; repair them (`aether doctor`), then restart the daemon"
            ))),
            Progress::NotRun => Err(RuntimeError::Invalid(format!(
                "agent {id} is not woken: startup has not yet brought finished agents' pause stamps up to date; see `aether doctor`, then restart the daemon"
            ))),
        }
    }

    fn stamp_progress(&self) -> Result<Progress> {
        let value = self.store.meta(FINISHED_STAMPS_META)?;
        let Some(value) = value.filter(|v| !v.is_empty()) else {
            return Ok(Progress::NotRun);
        };
        if value == UPGRADED {
            return Ok(Progress::Done);
        }
        let ids = value.strip_prefix(PENDING).ok_or_else(|| {
            RuntimeError::Invalid(format!("{FINISHED_STAMPS_META} holds {value:?}"))
        })?;
        let parsed = ids.split(',').map(str::parse::<AgentId>);
        let ids = parsed.collect::<std::result::Result<BTreeSet<_>, _>>();
        let ids = ids.map_err(|e| RuntimeError::Invalid(format!("{FINISHED_STAMPS_META}: {e}")))?;
        assert!(!ids.is_empty(), "a pending upgrade names who it waits for");
        Ok(Progress::Pending(ids))
    }

    /// The agents in quarantine the agent list leaves out, so the upgrade
    /// cannot yet read them; once `waiting`, only those still left out.
    fn unreadable_agents(
        &self,
        index: &HashMap<AgentId, &Agent>,
        waiting: Option<&BTreeSet<AgentId>>,
    ) -> Result<BTreeSet<AgentId>> {
        let quarantined = self.store.quarantines()?.into_iter();
        let ids = quarantined
            .filter(|q| q.table == "agents")
            .filter_map(|q| q.id.parse::<AgentId>().ok());
        Ok(ids
            .filter(|id| !index.contains_key(id))
            .filter(|id| waiting.is_none_or(|ids| ids.contains(id)))
            .collect())
    }
}

/// Sets each target's stamp to the last subtree command over it since it
/// last changed its own, and returns the agents restamped.
fn restamp(log: &PauseLog<'_>, targets: &[&Agent], commit: &mut Commit) -> Vec<AgentId> {
    let mut restamped = Vec::new();
    for &agent in targets {
        debug_assert!(super::reopen::ended_quietly(agent));
        let Some(command) = log.command_over(agent) else {
            continue;
        };
        let via = command.via();
        if command.doubtful {
            tracing::warn!(
                agent = %agent.id,
                "a pause above this finished agent may have been plain or subtree; it is held when woken until resumed"
            );
        }
        if agent.paused == via.is_some() && agent.paused_via == via {
            continue;
        }
        let mut row = agent.clone();
        row.paused = via.is_some();
        row.paused_via = via;
        // `updated_at` stays: it may date the end the resume window reads.
        commit.push_mutation(Mutation::UpsertAgent(row));
        restamped.push(agent.id);
    }
    restamped
}

fn progress_value(unresolved: &BTreeSet<AgentId>) -> String {
    if unresolved.is_empty() {
        return UPGRADED.into();
    }
    let ids: Vec<String> = unresolved.iter().map(AgentId::to_string).collect();
    format!("{PENDING}{}", ids.join(","))
}

/// The runs of every agent in a target's tree: a child may name a run of
/// its own, and the commands over a target are read across its tree.
fn family_runs(index: &HashMap<AgentId, &Agent>, targets: &[&Agent]) -> BTreeSet<RunId> {
    let top = |agent: &Agent| ancestors(index, agent).last().copied().unwrap_or(agent.id);
    let tops: HashSet<AgentId> = targets.iter().map(|a| top(a)).collect();
    let family = index.values().filter(|a| tops.contains(&top(a)));
    family.map(|a| a.run).collect()
}

/// The pause history of the given runs, oldest first. Each run is read on
/// its own: a run whose history expired has no agents left to upgrade.
fn run_events(runtime: &Runtime, runs: BTreeSet<RunId>) -> Result<Vec<Event>> {
    let mut events: Vec<Event> = Vec::new();
    for run in runs {
        let filter = EventFilter {
            run: Some(run),
            types: TYPES.iter().map(|t| (*t).to_owned()).collect(),
            ..EventFilter::default()
        };
        let mut after = 0;
        loop {
            let page = runtime.store.events(after, PAGE, &filter)?;
            assert!(
                page.first().is_none_or(|e| e.seq > after),
                "an event page starts past the last one read"
            );
            let more = page.len() == PAGE;
            after = page.last().map_or(after, |e| e.seq);
            events.extend(page);
            if !more {
                break;
            }
        }
    }
    events.sort_unstable_by_key(|e| e.seq);
    Ok(events)
}
