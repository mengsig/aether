use super::RESTART_TRANSCRIPT_TAIL;
use crate::{CommitHold, Result, Runtime, RuntimeError};
use aether_core::agent::{Agent, AgentConfig, AgentStats, AgentStatus, AgentStatusKind};
use aether_core::checkpoint::{Checkpoint, CheckpointProvenance};
use aether_core::event::{Actor, CompactionTrigger, EventDraft, EventKind};
use aether_core::id::{AgentId, CheckpointId};
use aether_core::inbox::InboxKind;
use aether_core::task::{Task, TaskStatus};
use aether_core::time::{Timestamp, now};
use aether_store::{Commit, Mutation};

pub(crate) const COMPACTION_WAKE: &str = "compaction requested";

impl Runtime {
    /// Fold older context promptly; a manual request alone needs no reply.
    /// Model-requested checkpoints still continue the agent's work.
    pub fn request_compaction(&self, id: AgentId, by: Actor) -> Result<()> {
        let hold = self.hold();
        let mut agent = self
            .store
            .agent(id)?
            .ok_or_else(|| RuntimeError::NotFound(id.to_string()))?;
        if agent.status.is_terminal() {
            return Err(RuntimeError::Invalid(format!(
                "agent {id} is {}",
                agent.status.kind()
            )));
        }
        // A handoff already owes a full checkpoint. A later explicit request
        // must not replace it with an ordinary, tail-retaining compaction.
        let handoff_pending = matches!(
            crate::turn::compaction_pending(self, id)?,
            Some(CompactionTrigger::Handoff { .. })
        );
        if handoff_pending && agent.status.kind() != AgentStatusKind::Waiting {
            return Ok(());
        }
        let mut commit = Commit::new();
        if !handoff_pending {
            commit.push_event(
                EventDraft::new(
                    by.clone(),
                    EventKind::CompactionRequested {
                        trigger: CompactionTrigger::Explicit { by: by.clone() },
                    },
                )
                .agent(id)
                .run(agent.run),
            );
        }
        // Running turns compact at their next context assembly or when they end;
        // a wake would steer the native model.
        self.ready_for_compaction(&hold, &mut commit, &mut agent, by)?;
        self.apply_held(hold, commit)?;
        Ok(())
    }

    /// Ready a waiting agent for its owed fold, keeping the wait it returns to.
    pub(crate) fn ready_for_compaction(
        &self,
        hold: &CommitHold<'_>,
        commit: &mut Commit,
        agent: &mut Agent,
        by: Actor,
    ) -> Result<()> {
        debug_assert!(!agent.status.is_terminal());
        if let AgentStatus::Waiting { condition } = &agent.status {
            agent.resume_wait = Some(condition.clone());
            agent.transition(AgentStatus::Ready, now())?;
            commit.push_mutation(Mutation::UpsertAgent(agent.clone()));
        }
        if agent.status.kind() != AgentStatusKind::Ready {
            return Ok(());
        }
        let wake = self.push_inbox(
            hold,
            commit,
            agent,
            InboxKind::Wake {
                reason: COMPACTION_WAKE.into(),
            },
            by,
        )?;
        debug_assert_eq!(wake.agent_id, agent.id);
        Ok(())
    }

    /// VISION §3.8: recreate a Failed or Cancelled agent from its last
    /// checkpoint and the tail of its transcript, as a new agent linked to
    /// the old one in both directions. The old agent is left as it ended;
    /// its spend stays on its own record, so nothing is counted twice.
    pub fn restart_agent(&self, id: AgentId, by: Actor) -> Result<Agent> {
        self.restart_agent_keyed(id, by, None)
    }

    pub fn restart_agent_keyed(
        &self,
        id: AgentId,
        by: Actor,
        submission: Option<aether_core::idempotency::Submission>,
    ) -> Result<Agent> {
        // The successor link is read here and written by the commit below, so
        // the read happens under the hold: two restarts racing on one agent
        // would otherwise both see no successor and both create one.
        let hold = self.hold();
        if let Some(receipt) = self.replay_receipt(&hold, submission.as_ref())? {
            return Ok(receipt);
        }
        let mut old = self
            .store
            .agent(id)?
            .ok_or_else(|| RuntimeError::NotFound(id.to_string()))?;
        match old.status.kind() {
            AgentStatusKind::Failed | AgentStatusKind::Cancelled => {}
            other => {
                return Err(RuntimeError::Invalid(format!(
                    "agent {id} is {other}; only a failed or cancelled agent is restarted"
                )));
            }
        }
        if let Some(successor) = old.restarted_as {
            return Err(RuntimeError::Invalid(format!(
                "agent {id} was already restarted as {successor}"
            )));
        }
        // The successor stays in the subsystem its predecessor was created under.
        let subsystem = self.store.agent_subsystem(id)?;
        self.refuse_collected_workspace(&old)?;
        self.models.resolve(&old.model)?;
        self.check_recovery_parent(&old)?;

        let at = now();
        // Everything the new agent inherits was committed before this point,
        // so this is where its own transcript begins.
        let boundary = self.store.last_seq()?;
        let source = self.store.latest_checkpoint(id)?;
        let carried = self.store.transcript(
            id,
            source.as_ref().map(|c| c.provenance.to_seq).unwrap_or(0),
        )?;
        let tail = &carried[carried.len().saturating_sub(RESTART_TRANSCRIPT_TAIL)..];

        let new_id = AgentId::new();
        let checkpoint = source.map(|c| Checkpoint {
            id: CheckpointId::new(),
            agent_id: new_id,
            version: c.version,
            draft: c.draft,
            provenance: CheckpointProvenance {
                from_seq: c.provenance.from_seq,
                // The copy stands for everything up to the restart: the new
                // agent has no history of its own before that.
                to_seq: boundary,
                source_snapshot: c.provenance.source_snapshot,
                compactor_model: c.provenance.compactor_model,
                previous: Some(c.id),
                trigger: c.provenance.trigger,
            },
            created_at: at,
        });
        let mut agent = Agent {
            id: new_id,
            parent: old.parent,
            role: old.role.clone(),
            name: old.name.clone(),
            scope: old.scope.clone(),
            model: old.model.clone(),
            fallbacks: old.fallbacks.clone(),
            status: AgentStatus::Created,
            // A restart is the person asking for work to resume; like any new
            // agent it starts unpaused.
            paused: false,
            paused_via: None,
            current_task: None,
            archived: false,
            inbox_cursor: 0,
            checkpoint: checkpoint.as_ref().map(|c| c.id),
            // An engine session belongs to the run that failed; the new agent
            // starts a fresh one from the checkpoint.
            engine_session: None,
            engine_usage: None,
            engine_sent: None,
            status_since: Some(at),
            resume_wait: None,
            restarted_from: Some(old.id),
            restarted_as: None,
            generation: 0,
            engine_alive: false,
            last_event_at: None,
            config: AgentConfig {
                // The usual reason to restart is the hard stop that fired.
                // Carrying a deadline that has already passed would fail the
                // successor on the very next tick.
                deadline: old.config.deadline.filter(|d| at < *d),
                // As creation stores it: a predecessor too old to say is headless.
                interactive: Some(old.config.interactive == Some(true)),
                ..old.config.clone()
            },
            stats: AgentStats::default(),
            run: old.run,
            created_at: at,
            updated_at: at,
        };

        let mut commit = Commit::new();
        let (parent_id, run) = (agent.parent, agent.run);
        let base = |kind: EventKind| {
            EventDraft::new(by.clone(), kind)
                .agent(new_id)
                .parent(parent_id)
                .run(run)
        };
        commit.push_event(base(EventKind::AgentCreated {
            role: agent.role.clone(),
            name: agent.name.clone(),
            parent: agent.parent,
            model: agent.model.clone(),
            fallbacks: agent.fallbacks.clone(),
            scope: agent.scope.clone(),
        }));
        // §17 line 7: a person's message is never lost. Anything the old
        // agent was given and never read reaches its successor.
        let carried_inbox = self.store.inbox(old.id, old.inbox_cursor)?;
        let restarted = EventKind::AgentRestarted {
            from: old.id,
            to: new_id,
            checkpoint: agent.checkpoint,
            transcript_tail: tail.len(),
            transcript_dropped: carried.len() - tail.len(),
            inbox_carried: carried_inbox.len(),
            dropped_deadline: old
                .config
                .deadline
                .filter(|d| agent.config.deadline.as_ref() != Some(d)),
        };
        commit.push_event(base(restarted.clone()));
        // The same fact on the old agent, so its stream shows where it went.
        commit.push_event(
            EventDraft::new(by.clone(), restarted)
                .agent(old.id)
                .parent(old.parent)
                .run(old.run),
        );
        for entry in tail {
            commit.push_event(base(EventKind::AgentMessage {
                role: entry.message.role,
                content: entry.message.content.clone(),
                // The invocation belongs to the old agent; this agent never
                // made that call.
                invocation: None,
            }));
        }
        if let Some(checkpoint) = checkpoint {
            commit.push_mutation(Mutation::PutCheckpoint(checkpoint));
        }

        // A restart is only useful if the work is picked up again: the old
        // task ended with the old agent, so the new one gets its own.
        if let Some(old_task) = old
            .current_task
            .and_then(|t| self.store.task(t).transpose())
        {
            let old_task = old_task?;
            let mut task = Task::new(old_task.objective.clone(), by.clone(), run, at);
            task.owner = Some(new_id);
            task.parent_task = old_task.parent_task;
            task.priority = old_task.priority;
            task.dependencies = old_task.dependencies.clone();
            task.transition(TaskStatus::Assigned, at)?;
            agent.current_task = Some(task.id);
            commit.push_event(
                base(EventKind::TaskCreated {
                    objective: task.objective.clone(),
                    parent_task: task.parent_task,
                    dependencies: task.dependencies.clone(),
                    priority: task.priority,
                })
                .task(task.id),
            );
            commit.push_event(base(EventKind::TaskAssigned { owner: new_id }).task(task.id));
            commit.push_mutation(Mutation::UpsertTask(task));
        }

        for item in carried_inbox {
            self.push_inbox(&hold, &mut commit, &agent, item.kind, by.clone())?;
        }
        agent.transition(AgentStatus::Ready, at)?;
        commit.push_event(base(EventKind::AgentReady));
        commit.push_mutation(Mutation::CreateAgent {
            agent: agent.clone(),
            subsystem,
        });
        old.restarted_as = Some(new_id);
        old.updated_at = at;
        commit.push_mutation(Mutation::UpsertAgent(old));
        self.commit_receipt(hold, commit, submission.as_ref(), &agent)?;
        Ok(agent)
    }

    /// Bring an ended agent back in place: same id, transcript, checkpoint
    /// and engine session, so the same context. A failure stays in its
    /// history (`agent.failed`, and the task that ended with it), and so does
    /// a completion, whose task stays completed. A completed agent wakes as
    /// its next run: what it left running went to an ancestor or was stopped
    /// when it completed, and is not this run's (`ProcessOwner`).
    ///
    /// Unlike `restart_agent` no successor is created: the point is to talk
    /// to the agent that ended, not to a copy of its last few messages.
    pub fn wake_agent(&self, id: AgentId, by: Actor) -> Result<Agent> {
        // Under the hold: a turn winding down, a restart or a second wake
        // racing on this row must either see this write or precede it.
        let mut hold = self.hold();
        if let Some(agent) = self.store.agent(id)?
            && self.completion_awaits_reap(&agent)
        {
            drop(hold);
            self.reap_ended_agent(super::PendingReap(Some(agent.process_owner())));
            hold = self.hold();
        }
        let (agent, commit) = self.prepare_wake(&hold, id, &by)?;
        // Not inside a sweep round: one that found the agent ended has signalled
        // before this lands, and one after spares it, as it ends again or not.
        self.engine_spawns
            .outside_holds(|| self.apply_held(hold, commit))?;
        Ok(agent)
    }

    /// The woken agent and the commit that wakes it, for the caller to apply
    /// under `hold` outside the sweep rounds, alone or with what it delivers.
    pub(crate) fn prepare_wake(
        &self,
        hold: &CommitHold<'_>,
        id: AgentId,
        by: &Actor,
    ) -> Result<(Agent, Commit)> {
        let mut agent = self
            .store
            .agent(id)?
            .ok_or_else(|| RuntimeError::NotFound(id.to_string()))?;
        let ended = Ended::of(&agent.status).ok_or_else(|| {
            RuntimeError::Invalid(format!(
                "agent {id} is {}; only a failed or completed agent is woken",
                agent.status.kind()
            ))
        })?;
        self.refuse_unwakeable(hold, &agent)?;
        self.refuse_unsettled_end(&agent)?;
        let generation = agent.generation;
        let at = now();
        let (parent, run) = (agent.parent, agent.run);
        let base = |kind: EventKind| {
            EventDraft::new(by.clone(), kind)
                .agent(id)
                .parent(parent)
                .run(run)
        };
        let mut commit = Commit::new();
        if self.reopen(&mut agent)? {
            commit.push_event(base(EventKind::AgentArchived { archived: false }));
        }
        let (reason, note) = ended.wake(&mut agent, by, at)?;
        assert_eq!(
            agent.generation > generation,
            ended == Ended::Completed,
            "only a wake past a completion starts a new run"
        );
        commit.push_event(base(EventKind::AgentResumed {
            reason: format!("woken by {} {reason}", by.label()),
            via: None,
        }));
        // Ready alone runs nothing when the last word was the agent's own
        // (`has_work`); the wake item is what gives it a turn, and says why.
        let wake = InboxKind::Wake { reason: note };
        self.push_inbox(hold, &mut commit, &agent, wake, by.clone())?;
        commit.push_mutation(Mutation::UpsertAgent(agent.clone()));
        Ok((agent, commit))
    }

    /// Make the ended `agent` ready to take work again, short of its status.
    /// Returns whether it was archived, which the caller records.
    fn reopen(&self, agent: &mut Agent) -> Result<bool> {
        assert!(
            agent.status.is_terminal(),
            "only an ended agent is reopened"
        );
        // The task ended with the agent and stays ended: it is the record of
        // what happened. Clearing the slot is what lets the agent take a new one.
        if let Some(task_id) = agent.current_task
            && self
                .store
                .task(task_id)?
                .is_some_and(|t| t.status.is_terminal())
        {
            agent.current_task = None;
        }
        // A live agent is never archived (`archive_agents` refuses one).
        let was_archived = std::mem::take(&mut agent.archived);
        // Like a restart: the person is asking for work to resume.
        agent.paused = false;
        agent.paused_via = None;
        agent.resume_wait = None;
        debug_assert!(!agent.archived && !agent.paused);
        Ok(was_archived)
    }

    pub(crate) fn completion_awaits_reap(&self, agent: &Agent) -> bool {
        matches!(agent.status, AgentStatus::Completed { .. })
            && self.awaiting_reap.lock().contains(&agent.process_owner())
    }

    fn refuse_unsettled_end(&self, agent: &Agent) -> Result<()> {
        let run = agent.process_owner();
        if self.awaiting_reap.lock().contains(&run)
            && (matches!(agent.status, AgentStatus::Completed { .. })
                || self.holds_handed_processes(run))
        {
            return Err(RuntimeError::Invalid(format!(
                "agent {}'s process cleanup is still being settled; wake it again in a moment",
                agent.id
            )));
        }
        Ok(())
    }

    /// Why an ended agent cannot be woken right now, if it cannot. Each
    /// refusal names what to do instead; none of them is a wake that would
    /// only be undone by the next scheduler tick.
    fn refuse_unwakeable(&self, hold: &CommitHold<'_>, agent: &Agent) -> Result<()> {
        let id = agent.id;
        if !matches!(agent.status, AgentStatus::Completed { .. })
            && self.sched.lock().running.contains_key(&id)
        {
            return Err(RuntimeError::Invalid(format!(
                "agent {id}'s last turn is still winding down; wake it again in a moment"
            )));
        }
        if let Some(successor) = agent.restarted_as {
            return Err(RuntimeError::Invalid(format!(
                "agent {id} was restarted as {successor}; that agent carries on for it"
            )));
        }
        // Its own pending cancellation, or an ancestor's, would cancel it
        // again as soon as the subtree walk repeats.
        crate::cancellation::check_parent(self, hold, id)?;
        self.refuse_collected_workspace(agent)?;
        self.models.resolve(&agent.model)?;
        self.check_recovery_parent(agent)?;
        // A limit that already stopped it would stop it again on the next
        // tick: the person raises it first, then wakes. Same three checks
        // as `start_turn`, since that is where the next turn would die.
        if let Some(reason) = agent.deadline_passed(now()) {
            return Err(RuntimeError::Invalid(format!(
                "agent {id} is past its {reason}; extend it before waking"
            )));
        }
        if let Some(max) = agent.config.max_turns
            && agent.stats.turns >= max
        {
            return Err(RuntimeError::Invalid(format!(
                "agent {id} is at its turn limit of {max}; raise it before waking"
            )));
        }
        if agent.config.token_budget.is_some() || agent.config.cost_budget.is_some() {
            let subtree = self.store.subtree_agents(id)?;
            let usage = aether_core::budget::subtree_usage(&subtree)
                .get(&id)
                .copied()
                .unwrap_or_default();
            if let Some(reason) = agent.budget_exceeded(&usage) {
                return Err(RuntimeError::Invalid(format!(
                    "agent {id} is over its {reason}; raise it before waking"
                )));
            }
        }
        Ok(())
    }

    /// Recovery re-admits a terminal child after changes to the live subtree
    /// could have tightened its parent without changing the child's row.
    fn check_recovery_parent(&self, agent: &Agent) -> Result<()> {
        debug_assert!(agent.status.is_terminal());
        let Some(parent_id) = agent.parent else {
            return Ok(());
        };
        let parent = self.live_agent(parent_id, "parent for recovery")?;
        debug_assert_ne!(agent.id, parent.id);
        if let Some(field) = self.scope_widened_for_existing(&agent.scope, agent, &parent)? {
            return Err(RuntimeError::Invalid(format!(
                "agent {}'s scope is wider than parent {parent_id}'s on `{field}`; \
                 narrow the child before recovery",
                agent.id,
            )));
        }
        if let Some(refusal) = self.ancestor_approval_refusal(agent)? {
            return Err(RuntimeError::Invalid(refusal));
        }
        Ok(())
    }
}

/// Where advice addressed to the operator starts in a failure: every such
/// clause trails the cause and names an `aether` command for them to run.
const OPERATOR_ADVICE: [&str; 2] = ["; run `aether ", ". Run `aether "];

/// How an agent that can be woken ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ended {
    Failed(String),
    Completed,
}

impl Ended {
    fn of(status: &AgentStatus) -> Option<Self> {
        match status {
            AgentStatus::Failed { error } => Some(Self::Failed(error.clone())),
            AgentStatus::Completed { .. } => Some(Self::Completed),
            _ => None,
        }
    }

    /// Make `agent` ready again: in place after a failure, as its next run
    /// after a completion. Returns why, for the record, and what it is told.
    fn wake(&self, agent: &mut Agent, by: &Actor, at: Timestamp) -> Result<(String, String)> {
        assert!(agent.status.is_terminal(), "only an ended agent is woken");
        let woken = match self {
            Self::Failed(error) => {
                agent.transition(AgentStatus::Ready, at)?;
                (format!("after failing: {error}"), wake_note(error))
            }
            Self::Completed => {
                agent.revive(at)?;
                let note = completed_wake_note(agent, by);
                ("after completing".to_owned(), note)
            }
        };
        debug_assert_eq!(agent.status, AgentStatus::Ready);
        Ok(woken)
    }
}

/// What a completed agent reads when it is woken: who woke it, that its task
/// stays completed, and that what it left running is no longer its own.
pub(crate) fn completed_wake_note(agent: &Agent, by: &Actor) -> String {
    let waker = match by {
        Actor::Agent { id } => format!("Agent {id} resumed you with a message"),
        _ => "The operator woke you".to_owned(),
    };
    let report = match agent.parent {
        Some(parent) => format!(
            " Your final answer is no longer delivered as a result: report with `send_message` to {parent}."
        ),
        None => String::new(),
    };
    format!(
        "You completed your task and ended. {waker}: carry on from your history and any newer \
         messages. That task stays completed.{report} What you left running when you completed \
         is no longer yours: it was handed to an ancestor or stopped."
    )
}

/// What a woken agent is told about its failure: the cause without the
/// operator's advice, which is not for it to act on, and to retry its work.
pub(crate) fn wake_note(error: &str) -> String {
    let cut = OPERATOR_ADVICE
        .iter()
        .filter_map(|advice| error.find(advice))
        .min()
        .unwrap_or(error.len());
    let cause = error[..cut].trim_end_matches(['.', ' ']);
    format!(
        "Your previous turn failed: {cause}. The operator woke you to try again: retry the \
         work you were doing, from your history and any newer messages. Any task you had \
         ended with that failure."
    )
}

#[cfg(test)]
mod tests {
    use super::wake_note;

    #[test]
    fn a_wake_note_drops_the_advice_meant_for_the_operator() {
        let failures = [
            "Agent a turn failed: sqlite: database is locked; run `aether doctor` and `aether diagnose` before retrying with `aether wake a`",
            "Agent a recovery is quarantined: bad row. Run `aether doctor` and `aether diagnose`; inspect surviving tool processes before `aether resume a`.",
        ];
        for failure in failures {
            let note = wake_note(failure);
            assert!(!note.contains("`aether "), "{note}");
            assert!(
                note.starts_with("Your previous turn failed: Agent a "),
                "{note}"
            );
            assert!(note.contains("retry the work"), "{note}");
        }
    }

    #[test]
    fn a_wake_note_keeps_a_failure_with_no_advice_whole() {
        let note = wake_note("model error: the provider refused the request.");
        assert!(
            note.contains("failed: model error: the provider refused the request. The operator"),
            "{note}"
        );
    }
}
