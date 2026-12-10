//! An explicit wake: a person or the parent brings a Failed agent back, or
//! reopens a Completed one, in place on a new task. The ended task keeps its
//! outcome. A message's revival of a worker that completed implicitly is
//! `prepare_wake`'s, on the task it completed, and unchanged by this.

use super::recovery::{ParentCheck, failure_cause};
use crate::{CommitHold, Result, Runtime, RuntimeError};
use aether_core::agent::{Agent, AgentStatus};
use aether_core::event::{Actor, CompactionTrigger, EventDraft, EventKind};
use aether_core::id::{AgentId, TaskId};
use aether_core::inbox::InboxKind;
use aether_core::task::{Task, TaskStatus};
use aether_core::time::{Timestamp, now};
use aether_store::{Commit, Mutation};

/// How much of the waking message becomes the new task's objective.
const OBJECTIVE_CHARS: usize = 300;
/// How much of an earlier summary or failure a wake note repeats.
const NOTE_QUOTE_CHARS: usize = 500;

/// An agent brought back by a wake, and the task it now has.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Reopened {
    pub agent: Agent,
    /// `None` when the agent had no ended task to follow up on.
    pub task: Option<TaskId>,
}

/// Who may wake an ended agent explicitly: a person or its parent.
fn may_wake(agent: &Agent, by: &Actor) -> bool {
    match by {
        Actor::User { .. } | Actor::Client { .. } => true,
        Actor::Agent { id } => agent.parent == Some(*id),
        _ => false,
    }
}

impl Runtime {
    /// Bring a Failed or Completed agent back in place, as a person or its
    /// parent asks. Unlike `restart_agent` no successor is created.
    pub fn wake_agent(&self, id: AgentId, by: Actor) -> Result<Agent> {
        Ok(self.wake_agent_with(id, by, None)?.agent)
    }

    /// [`Runtime::wake_agent`], delivering `message` in the same commit: it
    /// becomes the new task's objective and the agent's next input.
    pub fn wake_agent_with(
        &self,
        id: AgentId,
        by: Actor,
        message: Option<String>,
    ) -> Result<Reopened> {
        self.wake_agent_keyed(id, by, message, None)
    }

    /// [`Runtime::wake_agent_with`] a client can retry: under `submission`'s
    /// key a second identical wake returns the first one's outcome and opens
    /// no second task, even after the woken work ended.
    pub fn wake_agent_keyed(
        &self,
        id: AgentId,
        by: Actor,
        message: Option<String>,
        submission: Option<aether_core::idempotency::Submission>,
    ) -> Result<Reopened> {
        let message = message.filter(|text| !text.trim().is_empty());
        if let Some(text) = &message {
            super::messaging::check_text_size("message", text.len())?;
        }
        // Under the hold: a turn winding down, a restart, a cancellation or a
        // second wake racing on this row must either see this write or precede it.
        let mut hold = self.hold();
        if let Some(receipt) = self.replayed_wake(&hold, id, submission.as_ref())? {
            return Ok(receipt);
        }
        // A completed run's processes are settled before it wakes as its next run.
        let agent = self.explicitly_wakeable(id, &by)?;
        if let Some(pending) = self.prepare_reap_on_wake(&hold, &agent)? {
            drop(hold);
            self.reap_ended_agent(pending);
            hold = self.hold();
            if let Some(receipt) = self.replayed_wake(&hold, id, submission.as_ref())? {
                return Ok(receipt);
            }
        }
        let agent = self.explicitly_wakeable(id, &by)?;
        let mut commit = Commit::new();
        let reopened = self.reopen_held(&hold, agent, &by, message.as_deref(), &mut commit)?;
        if let Some(text) = message {
            let content = vec![aether_core::model::ContentBlock::text(text)];
            self.push_wake_message(&hold, &mut commit, &reopened.agent, content, &by)?;
        }
        // Not inside a sweep round: one that found the agent ended has signalled
        // before this lands, and one after spares it, as it ends again or not.
        self.engine_spawns
            .outside_holds(|| self.commit_receipt(hold, commit, submission.as_ref(), &reopened))?;
        Ok(reopened)
    }

    /// The first wake's outcome when `submission`'s key was already used.
    fn replayed_wake(
        &self,
        hold: &CommitHold<'_>,
        id: AgentId,
        submission: Option<&aether_core::idempotency::Submission>,
    ) -> Result<Option<Reopened>> {
        let receipt = self.replay_receipt::<Reopened>(hold, submission)?;
        if let Some(receipt) = &receipt {
            assert_eq!(
                receipt.agent.id, id,
                "a key is fingerprinted with its agent"
            );
        }
        Ok(receipt)
    }

    /// The agent `by` may wake now: Failed or Completed, and `by` a person or
    /// its parent.
    fn explicitly_wakeable(&self, id: AgentId, by: &Actor) -> Result<Agent> {
        let agent = self
            .store
            .agent(id)?
            .ok_or_else(|| RuntimeError::NotFound(id.to_string()))?;
        if !ended_quietly(&agent) {
            return Err(RuntimeError::Invalid(format!(
                "agent {id} is {}; only a failed or completed agent is woken",
                agent.status.kind()
            )));
        }
        if !may_wake(&agent, by) {
            return Err(RuntimeError::Invalid(format!(
                "agent {id} is {}; only its parent or a person can wake it",
                agent.status.kind()
            )));
        }
        debug_assert_eq!(agent.id, id);
        Ok(agent)
    }

    /// Adds to `commit` what brings `agent`, Failed or Completed, back to
    /// Ready: a new task after an ended one, the note saying why, and a cold
    /// start when it ended longer ago than the resume window. A Completed
    /// agent comes back as its next run, as a message's revival does.
    fn reopen_held(
        &self,
        hold: &CommitHold<'_>,
        mut agent: Agent,
        by: &Actor,
        message: Option<&str>,
        commit: &mut Commit,
    ) -> Result<Reopened> {
        let ended = agent.status.clone();
        assert!(
            ended_quietly(&agent),
            "only a failed or completed agent is reopened"
        );
        self.refuse_unwakeable(hold, &agent, ParentCheck::Reopen)?;
        self.settle_deferred_descendants(hold, agent.id)?;
        self.refuse_unsettled_end(&agent)?;
        let (generation, at) = (agent.generation, now());
        let ended_at = agent.status_since.unwrap_or(agent.updated_at);
        let ended_task = self.ended_task(&agent)?;
        let task = self.next_task(hold, commit, &mut agent, ended_task.as_ref(), by, message)?;
        let base = |agent: &Agent, kind: EventKind| {
            EventDraft::new(by.clone(), kind)
                .agent(agent.id)
                .parent(agent.parent)
                .run(agent.run)
        };
        // A live agent is never archived (`archive_agents` refuses one).
        if agent.archived {
            agent.archived = false;
            commit.push_event(base(&agent, EventKind::AgentArchived { archived: false }));
        }
        let mut note = reopen_note(&agent, &ended, by, ended_task.as_ref().map(|t| t.id), task);
        if let Some(cold) = self.cold_start(&mut agent, ended_at, at, &ended) {
            note.push(' ');
            note.push_str(&cold.note);
            if let Some(trigger) = cold.fold {
                commit.push_event(base(&agent, EventKind::CompactionRequested { trigger }));
            }
        }
        let held_via = self.pause_on_wake(&agent)?;
        (agent.paused, agent.paused_via) = (held_via.is_some(), held_via);
        agent.resume_wait = None;
        match ended {
            AgentStatus::Completed { .. } => agent.revive(at)?,
            _ => agent.transition(AgentStatus::Ready, at)?,
        }
        assert_eq!(
            agent.generation > generation,
            matches!(ended, AgentStatus::Completed { .. }),
            "only a wake past a completion starts a new run"
        );
        let reason = woken_reason(&agent, by, &ended);
        commit.push_event(base(&agent, EventKind::AgentResumed { reason, via: None }));
        // Ready alone runs nothing when the last word was the agent's own
        // (`has_work`); the wake item is what gives it a turn, and says why.
        let wake = InboxKind::Wake { reason: note };
        self.push_inbox(hold, commit, &agent, wake, by.clone())?;
        commit.push_mutation(Mutation::UpsertAgent(agent.clone()));
        debug_assert!(!agent.status.is_terminal());
        Ok(Reopened { agent, task })
    }

    /// The agent's task, if it ended: the record a follow-up is created after.
    fn ended_task(&self, agent: &Agent) -> Result<Option<Task>> {
        let Some(id) = agent.current_task else {
            return Ok(None);
        };
        let task = self
            .store
            .task(id)?
            .ok_or_else(|| RuntimeError::NotFound(id.to_string()))?;
        debug_assert_eq!(task.owner, Some(agent.id));
        Ok(task.status.is_terminal().then_some(task))
    }

    /// The task a reopened agent works on. A Completed agent, or one woken
    /// with a message, gets a new one; a bare wake of a Failed agent keeps
    /// the taskless retry: the slot is cleared so a host can assign one.
    fn next_task(
        &self,
        hold: &CommitHold<'_>,
        commit: &mut Commit,
        agent: &mut Agent,
        ended: Option<&Task>,
        by: &Actor,
        message: Option<&str>,
    ) -> Result<Option<TaskId>> {
        let message = message.map(str::trim).filter(|m| !m.is_empty());
        let completed = matches!(agent.status, AgentStatus::Completed { .. });
        let objective = match (message, ended) {
            (Some(text), _) => aether_model::http::truncate(text, OBJECTIVE_CHARS),
            (None, Some(old)) if completed => old.objective.clone(),
            (None, _) => {
                if ended.is_some() {
                    agent.current_task = None;
                }
                return Ok(None);
            }
        };
        let task = self.follow_up_task(hold, commit, agent, ended, by, objective)?;
        debug_assert_eq!(agent.current_task, Some(task));
        Ok(Some(task))
    }

    /// A new task for `agent`, reporting where its ended task `old` reported,
    /// or to `by` when it had none, so whoever delegated it hears the result.
    fn follow_up_task(
        &self,
        hold: &CommitHold<'_>,
        commit: &mut Commit,
        agent: &mut Agent,
        old: Option<&Task>,
        by: &Actor,
        objective: String,
    ) -> Result<TaskId> {
        assert!(!objective.trim().is_empty(), "a follow-up has an objective");
        let at = now();
        let creator = old.map_or_else(|| by.clone(), |old| old.creator.clone());
        let mut task = Task::new(objective, creator, agent.run, at);
        if let Some(old) = old {
            assert!(old.status.is_terminal(), "a follow-up comes after an end");
            task.parent_task = old.parent_task;
            task.priority = old.priority;
            task.references = old.references.clone();
        }
        task.owner = Some(agent.id);
        task.transition(TaskStatus::Assigned, at)?;
        let draft = |kind: EventKind| {
            EventDraft::new(by.clone(), kind)
                .agent(agent.id)
                .task(task.id)
                .run(agent.run)
        };
        commit.push_event(draft(EventKind::TaskCreated {
            objective: task.objective.clone(),
            parent_task: task.parent_task,
            dependencies: Vec::new(),
            priority: task.priority,
        }));
        commit.push_event(draft(EventKind::TaskAssigned { owner: agent.id }));
        commit.push_mutation(Mutation::UpsertTask(task.clone()));
        agent.current_task = Some(task.id);
        self.tell_overseers(hold, commit, agent, &task, by)?;
        debug_assert!(old.is_none_or(|old| old.id != task.id));
        Ok(task.id)
    }

    /// The live creator agent the follow-up reports to, and the live parent,
    /// learn of it, unless it was they who asked.
    fn tell_overseers(
        &self,
        hold: &CommitHold<'_>,
        commit: &mut Commit,
        agent: &Agent,
        task: &Task,
        by: &Actor,
    ) -> Result<()> {
        let creator = match task.creator {
            Actor::Agent { id } => Some(id),
            _ => None,
        };
        let mut told = Vec::with_capacity(2);
        for overseer in [creator, agent.parent].into_iter().flatten() {
            if told.contains(&overseer) || matches!(by, Actor::Agent { id } if *id == overseer) {
                continue;
            }
            told.push(overseer);
            let Some(overseer) = self.live_overseer(overseer)? else {
                continue;
            };
            debug_assert_ne!(overseer.id, agent.id);
            let reason = if creator == Some(overseer.id) {
                format!(
                    "{} was reopened on task {}; its result comes to you.",
                    agent.id, task.id
                )
            } else {
                format!("Your child {} was reopened on task {}.", agent.id, task.id)
            };
            let wake = InboxKind::Wake { reason };
            self.push_inbox(hold, commit, &overseer, wake, by.clone())?;
        }
        Ok(())
    }

    fn live_overseer(&self, id: AgentId) -> Result<Option<Agent>> {
        Ok(self.store.agent(id)?.filter(|a| !a.status.is_terminal()))
    }

    /// Whether a wake would still resume `agent` in its own session: it ended
    /// Completed or Failed inside the resume window, with no successor.
    pub(crate) fn resumable(&self, agent: &Agent, at: Timestamp) -> bool {
        if !ended_quietly(agent) || agent.restarted_as.is_some() {
            return false;
        }
        let window = self.models.config().retention.resume_window_days;
        let ended_at = agent.status_since.unwrap_or(agent.updated_at);
        (at - ended_at).num_days() < i64::from(window)
    }

    /// Past the resume window the engine session is dropped: the next turn
    /// rebuilds from the checkpoint and transcript, and the note says so.
    fn cold_start(
        &self,
        agent: &mut Agent,
        ended_at: Timestamp,
        at: Timestamp,
        ended: &AgentStatus,
    ) -> Option<ColdStart> {
        let window = self.models.config().retention.resume_window_days;
        let days = (at - ended_at).num_days().max(0);
        if days < i64::from(window) {
            return None;
        }
        // A new native session holds none of the old one's history: as on a
        // model change, the next turn first folds the transcript into a checkpoint.
        let fold = agent
            .engine_session
            .take()
            .map(|session| CompactionTrigger::Handoff {
                from: agent.model.clone(),
                to: agent.model.clone(),
                session: Some(session),
            });
        agent.engine_sent = None;
        debug_assert!(agent.engine_session.is_none(), "the old session is dropped");
        let last = match ended {
            AgentStatus::Completed { summary: Some(s) } => {
                format!(
                    " Your last summary: {}",
                    aether_model::http::truncate(s, NOTE_QUOTE_CHARS)
                )
            }
            _ => String::new(),
        };
        let note = format!(
            "You ended {days} days ago, past the {window}-day resume window, so this is a new \
             session rebuilt from your checkpoint and history.{last}"
        );
        Some(ColdStart { note, fold })
    }

    /// The parent must still admit the child: its scope, the approvals above
    /// it and its `max_parallel`. A parent that completed or failed still
    /// bounds it, as does each ended ancestor up to the nearest live one; a
    /// cancelled one's subtree stays ended.
    pub(super) fn check_reopen_parent(&self, agent: &Agent) -> Result<()> {
        let Some(parent_id) = agent.parent else {
            return Ok(());
        };
        let parent = self
            .store
            .agent(parent_id)?
            .ok_or_else(|| RuntimeError::NotFound(parent_id.to_string()))?;
        if ended_quietly(&parent) {
            self.check_ended_ancestry(agent, &parent)?;
        } else {
            self.check_recovery_parent(agent)?;
        }
        match self.parallel_refusal(&parent, agent.role.as_str())? {
            Some(refusal) => Err(RuntimeError::Invalid(refusal)),
            None => Ok(()),
        }
    }

    /// Under an ended parent, each link up to the nearest live ancestor must
    /// still nest: a live ancestor narrowed since never checked the ended ones.
    fn check_ended_ancestry(&self, agent: &Agent, parent: &Agent) -> Result<()> {
        let mut seen = std::collections::HashSet::from([agent.id]);
        self.check_parent_bounds(agent, parent)?;
        let mut child = parent.clone();
        while ended_quietly(&child) {
            assert!(
                seen.insert(child.id),
                "agent {} is its own ancestor",
                child.id
            );
            let Some(up) = child.parent else {
                return Ok(());
            };
            let ancestor = self
                .store
                .agent(up)?
                .ok_or_else(|| RuntimeError::NotFound(up.to_string()))?;
            // Cancelled or imported: its subtree stays ended.
            if ancestor.status.is_terminal() && !ended_quietly(&ancestor) {
                return Err(RuntimeError::Invalid(format!(
                    "agent {up} is {} and cannot be a parent for recovery",
                    ancestor.status.kind()
                )));
            }
            if let Some(field) = self.scope_widened_for_existing(&child.scope, &child, &ancestor)? {
                return Err(RuntimeError::Invalid(format!(
                    "agent {}'s scope is wider than its ancestor {up}'s on `{field}`; \
                     narrow the child before recovery",
                    child.id,
                )));
            }
            child = ancestor;
        }
        debug_assert!(
            !child.status.is_terminal(),
            "the walk ends at a live ancestor"
        );
        Ok(())
    }
}

/// What a wake past the resume window adds: the note, and the fold that
/// carries a dropped native session's history into a checkpoint.
struct ColdStart {
    note: String,
    fold: Option<CompactionTrigger>,
}

/// Completed or Failed: an end an explicit wake may undo.
pub(crate) fn ended_quietly(agent: &Agent) -> bool {
    matches!(
        agent.status,
        AgentStatus::Completed { .. } | AgentStatus::Failed { .. }
    )
}

/// The woken event's reason: who woke it, and the pause that still holds
/// it, if any, with the commands that lift it.
fn woken_reason(agent: &Agent, by: &Actor, ended: &AgentStatus) -> String {
    let woken = format!("woken by {} after it {}", by.label(), ended.kind());
    format!("{woken}{}", held_by(agent))
}

/// What a woken agent's resumed event adds when a subtree pause still holds
/// it: the agent the pause is rooted at, and the commands that lift it.
pub(super) fn held_by(agent: &Agent) -> String {
    debug_assert!(!agent.status.is_terminal(), "read after the wake");
    let Some(via) = agent.paused_via else {
        debug_assert!(!agent.paused, "a plain pause lapses with the end");
        return String::new();
    };
    assert!(agent.paused, "a subtree stamp is kept only on a held agent");
    let id = agent.id;
    format!(
        "; held by the pause on agent {via}: `aether resume {via} --subtree` lifts it, \
         or `aether resume {id}` this agent alone"
    )
}

/// Who brought the agent back, as the agent is told.
fn who(agent: &Agent, by: &Actor) -> String {
    match by {
        Actor::User { .. } | Actor::Client { .. } => "The operator".into(),
        Actor::Agent { id } if agent.parent == Some(*id) => format!("Your parent {id}"),
        Actor::Agent { id } => format!("Agent {id}"),
        _ => "Aether".into(),
    }
}

/// What a woken or reopened agent is told: why it is back, and on what task.
fn reopen_note(
    agent: &Agent,
    ended: &AgentStatus,
    by: &Actor,
    old: Option<TaskId>,
    new: Option<TaskId>,
) -> String {
    let who = who(agent, by);
    let on = new.map_or_else(String::new, |task| format!(" on task {task}"));
    match ended {
        AgentStatus::Failed { error } => failed_wake_note(error, &who, &on),
        _ => {
            let after =
                old.map_or_else(String::new, |task| format!(" after task {task} completed"));
            format!(
                "{who} reopened you{after}{on}. Your earlier result stands; read the newer \
                 messages and continue. What you left running when you completed is no \
                 longer yours: it was handed to an ancestor or stopped."
            )
        }
    }
}

/// What a woken agent is told about its failure: the cause without the
/// operator's advice, which is not for it to act on, and to retry its work.
fn failed_wake_note(error: &str, who: &str, on: &str) -> String {
    let cause = aether_model::http::truncate(failure_cause(error), NOTE_QUOTE_CHARS);
    format!(
        "Your previous turn failed: {cause}. {who} woke you{on}: retry the work you were \
         doing, from your history and any newer messages. The failed task stays failed."
    )
}

#[cfg(test)]
mod tests {
    use super::failed_wake_note;

    #[test]
    fn a_wake_note_drops_the_advice_meant_for_the_operator() {
        let failures = [
            "Agent a turn failed: sqlite: database is locked; run `aether doctor` and `aether diagnose` before retrying with `aether wake a`",
            "Agent a recovery is quarantined: bad row. Run `aether doctor` and `aether diagnose`; inspect surviving tool processes before `aether resume a`.",
        ];
        for failure in failures {
            let note = failed_wake_note(failure, "The operator", "");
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
        let note = failed_wake_note(
            "model error: the provider refused the request.",
            "The operator",
            " on task t",
        );
        assert!(
            note.contains(
                "failed: model error: the provider refused the request. The operator woke you on task t"
            ),
            "{note}"
        );
    }
}

#[cfg(test)]
#[path = "reopen_tests.rs"]
mod scenarios;

#[cfg(test)]
#[path = "reopen_pause_tests.rs"]
mod pause_scenarios;

#[cfg(test)]
#[path = "wake_pause_tests.rs"]
mod legacy_scenarios;
