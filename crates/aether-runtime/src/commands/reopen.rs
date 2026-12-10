//! Waking a Failed agent and reopening a Completed one in place: same id,
//! transcript and checkpoint, on a new task. The ended task keeps its outcome.

use crate::{CommitHold, Result, Runtime, RuntimeError};
use aether_core::agent::{Agent, AgentStatus};
use aether_core::event::{Actor, EventDraft, EventKind};
use aether_core::id::{AgentId, TaskId};
use aether_core::inbox::InboxKind;
use aether_core::task::{Task, TaskStatus};
use aether_core::time::{Timestamp, now};
use aether_store::{Commit, Mutation};

/// How much of the waking message becomes the new task's objective.
const OBJECTIVE_CHARS: usize = 300;

/// An agent brought back by a wake or a message, and the task it now has.
#[derive(Debug, Clone)]
pub struct Reopened {
    pub agent: Agent,
    /// `None` when the agent had no ended task to follow up on.
    pub task: Option<TaskId>,
}

/// Who may bring back an ended agent: a person or its parent wakes a Failed
/// one, and anyone who may message it reopens a Completed one.
pub(crate) fn may_reopen(agent: &Agent, by: &Actor) -> bool {
    let person_or_parent = match by {
        Actor::User { .. } | Actor::Client { .. } => true,
        Actor::Agent { id } => agent.parent == Some(*id),
        _ => false,
    };
    match agent.status {
        AgentStatus::Failed { .. } => person_or_parent,
        AgentStatus::Completed { .. } => person_or_parent || matches!(by, Actor::Agent { .. }),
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
        let message = message.filter(|text| !text.trim().is_empty());
        if let Some(text) = &message {
            super::messaging::check_text_size("message", text.len())?;
        }
        // Under the hold: a turn winding down, a restart, a cancellation or a
        // second wake racing on this row must either see this write or precede it.
        let hold = self.hold();
        let agent = self
            .store
            .agent(id)?
            .ok_or_else(|| RuntimeError::NotFound(id.to_string()))?;
        if !agent.status.is_terminal() {
            return Err(RuntimeError::Invalid(format!(
                "agent {id} is {}; only a failed or completed agent is woken",
                agent.status.kind()
            )));
        }
        if !may_reopen(&agent, &by) {
            return Err(RuntimeError::Invalid(format!(
                "agent {id} is {}; only its parent or a person can wake it",
                agent.status.kind()
            )));
        }
        let mut commit = Commit::new();
        let reopened = self.reopen_held(&hold, agent, &by, message.as_deref(), &mut commit)?;
        if let Some(text) = message {
            let content = vec![aether_core::model::ContentBlock::text(text)];
            self.push_message(&hold, &mut commit, &reopened.agent, content, &by)?;
        }
        self.engine_spawns
            .outside_holds(|| self.apply_held(hold, commit))?;
        Ok(reopened)
    }

    /// Adds to `commit` what brings `agent`, Failed or Completed, back to
    /// Ready: a new task after an ended one, the note saying why, and a cold
    /// start when it ended longer ago than the resume window.
    pub(crate) fn reopen_held(
        &self,
        hold: &CommitHold<'_>,
        mut agent: Agent,
        by: &Actor,
        message: Option<&str>,
        commit: &mut Commit,
    ) -> Result<Reopened> {
        let ended = agent.status.clone();
        assert!(
            matches!(
                ended,
                AgentStatus::Failed { .. } | AgentStatus::Completed { .. }
            ),
            "only a failed or completed agent is reopened"
        );
        self.refuse_unwakeable(hold, &agent)?;
        let at = now();
        let ended_at = agent.status_since.unwrap_or(agent.updated_at);
        let ended_task = self.ended_task(&agent)?;
        let task = match &ended_task {
            Some(old) => Some(self.follow_up_task(hold, commit, &mut agent, old, by, message)?),
            None => None,
        };
        let (id, parent, run) = (agent.id, agent.parent, agent.run);
        let base = |kind: EventKind| {
            EventDraft::new(by.clone(), kind)
                .agent(id)
                .parent(parent)
                .run(run)
        };
        // A live agent is never archived (`archive_agents` refuses one).
        if agent.archived {
            agent.archived = false;
            commit.push_event(base(EventKind::AgentArchived { archived: false }));
        }
        let mut note = reopen_note(&agent, &ended, by, ended_task.as_ref().map(|t| t.id), task);
        if let Some(cold) = self.cold_start(&mut agent, ended_at, at, &ended) {
            note.push(' ');
            note.push_str(&cold);
        }
        agent.paused = false;
        agent.paused_via = None;
        agent.resume_wait = None;
        agent.transition(AgentStatus::Ready, at)?;
        commit.push_event(base(EventKind::AgentResumed {
            reason: format!("woken by {} after it {}", by.label(), ended.kind()),
            via: None,
        }));
        // Ready alone runs nothing when the last word was the agent's own
        // (`has_work`); the wake item is what gives it a turn, and says why.
        self.push_inbox(
            hold,
            commit,
            &agent,
            InboxKind::Wake { reason: note },
            by.clone(),
        )?;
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

    /// A new task for `agent` after `old`, reporting where `old` reported, so
    /// the parent that delegated it hears the follow-up's result too.
    fn follow_up_task(
        &self,
        hold: &CommitHold<'_>,
        commit: &mut Commit,
        agent: &mut Agent,
        old: &Task,
        by: &Actor,
        message: Option<&str>,
    ) -> Result<TaskId> {
        assert!(old.status.is_terminal(), "a follow-up comes after an end");
        let at = now();
        let objective = match message.map(str::trim).filter(|m| !m.is_empty()) {
            Some(text) => aether_model::http::truncate(text, OBJECTIVE_CHARS),
            None => old.objective.clone(),
        };
        let mut task = Task::new(objective, old.creator.clone(), agent.run, at);
        task.parent_task = old.parent_task;
        task.priority = old.priority;
        task.references = old.references.clone();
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
        self.tell_creator(hold, commit, agent.id, &task, by)?;
        debug_assert_ne!(task.id, old.id);
        Ok(task.id)
    }

    /// The live agent the follow-up reports to learns of it, unless it asked.
    fn tell_creator(
        &self,
        hold: &CommitHold<'_>,
        commit: &mut Commit,
        agent: AgentId,
        task: &Task,
        by: &Actor,
    ) -> Result<()> {
        let Actor::Agent { id: creator } = task.creator else {
            return Ok(());
        };
        if matches!(by, Actor::Agent { id } if *id == creator) {
            return Ok(());
        }
        let Some(creator) = self
            .store
            .agent(creator)?
            .filter(|a| !a.status.is_terminal())
        else {
            return Ok(());
        };
        debug_assert_ne!(creator.id, agent);
        let reason = format!(
            "{agent} was reopened on task {}; its result comes to you.",
            task.id
        );
        self.push_inbox(
            hold,
            commit,
            &creator,
            InboxKind::Wake { reason },
            by.clone(),
        )?;
        Ok(())
    }

    /// Past the resume window the engine session is dropped: the next turn
    /// rebuilds from the checkpoint and transcript, and the note says so.
    fn cold_start(
        &self,
        agent: &mut Agent,
        ended_at: Timestamp,
        at: Timestamp,
        ended: &AgentStatus,
    ) -> Option<String> {
        let window = self.models.config().retention.resume_window_days;
        let days = (at - ended_at).num_days().max(0);
        if days < i64::from(window) {
            return None;
        }
        agent.engine_session = None;
        agent.engine_sent = None;
        let last = match ended {
            AgentStatus::Completed { summary: Some(s) } => format!(" Your last summary: {s}"),
            _ => String::new(),
        };
        Some(format!(
            "You ended {days} days ago, past the {window}-day resume window, so this is a new \
             session rebuilt from your checkpoint and history.{last}"
        ))
    }

    /// Why an ended agent cannot be brought back right now, if it cannot.
    /// Each refusal names what to do instead; none of them is a wake that
    /// would only be undone by the next scheduler tick.
    fn refuse_unwakeable(&self, hold: &CommitHold<'_>, agent: &Agent) -> Result<()> {
        let id = agent.id;
        if self.sched.lock().running.contains_key(&id) {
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
        self.refuse_spent_limits(agent)
    }

    /// A limit that already stopped it would stop it again on the next tick:
    /// the person raises it first. Same checks as `start_turn`.
    fn refuse_spent_limits(&self, agent: &Agent) -> Result<()> {
        let id = agent.id;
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
        if agent.config.token_budget.is_none() && agent.config.cost_budget.is_none() {
            return Ok(());
        }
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
        Ok(())
    }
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
        AgentStatus::Failed { error } => wake_note(error, &who, &on),
        _ => {
            let after =
                old.map_or_else(String::new, |task| format!(" after task {task} completed"));
            format!(
                "{who} reopened you{after}{on}. Your earlier result stands; read the newer \
                 messages and continue."
            )
        }
    }
}

/// Where advice addressed to the operator starts in a failure: every such
/// clause trails the cause and names an `aether` command for them to run.
const OPERATOR_ADVICE: [&str; 2] = ["; run `aether ", ". Run `aether "];

/// What a woken agent is told about its failure: the cause without the
/// operator's advice, which is not for it to act on, and to retry its work.
fn wake_note(error: &str, who: &str, on: &str) -> String {
    let cut = OPERATOR_ADVICE
        .iter()
        .filter_map(|advice| error.find(advice))
        .min()
        .unwrap_or(error.len());
    let cause = error[..cut].trim_end_matches(['.', ' ']);
    format!(
        "Your previous turn failed: {cause}. {who} woke you{on}: retry the work you were \
         doing, from your history and any newer messages. The failed task stays failed."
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
            let note = wake_note(failure, "The operator", "");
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
        let note = wake_note(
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
