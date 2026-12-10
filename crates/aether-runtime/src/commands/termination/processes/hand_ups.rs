//! The record of who holds what each completed run left running. Each
//! hand-up is one store meta entry, so a daemon start reads back who held
//! what when the daemon before it stopped.

use super::{Holder, MAX_ANCESTRY};
use crate::{CommitHold, Result, Runtime, RuntimeError};
use aether_core::agent::{Agent, AgentStatus, ProcessOwner};
use aether_store::{Commit, Mutation, Store};
use std::collections::HashMap;

/// Prefix of the meta keys: the rest names the run that handed its processes
/// up, and the value names the run it handed them to.
pub(crate) const HAND_UP_META_PREFIX: &str = "process_hand_up/";

fn hand_up_key(from: ProcessOwner) -> String {
    format!("{HAND_UP_META_PREFIX}{from}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Disposition {
    HandedTo(ProcessOwner),
    Stopped,
    Deferred,
}

impl Disposition {
    fn parse(from: ProcessOwner, value: &str) -> Option<Self> {
        match value {
            "stopped" => return Some(Self::Stopped),
            "deferred" => return Some(Self::Deferred),
            _ => {}
        }
        let to = value.parse::<ProcessOwner>().ok()?;
        (from.agent != to.agent).then_some(Self::HandedTo(to))
    }

    pub(super) fn mutation(self, run: ProcessOwner) -> Mutation {
        let value = match self {
            Self::HandedTo(to) => {
                assert_ne!(run.agent, to.agent, "an agent hands nothing to itself");
                to.to_string()
            }
            Self::Stopped => "stopped".to_owned(),
            Self::Deferred => "deferred".to_owned(),
        };
        Mutation::SetMeta {
            key: hand_up_key(run),
            value,
        }
    }
}

pub(crate) fn disposition_change(mutation: &Mutation) -> Option<(ProcessOwner, Disposition)> {
    let Mutation::SetMeta { key, value } = mutation else {
        return None;
    };
    let run = key.strip_prefix(HAND_UP_META_PREFIX)?.parse().ok()?;
    Some((run, Disposition::parse(run, value)?))
}

impl Runtime {
    pub(crate) fn stored_dispositions(
        store: &dyn Store,
    ) -> Result<HashMap<ProcessOwner, Disposition>> {
        let stored = store.metas_with_prefix(HAND_UP_META_PREFIX)?;
        let mut dispositions = HashMap::with_capacity(stored.len());
        for (key, value) in &stored {
            let found = key
                .strip_prefix(HAND_UP_META_PREFIX)
                .and_then(|run| run.parse::<ProcessOwner>().ok())
                .and_then(|run| Some((run, Disposition::parse(run, value)?)));
            let Some((run, disposition)) = found else {
                return Err(RuntimeError::Invalid(format!(
                    "invalid process ownership record {key}"
                )));
            };
            if dispositions.insert(run, disposition).is_some() {
                return Err(RuntimeError::Invalid(format!(
                    "duplicate process ownership record for {run}"
                )));
            }
        }
        Ok(dispositions)
    }

    /// Host jobs the startup journal leaves to the runtime's ownership sweep.
    pub fn retained_background_origins(
        store: &dyn Store,
    ) -> Result<std::collections::HashSet<ProcessOwner>> {
        Ok(Self::stored_dispositions(store)?
            .into_iter()
            .filter_map(|(run, disposition)| (disposition != Disposition::Stopped).then_some(run))
            .collect())
    }

    /// Called before dispatch so a temporarily unreadable deferred owner is retried.
    pub(super) fn enqueue_deferred_reaps(&self) {
        let deferred = self.deferred_handoffs.lock().clone();
        self.awaiting_reap.lock().extend(deferred);
    }

    pub(crate) fn update_dispositions(&self, changes: Vec<(ProcessOwner, Disposition)>) {
        if changes.is_empty() {
            return;
        }
        let mut dispositions = self.process_dispositions.lock();
        let mut deferred = self.deferred_handoffs.lock();
        for (run, disposition) in changes {
            if disposition == Disposition::Deferred {
                deferred.insert(run);
            } else {
                deferred.remove(&run);
            }
            dispositions.insert(run, disposition);
        }
    }

    /// Fix descendant destinations while the ancestor still has its old lifecycle state.
    pub(crate) fn settle_deferred_descendants(
        &self,
        hold: &CommitHold<'_>,
        ancestor: aether_core::id::AgentId,
    ) -> Result<()> {
        let deferred = self.deferred_handoffs.lock().clone();
        let mut commit = Commit::new();
        for run in deferred {
            assert_eq!(self.disposition(run), Some(Disposition::Deferred));
            if run.agent == ancestor || !self.store.is_descendant(ancestor, run.agent)? {
                continue;
            }
            let disposition = match self.holder(run)? {
                Holder::Live(owner) => Disposition::HandedTo(owner),
                Holder::Nobody => Disposition::Stopped,
                Holder::Unknown => {
                    return Err(RuntimeError::Invalid(format!(
                        "cannot change agent {ancestor}'s lifecycle while ownership of {run} is unresolved"
                    )));
                }
            };
            commit.push_mutation(disposition.mutation(run));
        }
        self.apply_keeping(hold, commit)
    }

    pub(super) fn disposition(&self, owner: ProcessOwner) -> Option<Disposition> {
        self.process_dispositions.lock().get(&owner).copied()
    }

    pub(super) fn remember_hand_up(
        &self,
        hold: &CommitHold<'_>,
        from: ProcessOwner,
        to: ProcessOwner,
    ) -> Result<()> {
        assert!(
            matches!(self.disposition(from), None | Some(Disposition::Deferred)),
            "ownership was already recorded"
        );
        self.apply_keeping(
            hold,
            Commit::new().mutate(Disposition::HandedTo(to).mutation(from)),
        )
    }

    /// Keep the stop durable until recovery can no longer rediscover these runs.
    pub(super) fn mark_stopped(
        &self,
        hold: &CommitHold<'_>,
        ending: &Agent,
        runs: impl IntoIterator<Item = ProcessOwner>,
    ) -> Result<()> {
        let mut commit = Commit::new();
        if matches!(ending.status, AgentStatus::Completed { .. })
            && self.disposition(ending.process_owner()).is_none()
        {
            commit.push_mutation(Disposition::Stopped.mutation(ending.process_owner()));
        }
        for run in runs {
            if matches!(self.disposition(run), Some(Disposition::HandedTo(_))) {
                commit.push_mutation(Disposition::Stopped.mutation(run));
            }
        }
        self.apply_keeping(hold, commit)
    }

    /// Trace durable hand-offs. During a reap the source is pending but is
    /// looking for its destination, so skip the liveness check on that source.
    fn trace_holder(
        &self,
        mut run: ProcessOwner,
        include_source: bool,
    ) -> Result<(ProcessOwner, Holder)> {
        for depth in 0..MAX_ANCESTRY {
            if (include_source || depth > 0) && self.holds(run)? {
                return Ok((run, Holder::Live(run)));
            }
            match self.disposition(run) {
                Some(Disposition::HandedTo(next)) => {
                    assert_ne!(next, run, "a run hands nothing to itself");
                    run = next;
                }
                Some(Disposition::Stopped) => return Ok((run, Holder::Nobody)),
                Some(Disposition::Deferred) | None => return Ok((run, self.holder(run)?)),
            }
        }
        Err(RuntimeError::Invalid(format!(
            "hand-up trail from {run} exceeds {MAX_ANCESTRY} runs"
        )))
    }

    pub(super) fn current_holder(&self, run: ProcessOwner) -> Holder {
        match self.trace_holder(run, true) {
            Ok((_, holder)) => holder,
            Err(error) => {
                tracing::warn!(%run, %error, "cannot read the process holder");
                Holder::Unknown
            }
        }
    }

    pub(super) fn resolve_holder(
        &self,
        hold: &CommitHold<'_>,
        run: ProcessOwner,
        include_source: bool,
    ) -> Result<Holder> {
        let (source, holder) = self.trace_holder(run, include_source)?;
        match holder {
            Holder::Live(next) if next != source => self.remember_hand_up(hold, source, next)?,
            Holder::Nobody if self.disposition(source) == Some(Disposition::Deferred) => {
                self.apply_keeping(
                    hold,
                    Commit::new().mutate(Disposition::Stopped.mutation(source)),
                )?;
            }
            _ => {}
        }
        Ok(holder)
    }

    pub(super) fn settle_holder(&self, hold: &CommitHold<'_>, run: ProcessOwner) -> Holder {
        match self.resolve_holder(hold, run, true) {
            Ok(holder) => holder,
            Err(error) => {
                self.report_problem(format!("process ownership for {run}"), error.to_string());
                Holder::Unknown
            }
        }
    }

    pub(super) fn mark_dead_hand_ups(&self) {
        let hold = self.hold();
        let recorded: Vec<_> = self
            .process_dispositions
            .lock()
            .iter()
            .filter_map(|(run, disposition)| {
                matches!(disposition, Disposition::HandedTo(_)).then_some(*run)
            })
            .collect();
        let dead: Vec<_> = recorded
            .iter()
            .copied()
            .filter(|run| self.current_holder(*run) == Holder::Nobody)
            .collect();
        assert!(dead.len() <= recorded.len(), "only recorded hand-ups die");
        let mut commit = Commit::new();
        for run in dead {
            commit.push_mutation(Disposition::Stopped.mutation(run));
        }
        if let Err(error) = self.apply_keeping(&hold, commit) {
            self.report_problem("process ownership".into(), error.to_string());
        }
    }

    #[cfg(test)]
    pub(super) fn recorded_hand_ups(&self) -> HashMap<ProcessOwner, ProcessOwner> {
        self.process_dispositions
            .lock()
            .iter()
            .filter_map(|(run, disposition)| match disposition {
                Disposition::HandedTo(to) => Some((*run, *to)),
                Disposition::Stopped | Disposition::Deferred => None,
            })
            .collect()
    }
}
