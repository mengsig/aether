//! The waits engines hold inside a live turn, and the cycle notices ending
//! them. Memory only: a held wait ends with its turn, so none is resumed.

use std::collections::{BTreeSet, HashMap};

use aether_core::agent::WaitCondition;
use aether_core::id::{AgentId, RunId};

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
    /// A tracked job of its turn runs whose end ends this `wait_for`, so it
    /// is never stuck. A held wait outlives its jobs.
    pub jobs_running: bool,
}

/// A recorded cycle notice whose event has not committed yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unpublished {
    pub agent: AgentId,
    pub serial: u64,
    pub run: RunId,
    pub notice: String,
}

/// The native waits by serial, their cycle notices, and notice events still to
/// commit: each at most once, as one queued at a daemon stop is lost.
#[derive(Debug, Default)]
pub(crate) struct NativeWaits {
    serial: u64,
    waits: HashMap<AgentId, (u64, NativeEntry)>,
    notices: HashMap<AgentId, (u64, String)>,
    outbox: Vec<Unpublished>,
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
        self.withdraw(agent, serial);
        debug_assert!(self.waits.get(&agent).is_none_or(|(s, _)| *s != serial));
    }

    /// Record that a job whose end ends the wait registered as `serial` runs.
    pub(crate) fn job_started(&mut self, agent: AgentId, serial: u64) {
        let Some((current, entry)) = self.waits.get_mut(&agent) else {
            return;
        };
        if *current == serial {
            debug_assert_eq!(
                entry.wakes,
                Wakes::OnAnyItem,
                "only a wait_for ends on a job"
            );
            entry.jobs_running = true;
        }
    }

    /// Set the cursor after which the held wait registered as `serial` hears
    /// urgent items, as its engine loop's latest look read them.
    pub(crate) fn hears_after(&mut self, agent: AgentId, serial: u64, cursor: u64) {
        let Some((current, entry)) = self.waits.get_mut(&agent) else {
            return;
        };
        if *current != serial {
            return;
        }
        debug_assert_eq!(entry.wakes, Wakes::Urgently, "a wait_for hears every item");
        debug_assert!(!entry.jobs_running, "a held wait outlives its jobs");
        entry.inbox_cursor = cursor;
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

    /// `agent`'s registered wait with its serial, if it holds one.
    pub(crate) fn of(&self, agent: AgentId) -> Option<(u64, NativeEntry)> {
        let (serial, entry) = self.waits.get(&agent)?;
        Some((*serial, entry.clone()))
    }

    /// Every registered wait with its serial.
    pub(crate) fn current(&self) -> Vec<(AgentId, u64, NativeEntry)> {
        self.waits
            .iter()
            .map(|(agent, (serial, entry))| (*agent, *serial, entry.clone()))
            .collect()
    }

    /// Record `notice` for the wait registered as `serial`, if that wait is
    /// still the agent's and has none yet, and queue its event. True when recorded.
    pub(crate) fn note(&mut self, agent: AgentId, serial: u64, run: RunId, notice: &str) -> bool {
        let current = self.waits.get(&agent).is_some_and(|(s, _)| *s == serial);
        if !current || self.notices.get(&agent).is_some_and(|(s, _)| *s == serial) {
            return false;
        }
        self.notices.insert(agent, (serial, notice.to_owned()));
        self.outbox.push(Unpublished {
            agent,
            serial,
            run,
            notice: notice.to_owned(),
        });
        debug_assert_eq!(self.notice(agent, serial).as_deref(), Some(notice));
        true
    }

    /// Take every queued event out to commit. [`Self::requeue`] puts back the
    /// failed, so none commits twice or is dropped while the daemon runs.
    pub(crate) fn take_outbox(&mut self) -> Vec<Unpublished> {
        let taken = std::mem::take(&mut self.outbox);
        debug_assert!(self.outbox.is_empty());
        taken
    }

    pub(crate) fn requeue(&mut self, failed: Vec<Unpublished>) {
        debug_assert!(
            failed.iter().all(|f| !self.outbox.contains(f)),
            "queued once"
        );
        let mut failed = failed;
        failed.append(&mut self.outbox);
        self.outbox = failed;
    }

    /// Forget the notice recorded for `serial`; its queued event stays.
    fn withdraw(&mut self, agent: AgentId, serial: u64) {
        if self.notices.get(&agent).is_some_and(|(s, _)| *s == serial) {
            self.notices.remove(&agent);
        }
        debug_assert!(self.notice(agent, serial).is_none());
    }
}
