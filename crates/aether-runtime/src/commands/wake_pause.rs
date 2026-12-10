//! The subtree pause a reopened agent comes back under. This daemon keeps the
//! stamps of completed and failed agents under subtree pauses and resumes; an
//! older one moved only live agents, so an agent it ended is read against
//! current state instead. Nothing here reads the event history.

use std::collections::HashSet;

use aether_core::agent::Agent;
use aether_core::id::AgentId;
use aether_core::time::Timestamp;
use aether_store::Mutation;

use crate::{Result, Runtime, RuntimeError};

/// When a daemon that keeps finished agents' stamps first started on this
/// store: an agent that ended before then ended under an older daemon.
pub(crate) const STAMPS_KEPT_SINCE_META: &str = "runtime.pause_stamps_kept_since";

impl Runtime {
    /// What the first start on a store records, before any agent can end
    /// under it; `None` once a start has recorded it.
    pub(crate) fn stamps_kept_mark(&self, at: Timestamp) -> Result<Option<Mutation>> {
        if self.stamps_kept_since()?.is_some() {
            return Ok(None);
        }
        let value = at.to_rfc3339();
        debug_assert!(chrono::DateTime::parse_from_rfc3339(&value).is_ok());
        Ok(Some(Mutation::SetMeta {
            key: STAMPS_KEPT_SINCE_META.into(),
            value,
        }))
    }

    /// The subtree pause `agent`, ended and about to be reopened, comes back
    /// under; a plain pause lapses with the end.
    pub(crate) fn pause_on_wake(&self, agent: &Agent) -> Result<Option<AgentId>> {
        assert!(
            super::reopen::ended_quietly(agent),
            "only a completed or failed agent is reopened"
        );
        let held = if self.stamp_kept(agent)? {
            agent.paused_via
        } else {
            self.legacy_pause(agent)?
        };
        debug_assert!(
            held != Some(agent.id) || agent.paused_via == held,
            "an agent holds its own subtree only by its kept stamp"
        );
        Ok(held)
    }

    fn stamps_kept_since(&self) -> Result<Option<Timestamp>> {
        let Some(raw) = self
            .store
            .meta(STAMPS_KEPT_SINCE_META)?
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };
        let since = chrono::DateTime::parse_from_rfc3339(&raw).map_err(|error| {
            RuntimeError::Internal(format!("{STAMPS_KEPT_SINCE_META} holds {raw:?}: {error}"))
        })?;
        Ok(Some(since.with_timezone(&chrono::Utc)))
    }

    /// Whether this daemon kept `agent`'s stamp since it ended. An end of
    /// unknown date, or with no mark yet, counts as an older daemon's.
    fn stamp_kept(&self, agent: &Agent) -> Result<bool> {
        let Some(since) = self.stamps_kept_since()? else {
            return Ok(false);
        };
        Ok(agent.status_since.is_some_and(|ended| ended >= since))
    }

    /// An older daemon's stamp is never trusted alone. The nearest ancestor
    /// whose subtree pause covers the agent now holds it; else the ancestor
    /// its stamp names, while that one is still paused; else nothing does.
    fn legacy_pause(&self, agent: &Agent) -> Result<Option<AgentId>> {
        let named = agent.paused_via.filter(|via| *via != agent.id);
        let mut named_paused = false;
        let mut seen = HashSet::from([agent.id]);
        let mut cursor = agent.parent;
        while let Some(id) = cursor {
            assert!(seen.insert(id), "agent {id} is its own ancestor");
            let ancestor = self
                .store
                .agent(id)?
                .ok_or_else(|| RuntimeError::NotFound(id.to_string()))?;
            if let Some(root) = covering_pause(&ancestor) {
                debug_assert_ne!(root, agent.id, "a pause above it is rooted above it");
                return Ok(Some(root));
            }
            named_paused |= named == Some(id) && ancestor.paused;
            cursor = ancestor.parent;
        }
        let held = named.filter(|_| named_paused);
        debug_assert!(held.is_none_or(|via| seen.contains(&via)));
        Ok(held)
    }
}

/// The subtree pause `ancestor` holds over everything beneath it: a live
/// one's stamp, or the record an ended pause root keeps of its own pause.
fn covering_pause(ancestor: &Agent) -> Option<AgentId> {
    debug_assert!(
        ancestor.paused || ancestor.paused_via.is_none(),
        "a pause stamp is kept only while paused"
    );
    if !ancestor.status.is_terminal() {
        return ancestor.paused_via;
    }
    let own = ancestor.paused && ancestor.paused_via == Some(ancestor.id);
    own.then_some(ancestor.id)
}
