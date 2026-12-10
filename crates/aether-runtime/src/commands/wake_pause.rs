//! The subtree pause a reopened agent comes back under, from its kept stamp, or
//! for one an older daemon ended, failing safe from current state, never history.
use std::collections::{HashMap, HashSet};

use aether_core::agent::Agent;
use aether_core::id::AgentId;
use aether_store::{Commit, Mutation, PAUSE_STAMP_KEPT_META_PREFIX, WRITER_EPOCH_META};

use crate::{Result, Runtime, RuntimeError};

/// The meta key that marks `id`'s stamp as kept by this daemon.
pub(crate) fn kept_key(id: AgentId) -> String {
    format!("{PAUSE_STAMP_KEPT_META_PREFIX}{id}")
}

impl Runtime {
    /// Marks the stamps of `ids`, completed or failed agents, as kept in this
    /// writer epoch: each is ending now, or a subtree command has just set or
    /// confirmed its stamp. Returns, in order, whether each mark is new.
    pub(crate) fn keep_stamps(&self, commit: &mut Commit, ids: &[AgentId]) -> Result<Vec<bool>> {
        let (epoch, marks) = self.epoch_and_marks(ids)?;
        let Some(epoch) = epoch else {
            // Every store open sets it; without one, a wake reads current state.
            tracing::warn!("the store has no {WRITER_EPOCH_META}; not marking stamps kept");
            return Ok(vec![false; ids.len()]);
        };
        debug_assert!(!epoch.is_empty(), "a store open sets a non-empty epoch");
        let mut fresh = Vec::with_capacity(ids.len());
        for (id, marked) in ids.iter().zip(marks) {
            let new = marked.as_ref() != Some(&epoch);
            if new {
                commit.push_mutation(Mutation::SetMeta {
                    key: kept_key(*id),
                    value: epoch.clone(),
                });
            }
            fresh.push(new);
        }
        Ok(fresh)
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
            "an agent holds its own subtree pause only by its own stamp"
        );
        Ok(held)
    }

    /// The current writer epoch and the mark of each of `ids`, read from one
    /// snapshot.
    fn epoch_and_marks(&self, ids: &[AgentId]) -> Result<(Option<String>, Vec<Option<String>>)> {
        let epoch_key = std::iter::once(WRITER_EPOCH_META.to_owned());
        let keys: Vec<String> = epoch_key
            .chain(ids.iter().map(|id| kept_key(*id)))
            .collect();
        let values = self.store.metas(&keys)?;
        if values.len() != keys.len() {
            return Err(RuntimeError::Internal(format!(
                "read {} meta values for {} keys",
                values.len(),
                keys.len()
            )));
        }
        let mut values = values.into_iter();
        let epoch = values.next().flatten();
        Ok((epoch, values.collect()))
    }

    /// Whether this daemon kept `id`'s stamp, with no write since that kept
    /// no record: an older daemon's write starts a new epoch.
    fn stamp_kept(&self, id: AgentId) -> Result<bool> {
        let (epoch, marks) = self.epoch_and_marks(&[id])?;
        if epoch.is_none() {
            // As in `keep_stamps`: without an epoch no stamp counts as kept.
            tracing::warn!(
                "the store has no {WRITER_EPOCH_META}; reading stamps from current state"
            );
            return Ok(false);
        }
        Ok(marks.first() == Some(&epoch))
    }

    /// An older daemon passed finished agents by, so any stamp of the tree may be
    /// stale either way. This fails safe, by the rule docs/engines.md gives.
    fn legacy_pause(&self, agent: &Agent) -> Result<Option<AgentId>> {
        let chain = self.chain_up(agent)?;
        let top = chain.last().copied().unwrap_or(agent.id);
        let tree = self.store.subtree_agents(top)?;
        let rows: HashMap<AgentId, &Agent> = tree.iter().map(|row| (row.id, row)).collect();
        let chain_rows = chain
            .iter()
            .map(|id| {
                rows.get(id).copied().ok_or_else(|| {
                    RuntimeError::Internal(format!(
                        "agent {}'s tree under {top} was read without {id}",
                        agent.id
                    ))
                })
            })
            .collect::<Result<Vec<&Agent>>>()?;
        let recorded = recorded_pause_roots(&tree, agent.id);
        let held = held_by(&chain_rows, &recorded);
        debug_assert!(held.is_none_or(|root| chain.contains(&root)));
        match (held, agent.parent) {
            (None, Some(parent)) => self.hold_if_unread(agent.id, parent, top, &rows),
            _ => Ok(held),
        }
    }

    /// With no hold found, a row the tree read left out might record one: the
    /// agent is then held under its parent, whose subtree resume lifts it.
    fn hold_if_unread(
        &self,
        agent: AgentId,
        parent: AgentId,
        top: AgentId,
        read: &HashMap<AgentId, &Agent>,
    ) -> Result<Option<AgentId>> {
        assert!(
            read.contains_key(&parent),
            "the parent is read with its tree"
        );
        let ids = self.store.subtree_ids(top)?;
        debug_assert!(
            read.keys().all(|id| ids.contains(id)),
            "one walk of one tree"
        );
        let unread: Vec<&AgentId> = ids.iter().filter(|id| !read.contains_key(id)).collect();
        if unread.is_empty() {
            return Ok(None);
        }
        tracing::warn!(
            "agent {agent}'s tree under {top} has unreadable agents {unread:?}; \
             waking it held under its parent {parent}"
        );
        Ok(Some(parent))
    }

    /// `agent` and its ancestors, nearest first.
    fn chain_up(&self, agent: &Agent) -> Result<Vec<AgentId>> {
        let mut chain = vec![agent.id];
        let mut seen = HashSet::from([agent.id]);
        let mut cursor = agent.parent;
        while let Some(id) = cursor {
            assert!(seen.insert(id), "agent {id} is its own ancestor");
            let ancestor = self
                .store
                .agent(id)?
                .ok_or_else(|| RuntimeError::NotFound(id.to_string()))?;
            if ancestor.id != id {
                return Err(RuntimeError::Internal(format!(
                    "read agent {} for {id}",
                    ancestor.id
                )));
            }
            chain.push(id);
            cursor = ancestor.parent;
        }
        Ok(chain)
    }
}

/// The root holding an agent whose rows, itself then its ancestors, are `chain`.
/// The nearest live ancestor's subtree stamp settles the roots at or above it.
fn held_by(chain: &[&Agent], recorded: &HashSet<AgentId>) -> Option<AgentId> {
    debug_assert!(
        chain
            .first()
            .is_some_and(|agent| agent.status.is_terminal()),
        "the chain starts at the ended agent"
    );
    let nearest = |rows: &[&Agent]| {
        rows.iter()
            .map(|row| row.id)
            .find(|id| recorded.contains(id))
    };
    let Some(at) = chain.iter().position(|row| !row.status.is_terminal()) else {
        return nearest(chain);
    };
    let Some(root) = chain[at].paused_via.filter(|_| chain[at].paused) else {
        return nearest(chain);
    };
    debug_assert!(
        chain[at..].iter().any(|row| row.id == root),
        "a live agent's subtree pause is rooted at or above it"
    );
    nearest(&chain[..at]).or(Some(root))
}

/// The subtree pause roots the live, completed or failed rows of `tree` record;
/// one rooted at `agent` only from its own row, as a plain resume lifts it there.
fn recorded_pause_roots(tree: &[Agent], agent: AgentId) -> HashSet<AgentId> {
    let mut roots = HashSet::new();
    for row in tree {
        debug_assert!(
            row.paused || row.paused_via.is_none(),
            "a pause stamp is kept only while paused"
        );
        let moved = !row.status.is_terminal() || super::reopen::ended_quietly(row);
        let Some(root) = row.paused_via.filter(|_| row.paused && moved) else {
            continue;
        };
        if root != agent || row.id == agent {
            roots.insert(root);
        }
    }
    roots
}
