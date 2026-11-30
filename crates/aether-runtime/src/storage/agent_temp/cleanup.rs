//! Admit only a permanently final owner and recheck admission between batches.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use aether_core::agent_temp::{
    CleanupClaim, CleanupIdentity, LeafCleanup, is_leaf_name, leaf_name,
};
use aether_core::id::AgentId;
use aether_store::{AgentFilter, Commit, Mutation};
use serde::{Deserialize, Serialize};

use crate::storage::{MAX_ENTRIES, invalid, read_directory};

#[cfg(test)]
#[path = "gc_tests.rs"]
mod gc_tests;

#[derive(Default, Serialize)]
struct TempCleanupReport {
    truncated: bool,
    entries: Vec<TempDecision>,
}

#[derive(Serialize)]
struct TempDecision {
    path: PathBuf,
    action: &'static str,
    reason: &'static str,
}

// The storage sweep serializes writes and completes one leaf at a time.
const PENDING_TEMP_CLEANUP: &str = "agent_temp.pending_cleanup";

#[derive(Debug, Deserialize, Serialize)]
struct PendingTempCleanup {
    agent: AgentId,
    instance: String,
    identity: CleanupIdentity,
}

#[derive(Clone, Copy)]
enum TempOwners {
    Unknown,
    Unique(AgentId),
    Ambiguous,
}

enum TempOutcome {
    Finished(&'static str),
    Paused(&'static str),
}

const ADMISSION_REFUSED: &str = "owner is live, resumable or in flight";
const SHUTDOWN_PAUSED: &str = "cleanup paused for shutdown";

impl crate::Runtime {
    pub(in crate::storage) fn gc_agent_temp(
        &self,
        root: &Path,
        dry_run: bool,
    ) -> crate::Result<serde_json::Value> {
        let mut report = TempCleanupReport::default();
        // Decode leases once outside the admission gates to surface quarantined rows.
        self.store.leases()?;
        self.require_gc_ownership()?;
        let pending = self.pending_temp_cleanup()?;
        if let Some(saved) = &pending {
            let outcome = self.gc_temp_leaf(root, saved.agent, Some(saved), dry_run)?;
            if !report.push(root, saved.agent, outcome) {
                return serde_json::to_value(report).map_err(invalid);
            }
        }

        let skip = pending.as_ref().map(|saved| leaf_name(saved.agent));
        let (names, truncated) =
            cleanup_leaf_names(root, skip.as_deref(), report.entries.len()).map_err(invalid)?;
        report.truncated |= truncated;
        let owners = self.temp_owners(&names)?;
        for name in names {
            if let Some(TempOwners::Unique(agent)) = owners.get(&name) {
                let outcome = self.gc_temp_leaf(root, *agent, None, dry_run)?;
                if !report.push(root, *agent, outcome) {
                    break;
                }
            }
        }
        debug_assert!(report.entries.len() <= MAX_ENTRIES);
        debug_assert!(dry_run || report.entries.iter().all(|e| e.action != "would_remove"));
        serde_json::to_value(report).map_err(invalid)
    }

    fn temp_owners(&self, names: &[String]) -> crate::Result<HashMap<String, TempOwners>> {
        let mut owners: HashMap<_, _> = names
            .iter()
            .cloned()
            .map(|name| (name, TempOwners::Unknown))
            .collect();
        let mut after = None;
        let filter = AgentFilter::default();
        while !owners.is_empty() {
            let page = self.store.agents_page(&filter, after, 256)?;
            for agent in page.agents {
                if let Some(owner) = owners.get_mut(&leaf_name(agent.id)) {
                    *owner = match owner {
                        TempOwners::Unknown => TempOwners::Unique(agent.id),
                        _ => TempOwners::Ambiguous,
                    };
                }
            }
            let Some(next) = page.next_after else { break };
            debug_assert!(after.is_none_or(|previous| next > previous));
            after = Some(next);
        }
        self.require_gc_ownership()?;
        debug_assert_eq!(owners.len(), names.len());
        Ok(owners)
    }

    fn gc_temp_leaf(
        &self,
        root: &Path,
        agent: AgentId,
        pending: Option<&PendingTempCleanup>,
        dry_run: bool,
    ) -> crate::Result<TempOutcome> {
        let mut cleanup = match self.begin_temp_cleanup(root, agent, pending, dry_run)? {
            CleanupClaim::Owned(cleanup) => cleanup,
            CleanupClaim::Kept(SHUTDOWN_PAUSED) => {
                return Ok(TempOutcome::Paused(SHUTDOWN_PAUSED));
            }
            CleanupClaim::Kept(ADMISSION_REFUSED) if pending.is_some() && !dry_run => {
                return Ok(TempOutcome::Paused(ADMISSION_REFUSED));
            }
            CleanupClaim::Kept(reason) => return Ok(TempOutcome::Finished(reason)),
        };
        loop {
            match self.temp_cleanup_batch(agent, &mut cleanup, dry_run)? {
                None => {
                    #[cfg(test)]
                    gc_tests::pause_at_batch_boundary();
                }
                Some(reason @ (ADMISSION_REFUSED | SHUTDOWN_PAUSED)) if !dry_run => {
                    return Ok(TempOutcome::Paused(reason));
                }
                Some(reason) => return Ok(TempOutcome::Finished(reason)),
            }
        }
    }

    fn pending_temp_cleanup(&self) -> crate::Result<Option<PendingTempCleanup>> {
        self.store
            .meta(PENDING_TEMP_CLEANUP)?
            .map(|value| serde_json::from_str(&value).map_err(invalid))
            .transpose()
    }

    fn begin_temp_cleanup(
        &self,
        root: &Path,
        agent: AgentId,
        pending: Option<&PendingTempCleanup>,
        dry_run: bool,
    ) -> crate::Result<CleanupClaim> {
        debug_assert!(pending.is_none_or(|saved| saved.agent == agent));
        let identity = pending
            .filter(|saved| saved.instance == self.config.instance_id.as_ref())
            .map(|saved| saved.identity);
        let admitted = self.with_temp_admission(agent, pending.is_some(), |hold| {
            if !dry_run && self.shutdown.is_cancelled() {
                return Ok(CleanupClaim::Kept(SHUTDOWN_PAUSED));
            }
            let claim = if pending.is_some() && identity.is_none() {
                CleanupClaim::Kept("foreign instance")
            } else {
                LeafCleanup::open(root, agent, &self.config.instance_id, identity)
                    .map_err(invalid)?
            };
            if dry_run {
                return Ok(claim);
            }
            match &claim {
                CleanupClaim::Owned(cleanup) if pending.is_none() => {
                    let proof = PendingTempCleanup {
                        agent,
                        instance: self.config.instance_id.to_string(),
                        identity: cleanup.identity(),
                    };
                    let value = serde_json::to_string(&proof).map_err(invalid)?;
                    self.apply_held(
                        hold,
                        Commit::new().mutate(Mutation::SetMeta {
                            key: PENDING_TEMP_CLEANUP.into(),
                            value,
                        }),
                    )?;
                }
                CleanupClaim::Kept(_) if pending.is_some() => self.clear_temp_cleanup(hold)?,
                _ => {}
            }
            Ok(claim)
        })?;
        Ok(admitted.unwrap_or(CleanupClaim::Kept(ADMISSION_REFUSED)))
    }

    fn temp_cleanup_batch(
        &self,
        agent: AgentId,
        cleanup: &mut LeafCleanup,
        dry_run: bool,
    ) -> crate::Result<Option<&'static str>> {
        // The pinned claim carries initial finality across history expiry.
        let decision = self.with_temp_admission(agent, true, |hold| {
            if !dry_run && self.shutdown.is_cancelled() {
                return Ok(Some(SHUTDOWN_PAUSED));
            }
            let decision = cleanup.batch(dry_run).map_err(invalid)?;
            debug_assert!(decision != Some("removed") || !dry_run);
            debug_assert!(decision != Some("would_remove") || dry_run);
            if !dry_run && decision == Some("removed") {
                self.clear_temp_cleanup(hold)?;
            }
            Ok(decision)
        })?;
        Ok(decision.unwrap_or(Some(ADMISSION_REFUSED)))
    }

    fn clear_temp_cleanup(&self, hold: crate::CommitHold<'_>) -> crate::Result<()> {
        self.apply_held(
            hold,
            Commit::new().mutate(Mutation::DeleteMeta {
                key: PENDING_TEMP_CLEANUP.into(),
            }),
        )?;
        Ok(())
    }

    fn with_temp_admission<T>(
        &self,
        agent: AgentId,
        allow_missing: bool,
        work: impl FnOnce(crate::CommitHold<'_>) -> crate::Result<T>,
    ) -> crate::Result<Option<T>> {
        let hold = self.hold();
        let sched = self.sched.lock();
        let turns = self.engine_turns.lock();
        let owner = self.store.agent(agent)?;
        let leased = self.store.lease(agent)?.is_some();
        self.require_gc_ownership()?;
        debug_assert!(owner.as_ref().is_none_or(|row| row.id == agent));
        let name = leaf_name(agent);
        let same_leaf = |id| id == agent || leaf_name(id) == name;
        let in_flight = sched
            .running
            .keys()
            .chain(&sched.engine_retakers)
            .chain(turns.keys())
            .copied()
            .any(same_leaf);
        if !owner.as_ref().map_or(allow_missing, temp_owner_final)
            || leased
            || in_flight
            || self.resources.has_holding(same_leaf)
        {
            return Ok(None);
        }
        work(hold).map(Some)
    }
}

impl TempCleanupReport {
    fn push(&mut self, root: &Path, agent: AgentId, outcome: TempOutcome) -> bool {
        debug_assert!(self.entries.len() < MAX_ENTRIES);
        debug_assert!(!matches!(
            outcome,
            TempOutcome::Paused("removed" | "would_remove")
        ));
        let decision = match outcome {
            TempOutcome::Finished(reason) | TempOutcome::Paused(reason) => reason,
        };
        let action = match decision {
            "removed" | "would_remove" => decision,
            _ => "kept",
        };
        self.entries.push(TempDecision {
            path: root.join(leaf_name(agent)),
            action,
            reason: decision,
        });
        let finished = matches!(outcome, TempOutcome::Finished(_));
        self.truncated |= !finished;
        finished
    }
}

fn cleanup_leaf_names(
    root: &Path,
    skip: Option<&str>,
    already_reported: usize,
) -> io::Result<(Vec<String>, bool)> {
    debug_assert!(already_reported <= 1);
    debug_assert!(skip.is_none_or(is_leaf_name));
    let Some(entries) = read_directory(root)? else {
        return Ok((Vec::new(), false));
    };
    let mut names = Vec::new();
    for (index, entry) in entries.enumerate() {
        if index == MAX_ENTRIES - already_reported {
            return Ok((names, true));
        }
        let name = entry?.file_name();
        if let Some(name) = name.to_str()
            && is_leaf_name(name)
            && Some(name) != skip
        {
            names.push(name.to_owned());
        }
    }
    Ok((names, false))
}

fn temp_owner_final(agent: &aether_core::agent::Agent) -> bool {
    use aether_core::agent::AgentStatusKind;
    matches!(
        agent.status.kind(),
        AgentStatusKind::Completed | AgentStatusKind::Cancelled
    ) || (agent.status.kind() == AgentStatusKind::Failed && agent.restarted_as.is_some())
}
