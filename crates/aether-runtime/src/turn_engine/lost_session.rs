//! A native session the engine could not reopen: recorded with the engine's
//! own reason, so a lost session can be diagnosed after the fact.
use aether_engine::contract::Replay;

use super::driver::DriveResult;
use super::{Commit, EngineKind, EventKind, Result, Runtime, TurnCtx, json};

/// Recorded each time a turn moves to a fresh session because its own was lost.
pub(super) const SESSION_LOST_EVENT: &str = "engine.session_lost";

/// Log and record that `session` could not be resumed, with the engine's
/// error (redacted) and how much of the transcript the fresh session replays.
pub(super) fn record(
    runtime: &Runtime,
    ctx: &TurnCtx,
    engine: EngineKind,
    run: &DriveResult,
    session: Option<&str>,
    replay: &Replay,
) -> Result<()> {
    assert!(run.outcome.session_lost, "only a lost session is recorded");
    assert!(session.is_some(), "a fresh session has nothing to lose");
    let raw = run.outcome.error.as_deref().unwrap_or("no reason given");
    let error = runtime.tool_runtime.redactor().redact(raw);
    tracing::warn!(
        agent = %ctx.agent.id,
        engine = engine.as_str(),
        session = session.unwrap_or_default(),
        error = %error,
        replayed_messages = replay.len(),
        "engine session could not be resumed; starting a fresh one with the transcript replayed"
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
