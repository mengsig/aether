//! The subtree pause a reopened agent comes back under. This daemon keeps
//! the stamps of completed and failed agents under subtree pauses and resumes,
//! and marks each one it kept with the store's writer epoch. An older daemon
//! moved only live agents, and any write of its starts a new epoch, so an
//! agent without a mark of the current epoch is read against current state
//! instead. Nothing here reads the event history.

use std::collections::HashSet;

use aether_core::agent::Agent;
use aether_core::id::AgentId;
use aether_store::{Commit, Mutation, PAUSE_STAMP_KEPT_META_PREFIX, WRITER_EPOCH_META};

use crate::{Result, Runtime, RuntimeError};

/// The meta key that marks `id`'s stamp as kept by this daemon.
pub(crate) fn kept_key(id: AgentId) -> String {
    format!("{PAUSE_STAMP_KEPT_META_PREFIX}{id}")
}

impl Runtime {
    /// Marks the stamp of `id`, a completed or failed agent, as kept in this
    /// writer epoch: it is ending now, or a subtree command has just set or
    /// confirmed its stamp. Returns whether the mark is new.
    pub(crate) fn keep_stamp(&self, commit: &mut Commit, id: AgentId) -> Result<bool> {
        let [marked, epoch] = self.mark_and_epoch(id)?;
        let Some(epoch) = epoch else {
            // Every store open sets it; without one, the wake reads current state.
            tracing::warn!(agent = %id, "the store has no {WRITER_EPOCH_META}; not marking the stamp kept");
            return Ok(false);
        };
        if marked.as_ref() == Some(&epoch) {
            return Ok(false);
        }
        debug_assert!(!epoch.is_empty(), "a store open sets a non-empty epoch");
        commit.push_mutation(Mutation::SetMeta {
            key: kept_key(id),
            value: epoch,
        });
        Ok(true)
    }

    /// The subtree pause `agent`, ended and about to be reopened, comes back
    /// under; a plain pause lapses with the end.
    pub(crate) fn pause_on_wake(&self, agent: &Agent) -> Result<Option<AgentId>> {
        assert!(
            super::reopen::ended_quietly(agent),
            "only a completed or failed agent is reopened"
        );
        let held = if self.stamp_kept(agent.id)? {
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

    /// `id`'s mark and the current writer epoch, read from one snapshot.
    fn mark_and_epoch(&self, id: AgentId) -> Result<[Option<String>; 2]> {
        let keys = [kept_key(id), WRITER_EPOCH_META.to_owned()];
        let values = self.store.metas(&keys)?;
        <[Option<String>; 2]>::try_from(values).map_err(|values| {
            RuntimeError::Internal(format!("read {} meta values for 2 keys", values.len()))
        })
    }

    /// Whether this daemon kept `id`'s stamp, with no write since that kept
    /// no record: an older daemon's write starts a new epoch.
    fn stamp_kept(&self, id: AgentId) -> Result<bool> {
        let [marked, epoch] = self.mark_and_epoch(id)?;
        debug_assert!(epoch.is_some(), "every store open sets the writer epoch");
        Ok(marked.is_some() && marked == epoch)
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
