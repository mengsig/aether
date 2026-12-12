//! A native session the engine could not reopen: recorded with the engine's
//! own reason, so a lost session can be diagnosed after the fact.
use aether_engine::contract::Replay;

use super::{
    Commit, EngineKind, EventKind, Mutation, Result, Runtime, RuntimeError, TurnCtx, json,
};

/// Recorded each time a turn moves to a fresh session because its own was lost.
pub(super) const SESSION_LOST_EVENT: &str = "engine.session_lost";
const TEARDOWN_UNCONFIRMED_EVENT: &str = "engine.teardown_unconfirmed";
pub(super) const TEARDOWN_UNCONFIRMED: &str = "could not confirm codex app-server group exit";

/// Log why the session is being replaced and how much history is replayed.
pub(super) fn record(
    runtime: &Runtime,
    ctx: &TurnCtx,
    engine: EngineKind,
    session: &str,
    reason: &str,
    replay: &Replay,
) -> Result<()> {
    debug_assert!(!session.is_empty());
    debug_assert!(!reason.is_empty());
    let error = runtime.tool_runtime.redactor().redact(reason);
    tracing::warn!(
        agent = %ctx.agent.id,
        engine = engine.as_str(),
        session,
        error = %error,
        replayed_messages = replay.len(),
        "replacing engine session and replaying the transcript"
    );
    runtime.apply(Commit::new().event(ctx.draft(EventKind::Custom {
        name: SESSION_LOST_EVENT.into(),
        payload: json!({
            "engine": engine.as_str(),
            "session": session,
            "error": error,
            "replayed_messages": replay.len(),
        }),
    })))?;
    Ok(())
}

/// Clear the session and persist why its replacement needs the transcript.
pub(super) fn fence(runtime: &Runtime, ctx: &mut TurnCtx) -> Result<()> {
    let Some(session) = ctx.agent.engine_session.take() else {
        return Ok(());
    };
    debug_assert!(!session.is_empty());
    ctx.agent.engine_sent = None;
    let hold = runtime.hold();
    let mut row = crate::turn::agent_row(runtime, ctx, &hold)?;
    if row
        .engine_session
        .as_deref()
        .is_some_and(|current| current != session)
    {
        return Ok(());
    }
    row.engine_session = None;
    let commit = Commit::new()
        .event(ctx.draft(EventKind::Custom {
            name: TEARDOWN_UNCONFIRMED_EVENT.into(),
            payload: json!({ "session": session, "error": TEARDOWN_UNCONFIRMED }),
        }))
        .mutate(Mutation::UpsertAgent(row));
    runtime.apply_held_through_lock(hold, commit, ctx.agent.id, "the fenced engine session")?;
    Ok(())
}

/// An unconfirmed teardown remains relevant until a replacement session opens.
pub(super) fn pending_replay(runtime: &Runtime, ctx: &TurnCtx) -> Result<Option<String>> {
    if ctx.agent.engine_session.is_some() {
        return Ok(None);
    }
    let Some(fenced) = runtime
        .store
        .latest_agent_custom_event(ctx.agent.id, TEARDOWN_UNCONFIRMED_EVENT)?
    else {
        return Ok(None);
    };
    debug_assert_eq!(fenced.agent_id, Some(ctx.agent.id));
    if runtime
        .store
        .latest_agent_custom_event(ctx.agent.id, "engine.session")?
        .is_some_and(|opened| opened.seq > fenced.seq)
    {
        return Ok(None);
    }
    let EventKind::Custom { payload, .. } = fenced.kind else {
        unreachable!("queried a custom event");
    };
    let session = payload["session"]
        .as_str()
        .filter(|session| !session.is_empty())
        .ok_or_else(|| RuntimeError::Internal("teardown event has no engine session".into()))?;
    Ok(Some(session.to_owned()))
}
