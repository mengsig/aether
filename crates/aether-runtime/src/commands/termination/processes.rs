//! What an ended agent leaves running. A child that completed under a live
//! ancestor hands it to the nearest one; any other end stops it, together
//! with what reaped agents handed up to it. A daemon stop or start stops
//! what no live agent holds at start, and all its own agents at stop.
//!
//! The owner of a process is one run of an agent ([`ProcessOwner`]): an agent
//! woken after it completed is a new run, which neither takes back nor stops
//! what the completed run handed up.

use crate::commands::PendingReap;
use crate::{CommitHold, Result, Runtime, RuntimeError};
use aether_core::agent::{Agent, AgentStatus, ProcessOwner};
use aether_core::event::{Actor, EventDraft, EventKind};
use aether_core::id::AgentId;
use aether_core::model::ContentBlock;
use aether_core::time::Timestamp;
use aether_engine::reap::AgentProcess;
use aether_store::Commit;
use aether_tools::background::{BackgroundProcesses, ProcessStatus};
use std::collections::{HashMap, HashSet};

mod hand_ups;
pub(crate) use hand_ups::{Disposition, disposition_change};

/// The custom event naming what an ended agent's engines left running.
pub(crate) const PROCESSES_REAPED_EVENT: &str = "agent.processes_reaped";
/// The custom event naming what a completed child handed to its new owner.
pub(crate) const PROCESSES_HANDED_UP_EVENT: &str = "agent.processes_handed_up";

/// The longest a daemon stop waits between SIGTERM and SIGKILL to its agents'
/// processes, whatever `reap_grace_secs` says, so `aether stop` ends within its limit.
const SHUTDOWN_REAP_GRACE: std::time::Duration = std::time::Duration::from_secs(3);
/// How often a daemon sweep goes back for agents it spared for a holder that
/// may have ended again since; each pass needs another wake and end to race it.
const SWEEP_PASSES: usize = 3;
/// The most processes a hand-up message names with their command; the rest
/// are named by pid alone, and its event records them all.
const HANDED_UP_LISTED: usize = 50;
/// The deepest ancestry walked for an owner; a parent cycle must not spin.
const MAX_ANCESTRY: usize = 10_000;

/// Who holds what an ended run left running, as the store says now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holder {
    /// The nearest ancestor of a completed run that holds processes.
    Live(ProcessOwner),
    /// It ended otherwise, or no ancestor holds processes.
    Nobody,
    /// It or one of its ancestors could not be read, or is gone from the store.
    Unknown,
}

impl Runtime {
    /// Let go of what an ended agent was holding, once its terminal
    /// transition is committed: its quarantine hold, whose release the commit
    /// just recorded, the background shell processes it started and whatever
    /// its engines and shell commands left running. Every terminal transition
    /// goes through `terminate_agent`, so this runs however the agent ended.
    pub(crate) fn reap_ended_agent(&self, pending: PendingReap) {
        let Some(run) = pending.0 else {
            return;
        };
        self.engine_spawns.fence();
        if let Some(processes) = self.tools.background() {
            processes.fence_spawns();
        }
        let hold = self.hold();
        if !self.awaiting_reap.lock().contains(&run) {
            return;
        }
        let problem = format!("process cleanup for {run}");
        match self.reap_pending_run(&hold, run) {
            Ok(()) => {
                assert!(self.awaiting_reap.lock().remove(&run));
                self.clear_problem(&problem);
            }
            Err(error) => self.report_problem(problem, error.to_string()),
        }
    }

    /// Retry pending terminal cleanups off the scheduler's task.
    pub(crate) fn spawn_process_cleanup(&self) {
        self.enqueue_deferred_reaps();
        let me = self.me.clone();
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                }
                let Some(runtime) = me.upgrade() else {
                    return;
                };
                if runtime.awaiting_reap.lock().is_empty() {
                    continue;
                }
                let result =
                    tokio::task::spawn_blocking(move || runtime.retry_process_cleanup()).await;
                if let Err(error) = result {
                    tracing::error!(%error, "pending process cleanup did not finish");
                }
            }
        });
    }

    fn retry_process_cleanup(&self) {
        let pending: Vec<_> = self.awaiting_reap.lock().iter().copied().collect();
        for run in pending {
            if self.shutdown.is_cancelled() {
                return;
            }
            self.reap_ended_agent(PendingReap(Some(run)));
        }
    }

    fn reap_pending_run(&self, hold: &CommitHold<'_>, run: ProcessOwner) -> Result<()> {
        let Some(row) = self.store.agent(run.agent)? else {
            return Err(RuntimeError::NotFound(run.agent.to_string()));
        };
        assert_eq!(
            row.process_owner(),
            run,
            "a wake past completion settles its pending reap"
        );
        if !row.status.is_terminal() {
            return Ok(());
        }
        self.settle_deferred_descendants(hold, run.agent)?;
        let handle = tokio::runtime::Handle::try_current().map_err(|error| {
            RuntimeError::Invalid(format!(
                "no async runtime to stop processes for {run}: {error}"
            ))
        })?;
        match self.resolve_holder(hold, run, false)? {
            Holder::Live(holder) => self.hand_up_processes(hold, &handle, run, holder),
            Holder::Nobody => self.stop_owned_processes(hold, &handle, &row),
            Holder::Unknown => Err(RuntimeError::Invalid(format!(
                "cannot determine the holder of {run}'s processes"
            ))),
        }
    }

    pub(crate) fn wake_needs_reap(&self, agent: &Agent) -> bool {
        let run = agent.process_owner();
        match agent.status {
            AgentStatus::Completed { .. } => {
                self.awaiting_reap.lock().contains(&run)
                    || matches!(self.disposition(run), None | Some(Disposition::Deferred))
            }
            AgentStatus::Failed { .. } => self.holds_handed_processes(run),
            _ => false,
        }
    }

    pub(crate) fn prepare_reap_on_wake(
        &self,
        hold: &CommitHold<'_>,
        agent: &Agent,
    ) -> Result<Option<PendingReap>> {
        if matches!(
            agent.status,
            AgentStatus::Failed { .. } | AgentStatus::Completed { .. }
        ) {
            self.settle_deferred_descendants(hold, agent.id)?;
        }
        if !self.wake_needs_reap(agent) {
            return Ok(None);
        }
        let run = agent.process_owner();
        self.awaiting_reap.lock().insert(run);
        Ok(Some(PendingReap(Some(run))))
    }

    /// Record the completed run's destination with its terminal transition.
    pub(super) fn prepare_process_completion(
        &self,
        _hold: &CommitHold<'_>,
        commit: &mut Commit,
        agent: &Agent,
    ) {
        assert!(matches!(agent.status, AgentStatus::Completed { .. }));
        let run = agent.process_owner();
        assert!(self.disposition(run).is_none(), "a run completes once");
        let disposition = match self.nearest_holder(agent.parent) {
            Ok(Holder::Live(holder)) => Disposition::HandedTo(holder),
            Ok(Holder::Nobody) => Disposition::Stopped,
            Ok(Holder::Unknown) => Disposition::Deferred,
            Err(error) => {
                tracing::warn!(%run, %error, "deferring process ownership until reap");
                Disposition::Deferred
            }
        };
        commit.push_mutation(disposition.mutation(run));
    }

    /// Whether `row` still holds what is handed to it: it is live, or it
    /// ended and awaits the reap that passes it on or stops it.
    fn holds_processes(&self, row: &Agent) -> bool {
        !row.status.is_terminal() || self.awaiting_reap.lock().contains(&row.process_owner())
    }

    #[cfg(test)]
    fn handed_up_to(&self, _hold: &CommitHold<'_>, run: ProcessOwner) -> Option<ProcessOwner> {
        match self.holder(run).unwrap() {
            Holder::Live(holder) => Some(holder),
            Holder::Nobody | Holder::Unknown => None,
        }
    }

    /// Who the ended `run` hands what it left to, read from the store now:
    /// the nearest ancestor that holds processes, if the run completed.
    fn holder(&self, run: ProcessOwner) -> Result<Holder> {
        let agent = run.agent;
        let Some(row) = self.store.agent(agent)? else {
            return Ok(Holder::Unknown);
        };
        // Only a completion is woken past, so an earlier run completed. The
        // current one restarted in place keeps its processes: no reap signals them.
        let completed = match row.generation.cmp(&run.generation) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Equal => matches!(row.status, AgentStatus::Completed { .. }),
            std::cmp::Ordering::Less => return Ok(Holder::Unknown),
        };
        if !completed {
            return Ok(Holder::Nobody);
        }
        let holder = self.nearest_holder(row.parent)?;
        assert!(
            !matches!(holder, Holder::Live(holder) if holder.agent == agent),
            "an ended agent is not its own owner"
        );
        Ok(holder)
    }

    /// The first agent from `next` up the parent chain that holds processes,
    /// as the run it is in now.
    fn nearest_holder(&self, mut next: Option<AgentId>) -> Result<Holder> {
        for _ in 0..MAX_ANCESTRY {
            let Some(id) = next else {
                return Ok(Holder::Nobody);
            };
            let Some(row) = self.store.agent(id)? else {
                return Ok(Holder::Unknown);
            };
            if self.holds_processes(&row) {
                return Ok(Holder::Live(row.process_owner()));
            }
            next = row.parent;
        }
        Err(RuntimeError::Invalid(format!(
            "process ancestry exceeds {MAX_ANCESTRY} agents"
        )))
    }

    fn holds(&self, run: ProcessOwner) -> Result<bool> {
        Ok(self
            .store
            .agent(run.agent)?
            .is_some_and(|row| row.process_owner() == run && self.holds_processes(&row)))
    }

    /// `run` and each reaped run whose processes were handed to it, or on to
    /// it through other reaped runs.
    #[cfg(test)]
    fn owned_runs(&self, run: ProcessOwner) -> Vec<ProcessOwner> {
        self.handed_runs(run).unwrap().0
    }

    /// Returns the runs that have already reaped and the pending runs at their boundary.
    fn handed_runs(&self, run: ProcessOwner) -> Result<(Vec<ProcessOwner>, Vec<ProcessOwner>)> {
        let mut handed_by: HashMap<ProcessOwner, Vec<ProcessOwner>> = HashMap::new();
        let recorded = {
            let dispositions = self.process_dispositions.lock();
            for (from, disposition) in dispositions.iter() {
                if let Disposition::HandedTo(to) = disposition {
                    handed_by.entry(*to).or_default().push(*from);
                }
            }
            dispositions.len()
        };
        let mut owned = vec![run];
        let mut pending = Vec::new();
        let mut next = 0;
        while let Some(holder) = owned.get(next).copied() {
            next += 1;
            let children = handed_by.remove(&holder).unwrap_or_default();
            for from in children {
                if self.holds(from)? {
                    pending.push(from);
                } else {
                    owned.push(from);
                }
            }
            assert!(
                owned.len() + pending.len() <= recorded + 1,
                "a cycle among the hand-ups"
            );
        }
        debug_assert!(
            owned.iter().skip(1).all(|owned| *owned != run),
            "a hand-up cycle reached the ending run"
        );
        Ok((owned, pending))
    }

    fn holds_handed_processes(&self, run: ProcessOwner) -> bool {
        self.process_dispositions
            .lock()
            .values()
            .any(|disposition| *disposition == Disposition::HandedTo(run))
    }

    /// The agents whose background jobs the `owned` runs still hold. Jobs are
    /// filed by agent: a run the agent was woken past handed its jobs on at
    /// its end, so those under its agent now are the later run's.
    fn job_agents(&self, owned: &[ProcessOwner]) -> Result<Vec<AgentId>> {
        let mut agents = Vec::with_capacity(owned.len());
        for run in owned {
            if self
                .store
                .agent(run.agent)?
                .is_none_or(|row| row.process_owner() == *run)
            {
                agents.push(run.agent);
            }
        }
        debug_assert!(agents.len() <= owned.len());
        Ok(agents)
    }

    /// Stop what `run` and the ended runs it owns left running, their
    /// background jobs included, and record what the reap took.
    fn stop_owned_processes(
        &self,
        hold: &CommitHold<'_>,
        handle: &tokio::runtime::Handle,
        row: &Agent,
    ) -> Result<()> {
        let run = row.process_owner();
        let (owned, pending) = self.handed_runs(run)?;
        assert_eq!(owned.first(), Some(&run), "an end stops its own first");
        let job_agents = self.job_agents(&owned)?;
        // A pending child stops its own subtree when it reaps.
        self.mark_stopped(hold, row, owned.iter().chain(&pending).copied())?;
        self.reap_engine_processes(hold, handle, run, owned);
        let Some(processes) = self.tools.background() else {
            return Ok(());
        };
        // Taken now: a job an agent woken meanwhile starts is not stopped with these.
        let stopping = processes.stop_agents(&job_agents);
        let agent = run.agent;
        handle.spawn(async move {
            let stopped = stopping.await;
            if stopped > 0 {
                tracing::info!(%agent, stopped, "stopped background processes with the agent");
            }
        });
        Ok(())
    }

    /// Stop what `owned`'s engines and shell commands left running - a
    /// server, a detached job - and record it on `run`'s agent as `agent.processes_reaped`.
    fn reap_engine_processes(
        &self,
        _hold: &CommitHold<'_>,
        handle: &tokio::runtime::Handle,
        run: ProcessOwner,
        owned: Vec<ProcessOwner>,
    ) {
        let grace = self.models.config().agents.reap_grace();
        let me = self.me.clone();
        let gates = self.spawn_gates();
        let ends = self.current_ends(&owned);
        let agent = run.agent;
        handle.spawn(async move {
            // An agent restarted since, even one that has ended again, is spared:
            // its tag is its new engine's, or what that end handed up.
            let ended = |run| {
                me.upgrade()
                    .is_some_and(|runtime| runtime.still_stopping(run, ends.get(&run)))
            };
            let report = aether_engine::reap::reap_agents(&owned, grace, ended, &gates).await;
            let Some(runtime) = me.upgrade() else {
                tracing::warn!(%agent, ?report, "runtime gone before the reaped processes were recorded");
                return;
            };
            let recovered = runtime.recovered_background_runs();
            let stopping = owned.into_iter().filter(|run| recovered.contains(run)).collect();
            runtime.sweep_recovered_background(stopping).await;
            if report.is_empty() {
                return;
            }
            if let Err(error) = runtime.record_processes_reaped(run, &report) {
                tracing::error!(%agent, %error, "could not record the agent's reaped processes");
            }
        });
    }

    /// Give `holder` what the completed `run` and the ended runs it owns left
    /// running, background jobs included, and tell `holder` what that is.
    fn hand_up_processes(
        &self,
        _hold: &CommitHold<'_>,
        handle: &tokio::runtime::Handle,
        run: ProcessOwner,
        holder: ProcessOwner,
    ) -> Result<()> {
        assert_ne!(run.agent, holder.agent, "an agent hands nothing to itself");
        let (owned, _) = self.handed_runs(run)?;
        assert!(
            !owned.contains(&holder),
            "the holder is an ancestor, so not among what the run owns"
        );
        let me = self.me.clone();
        // Moved now: a job an agent woken meanwhile starts stays its own.
        let handed_jobs = match self.tools.background() {
            Some(jobs) => hand_up_jobs(jobs, &self.job_agents(&owned)?, holder.agent)?,
            None => Vec::new(),
        };
        handle.spawn(async move {
            let processes = aether_engine::reap::live_processes(&owned).await;
            let Some(runtime) = me.upgrade() else {
                tracing::warn!(%run, %holder, "runtime gone before the hand-up was recorded");
                return;
            };
            // With no live owner left, the ends that stopped it stopped all of this.
            let Some(holder) = runtime.settle_owner(holder) else {
                return;
            };
            if processes.is_empty() && handed_jobs.is_empty() {
                return;
            }
            runtime.report_hand_up(run, holder, &processes, &handed_jobs);
        });
        Ok(())
    }

    /// The live run that holds what was handed to `owner`, to be told of it:
    /// `owner`'s own reap took it along, so follow its hand-ups. `None` when
    /// a stop took it, or a reap still to come reports it itself.
    fn settle_owner(&self, mut owner: ProcessOwner) -> Option<ProcessOwner> {
        // Held so no reap moves what `owner` holds while it is followed.
        let _hold = self.hold();
        for _ in 0..MAX_ANCESTRY {
            if !self.run_ended(owner) {
                return Some(owner);
            }
            match self.holds(owner) {
                Ok(false) => {}
                Ok(true) => return None,
                Err(error) => {
                    tracing::warn!(%owner, %error, "cannot read the holder to notify");
                    return None;
                }
            }
            let Disposition::HandedTo(next) = self.disposition(owner)? else {
                return None;
            };
            assert_ne!(next, owner, "an ended owner hands nothing to itself");
            owner = next;
        }
        tracing::error!(%owner, "the hand-up walk exceeded {MAX_ANCESTRY} agents");
        None
    }

    /// Record the hand-up on `run`'s agent and tell `owner` what now runs for it.
    fn report_hand_up(
        &self,
        run: ProcessOwner,
        owner: ProcessOwner,
        processes: &[AgentProcess],
        jobs: &[ProcessStatus],
    ) {
        assert!(
            !processes.is_empty() || !jobs.is_empty(),
            "nothing handed up is not reported"
        );
        // A command line can carry a credential; the owner sees it masked.
        let redactor = self.tool_runtime.redactor();
        let processes: Vec<AgentProcess> = processes
            .iter()
            .map(|process| AgentProcess {
                pid: process.pid,
                command: redactor.redact(&process.command).into_owned(),
            })
            .collect();
        let jobs: Vec<(String, String)> = jobs
            .iter()
            .map(|job| {
                (
                    job.id.to_string(),
                    redactor.redact(&job.command).into_owned(),
                )
            })
            .collect();
        let (processes, jobs) = (processes.as_slice(), jobs.as_slice());
        if let Err(error) = self.record_hand_up(run, owner, processes, jobs) {
            tracing::error!(%run, %owner, %error, "could not record the handed-up processes");
        }
        let text = hand_up_message(run.agent, processes, jobs);
        let told = self.send_process_handoff(owner, text);
        if let Err(error) = told {
            tracing::warn!(%run, %owner, %error, "could not tell the owner of the handed-up processes");
        }
    }

    fn record_hand_up(
        &self,
        run: ProcessOwner,
        owner: ProcessOwner,
        processes: &[AgentProcess],
        jobs: &[(String, String)],
    ) -> crate::Result<()> {
        let agent = run.agent;
        let Some(row) = self.store.agent(agent)? else {
            return Ok(());
        };
        let jobs: Vec<serde_json::Value> = jobs
            .iter()
            .map(|(id, command)| serde_json::json!({ "id": id, "command": command }))
            .collect();
        let payload = serde_json::json!({
            "to": owner.agent,
            "generation": run.generation,
            "to_generation": owner.generation,
            "pids": processes.iter().map(|process| process.pid).collect::<Vec<_>>(),
            "processes": processes,
            "jobs": jobs,
        });
        let kind = EventKind::Custom {
            name: PROCESSES_HANDED_UP_EVENT.to_owned(),
            payload,
        };
        self.apply(
            Commit::new().event(
                EventDraft::new(Actor::System, kind)
                    .agent(agent)
                    .run(row.run),
            ),
        )?;
        Ok(())
    }

    /// The tokens of the engines recorded now, for a daemon stop; none when
    /// the registry cannot be read, which is logged.
    pub(crate) fn recorded_engines() -> Vec<String> {
        match aether_engine::orphans::recorded_tokens() {
            Ok(tokens) => tokens,
            Err(error) => {
                tracing::error!(%error, "cannot read the engine records; a stop may leave interrupted commands running");
                Vec::new()
            }
        }
    }

    /// Stop what the engines with `tokens` left outside their process groups
    /// for the `interrupted` agents, whose turns this stop cut short: their
    /// in-flight commands, such as one Claude Code ran in a session of its
    /// own, which no record names once those engines are gone. Kept processes
    /// and what runs for any other agent are spared.
    pub(crate) async fn stop_interrupted_engine_commands(
        mut tokens: Vec<String>,
        interrupted: HashSet<ProcessOwner>,
    ) {
        tokens.sort_unstable();
        tokens.dedup();
        if tokens.is_empty() {
            return;
        }
        let swept = tokio::task::spawn_blocking(move || {
            aether_engine::orphans::kill_carriers(&tokens, &interrupted)
        })
        .await;
        match swept {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::error!(%error, "could not stop the commands of the engines this stop interrupted");
            }
            Err(error) => {
                tracing::error!(%error, "the sweep of the interrupted engines' commands did not finish");
            }
        }
    }

    fn recovered_background_runs(&self) -> Vec<ProcessOwner> {
        let Some(jobs) = self.tools.background() else {
            return Vec::new();
        };
        match jobs.recovered_runs() {
            Ok(runs) => runs,
            Err(error) => {
                self.report_problem("background recovery".into(), error.to_string());
                Vec::new()
            }
        }
    }

    async fn sweep_recovered_background(&self, runs: Vec<ProcessOwner>) {
        let Some(jobs) = self.tools.background().cloned() else {
            return;
        };
        if runs.is_empty() {
            return;
        }
        match tokio::task::spawn_blocking(move || jobs.stop_recovered_runs(&runs)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => self.report_problem("background recovery".into(), error.to_string()),
            Err(error) => self.report_problem("background recovery".into(), error.to_string()),
        }
    }

    /// Stop what this daemon's agents left running that no live agent holds
    /// after a daemon died. A live agent keeps its own, and a completed run's
    /// stay with the run the recorded hand-ups lead to, so agents a restart
    /// resumes find their servers up. Returns how many processes were signalled.
    pub(crate) async fn reap_unheld_agent_processes(&self) -> usize {
        let mut found = aether_engine::reap::owners_with_processes().await;
        // An ended agent whose turn outlived the wait for it may still fork.
        found.extend(self.running_runs());
        let mut recovered = self.recovered_background_runs();
        found.extend_from_slice(&recovered);
        found.sort_unstable();
        found.dedup();
        let mut unheld = self.unheld_runs(&found);
        let mut signalled = 0;
        for _ in 0..SWEEP_PASSES {
            if unheld.is_empty() {
                break;
            }
            let (stopped, spared) = self.sweep_unheld(&unheld).await;
            signalled += stopped;
            // An ancestor woken meanwhile holds what the sweep spared for it,
            // unless it ended again before this records the hand-up.
            unheld = self.unheld_runs(&spared);
        }
        if !unheld.is_empty() {
            tracing::warn!(runs = ?unheld, "agents kept waking through the daemon sweep; leaving their processes");
        }
        recovered.sort_unstable();
        let unheld_recovered = self.unheld_runs(&recovered);
        self.sweep_recovered_background(unheld_recovered).await;
        self.mark_dead_hand_ups();
        signalled
    }

    /// The run each agent with a turn in flight is in now.
    fn running_runs(&self) -> Vec<ProcessOwner> {
        let running: Vec<AgentId> = self.sched.lock().running.keys().copied().collect();
        self.process_runs(&running)
    }

    pub(crate) fn process_runs(&self, agents: &[AgentId]) -> Vec<ProcessOwner> {
        let mut runs = Vec::with_capacity(agents.len());
        for agent in agents {
            match self.store.agent(*agent) {
                Ok(Some(row)) => runs.push(row.process_owner()),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%agent, %error, "cannot read a running agent; sparing its processes");
                }
            }
        }
        debug_assert!(runs.len() <= agents.len(), "a run per running agent");
        runs
    }

    /// Stop processes belonging to this store's agents before the daemon exits.
    pub(crate) async fn reap_shutdown_agent_processes(&self) -> aether_engine::reap::ReapReport {
        self.sweep_recovered_background(self.recovered_background_runs())
            .await;
        let found = aether_engine::reap::owners_with_processes().await;
        debug_assert!(found.is_sorted(), "the process scan returns sorted runs");
        let owned: Vec<_> = found
            .into_iter()
            .filter(|run| self.agent_ran_here(run.agent))
            .collect();
        assert!(owned.is_sorted(), "filtering preserves run order");
        let grace = self
            .models
            .config()
            .agents
            .reap_grace()
            .min(SHUTDOWN_REAP_GRACE);
        aether_engine::reap::reap_agents(
            &owned,
            grace,
            |run| self.agent_ran_here(run.agent),
            &self.spawn_gates(),
        )
        .await
    }

    fn agent_ran_here(&self, agent: AgentId) -> bool {
        match self.store.agent(agent) {
            Ok(Some(row)) => !matches!(row.status, AgentStatus::Imported { .. }),
            Ok(None) => false,
            Err(error) => {
                tracing::warn!(%agent, %error, "cannot determine process ownership; sparing the agent's processes");
                false
            }
        }
    }

    /// Stop what the ended `unheld` left running, sparing each one that a
    /// live agent holds by the time a round signals it. Returns how many were
    /// signalled, and the sorted runs spared.
    async fn sweep_unheld(&self, unheld: &[ProcessOwner]) -> (usize, Vec<ProcessOwner>) {
        assert!(!unheld.is_empty(), "a sweep needs a run to stop");
        let grace = self
            .models
            .config()
            .agents
            .reap_grace()
            .min(SHUTDOWN_REAP_GRACE);
        let ends = self.current_ends(unheld);
        // An agent woken meanwhile, or one whose ancestor was, is spared; each
        // round holds the gates a wake commits outside of, so none lands mid-round.
        let spared = parking_lot::Mutex::new(Vec::new());
        let ended = |run| {
            let unheld = self.still_in_end(run, ends.get(&run))
                && self.current_holder(run) == Holder::Nobody;
            if !unheld {
                spared.lock().push(run);
            }
            unheld
        };
        let gates = self.spawn_gates();
        let report = aether_engine::reap::reap_agents(unheld, grace, ended, &gates).await;
        let mut spared = spared.into_inner();
        spared.sort_unstable();
        spared.dedup();
        debug_assert!(
            spared.iter().all(|run| unheld.binary_search(run).is_ok()),
            "only swept runs are spared"
        );
        (report.terminated.len(), spared)
    }

    /// The ended runs among the sorted `found` that this store ran and whose
    /// processes no live agent holds. One whose recorded hand-ups stop short
    /// of a holder, as a crash before a reap leaves them, is settled by its
    /// ancestry and that recorded; one that cannot be read is spared.
    fn unheld_runs(&self, found: &[ProcessOwner]) -> Vec<ProcessOwner> {
        debug_assert!(found.is_sorted(), "found runs are sorted");
        let hold = self.hold();
        let mut unheld = Vec::new();
        for run in found.iter().copied().filter(|run| self.ended_here(*run)) {
            match self.settle_holder(&hold, run) {
                Holder::Nobody => unheld.push(run),
                Holder::Live(holder) => {
                    tracing::info!(%run, %holder, "a completed run's processes stay with the live agent that holds them");
                }
                Holder::Unknown => {
                    tracing::warn!(%run, "cannot tell who holds the run's processes; sparing them");
                }
            }
        }
        assert!(unheld.len() <= found.len(), "only found runs are swept");
        unheld
    }

    /// Whether `run` is of an agent this store ran and is over. Another
    /// daemon's agents carry tags too, and an imported agent ran elsewhere;
    /// neither is ours to stop, and a live run's processes are its own.
    fn ended_here(&self, run: ProcessOwner) -> bool {
        match self.store.agent(run.agent) {
            Ok(Some(row)) if matches!(row.status, AgentStatus::Imported { .. }) => false,
            Ok(Some(row)) => {
                row.generation > run.generation
                    || (row.generation == run.generation && row.status.is_terminal())
            }
            Ok(None) => self.disposition(run).is_some(),
            Err(error) => {
                tracing::warn!(%run, %error, "cannot tell whether the run is ours and over; sparing its processes");
                false
            }
        }
    }

    /// The gates every engine and host command starts through, in the order
    /// a sweep holds them.
    fn spawn_gates(&self) -> Vec<aether_engine::SpawnGate> {
        let mut gates = vec![self.engine_spawns.clone()];
        gates.extend(self.tools.background().map(|jobs| jobs.spawn_gate()));
        gates
    }

    /// When the agent of each of `runs` entered its current status: that
    /// names its end, which a later wake and end would replace. An unreadable
    /// one is left out.
    fn current_ends(&self, runs: &[ProcessOwner]) -> HashMap<ProcessOwner, Option<Timestamp>> {
        let mut ends = HashMap::with_capacity(runs.len());
        for run in runs {
            match self.store.agent(run.agent) {
                Ok(row) => {
                    ends.insert(*run, row.and_then(|row| row.status_since));
                }
                Err(error) => {
                    tracing::warn!(%run, %error, "cannot read the ended agent; sparing its processes");
                }
            }
        }
        debug_assert!(ends.len() <= runs.len(), "an end per run at most");
        ends
    }

    /// Whether `run` is still over as it was when `since` was read: its agent
    /// was woken past it, which is for good, or is still in the end `since`
    /// names. A missing row has ended for good; an unreadable `since` spares it.
    fn still_in_end(&self, run: ProcessOwner, since: Option<&Option<Timestamp>>) -> bool {
        let Some(since) = since else {
            return false;
        };
        match self.store.agent(run.agent) {
            Ok(Some(row)) if row.generation > run.generation => true,
            Ok(Some(row)) => {
                row.generation == run.generation
                    && row.status.is_terminal()
                    && row.status_since == *since
            }
            Ok(None) => true,
            Err(error) => {
                tracing::warn!(%run, %error, "cannot tell whether the run is still over; sparing its processes");
                false
            }
        }
    }

    /// A failed agent can wake in place and hand up before this sweep signals.
    /// A hand-off supersedes the earlier stop even after another wake.
    fn still_stopping(&self, run: ProcessOwner, since: Option<&Option<Timestamp>>) -> bool {
        self.still_in_end(run, since)
            && !matches!(self.disposition(run), Some(Disposition::HandedTo(_)))
    }

    /// Whether `run` is over: its agent ended in it, or was woken past it. A
    /// restart in place means its processes are its new engine's.
    fn run_ended(&self, run: ProcessOwner) -> bool {
        match self.store.agent(run.agent) {
            Ok(Some(row)) => row.generation != run.generation || row.status.is_terminal(),
            Ok(None) => true,
            Err(error) => {
                tracing::warn!(%run, %error, "cannot tell whether the run is over; sparing its processes");
                false
            }
        }
    }

    fn record_processes_reaped(
        &self,
        run: ProcessOwner,
        report: &aether_engine::reap::ReapReport,
    ) -> crate::Result<()> {
        assert!(!report.is_empty(), "nothing reaped is not recorded");
        let agent = run.agent;
        let Some(row) = self.store.agent(agent)? else {
            return Ok(());
        };
        let payload = serde_json::json!({
            "generation": run.generation,
            "terminated": report.terminated.len(),
            "killed": report.killed.len(),
            "pids": report.terminated,
            "killed_pids": report.killed,
            "survived": report.survived,
        });
        let kind = EventKind::Custom {
            name: PROCESSES_REAPED_EVENT.to_owned(),
            payload,
        };
        self.apply(
            Commit::new().event(
                EventDraft::new(Actor::System, kind)
                    .agent(agent)
                    .run(row.run),
            ),
        )?;
        Ok(())
    }
}

/// Give `owner` the background jobs of each of `from`; those still running.
fn hand_up_jobs(
    jobs: &BackgroundProcesses,
    from: &[AgentId],
    owner: AgentId,
) -> Result<Vec<ProcessStatus>> {
    let mut handed = Vec::new();
    for agent in from {
        assert_ne!(*agent, owner, "an agent hands nothing to itself");
        handed.extend(jobs.hand_up(*agent, owner).map_err(|error| {
            RuntimeError::Invalid(format!(
                "could not transfer {agent}'s background jobs to {owner}: {error}"
            ))
        })?);
    }
    Ok(handed)
}

/// What the new owner reads: what runs for it now, and when it stops.
/// `jobs` are each a background job's id and command line.
fn hand_up_message(
    agent: AgentId,
    processes: &[AgentProcess],
    jobs: &[(String, String)],
) -> String {
    use std::fmt::Write as _;

    let mut text = format!(
        "Agent {agent} completed and handed you what it left running. It is stopped \
         when you end with no live ancestor, are cancelled or fail; a daemon \
         restart leaves it running. Stop it sooner with `kill <pid>`."
    );
    if !jobs.is_empty() {
        text.push_str("\nBackground shell jobs, now yours to read and stop:");
        for (id, command) in jobs {
            let _ = write!(text, "\n- {id}: {command}");
        }
    }
    if !processes.is_empty() {
        text.push_str("\nProcesses (pid: command):");
        for process in processes.iter().take(HANDED_UP_LISTED) {
            let _ = write!(text, "\n- {}: {}", process.pid, process.command);
        }
        let rest = processes.get(HANDED_UP_LISTED..).unwrap_or_default();
        if !rest.is_empty() {
            let _ = write!(text, "\n- and {} more, by pid:", rest.len());
            for process in rest {
                let _ = write!(text, " {}", process.pid);
            }
        }
    }
    text
}

#[cfg(test)]
mod tests;
