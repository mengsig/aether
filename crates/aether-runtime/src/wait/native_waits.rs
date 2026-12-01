//! The waits engines hold inside a live turn, which stored statuses do not
//! show, and the wait-cycle notices that end them.

use std::collections::{BTreeSet, HashMap};

use aether_core::agent::WaitCondition;
use aether_core::id::AgentId;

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
/// and the cycle notices recorded for exactly those registrations.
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
        self.withdraw(agent, serial);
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

    /// Every registered wait with its serial.
    pub(crate) fn current(&self) -> Vec<(AgentId, u64, NativeEntry)> {
        self.waits
            .iter()
            .map(|(agent, (serial, entry))| (*agent, *serial, entry.clone()))
            .collect()
    }

    /// Record `notice` for the wait registered as `serial`, if that wait is
    /// still the agent's and has none yet. True when recorded.
    pub(crate) fn note(&mut self, agent: AgentId, serial: u64, notice: &str) -> bool {
        let current = self.waits.get(&agent).is_some_and(|(s, _)| *s == serial);
        if !current || self.notices.get(&agent).is_some_and(|(s, _)| *s == serial) {
            return false;
        }
        self.notices.insert(agent, (serial, notice.to_owned()));
        debug_assert_eq!(self.notice(agent, serial).as_deref(), Some(notice));
        true
    }

    /// Take back a notice recorded for `serial`, so a later pass records and
    /// publishes it again.
    pub(crate) fn withdraw(&mut self, agent: AgentId, serial: u64) {
        if self.notices.get(&agent).is_some_and(|(s, _)| *s == serial) {
            self.notices.remove(&agent);
        }
        debug_assert!(self.notice(agent, serial).is_none());
    }
}
