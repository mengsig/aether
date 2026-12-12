//! Invalidating native sessions and tracking Codex replay across restarts.
use std::path::PathBuf;
use std::sync::Arc;

use aether_core::agent::{AgentStatus, EngineSentLayers};
use aether_core::event::EventDraft;
use aether_core::id::AgentId;
use aether_core::model::ModelRef;
use aether_engine::{EngineOutcome, SessionRecorder, contract::Replay};
use serde::{Deserialize, Serialize};

use super::{
    Commit, DriveResult, EngineKind, EventKind, Mutation, Result, Runtime, RuntimeError, TurnCtx,
    json,
};

pub(super) const SESSION_LOST_EVENT: &str = "engine.session_lost";
const TEARDOWN_UNCONFIRMED_EVENT: &str = "engine.teardown_unconfirmed";
const TEARDOWN_UNCONFIRMED: &str = "could not confirm codex app-server group exit";
const REPLAY_UNCERTAIN: &str =
    "Codex transcript replay may have been submitted; cannot safely send it again";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct PendingReplay {
    pub(super) lost_session: String,
    pub(super) report_teardown: bool,
    pub(super) submission: Option<ReplaySubmission>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct ReplaySubmission {
    session: String,
    digest: String,
}

fn replay_key(agent: AgentId) -> String {
    format!("engine.replay.{agent}")
}

fn save_replay(agent: AgentId, pending: &PendingReplay) -> Result<Mutation> {
    let value = serde_json::to_string(pending).map_err(|error| {
        RuntimeError::Internal(format!("could not encode engine replay: {error}"))
    })?;
    Ok(Mutation::SetMeta {
        key: replay_key(agent),
        value,
    })
}

pub(super) fn pending_replay(
    runtime: &Runtime,
    ctx: &mut TurnCtx,
) -> Result<Option<PendingReplay>> {
    let pending = read_replay(runtime, ctx.agent.id)?;
    if pending
        .as_ref()
        .is_some_and(|replay| replay.submission.is_none())
    {
        ctx.agent.engine_session = None;
        ctx.agent.engine_sent = None;
    }
    Ok(pending)
}

fn read_replay(runtime: &Runtime, agent: AgentId) -> Result<Option<PendingReplay>> {
    let Some(value) = runtime.store.meta(&replay_key(agent))? else {
        return Ok(None);
    };
    let pending: PendingReplay = serde_json::from_str(&value)
        .map_err(|error| RuntimeError::Internal(format!("invalid engine replay state: {error}")))?;
    debug_assert!(!pending.lost_session.is_empty());
    debug_assert!(
        pending
            .submission
            .as_ref()
            .is_none_or(|s| s.session != pending.lost_session)
    );
    Ok(Some(pending))
}

fn loss_event(
    runtime: &Runtime,
    ctx: &TurnCtx,
    engine: EngineKind,
    session: &str,
    reason: &str,
    replay: &Replay,
) -> EventDraft {
    debug_assert!(!session.is_empty());
    debug_assert!(!reason.is_empty());
    let error = runtime.tool_runtime.redactor().redact(reason);
    tracing::warn!(
        agent = %ctx.agent.id, engine = engine.as_str(), session, error = %error,
        replayed_messages = replay.len(), "replacing engine session and replaying the transcript"
    );
    ctx.draft(EventKind::Custom {
        name: SESSION_LOST_EVENT.into(),
        payload: json!({
            "engine": engine.as_str(),
            "session": session,
            "error": error,
            "replayed_messages": replay.len(),
        }),
    })
}

pub(super) fn report_teardown_replay(
    runtime: &Runtime,
    ctx: &TurnCtx,
    session: &str,
    replay: &Replay,
) -> Result<()> {
    runtime.apply(Commit::new().event(loss_event(
        runtime,
        ctx,
        EngineKind::CODEX,
        session,
        TEARDOWN_UNCONFIRMED,
        replay,
    )))?;
    Ok(())
}

pub(super) fn replace(
    runtime: &Runtime,
    ctx: &mut TurnCtx,
    engine: EngineKind,
    session: &str,
    outcome: &EngineOutcome,
    replay: &Replay,
) -> Result<Option<PendingReplay>> {
    let mut commit = Commit::new().event(loss_event(
        runtime,
        ctx,
        engine,
        session,
        outcome.error.as_deref().unwrap_or("no reason given"),
        replay,
    ));
    if outcome.teardown_unconfirmed {
        commit.push_event(teardown_event(ctx, session));
    }
    let pending = (engine == EngineKind::CODEX).then(|| PendingReplay {
        lost_session: session.into(),
        report_teardown: false,
        submission: None,
    });
    invalidate(runtime, ctx, session, commit, pending)
}

pub(super) fn fence(
    runtime: &Runtime,
    ctx: &mut TurnCtx,
    pending: Option<&PendingReplay>,
) -> Result<()> {
    let session = pending
        .and_then(|replay| replay.submission.as_ref())
        .map(|submission| submission.session.clone())
        .or_else(|| ctx.agent.engine_session.clone());
    let Some(session) = session else {
        return Ok(());
    };
    let commit = Commit::new().event(teardown_event(ctx, &session));
    let new_replay = pending.is_none().then(|| PendingReplay {
        lost_session: session.clone(),
        report_teardown: true,
        submission: None,
    });
    invalidate(runtime, ctx, &session, commit, new_replay)?;
    Ok(())
}

fn teardown_event(ctx: &TurnCtx, session: &str) -> EventDraft {
    ctx.draft(EventKind::Custom {
        name: TEARDOWN_UNCONFIRMED_EVENT.into(),
        payload: json!({ "session": session, "error": TEARDOWN_UNCONFIRMED }),
    })
}

fn invalidate(
    runtime: &Runtime,
    ctx: &mut TurnCtx,
    session: &str,
    mut commit: Commit,
    pending: Option<PendingReplay>,
) -> Result<Option<PendingReplay>> {
    debug_assert!(!session.is_empty());
    ctx.agent.engine_session = None;
    ctx.agent.engine_sent = None;
    let hold = runtime.hold();
    let current = crate::turn::agent_row(runtime, ctx, &hold)?;
    if current
        .engine_session
        .as_deref()
        .is_some_and(|current| current != session)
    {
        return Ok(None);
    }
    let row = crate::turn::agent_row_with_session(runtime, ctx, &hold)?;
    let pending = pending.filter(|_| {
        row.engine_session.is_none() && runtime.engine_of(&row.model) == Some(EngineKind::CODEX)
    });
    if let Some(pending) = &pending {
        debug_assert!(pending.submission.is_none());
        commit.push_mutation(save_replay(ctx.agent.id, pending)?);
    }
    commit.push_mutation(Mutation::UpsertAgent(row));
    runtime.apply_held_through_lock(
        hold,
        commit,
        ctx.agent.id,
        "the invalidated engine session",
    )?;
    Ok(pending)
}

pub(super) fn missing_submission_thread(
    runtime: &Runtime,
    ctx: &TurnCtx,
    pending: Option<&PendingReplay>,
) -> Result<bool> {
    let Some(submission) = pending
        .and_then(|replay| replay.submission.as_ref())
        .filter(|submission| ctx.agent.engine_session.as_deref() != Some(&submission.session))
    else {
        return Ok(false);
    };
    runtime.apply(Commit::new().event(ctx.draft(EventKind::Custom {
        name: "engine.interrupted".into(),
        payload: json!({
            "engine": EngineKind::CODEX.as_str(),
            "reason": REPLAY_UNCERTAIN,
            "session": submission.session,
        }),
    })))?;
    Ok(true)
}

pub(super) fn after_run(
    runtime: &Runtime,
    ctx: &TurnCtx,
    run: &DriveResult,
) -> Result<Option<PendingReplay>> {
    let hold = runtime.hold();
    let pending = read_replay(runtime, ctx.agent.id)?;
    if pending.is_some()
        && run.receipt_seen
        && !run.outcome.is_error
        && !run.outcome.interrupted
        && !run.outcome.forced
        && !run.outcome.prompt_not_submitted
        && ctx.agent.engine_session.is_some()
    {
        // A replacement with uncertain teardown also needs fencing. Let
        // that transaction replace the obligation rather than clearing it here.
        if !run.outcome.teardown_unconfirmed {
            runtime.apply_held(
                hold,
                Commit::new().mutate(Mutation::DeleteMeta {
                    key: replay_key(ctx.agent.id),
                }),
            )?;
        }
        return Ok(None);
    }
    Ok(pending)
}

pub(super) fn stop_if_submission_uncertain(
    runtime: &Runtime,
    ctx: &mut TurnCtx,
    run: &mut DriveResult,
    pending: Option<&PendingReplay>,
) -> Result<bool> {
    if !pending.is_some_and(|p| p.submission.is_some()) {
        return Ok(false);
    }
    if run.outcome.teardown_unconfirmed {
        fence(runtime, ctx, pending)?;
    }
    run.outcome.interrupted = true;
    run.outcome.error = Some(match run.outcome.error.take() {
        Some(error) => format!(
            "{REPLAY_UNCERTAIN}: {}",
            runtime.tool_runtime.redactor().redact(&error)
        ),
        None => REPLAY_UNCERTAIN.into(),
    });
    Ok(true)
}

pub(super) fn recorder(
    runtime: &Arc<Runtime>,
    ctx: &TurnCtx,
    pending: PendingReplay,
) -> Arc<dyn SessionRecorder> {
    Arc::new(ReplayRecorder {
        owner: super::session_recorder(runtime, ctx.agent.id),
        runtime: runtime.clone(),
        agent: ctx.agent.id,
        model: ctx.agent.model.clone(),
        generation: ctx.agent.generation,
        pending,
    })
}

/// The app-server can accept a prompt before the runtime reads its queued
/// Session event. The replacement ID and the submission marker commit first.
struct ReplayRecorder {
    owner: Arc<dyn SessionRecorder>,
    runtime: Arc<Runtime>,
    agent: AgentId,
    model: ModelRef,
    generation: u32,
    pending: PendingReplay,
}

impl std::fmt::Debug for ReplayRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplayRecorder")
            .field("agent", &self.agent)
            .finish_non_exhaustive()
    }
}

impl SessionRecorder for ReplayRecorder {
    fn record(
        &self,
        engine: EngineKind,
        id: &str,
        paths: Vec<PathBuf>,
    ) -> std::result::Result<(), String> {
        self.owner.record(engine, id, paths)
    }

    fn codex_replay_to_confirm(&self) -> Option<&str> {
        self.pending
            .submission
            .as_ref()
            .map(|submission| submission.digest.as_str())
    }

    fn before_codex_prompt(&self, session: &str, prompt: &str) -> std::result::Result<(), String> {
        self.record_submission(session, prompt)
            .map_err(|error| error.to_string())
    }
}

impl ReplayRecorder {
    fn record_submission(&self, session: &str, prompt: &str) -> Result<()> {
        let agent = self.agent;
        let hold = self.runtime.hold();
        let mut row = self
            .runtime
            .store
            .agent(agent)?
            .ok_or_else(|| RuntimeError::NotFound(agent.to_string()))?;
        if session.is_empty()
            || row.status != AgentStatus::Running
            || row.generation != self.generation
            || row.model != self.model
            || read_replay(&self.runtime, agent)?.as_ref() != Some(&self.pending)
        {
            return Err(RuntimeError::Internal(
                "the agent or its replay state changed".into(),
            ));
        }
        let mut commit = Commit::new();
        if let Some(submission) = &self.pending.submission {
            if submission.session != session || row.engine_session.as_deref() != Some(session) {
                return Err(RuntimeError::Internal("the replay thread changed".into()));
            }
            commit.push_mutation(Mutation::DeleteMeta {
                key: replay_key(agent),
            });
        } else {
            debug_assert_ne!(self.pending.lost_session, session);
            let mut pending = self.pending.clone();
            pending.submission = Some(ReplaySubmission {
                session: session.into(),
                digest: EngineSentLayers::digest(prompt),
            });
            row.engine_session = Some(session.into());
            commit.push_mutation(Mutation::UpsertAgent(row));
            commit.push_mutation(save_replay(agent, &pending)?);
        }
        self.runtime.apply_held(hold, commit)?;
        Ok(())
    }
}
