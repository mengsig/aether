//! Invalidating native sessions and tracking Codex replay across restarts.
use std::path::PathBuf;
use std::sync::Arc;

use aether_core::agent::{Agent, AgentStatus, BlockReason, EngineSentLayers};
use aether_core::event::EventDraft;
use aether_core::id::AgentId;
use aether_core::model::ModelRef;
use aether_engine::{EngineOutcome, SessionRecorder, contract::Replay};
use serde::{Deserialize, Serialize};

use super::steering::PendingInbox;
use super::{
    Commit, DriveResult, EngineKind, EventKind, Mutation, Result, Runtime, RuntimeError, TurnCtx,
    json,
};

pub(super) const SESSION_LOST_EVENT: &str = "engine.session_lost";
const TEARDOWN_UNCONFIRMED_EVENT: &str = "engine.teardown_unconfirmed";
const TEARDOWN_UNCONFIRMED: &str = "could not confirm codex app-server group exit";
pub(crate) const REPLAY_UNCERTAIN: &str =
    "Codex transcript replay may have been submitted. Sending it again could duplicate work.";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct PendingReplay {
    pub(super) lost_session: String,
    pub(super) report_teardown: bool,
    pub(super) submission: Option<ReplaySubmission>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct ReplaySubmission {
    session: Option<String>,
    digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transferred_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inbox_up_to: Option<u64>,
}

impl ReplaySubmission {
    fn matches_thread(&self, session: Option<&str>) -> bool {
        self.transferred_to.is_none()
            && session.is_some()
            && self.session.as_deref().is_none_or(|id| Some(id) == session)
    }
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

pub(super) fn read_replay(runtime: &Runtime, agent: AgentId) -> Result<Option<PendingReplay>> {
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
            .and_then(|s| s.session.as_deref())
            != Some(pending.lost_session.as_str())
    );
    Ok(Some(pending))
}

pub(crate) enum ReplayDispatch {
    Unsent,
    VerifyCodex,
    InspectTransfer,
}

pub(crate) fn replay_dispatch(runtime: &Runtime, agent: AgentId) -> Result<Option<ReplayDispatch>> {
    Ok(
        read_replay(runtime, agent)?.map(|replay| match replay.submission {
            Some(submission) if submission.transferred_to.is_some() => {
                ReplayDispatch::InspectTransfer
            }
            Some(_) => ReplayDispatch::VerifyCodex,
            None => ReplayDispatch::Unsent,
        }),
    )
}

/// The resume commit authorizes a fresh start without resubmitting the replay.
pub(crate) fn clear_replay_inspection(
    runtime: &Runtime,
    agent: &mut Agent,
    _hold: &crate::CommitHold<'_>,
) -> Result<Option<Mutation>> {
    let AgentStatus::Blocked {
        reason: BlockReason::Inspection { detail },
    } = &agent.status
    else {
        return Ok(None);
    };
    if !detail.starts_with(REPLAY_UNCERTAIN)
        || !read_replay(runtime, agent.id)?.is_some_and(|replay| replay.submission.is_some())
    {
        return Ok(None);
    }
    debug_assert!(!agent.paused);
    agent.engine_session = None;
    agent.engine_sent = None;
    Ok(Some(delete_replay(agent.id)))
}

/// API links rebuild from the durable transcript in their ordinary request.
pub(crate) fn abandon_unsent_replay(runtime: &Runtime, ctx: &TurnCtx) -> Result<()> {
    if runtime.store.meta(&replay_key(ctx.agent.id))?.is_none() {
        return Ok(());
    }
    let hold = runtime.hold();
    let Some(pending) = read_replay(runtime, ctx.agent.id)? else {
        return Ok(());
    };
    if pending.submission.is_some() {
        return Err(RuntimeError::Internal(REPLAY_UNCERTAIN.into()));
    }
    let mut commit = Commit::new().mutate(delete_replay(ctx.agent.id));
    if pending.report_teardown {
        commit.push_event(loss_event(
            runtime,
            ctx,
            EngineKind::CODEX,
            &pending.lost_session,
            TEARDOWN_UNCONFIRMED,
            &Replay::default(),
        ));
    }
    commit.push_event(ctx.draft(EventKind::Custom {
        name: "engine.replay_abandoned".into(),
        payload: json!({
            "session": pending.lost_session,
            "reason": "the selected API link rebuilds from the durable transcript",
        }),
    }));
    runtime.apply_held(hold, commit)?;
    Ok(())
}

fn delete_replay(agent: AgentId) -> Mutation {
    Mutation::DeleteMeta {
        key: replay_key(agent),
    }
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
        replayed_messages = replay.len(), "engine session could not be reused"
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
        .and_then(|submission| submission.session.clone())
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
    let current_session = current.engine_session.as_deref();
    if current_session.is_some_and(|current| current != session)
        || current.generation != ctx.agent.generation
    {
        return Ok(None);
    }
    let same_chain = current.model == ctx.agent.model && current.fallbacks == ctx.agent.fallbacks;
    let row = crate::turn::agent_row_with_session(runtime, ctx, &hold)?;
    let pending = pending.filter(|_| {
        row.engine_session.is_none() && (same_chain || current_session == Some(session))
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
    // Keep the debt for the next turn when an edit made this turn's link stale.
    Ok(pending.filter(|_| same_chain))
}

pub(super) fn missing_submission_thread(
    ctx: &TurnCtx,
    pending: Option<&PendingReplay>,
) -> Option<String> {
    let submission = pending?.submission.as_ref()?;
    (!submission.matches_thread(ctx.agent.engine_session.as_deref()))
        .then(|| format!("{REPLAY_UNCERTAIN} No usable replacement thread is available."))
}

pub(super) fn submitted_inbox(
    runtime: &Runtime,
    ctx: &TurnCtx,
    replay: Option<&PendingReplay>,
) -> Result<Option<PendingInbox>> {
    let Some(up_to) = replay
        .and_then(|p| p.submission.as_ref())
        .and_then(|s| s.inbox_up_to)
    else {
        return Ok(None);
    };
    if up_to <= ctx.agent.inbox_cursor {
        return Ok(None);
    }
    let items = runtime
        .store
        .inbox_through(ctx.agent.id, ctx.agent.inbox_cursor, up_to)?;
    let (message, ids, end) =
        aether_context::render::inbox_message(&items, runtime.attachment_dir());
    let Some(message) = message.filter(|_| end == Some(up_to)) else {
        return Err(RuntimeError::Internal(
            "the submitted replay's inbox range is missing".into(),
        ));
    };
    debug_assert_eq!(ids.len(), items.len());
    Ok(Some(PendingInbox {
        message,
        ids,
        up_to,
        from_user: crate::turn::has_direct_user_message(&items),
        more_queued: false,
    }))
}

pub(super) fn after_run(
    runtime: &Runtime,
    ctx: &TurnCtx,
    run: &DriveResult,
    before: &PendingReplay,
) -> Result<Option<PendingReplay>> {
    let hold = runtime.hold();
    let pending = read_replay(runtime, ctx.agent.id)?;
    // Exec records dispatch before spawn. A proven launch failure leaves a replay to send.
    if before.submission.is_none()
        && pending.as_ref().is_some_and(|p| p.submission.is_some())
        && run.outcome.prompt_not_submitted
        && run.unanswered()
    {
        runtime.apply_held(
            hold,
            Commit::new().mutate(save_replay(ctx.agent.id, before)?),
        )?;
        return Ok(Some(before.clone()));
    }
    let transfer = pending
        .as_ref()
        .and_then(|p| p.submission.as_ref())
        .is_some_and(|s| s.transferred_to.is_some());
    if pending.is_some()
        && (run.receipt_seen || (transfer && run.received_done))
        && !run.outcome.is_error
        && !run.outcome.interrupted
        && !run.outcome.forced
        && !run.outcome.prompt_not_submitted
        && (ctx.agent.engine_session.is_some() || transfer)
    {
        // A replacement with uncertain teardown also needs fencing. Let
        // that transaction replace the obligation rather than clearing it here.
        if !run.outcome.teardown_unconfirmed {
            runtime.apply_held(hold, Commit::new().mutate(delete_replay(ctx.agent.id)))?;
        }
        return Ok(None);
    }
    Ok(pending)
}

pub(super) fn inspect_uncertain_submission(
    runtime: &Runtime,
    ctx: &mut TurnCtx,
    run: &DriveResult,
    pending: Option<&PendingReplay>,
) -> Result<Option<String>> {
    if !pending.is_some_and(|p| p.submission.is_some()) {
        return Ok(None);
    }
    if run.outcome.teardown_unconfirmed {
        fence(runtime, ctx, pending)?;
    }
    let detail = match run.outcome.error.as_deref() {
        Some(error) => format!(
            "{REPLAY_UNCERTAIN} {}",
            runtime.tool_runtime.redactor().redact(error)
        ),
        None => REPLAY_UNCERTAIN.into(),
    };
    Ok(Some(super::clamp(&detail, super::MAX_ENGINE_ERROR)))
}

pub(super) fn recorder(
    runtime: &Arc<Runtime>,
    ctx: &TurnCtx,
    pending: Option<&PendingReplay>,
    engine: EngineKind,
    prompt: &str,
    input: Option<&PendingInbox>,
) -> Result<Arc<dyn SessionRecorder>> {
    let owner = super::session_recorder(runtime, ctx.agent.id);
    if pending.is_none() && input.is_none() {
        return Ok(owner);
    }
    let consumption_events = input
        .filter(|_| pending.is_none_or(|p| p.submission.is_some()))
        .map_or_else(Vec::new, |input| input.consumption_events(ctx));
    let recorder = ReplayRecorder {
        owner,
        runtime: runtime.clone(),
        agent: ctx.agent.id,
        model: ctx.agent.model.clone(),
        fallbacks: ctx.agent.fallbacks.clone(),
        generation: ctx.agent.generation,
        pending: pending.cloned(),
        inbox_up_to: input.map(|input| input.up_to),
        consumption_events,
    };
    if engine != EngineKind::CODEX {
        // These adapters have no replay verification hook. Fence before launch.
        recorder.record_submission(engine, None, prompt)?;
    }
    Ok(Arc::new(recorder))
}

/// Records dispatch before the prompt leaves the runtime. Finishing verified
/// replay commits its inbox consumption and marker removal together.
struct ReplayRecorder {
    owner: Arc<dyn SessionRecorder>,
    runtime: Arc<Runtime>,
    agent: AgentId,
    model: ModelRef,
    fallbacks: Vec<ModelRef>,
    generation: u32,
    pending: Option<PendingReplay>,
    inbox_up_to: Option<u64>,
    consumption_events: Vec<EventDraft>,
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
            .as_ref()
            .and_then(|p| p.submission.as_ref())
            .map(|submission| submission.digest.as_str())
    }

    fn before_codex_prompt(
        &self,
        session: Option<&str>,
        prompt: &str,
    ) -> std::result::Result<(), String> {
        self.record_submission(EngineKind::CODEX, session, prompt)
            .map_err(|error| error.to_string())
    }
}

impl ReplayRecorder {
    fn record_submission(
        &self,
        engine: EngineKind,
        session: Option<&str>,
        prompt: &str,
    ) -> Result<()> {
        debug_assert!(engine == EngineKind::CODEX || session.is_none());
        let agent = self.agent;
        let hold = self.runtime.hold();
        let mut row = self
            .runtime
            .store
            .agent(agent)?
            .ok_or_else(|| RuntimeError::NotFound(agent.to_string()))?;
        if session.is_some_and(str::is_empty)
            || row.status != AgentStatus::Running
            || row.generation != self.generation
            || (self.pending.is_some()
                && (row.model != self.model || row.fallbacks != self.fallbacks))
            || read_replay(&self.runtime, agent)? != self.pending
        {
            return Err(RuntimeError::Internal(
                "the agent or its replay state changed".into(),
            ));
        }
        let mut commit = Commit::new();
        let Some(replay) = &self.pending else {
            self.consume_input(row, &mut commit);
            if !commit.mutations.is_empty() {
                self.runtime.apply_held(hold, commit)?;
            }
            return Ok(());
        };
        if let Some(submission) = &replay.submission {
            if engine != EngineKind::CODEX
                || !submission.matches_thread(session)
                || row.engine_session.as_deref() != session
            {
                return Err(RuntimeError::Internal("the replay thread changed".into()));
            }
            self.consume_input(row, &mut commit);
            commit.push_mutation(delete_replay(agent));
        } else {
            debug_assert_ne!(Some(replay.lost_session.as_str()), session);
            let mut pending = replay.clone();
            row.engine_session = session.map(str::to_owned);
            pending.submission = Some(ReplaySubmission {
                session: row.engine_session.clone(),
                digest: EngineSentLayers::digest(prompt),
                transferred_to: (engine != EngineKind::CODEX).then(|| engine.as_str().to_owned()),
                inbox_up_to: self.inbox_up_to,
            });
            commit.push_mutation(Mutation::UpsertAgent(row));
            commit.push_mutation(save_replay(agent, &pending)?);
        }
        self.runtime.apply_held(hold, commit)?;
        Ok(())
    }

    fn consume_input(&self, mut row: Agent, commit: &mut Commit) {
        if let Some(up_to) = self.inbox_up_to.filter(|&up_to| up_to > row.inbox_cursor) {
            debug_assert_eq!(row.id, self.agent);
            debug_assert!(!self.consumption_events.is_empty());
            row.inbox_cursor = up_to;
            commit
                .events
                .extend(self.consumption_events.iter().cloned());
            commit.push_mutation(Mutation::UpsertAgent(row));
        }
    }
}
