//! The record of who holds what each completed run left running. Each
//! hand-up is one store meta entry, so a daemon start reads back who held
//! what when the daemon before it stopped.

use super::{Holder, MAX_ANCESTRY};
use crate::{CommitHold, Result, Runtime, RuntimeError};
use aether_core::agent::ProcessOwner;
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
}

impl Disposition {
    fn parse(from: ProcessOwner, value: &str) -> Option<Self> {
        if value == "stopped" {
            return Some(Self::Stopped);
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

    /// Origins whose journal records are recovered by the runtime ownership sweep.
    pub fn handed_up_process_origins(
        store: &dyn Store,
    ) -> Result<std::collections::HashSet<ProcessOwner>> {
        Ok(Self::stored_dispositions(store)?
            .into_iter()
            .filter_map(|(run, disposition)| {
                matches!(disposition, Disposition::HandedTo(_)).then_some(run)
            })
            .collect())
    }

    pub(crate) fn update_dispositions(&self, changes: Vec<(ProcessOwner, Disposition)>) {
        if !changes.is_empty() {
            self.process_dispositions.lock().extend(changes);
        }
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
            self.disposition(from).is_none(),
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
        runs: impl IntoIterator<Item = ProcessOwner>,
    ) -> Result<()> {
        let mut commit = Commit::new();
        for run in runs {
            if matches!(self.disposition(run), Some(Disposition::HandedTo(_))) {
                commit.push_mutation(Disposition::Stopped.mutation(run));
            }
        }
        self.apply_keeping(hold, commit)
    }

    /// The first run from `run` along the recorded hand-ups that holds
    /// processes, or that handed nothing on. `None` when the trail does not end.
    fn trail_end(&self, mut run: ProcessOwner) -> Option<ProcessOwner> {
        for _ in 0..MAX_ANCESTRY {
            if self.holds(run) {
                return Some(run);
            }
            match self.disposition(run) {
                Some(Disposition::HandedTo(next)) => {
                    assert_ne!(next, run, "a run hands nothing to itself");
                    run = next;
                }
                Some(Disposition::Stopped) | None => return Some(run),
            }
        }
        tracing::error!(%run, "the hand-up trail exceeded {MAX_ANCESTRY} runs");
        None
    }

    /// Who holds what the ended `run` left: the run its recorded hand-ups
    /// lead to, and past the last record whoever its ancestry names.
    pub(super) fn current_holder(&self, run: ProcessOwner) -> Holder {
        let Some(end) = self.trail_end(run) else {
            return Holder::Unknown;
        };
        if self.holds(end) {
            return Holder::Live(end);
        }
        self.recorded_end_holder(end)
    }

    /// For a starting daemon: who holds what the ended `run` left, recording
    /// the hand-up a crash lost when its ancestry names a holder.
    pub(super) fn settle_holder(&self, hold: &CommitHold<'_>, run: ProcessOwner) -> Holder {
        let Some(end) = self.trail_end(run) else {
            return Holder::Unknown;
        };
        if self.holds(end) {
            return Holder::Live(end);
        }
        let holder = self.recorded_end_holder(end);
        if let Holder::Live(next) = holder
            && let Err(error) = self.remember_hand_up(hold, end, next)
        {
            self.report_problem(
                format!("process ownership for {end}"),
                format!("Could not save the ownership of {end} by {next}: {error}"),
            );
            return Holder::Unknown;
        }
        holder
    }

    fn recorded_end_holder(&self, end: ProcessOwner) -> Holder {
        if self.disposition(end) == Some(Disposition::Stopped) {
            return Holder::Nobody;
        }
        self.holder(end)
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
        if let Err(error) = self.mark_stopped(&hold, dead) {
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
                Disposition::Stopped => None,
            })
            .collect()
    }
}
