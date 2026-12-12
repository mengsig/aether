//! Invalidating native sessions and tracking Codex replay across restarts.
use std::path::PathBuf;
use std::sync::Arc;

use aether_core::agent::{Agent, AgentStatus, BlockReason, EngineSentLayers};
use aether_core::event::EventDraft;
use aether_core::id::AgentId;
use aether_core::model::ModelRef;
use aether_engine::{EngineError, EngineOutcome, SessionRecorder, contract::Replay};
use serde::{Deserialize, Serialize};

use super::steering::{InboxReceipt, PendingInbox, append_consumption};
use super::{
    Commit, DriveResult, EngineKind, EventKind, Mutation, Result, Runtime, RuntimeError, TurnCtx,
    json,
};

pub(super) const SESSION_LOST_EVENT: &str = "engine.session_lost";
const TEARDOWN_UNCONFIRMED_EVENT: &str = "engine.teardown_unconfirmed";
const TEARDOWN_UNCONFIRMED: &str = "could not confirm codex app-server group exit";
const LEGACY_REPLAY_UNCERTAIN: &str =
    "Codex transcript replay may have been submitted. Sending it again could duplicate work.";
pub(crate) const REPLAY_UNCERTAIN: &str =
    "The native prompt may have been submitted. Sending it again could duplicate work.";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct PendingReplay {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) lost_session: Option<String>,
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
    let valid = match pending.lost_session.as_deref() {
        Some(lost) => {
            !lost.is_empty()
                && pending
                    .submission
                    .as_ref()
                    .and_then(|s| s.session.as_deref())
                    != Some(lost)
        }
        None => {
            !pending.report_teardown
                && pending.submission.as_ref().is_some_and(|s| {
                    s.session
                        .as_ref()
                        .is_some_and(|session| !session.is_empty())
                        && s.inbox_up_to.is_some()
                        && s.transferred_to.is_none()
                })
        }
    };
    if !valid {
        return Err(RuntimeError::Internal(
            "invalid native prompt recovery state".into(),
        ));
    }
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
    if !(detail.starts_with(REPLAY_UNCERTAIN) || detail.starts_with(LEGACY_REPLAY_UNCERTAIN))
        || !read_replay(runtime, agent.id)?.is_some_and(|replay| replay.submission.is_some())
    {
        return Ok(None);
    }
    debug_assert!(!agent.paused);
    agent.engine_session = None;
    agent.engine_sent = None;
    Ok(Some(delete_replay(agent.id)))
}

pub(crate) struct StagedApiReplay {
    pub(crate) input: Option<PendingInbox>,
}

impl StagedApiReplay {
    /// Put acknowledged input before the response that proves delivery.
    pub(crate) fn record_delivery(
        &self,
        runtime: &Runtime,
        ctx: &TurnCtx,
        _hold: &crate::CommitHold<'_>,
        row: &mut Agent,
        response: &mut Commit,
    ) -> Result<()> {
        debug_assert_eq!(row.id, ctx.agent.id);
        let mut delivery = Commit::new();
        if let Some(input) = &self.input {
            input.receipt(ctx).append_to(row, &mut delivery);
        }
        if let Some(pending) = read_replay(runtime, ctx.agent.id)? {
            let Some(session) = pending
                .lost_session
                .filter(|_| pending.submission.is_none())
            else {
                return Err(RuntimeError::Internal(REPLAY_UNCERTAIN.into()));
            };
            debug_assert!(!session.is_empty());
            delivery.push_mutation(delete_replay(ctx.agent.id));
            if pending.report_teardown {
                delivery.push_event(loss_event(
                    runtime,
                    ctx,
                    EngineKind::CODEX,
                    &session,
                    TEARDOWN_UNCONFIRMED,
                    &Replay::default(),
                ));
            }
            delivery.push_event(ctx.draft(EventKind::Custom {
                name: "engine.replay_abandoned".into(),
                payload: json!({
                    "session": session,
                    "reason": "the selected API link rebuilds from the durable transcript",
                }),
            }));
        }
        delivery.events.append(&mut response.events);
        response.events = delivery.events;
        response.mutations.extend(delivery.mutations);
        Ok(())
    }
}

/// Delivery evidence settles staged native input and the replay it accompanied.
pub(super) fn acknowledge_native_input(
    runtime: &Runtime,
    ctx: &mut TurnCtx,
    input: &mut Option<PendingInbox>,
    replay: &mut bool,
) -> Result<()> {
    if input.is_none() && !*replay {
        return Ok(());
    }
    let hold = runtime.hold();
    let mut commit = Commit::new();
    if let Some(input) = input.take() {
        append_consumption(runtime, ctx, &hold, &mut commit, &input)?;
    }
    if std::mem::take(replay) {
        commit.push_mutation(delete_replay(ctx.agent.id));
    }
    if !commit.mutations.is_empty() {
        runtime.apply_held(hold, commit)?;
    }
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
        lost_session: Some(session.into()),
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
        lost_session: Some(session.clone()),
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
    let mut row = crate::turn::agent_row(runtime, ctx, &hold)?;
    let owns_thread = row.engine_session.as_deref() == Some(session);
    if (row.engine_session.is_some() && !owns_thread) || row.generation != ctx.agent.generation {
        return Ok(None);
    }
    let same_chain = row.model == ctx.agent.model && row.fallbacks == ctx.agent.fallbacks;
    row.engine_session = None;
    let pending = pending.filter(|_| same_chain || owns_thread);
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
    before: Option<&PendingReplay>,
    class: super::ModelErrorClass,
) -> Result<Option<PendingReplay>> {
    let hold = runtime.hold();
    let pending = read_replay(runtime, ctx.agent.id)?;
    // Exec records dispatch before spawn, including attempts to reopen a missing thread.
    let refused = run.outcome.prompt_not_submitted
        || (before.is_none()
            && (run.outcome.session_lost || crate::exhaustion::native_suspends(class)));
    if before.is_none_or(|p| p.submission.is_none())
        && pending.as_ref().is_some_and(|p| p.submission.is_some())
        && refused
        && run.unanswered()
    {
        let mutation = match before {
            Some(replay) => save_replay(ctx.agent.id, replay)?,
            None => delete_replay(ctx.agent.id),
        };
        runtime.apply_held(hold, Commit::new().mutate(mutation))?;
        return Ok(before.cloned());
    }
    Ok(pending)
}

pub(super) fn inspect_uncertain_submission(
    runtime: &Runtime,
    run: &DriveResult,
    pending: Option<&PendingReplay>,
) -> Option<String> {
    if !pending.is_some_and(|p| p.submission.is_some()) {
        return None;
    }
    let detail = match run.outcome.error.as_deref() {
        Some(error) => format!(
            "{REPLAY_UNCERTAIN} {}",
            runtime.tool_runtime.redactor().redact(error)
        ),
        None => REPLAY_UNCERTAIN.into(),
    };
    Some(super::clamp(&detail, super::MAX_ENGINE_ERROR))
}

pub(super) fn recorder(
    runtime: &Arc<Runtime>,
    ctx: &TurnCtx,
    pending: Option<&PendingReplay>,
    engine: EngineKind,
    prompt: &str,
    input: Option<&PendingInbox>,
) -> std::result::Result<Arc<dyn SessionRecorder>, EngineError> {
    let owner = super::session_recorder(runtime, ctx.agent.id);
    if pending.is_none() && (input.is_none() || engine != EngineKind::CODEX) {
        return Ok(owner);
    }
    debug_assert!(pending.is_some() || engine == EngineKind::CODEX);
    let recorder = ReplayRecorder {
        owner,
        runtime: runtime.clone(),
        agent: ctx.agent.id,
        model: ctx.agent.model.clone(),
        fallbacks: ctx.agent.fallbacks.clone(),
        generation: ctx.agent.generation,
        pending: pending.cloned(),
        inbox_up_to: input.map(|input| input.up_to),
        verified_input: input
            .filter(|_| pending.is_some_and(|p| p.submission.is_some()))
            .map(|input| input.receipt(ctx)),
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
    verified_input: Option<InboxReceipt>,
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
    ) -> std::result::Result<(), EngineError> {
        self.record_submission(EngineKind::CODEX, session, prompt)
    }
}

impl ReplayRecorder {
    fn record_submission(
        &self,
        engine: EngineKind,
        session: Option<&str>,
        prompt: &str,
    ) -> std::result::Result<(), EngineError> {
        debug_assert!(engine == EngineKind::CODEX || session.is_none());
        let agent = self.agent;
        let hold = self.runtime.hold();
        let mut row = self
            .runtime
            .store
            .agent(agent)
            .map_err(|error| EngineError::SessionOwnership(error.to_string()))?
            .ok_or_else(|| EngineError::SessionOwnership(format!("missing agent {agent}")))?;
        self.check_selection(&row, session)?;
        let mut commit = Commit::new();
        if let Some(submission) = self.pending.as_ref().and_then(|p| p.submission.as_ref()) {
            if engine != EngineKind::CODEX
                || !submission.matches_thread(session)
                || row.engine_session.as_deref() != session
            {
                return Err(EngineError::SessionOwnership(
                    "the replay thread changed".into(),
                ));
            }
            if let Some(input) = self.verified_input.clone() {
                input.append_to(&mut row, &mut commit);
                commit.push_mutation(Mutation::UpsertAgent(row));
            }
            commit.push_mutation(delete_replay(agent));
        } else {
            let lost_session = self.pending.as_ref().and_then(|p| p.lost_session.clone());
            debug_assert!(
                lost_session
                    .as_deref()
                    .is_none_or(|lost| Some(lost) != session)
            );
            row.engine_session = session.map(str::to_owned);
            let pending = PendingReplay {
                lost_session,
                report_teardown: self.pending.as_ref().is_some_and(|p| p.report_teardown),
                submission: Some(ReplaySubmission {
                    session: row.engine_session.clone(),
                    digest: EngineSentLayers::digest(prompt),
                    transferred_to: (engine != EngineKind::CODEX)
                        .then(|| engine.as_str().to_owned()),
                    inbox_up_to: self.inbox_up_to,
                }),
            };
            commit.push_mutation(Mutation::UpsertAgent(row));
            commit.push_mutation(
                save_replay(agent, &pending)
                    .map_err(|error| EngineError::SessionOwnership(error.to_string()))?,
            );
        }
        self.runtime
            .apply_held(hold, commit)
            .map_err(|error| EngineError::SessionOwnership(error.to_string()))?;
        Ok(())
    }

    fn check_selection(
        &self,
        row: &Agent,
        session: Option<&str>,
    ) -> std::result::Result<(), EngineError> {
        debug_assert_eq!(row.id, self.agent);
        debug_assert!(self.pending.is_some() || self.inbox_up_to.is_some());
        if session.is_some_and(str::is_empty)
            || row.status != AgentStatus::Running
            || row.generation != self.generation
            || read_replay(&self.runtime, row.id)
                .map_err(|error| EngineError::SessionOwnership(error.to_string()))?
                .as_ref()
                != self.pending.as_ref()
        {
            return Err(EngineError::SessionOwnership(
                "the agent or its replay state changed".into(),
            ));
        }
        if row.model == self.model && row.fallbacks == self.fallbacks {
            if self.pending.is_none()
                && (session.is_none() || row.engine_session.as_deref() != session)
            {
                return Err(EngineError::SessionOwnership(
                    "the retained Codex thread changed".into(),
                ));
            }
            return Ok(());
        }
        if self.pending.as_ref().is_none_or(|p| p.submission.is_none()) {
            return Err(EngineError::StaleReplaySelection);
        }
        Err(EngineError::SessionOwnership(
            "the model chain changed during replay verification".into(),
        ))
    }
}
