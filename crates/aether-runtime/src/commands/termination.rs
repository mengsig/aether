use super::PendingReap;
use crate::{CommitHold, Result, Runtime, RuntimeError};
use aether_core::agent::{Agent, AgentStatus};
use aether_core::event::{Actor, EventDraft, EventKind};
use aether_core::id::AgentId;
use aether_core::inbox::InboxKind;
use aether_core::task::{TaskResult, TaskStatus};
use aether_core::time::now;
use aether_store::{AgentFilter, Commit, Mutation};

impl Runtime {
    /// Stop the running turn but keep the agent: it records what it has so
    /// far and waits for the next message. False when no turn was running.
    pub fn interrupt_agent(&self, id: AgentId, by: Actor) -> Result<bool> {
        self.interrupt_agent_keyed(id, by, None)
    }

    pub fn interrupt_agent_keyed(
        &self,
        id: AgentId,
        by: Actor,
        submission: Option<aether_core::idempotency::Submission>,
    ) -> Result<bool> {
        let hold = self.hold();
        if let Some(receipt) = self.replay_receipt(&hold, submission.as_ref())? {
            return Ok(receipt);
        }
        let agent = self
            .store
            .agent(id)?
            .ok_or_else(|| RuntimeError::NotFound(id.to_string()))?;
        if agent.status.is_terminal() {
            return Err(RuntimeError::Invalid(format!(
                "agent {id} is {}",
                agent.status.kind()
            )));
        }
        let token = self
            .sched
            .lock()
            .running
            .get(&id)
            .map(|r| r.interrupt.clone());
        let was_running = token.is_some();
        self.commit_receipt(hold, Commit::new(), submission.as_ref(), &was_running)?;
        if let Some(token) = token {
            tracing::info!(agent = %id, by = %by.label(), "turn interrupted");
            token.cancel();
        }
        Ok(was_running)
    }

    /// Cancel an agent and everything beneath it.
    pub fn cancel_agent(&self, id: AgentId, reason: Option<String>, by: Actor) -> Result<()> {
        crate::cancellation::request(self, id, reason, by)?;
        crate::cancellation::process(self, id)
    }

    pub fn cancel_agent_keyed(
        &self,
        id: AgentId,
        reason: Option<String>,
        by: Actor,
        submission: Option<aether_core::idempotency::Submission>,
    ) -> Result<()> {
        let hold = self.hold();
        if let Some(receipt) = self.replay_receipt(&hold, submission.as_ref())? {
            return Ok(receipt);
        }
        let commit = crate::cancellation::prepare(self, &hold, id, reason, by)?;
        self.commit_receipt(hold, commit, submission.as_ref(), &())?;
        crate::cancellation::process(self, id)
    }

    pub(crate) fn cancel_agent_now(
        &self,
        id: AgentId,
        reason: Option<String>,
        by: Actor,
    ) -> Result<()> {
        let hold = self.hold();
        let agent = self
            .store
            .agent(id)?
            .ok_or_else(|| RuntimeError::NotFound(id.to_string()))?;
        if agent.status.is_terminal() {
            drop(hold);
            return self.cancel_live_children(id, by);
        }
        // A running turn is cancelled cooperatively; the turn records the outcome.
        let running = self.sched.lock().running.get_mut(&id).map(|running| {
            running
                .cancel_request
                .get_or_insert_with(|| crate::CancelRequest {
                    by: by.clone(),
                    reason: reason.clone(),
                });
            running.cancel.clone()
        });
        if let Some(token) = running {
            drop(hold);
            token.cancel();
        } else {
            let mut commit = Commit::new();
            let reap = self.terminate_agent(
                &hold,
                &mut commit,
                agent,
                AgentStatus::Cancelled {
                    reason: reason.clone(),
                },
                by.clone(),
            )?;
            self.apply_held(hold, commit)?;
            self.reap_ended_agent(reap);
        }
        self.cancel_live_children(id, by)
    }

    /// Cancel every live descendant of `id`, at any depth. Cooperative
    /// turns may settle after the first walk, so turn completion repeats it.
    /// The durable request remains pending until the entire subtree is terminal.
    /// This also works after the root itself has already ended.
    ///
    /// Fetches ALL children, not just live ones: a child that already ended
    /// (completed, failed) is not itself cancelled, but the walk passes
    /// through it transparently to reach a live grandchild beneath it -
    /// cancelling a subtree ends every live agent in it, regardless of a
    /// finished intermediate. Terminates
    /// because parentage is a tree: each recursive call strictly descends.
    pub(crate) fn cancel_live_children(&self, id: AgentId, by: Actor) -> Result<()> {
        for child in self.store.agents(&AgentFilter {
            parent: Some(id),
            ..Default::default()
        })? {
            if child.status.is_terminal() {
                self.cancel_live_children(child.id, by.clone())?;
            } else {
                self.cancel_agent_now(
                    child.id,
                    Some(format!("parent {id} cancelled")),
                    by.clone(),
                )?;
            }
        }
        Ok(())
    }

    /// Move an agent to a terminal state, settle its task, notify its parent,
    /// and release its lease. Appends to `commit`; the caller applies it and
    /// then reaps the agent with the returned handle.
    pub(crate) fn terminate_agent(
        &self,
        hold: &CommitHold<'_>,
        commit: &mut Commit,
        agent: Agent,
        status: AgentStatus,
        by: Actor,
    ) -> Result<PendingReap> {
        self.terminate_agent_with_result(hold, commit, agent, status, by, None)
    }

    pub(crate) fn terminate_agent_with_result(
        &self,
        hold: &CommitHold<'_>,
        commit: &mut Commit,
        mut agent: Agent,
        status: AgentStatus,
        by: Actor,
        implicit: Option<TaskResult>,
    ) -> Result<PendingReap> {
        assert!(
            implicit
                .as_ref()
                .is_none_or(|result| result.ended_without_completion)
        );
        assert!(implicit.is_none() || matches!(status, AgentStatus::Completed { .. }));
        // Callers can carry a stale in-flight row. The hold makes this check
        // and every resulting delivery one terminal-transition dedup fence.
        let stored = self.store.agent(agent.id)?;
        if stored.as_ref().is_some_and(|row| row.status.is_terminal()) {
            return Ok(PendingReap(None));
        }
        // A row read before a wake past a completion would end the wrong run.
        if let Some(row) = stored.filter(|row| row.generation != agent.generation) {
            return Err(RuntimeError::Invalid(format!(
                "agent {} is in run {} of its processes, not run {}; read it again",
                agent.id, row.generation, agent.generation
            )));
        }
        self.settle_deferred_descendants(hold, agent.id)?;
        let mut failure_notified = false;
        let mut structured = None;
        let status = match status {
            AgentStatus::Failed { error } => {
                structured = crate::exhaustion::provider_auth_failure(self, &agent, &error)?;
                let error = if let Some(diagnostic) =
                    crate::exhaustion::prepare(self, hold, commit, &agent, &error, &by)?
                {
                    failure_notified = true;
                    diagnostic
                } else {
                    failure_notified = crate::exhaustion::prepare_native_failure(
                        self, hold, commit, &agent, &error, &by,
                    )?;
                    error
                };
                AgentStatus::Failed { error }
            }
            other => other,
        };
        let at = now();
        let kind = match &status {
            AgentStatus::Completed { summary } => EventKind::AgentCompleted {
                summary: summary.clone(),
            },
            AgentStatus::Failed { error } => EventKind::AgentFailed {
                error: error.clone(),
            },
            AgentStatus::Cancelled { reason } => EventKind::AgentCancelled {
                reason: reason.clone(),
            },
            // Terminal, but not an ending: an agent becomes `imported` by
            // arriving in an export, never by finishing here. Naming it keeps
            // the `other` arm's "is not terminal" true.
            AgentStatus::Imported { .. } => {
                return Err(RuntimeError::Invalid(format!(
                    "agent {} cannot be ended as `imported`; that status is what an export \
                     arrives as",
                    agent.id
                )));
            }
            other => {
                return Err(RuntimeError::Invalid(format!(
                    "{} is not terminal",
                    other.kind()
                )));
            }
        };
        agent.transition(status.clone(), at)?;
        // Its stamp is current as it ends; subtree commands keep it so.
        if super::reopen::ended_quietly(&agent) {
            self.keep_stamps(commit, &[agent.id])?;
        }
        commit.push_event(
            EventDraft::new(by.clone(), kind)
                .agent(agent.id)
                .parent(agent.parent)
                .run(agent.run),
        );
        // An ended agent runs nothing more, so nothing it asked about may
        // stay answerable.
        self.expire_agent_approvals(hold, commit, &agent, &format!("agent {}", status.kind()))?;
        commit.push_mutation(Mutation::ClearLease(agent.id));
        commit.push_event(
            EventDraft::new(by.clone(), EventKind::LeaseReleased)
                .agent(agent.id)
                .run(agent.run),
        );
        // An agent that has ended fences nothing off any more (§15). The
        // hold comes off after the commit that records the release: the log
        // must never be behind what the fleet can already take.
        let quarantined = self.resources.quarantined_keys(agent.id);
        if !quarantined.is_empty() {
            commit.push_event(
                EventDraft::new(
                    by.clone(),
                    EventKind::ResourceReleased { keys: quarantined },
                )
                .agent(agent.id)
                .run(agent.run),
            );
        }

        if let Some(task_id) = agent.current_task
            && let Some(mut task) = self.store.task(task_id)?
            && !task.status.is_terminal()
        {
            let (task_status, task_kind, inbox_kind) = match &status {
                AgentStatus::Failed { error } => (
                    TaskStatus::Failed {
                        error: error.clone(),
                        structured: structured.clone(),
                    },
                    EventKind::TaskFailed {
                        error: error.clone(),
                        structured: structured.clone(),
                    },
                    InboxKind::TaskFailed {
                        task: task_id,
                        error: error.clone(),
                        structured,
                    },
                ),
                AgentStatus::Cancelled { reason } => (
                    TaskStatus::Cancelled {
                        reason: reason.clone(),
                    },
                    EventKind::TaskCancelled {
                        reason: reason.clone(),
                    },
                    InboxKind::TaskCancelled {
                        task: task_id,
                        reason: reason.clone(),
                    },
                ),
                AgentStatus::Completed { summary } => {
                    let result = implicit.unwrap_or_else(|| {
                        TaskResult::summary(summary.clone().unwrap_or_else(|| "completed".into()))
                    });
                    (
                        TaskStatus::Completed {
                            result: result.clone(),
                        },
                        EventKind::TaskCompleted {
                            result: result.clone(),
                        },
                        InboxKind::TaskCompleted {
                            task: task_id,
                            result,
                            agent: Some(agent.id),
                        },
                    )
                }
                _ => unreachable!("checked above"),
            };
            match task_status {
                TaskStatus::Completed { result } => {
                    crate::turn::mark_completed(&mut task, result, at)?
                }
                other => task.transition(other, at)?,
            }
            commit.push_event(
                EventDraft::new(by.clone(), task_kind)
                    .agent(agent.id)
                    .task(task_id)
                    .run(agent.run),
            );
            commit.push_mutation(Mutation::UpsertTask(task.clone()));
            self.notify_task_creator(hold, commit, &task, inbox_kind, by.clone())?;
        }
        if let (AgentStatus::Failed { error }, Some(parent_id)) = (&status, agent.parent)
            && !failure_notified
            && let Some(parent) = self.store.agent(parent_id)?
            && !parent.status.is_terminal()
        {
            self.push_inbox(
                hold,
                commit,
                &parent,
                InboxKind::ChildFailed {
                    agent: agent.id,
                    error: error.clone(),
                },
                by,
            )?;
        }
        let run = agent.process_owner();
        if matches!(status, AgentStatus::Completed { .. }) {
            self.prepare_process_completion(hold, commit, &agent);
        }
        commit.push_mutation(Mutation::UpsertAgent(agent));
        Ok(PendingReap(Some(run)))
    }
}

mod processes;
#[cfg(test)]
mod tests;

pub(crate) use processes::{Disposition, disposition_change};
