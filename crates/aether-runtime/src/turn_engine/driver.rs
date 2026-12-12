//! Native engine driver.
use std::collections::VecDeque;

use super::events::SYNTHETIC_ERROR_MODEL;
use super::lost_session::acknowledge_native_input;
use super::steering::PendingInbox;
use super::{
    Arc, BACKGROUND_GRACE, BTreeSet, BusMessage, CancellationToken, Commit, ContentBlock, Crossed,
    DeltaKind, Engine, EngineEvent, EngineOutcome, EngineRequest, EngineTurn, EventKind,
    GateSubject, InvocationSnapshot, MAX_BACKGROUND_IDS, MAX_ENGINE_NAME, MessageRole, Park,
    PermissionDecision, REFUSAL_GRACE, ReapGrace, ResolvedModel, Result, Runtime, STEER_GRACE,
    Served, Steering, StreamState, SubtreeUsage, TURN_IS_OVER, ToolContext, ToolEffects, TurnCtx,
    TurnPricing, Uncommitted, Usage, Verdict, answer_question, budget_crossed, budget_outcome,
    clamp, disallowed_native_spawn_tool, flush_accounting, gated_call, handle_event,
    handle_request, json, missing_harness_tools_note, mpsc, names_exhaustion, park_grace,
    permission_verdict, raise_to, record_consumed, record_refused_call, refusal, side_effect_of,
    start_park, steer, stop_for_crossing, stopping,
};

/// Legacy per-message streams use turn totals as a fallback. Incremental
/// billing streams retain a baseline so final CLI totals replace only this
/// run's provisional accounting.
pub(super) struct DriveResult {
    pub(super) outcome: EngineOutcome,
    /// Later activity invalidates an earlier closing outcome.
    pub(super) receipt_seen: bool,
    /// The caller's token was cancelled; local harness stops use the engine child.
    pub(super) user_cancelled: bool,
    /// Streamed content, tool/bridge activity or steering prevents replay.
    pub(super) activity_seen: bool,
    /// Present when a harness action ended the turn while the engine was
    /// still running: how the wind-down went.
    pub(super) park: Option<Park>,
    /// An invocation this turn carried a cost from the registry's price.
    pub(super) priced: bool,
    /// Per-message usage arrived, so the turn's tokens are already counted.
    pub(super) usage_seen: bool,
    /// The model answered at least once, so this turn recorded an invocation.
    pub(super) invoked: bool,
    /// The model called at least one tool this turn.
    pub(super) ran_tools: bool,
    /// The engine folded its own context during this run.
    pub(super) compacted: bool,
    /// The provider answered this run: a real model message or a finished tool call.
    pub(super) progressed: bool,
    /// Present only for incremental billing; previous runs must survive reconciliation.
    pub(super) usage_before: Option<(Usage, Usage)>,
    pub(super) stream_usage: Usage,
    pub(super) request_usage_seen: bool,
    /// The grant this run crossed while it ran. The turn ends as a budget
    /// stop, not as an engine failure.
    pub(super) budget_stop: Option<Crossed>,
    /// This run's configured or session-reported price, retained for non-request
    /// streams that estimate their closing counters rather than each request.
    pub(super) pricing: TurnPricing,
    /// The failed run's process was seen to exit, or never started: its
    /// session is free for another run to resume.
    pub(super) cleaned_up: bool,
    /// Streamed after the engine's last committed message; shown live, so a
    /// failure record keeps it.
    pub(super) uncommitted: Uncommitted,
    /// The watchdog ended the turn after this much silence.
    pub(super) stalled: Option<std::time::Duration>,
    /// Whether the engine gave its final answer while background jobs ran.
    pub(super) answer_jobs: crate::turn::AnswerJobs,
}

/// How long Claude Code's result is held, when nothing is owed, before stdin
/// closes: it can stream a tool call after a mid-turn result (2 s later on 2026-11-21).
pub(super) const RESULT_QUIET_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Why a plain engine result is held instead of ending the turn at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldResult {
    /// Background work or a steered message is still owed an answer.
    Owed,
    /// Nothing is owed; the engine gets [`RESULT_QUIET_GRACE`] to go on.
    Quiet,
}

/// Model output or a tool call after a held result: the result was not final.
fn continues_after_result(event: &EngineEvent) -> bool {
    event_may_start_request(event) && !matches!(event, EngineEvent::BackgroundTask { .. })
}

/// The turn goes on past a held result: forget it and its deadline, so only
/// the engine's next result, its exit or the stall watchdog can end the turn.
fn reopen_held_result(
    held: &mut Option<HeldResult>,
    settled: &mut Option<EngineOutcome>,
    settle_deadline: &mut Option<tokio::time::Instant>,
    answered_over_jobs: &mut bool,
) {
    if held.take().is_none() {
        return;
    }
    debug_assert!(settled.is_some(), "a held result is a settled one");
    *settled = None;
    *settle_deadline = None;
    *answered_over_jobs = false;
}

fn event_has_activity(event: &EngineEvent, ctx: &TurnCtx) -> bool {
    match event {
        EngineEvent::Session { .. }
        | EngineEvent::ContextUsage { .. }
        | EngineEvent::RateLimit { .. }
        | EngineEvent::Note(_)
        | EngineEvent::ProtocolNote(_)
        | EngineEvent::Done(_) => false,
        EngineEvent::UsageDelta { usage } if is_cost_gap_only(*usage) => false,
        EngineEvent::SessionUsage { session, total, .. } => {
            let mut baseline = ctx
                .agent
                .engine_usage
                .as_ref()
                .filter(|usage| &usage.session == session)
                .map(|usage| usage.total)
                .unwrap_or_default();
            // A receipt's price-source label alone is not model activity.
            baseline.cost_basis = total.cost_basis;
            *total != baseline
        }
        _ => true,
    }
}

/// An empty unreported-cost delta establishes reconciliation without model activity.
pub(super) fn is_cost_gap_only(usage: Usage) -> bool {
    debug_assert!(usage.cost_usd.is_finite() && usage.cost_usd >= 0.0);
    debug_assert!(
        usage
            .estimated_cost_usd
            .is_none_or(|cost| cost.is_finite() && cost >= 0.0)
    );
    !usage.cost_complete
        && usage.cost_gap == Some(aether_core::model::CostGap::Unreported)
        && usage.total_tokens() == 0
        && usage.reasoning_tokens.is_none_or(|tokens| tokens == 0)
        && usage.cost_usd == 0.0
        && usage.estimated_cost_usd.is_none_or(|cost| cost == 0.0)
}

/// An unreported-cost marker after the held receipt names work that receipt cannot cover.
fn uncovers_held_receipt(event: &EngineEvent) -> bool {
    matches!(event, EngineEvent::UsageDelta { usage } if is_cost_gap_only(*usage))
}

/// Only evidence of a possible new model request invalidates closing accounting.
fn event_may_start_request(event: &EngineEvent) -> bool {
    matches!(
        event,
        EngineEvent::Assistant { .. }
            | EngineEvent::Delta(
                aether_core::model::StreamEvent::MessageStart { .. }
                    | aether_core::model::StreamEvent::TextDelta { .. }
                    | aether_core::model::StreamEvent::ThinkingDelta { .. }
                    | aether_core::model::StreamEvent::BlockStart { .. }
                    | aether_core::model::StreamEvent::ToolInputDelta { .. }
            )
            | EngineEvent::ToolResult { .. }
            | EngineEvent::Permission { .. }
            | EngineEvent::Question { .. }
            | EngineEvent::BackgroundTask { running: false, .. }
            | EngineEvent::InputAccepted
    )
}

fn confirms_prompt_delivery(event: &EngineEvent) -> bool {
    match event {
        EngineEvent::Done(outcome) => {
            !outcome.prompt_not_submitted
                && !outcome.is_error
                && !outcome.interrupted
                && !outcome.forced
        }
        EngineEvent::Assistant { model, .. }
        | EngineEvent::Delta(aether_core::model::StreamEvent::MessageStart { model, .. }) => {
            model.as_deref() != Some(SYNTHETIC_ERROR_MODEL)
        }
        EngineEvent::BackgroundTask { .. }
        | EngineEvent::ToolResult { .. }
        | EngineEvent::InputAccepted => false,
        _ => event_may_start_request(event),
    }
}

/// Begin the wind-down for the end a harness action just recorded.
#[allow(clippy::too_many_arguments)]
fn begin_park(
    runtime: &Runtime,
    agent: aether_core::id::AgentId,
    effects: &ToolEffects,
    background: &BTreeSet<String>,
    input: &mut Option<mpsc::Sender<aether_engine::EngineInput>>,
    stop: Option<&mpsc::Sender<std::time::Duration>>,
    engine_cancel: &CancellationToken,
    fired: mpsc::Sender<()>,
    await_reply: bool,
) -> Park {
    debug_assert!(effects.parked(), "no harness action ended the turn");
    debug_assert!(!await_reply || !effects.terminal());
    let grace = park_grace(
        &effects.next,
        !background.is_empty(),
        runtime.config.engine_park_grace,
    );
    start_park(
        agent,
        grace,
        background,
        input,
        // Preserve the native final response and usage receipt after
        // terminal task tools. The bounded park timer still stops an
        // unresponsive engine.
        stop.filter(|_| !effects.terminal()),
        engine_cancel,
        fired,
        await_reply,
    )
}

fn failed_launch(
    error: aether_engine::EngineError,
    kind: super::EngineKind,
    pricing: TurnPricing,
    user_cancelled: bool,
) -> DriveResult {
    debug_assert!(pricing.billed.is_none() || pricing.estimate.is_none());
    let prompt_not_submitted = error.proves_no_submission();
    let teardown_unconfirmed =
        kind == super::EngineKind::CODEX && matches!(error, aether_engine::EngineError::Exited(_));
    debug_assert!(
        pricing
            .billed
            .into_iter()
            .chain(pricing.estimate)
            .all(|cost| cost.rates().all(|rate| rate.is_finite() && rate >= 0.0))
    );
    DriveResult {
        outcome: EngineOutcome {
            is_error: true,
            error: Some(error.to_string()),
            prompt_not_submitted,
            teardown_unconfirmed,
            stale_replay_selection: matches!(
                error,
                aether_engine::EngineError::StaleReplaySelection
            ),
            ..Default::default()
        },
        receipt_seen: false,
        user_cancelled,
        activity_seen: false,
        park: None,
        priced: false,
        usage_seen: false,
        invoked: false,
        ran_tools: false,
        compacted: false,
        progressed: false,
        usage_before: None,
        stream_usage: Usage::default(),
        request_usage_seen: false,
        budget_stop: None,
        pricing,
        cleaned_up: !teardown_unconfirmed,
        uncommitted: Uncommitted::default(),
        stalled: None,
        answer_jobs: crate::turn::AnswerJobs::Idle,
    }
}

impl DriveResult {
    pub(super) fn unanswered(&self) -> bool {
        !self.activity_seen
            && !self.invoked
            && !self.ran_tools
            && (!self.usage_seen || is_cost_gap_only(self.stream_usage))
            && self
                .outcome
                .text
                .as_deref()
                .is_none_or(|text| text.is_empty())
            && self.outcome.usage.total_tokens() == 0
            && self
                .outcome
                .usage
                .reasoning_tokens
                .is_none_or(|tokens| tokens == 0)
            && self.outcome.cost_usd.is_none_or(|cost| cost == 0.0)
            && self.outcome.usage.cost_usd == 0.0
            && self
                .outcome
                .usage
                .estimated_cost_usd
                .is_none_or(|cost| cost == 0.0)
    }
}

/// Run the engine once and pump its events and bridge requests until it
/// reports an outcome.
#[allow(clippy::too_many_arguments)]
pub(super) async fn drive(
    runtime: &Arc<Runtime>,
    ctx: &mut TurnCtx,
    engine: &dyn Engine,
    turn: EngineTurn,
    snapshot: &InvocationSnapshot,
    tool_ctx: &Arc<ToolContext>,
    req_rx: &mut mpsc::Receiver<EngineRequest>,
    effects: &mut ToolEffects,
    resolved: &ResolvedModel,
    cancel: &CancellationToken,
    initial_input: &mut Option<PendingInbox>,
    mut acknowledge_replay: bool,
) -> Result<DriveResult> {
    // The registry's price is the cost authority when it has one, exactly as
    // on the API path. The engine's own turn total is the fallback, so a
    // model the registry cannot price reports no cost rather than a
    // made-up one - and where the registry knows the API model behind the
    // subscription, an API-equivalent estimate rides alongside it. A `default`
    // model the registry cannot price at all is repriced once the session
    // says which model the CLI picked.
    let pricing = TurnPricing::of(runtime, resolved);
    // Subscribed before the engine starts so nothing delivered meanwhile is missed.
    let mut bus = runtime.bus.subscribe();
    // Bound, not thrown away: a detected kill-switch bypass below needs to
    // cancel the process this token was given to, not just close its stdin.
    let engine_cancel = cancel.child_token();
    let mut run = match engine
        .run_with_context(
            turn,
            ctx.launch_context(&runtime.engine_spawns),
            engine_cancel.clone(),
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(failed_launch(
                e,
                engine.kind(),
                pricing,
                cancel.is_cancelled(),
            ));
        }
    };
    let mut input = run.input.take();
    let decisions = run.decisions.take();
    let stop = run.stop.take();
    let initial_cursor = initial_input
        .as_ref()
        .map_or(ctx.agent.inbox_cursor, |input| input.up_to);
    let inbox_before = initial_cursor;
    let mut activity_seen = false;
    let mut receipt_seen = false;
    let mut cleaned_up = false;
    let mut cleanup_expired = false;
    let mut request_after_stop = false;
    let mut receipt_input_cursor = inbox_before;
    let mut steering = Steering::new(inbox_before);
    // Delivered between context assembly and now: hand it over straight away.
    if initial_input.is_some() || acknowledge_replay {
        steering.retry = true;
    } else {
        steer(runtime, ctx, &mut steering, &mut input).await?;
    }
    // A question the engine is blocked on; the next message answers it.
    let mut question: Option<String> = None;
    let mut state = StreamState::new(pricing, resolved.clone());
    runtime.bus.publish_delta(
        ctx.agent.id,
        &mut state.deltas,
        DeltaKind::TurnStarted { turn: ctx.turn },
    );
    // Tools the engine moved to the background: the turn is not over until
    // they report back and the model has answered again.
    let mut background: BTreeSet<String> = BTreeSet::new();
    // The engine's latest result came while background jobs still ran.
    let mut answered_over_jobs = false;
    // The engine's result while it still owes an answer: to background work,
    // or to a steered message it has not folded in yet.
    let mut settled: Option<EngineOutcome> = None;
    let mut settle_deadline: Option<tokio::time::Instant> = None;
    // Set while `settled` is a plain result that later engine output reopens.
    let mut held_result: Option<HeldResult> = None;
    // A harness action ended the turn; the engine is winding down and may
    // not decide the agent's state again.
    let mut park: Option<Park> = None;
    let mut park_reply: Option<(String, serde_json::Value)> = None;
    let mut native_wait: Option<super::native_wait::NativeWait> = None;
    // The turn's slot went to what its native wait waits on.
    let mut off_slot = false;
    // A Codex wait that arrived before any job was reported, held back until
    // a command its batch started reports in or the settle bound passes;
    // then released to be served.
    let mut deferred: Option<(EngineRequest, tokio::time::Instant)> = None;
    // A parking request due to be decided, and whether its deferral is spent:
    // released from `deferred`, or put back behind engine events still buffered.
    let mut released: Option<(EngineRequest, bool)> = None;
    // How many buffered engine events a request put back is decided after.
    let mut events_ahead: usize = 0;
    // Events that arrived while an approval wait watched for the engine leaving.
    let mut kept: VecDeque<EngineEvent> = VecDeque::new();
    // A held action's last job finished: it parks once no job, no buffered
    // engine event and no call of the turn without a result is left.
    let mut held_park_due = false;
    // The park's stop runs on its own timer (`Park::arm_stop`); this is only
    // how the loop learns that it fired.
    let (stop_fired_tx, mut stop_fired_rx) = mpsc::channel::<()>(1);
    // Set once the process has been stopped: the turn ends when its stream
    // closes, or when this expires.
    let mut reap_grace: Option<ReapGrace> = None;
    // Set exactly where the grant is found crossed; the caller turns it into
    // the same stop the scheduler's sweep performs.
    let mut budget_stop: Option<Crossed> = None;
    let mut subtree = SubtreeUsage::default();
    let mut watchdog = super::stall::Watchdog::new(runtime.config.engine_stall_timeout);
    let mut stalled: Option<std::time::Duration> = None;
    // Set by an engine event or bridge request; applied once it is handled,
    // so an approval the operator took hours over is not engine silence.
    let mut touch_pending = false;
    // Outstanding native calls get their own clock, restarted only by model
    // activity: the engine's own timeout should have ended a call long before.
    let mut tool_clock = super::stall::Watchdog::new(runtime.config.tool_call_bound);
    let mut tool_touch_pending = false;
    // Set once the bound stopped the turn: the reason it ends with, whatever the reap reports.
    let mut overdue_reason: Option<String> = None;
    let mut outcome = loop {
        if std::mem::take(&mut touch_pending) {
            watchdog.touch();
        }
        if std::mem::take(&mut tool_touch_pending) {
            tool_clock.touch();
        }
        let woken = match native_wait.as_ref() {
            Some(wait) => wait.ready(runtime, ctx, steering.sent_up_to)?,
            None => None,
        };
        if let Some(first) = woken
            && let Some(wait) = native_wait.take()
        {
            // Back on a slot before the reply lets the engine call its model.
            let slot = (false, park.is_some());
            super::native_wait::follow_slot(runtime, ctx.agent.id, cancel, slot, &mut off_slot)
                .await;
            // Queuing for the slot took time: say what holds now.
            let woken = first.updated(wait.ready(runtime, ctx, steering.sent_up_to)?);
            let steerable = input.is_some();
            // Held past its last job, beside a call still open.
            let outlived_jobs = wait.is_held() && background.is_empty();
            if let Some((tool, call, reply)) =
                wait.release(&woken, steerable, runtime, ctx, &mut steering, effects)?
            {
                state.remember_bridge_reply(tool, call, reply);
                // Its answer lets the engine go on: an earlier result is stale.
                if outlived_jobs && park.is_none() && reap_grace.is_none() {
                    reopen_held_result(
                        &mut held_result,
                        &mut settled,
                        &mut settle_deadline,
                        &mut answered_over_jobs,
                    );
                }
            }
        }
        if held_park_due && kept.is_empty() && run.events.is_empty() {
            let held = native_wait.as_ref().and_then(|wait| wait.held_tool());
            held_park_due = park.is_none() && background.is_empty() && held.is_some();
            // Beside a call with no result yet it stays held, and is decided again.
            if held_park_due
                && held.is_some_and(|tool| state.open_beside(tool).is_empty())
                && let Some(wait) = native_wait.take()
            {
                held_park_due = false;
                let replied = wait.into_park(effects).map(|(tool, input, reply)| {
                    state.remember_bridge_reply(tool.clone(), input.clone(), reply);
                    (tool, input)
                });
                park_reply = replied
                    .filter(|_| engine.kind() == super::EngineKind::CLAUDE_CODE && stop.is_some());
                let started = begin_park(
                    runtime,
                    ctx.agent.id,
                    effects,
                    &background,
                    &mut input,
                    stop.as_ref(),
                    &engine_cancel,
                    stop_fired_tx.clone(),
                    park_reply.is_some(),
                );
                if started.killed() {
                    reap_grace = Some(ReapGrace::start(engine.kind()));
                }
                park = Some(started);
            }
        }
        // Background work and a call awaiting its answer have no deadline. Once
        // neither is left, the engine gets bounded time to answer. Set before
        // the select, so the pass that answered the call already runs under it.
        if settled.is_some()
            && background.is_empty()
            && native_wait.is_none()
            && settle_deadline.is_none()
            && reap_grace.is_none()
        {
            let grace = if steering.outstanding.is_empty() {
                BACKGROUND_GRACE
            } else {
                STEER_GRACE
            };
            settle_deadline = Some(tokio::time::Instant::now() + grace);
        }
        let slot = (native_wait.is_some(), park.is_some());
        super::native_wait::follow_slot(runtime, ctx.agent.id, cancel, slot, &mut off_slot).await;
        let native_deadline = native_wait.as_ref().and_then(|wait| wait.deadline());
        let settle_by = deferred.as_ref().map(|(_, by)| *by);
        let accounting_deadline = state.accounting.deadline();
        // Something else owns the clock while a tool runs, the engine owes
        // an answer to background work, or the turn is winding down.
        let waiting = !state.calls.is_empty()
            || !background.is_empty()
            || settled.is_some()
            || park.is_some()
            || reap_grace.is_some()
            || question.is_some()
            || native_wait.is_some()
            || deferred.is_some()
            || released.is_some();
        let stall_deadline = watchdog.deadline(waiting);
        // A held wait reports in through the harness; only a plain call is bounded.
        let held = native_wait.is_some()
            || question.is_some()
            || park.is_some()
            || reap_grace.is_some()
            || deferred.is_some()
            || settled.is_some();
        // A call the engine reports as a live process (a Codex command) is a background job.
        let bounded = state.calls.keys().any(|id| !background.contains(id));
        let overdue_at = tool_clock.deadline(!bounded || held);
        // Checked before anything is steered: a message never queues behind a call already past it.
        if overdue_at.is_some_and(|at| at <= tokio::time::Instant::now()) {
            let stopped = stop_overdue(
                runtime,
                ctx,
                engine.kind(),
                &bounded_calls(&state, &background),
                &tool_clock,
                &engine_cancel,
                &mut input,
            )?;
            overdue_reason = stopped.error.clone();
            settled = Some(stopped);
            // Reaped like a park: the next turn must not resume a session still being killed.
            reap_grace = Some(ReapGrace::start(engine.kind()));
            continue;
        }
        // Only the events buffered when it arrived: later ones cannot hold it back.
        let behind_events = events_ahead > 0 && !(kept.is_empty() && run.events.is_empty());
        tokio::select! {
            // The check above stops the turn on the next pass.
            () = tokio::time::sleep_until(overdue_at.unwrap_or_else(tokio::time::Instant::now)), if overdue_at.is_some() => {}
            () = tokio::time::sleep_until(stall_deadline.unwrap_or_else(tokio::time::Instant::now)), if stall_deadline.is_some() => {
                let silent = watchdog.silent_for();
                tracing::warn!(agent = %ctx.agent.id, silent_secs = silent.as_secs(), "engine turn stalled; interrupting it");
                stalled = Some(silent);
                break super::stall::stalled_outcome(silent);
            }
            ready = async {
                match input.as_ref() {
                    Some(tx) => tx.reserve().await.is_ok(),
                    None => false,
                }
            }, if steering.retry && input.is_some() && park.is_none() && question.is_none()
                && initial_input.is_none() && !acknowledge_replay => {
                if ready {
                    flush_accounting(runtime, ctx, &mut state.accounting)?;
                    steer(runtime, ctx, &mut steering, &mut input).await?;
                } else {
                    input = None;
                    steering.retry = false;
                }
            }
            () = tokio::time::sleep_until(native_deadline.unwrap_or_else(tokio::time::Instant::now)), if native_deadline.is_some() => {
                // The loop's next pass answers it, back on a slot. A held
                // wait's check-in time is part of its condition instead.
                if let Some(wait) = native_wait.as_mut().filter(|wait| !wait.is_held()) {
                    wait.deadline_reached();
                }
            }
            () = tokio::time::sleep_until(settle_by.unwrap_or_else(tokio::time::Instant::now)), if settle_by.is_some() => {
                released = deferred.take().map(|(req, _)| (req, true));
                // Decided after what the engine reported while it was deferred.
                events_ahead = kept.len() + run.events.len();
            }
            () = tokio::time::sleep_until(accounting_deadline.unwrap_or_else(tokio::time::Instant::now)), if accounting_deadline.is_some() => {
                let commits_before = runtime.store.commits();
                flush_accounting(runtime, ctx, &mut state.accounting)?;
                subtree.note_own_commits(runtime.store.commits().saturating_sub(commits_before));
            }
            ev = next_event(&mut run.events, &mut kept) => {
                events_ahead = events_ahead.saturating_sub(1);
                touch_pending = true;
                if ev.as_ref().is_some_and(|event| state.accounting.flush_before(event)) {
                    // Held readings precede what this commits, and are never
                    // left behind a wait on an operator or the engine.
                    let commits_before = runtime.store.commits();
                    flush_accounting(runtime, ctx, &mut state.accounting)?;
                    subtree.note_own_commits(runtime.store.commits().saturating_sub(commits_before));
                }
                let active = ev.as_ref().is_some_and(|event| event_has_activity(event, ctx));
                if ev.as_ref().is_some_and(confirms_prompt_delivery) {
                    acknowledge_native_input(runtime, ctx, initial_input, &mut acknowledge_replay)?;
                }
                tool_touch_pending |= active;
                if let Some(EngineEvent::Done(outcome)) = &ev {
                    // A requested park stop only loses usage if a request began after it.
                    let stopped = engine_cancel.is_cancelled() || (request_after_stop && park.as_ref().is_some_and(|park| park.stop_requested));
                    observe_closing(outcome, stopped, steering.sent_up_to, &mut receipt_seen, &mut receipt_input_cursor);
                } else if let Some(event) = ev.as_ref() {
                    let starts_request = event_may_start_request(event);
                    if starts_request || (settled.is_some() && uncovers_held_receipt(event)) {
                        receipt_seen = false;
                    }
                    request_after_stop |= starts_request && park.as_ref().is_some_and(|park| park.stop_requested);
                    if continues_after_result(event) && park.is_none() && reap_grace.is_none() {
                        reopen_held_result(&mut held_result, &mut settled, &mut settle_deadline, &mut answered_over_jobs);
                    }
                }
                activity_seen |= active;
                state.interruption = interruption_cause(runtime, ctx, cancel, park.as_ref(), budget_stop.as_ref());
                match ev {
                None => {
                    cleaned_up = true;
                    break settled.take().unwrap_or_else(|| EngineOutcome {
                    is_error: true,
                    error: Some(match reap_grace {
                        Some(_) => "engine stopped after a harness tool ended the turn".into(),
                        None => "engine stream ended unexpectedly".into(),
                    }),
                    ..Default::default()
                    });
                }
                // Being reaped: keep its last word, but the turn is not over
                // until the stream closes, which is when the process is gone.
                Some(EngineEvent::Done(o)) if reap_grace.is_some() || stopping(&park) || cancel.is_cancelled() => {
                    let exhaustion = settled
                        .as_ref()
                        .and_then(|held| held.error.clone())
                        .filter(|error| names_exhaustion(error));
                    settled = Some(merge_reaped_outcome(settled.take(), o));
                    // A synthetic cancellation during reap is not the cause
                    // that made the provider stop answering.
                    if let (Some(error), Some(outcome)) = (exhaustion, settled.as_mut()) {
                        outcome.error = Some(error);
                        outcome.is_error = true;
                    }
                    reap_grace.get_or_insert_with(|| ReapGrace::start(engine.kind()));
                }
                Some(EngineEvent::Done(o)) => {
                    answered_over_jobs = !background.is_empty();
                    // No native background/input acknowledgement can make an
                    // exhausted provider answer. Do not strand the turn on it.
                    if o.error.as_deref().is_some_and(names_exhaustion) {
                        match park.as_mut() {
                            Some(park) => park.stop_now(&engine_cancel),
                            None => engine_cancel.cancel(),
                        }
                        drop(input.take());
                        break o;
                    }
                    if effects.terminal() && !background.is_empty() {
                        // A final receipt does not settle background work still
                        // reported live. Keep it while the bounded park drains
                        // or kills the process; its waiter remains fenced out.
                        settled = Some(o);
                        continue;
                    }
                    // A call the harness has yet to answer is owed like a job's result.
                    let owed = !background.is_empty() || !steering.outstanding.is_empty() || native_wait.is_some();
                    // Claude Code can stream on after a successful result; a failed one goes to
                    // the cleanup below, which merges any later receipt and refuses later calls.
                    let quiet = engine.kind() == super::EngineKind::CLAUDE_CODE && !effects.terminal() && !o.is_error;
                    if input.is_none() || (!owed && !quiet) {
                        // Close stdin first so the engine exits on its own.
                        drop(input.take());
                        break o;
                    }
                    settled = Some(o);
                    held_result = Some(if owed { HeldResult::Owed } else { HeldResult::Quiet });
                    settle_deadline = (!owed).then(|| tokio::time::Instant::now() + RESULT_QUIET_GRACE);
                }
                Some(EngineEvent::BackgroundTask { id, running }) => {
                    // Filled from the engine's own stdout, so bounded like
                    // any other input it controls.
                    let id = clamp(&id, MAX_ENGINE_NAME);
                    // A `wait_for` ending on it is answered at the loop's next pass.
                    if !running && background.contains(&id)
                        && let Some(wait) = native_wait.as_mut()
                    {
                        wait.job_finished(&id);
                    }
                    if running {
                        if background.len() < MAX_BACKGROUND_IDS {
                            background.insert(id);
                        } else {
                            tracing::warn!(agent = %ctx.agent.id, %id, "engine reported more background tasks than the turn tracks; not waiting on this one");
                        }
                        // The command its batch started is live: serve the wait now.
                        if let Some((req, _)) = deferred.take() {
                            released = Some((req, true));
                            events_ahead = kept.len() + run.events.len();
                        }
                    } else if background.remove(&id) && background.is_empty() {
                        // The last result a parked turn was waiting for is
                        // in. Whatever the engine learns from it may no
                        // longer decide anything, so the turn stops paying
                        // for the model loop that would read it.
                        if let Some(park) = park.as_mut()
                            && !park.killed()
                        {
                            park.stop_now(&engine_cancel);
                            reap_grace = Some(ReapGrace::start(engine.kind()));
                        } else if park.is_none() {
                            // Decided at the loop's top, once buffered events are handled.
                            held_park_due = true;
                        }
                    }
                }
                Some(EngineEvent::InputAccepted) => {
                    if park.is_some() {
                        // Taken in after the turn's end was decided, only to be stopped:
                        // the model never acts on it, so it stays queued and wakes the next turn.
                        steering.rewind(ctx.agent.inbox_cursor.max(initial_cursor));
                    } else if let Some(pending) = steering.outstanding.pop_front() {
                        record_consumed(runtime, ctx, pending)?;
                    }
                    // The engine is answering it; its next result decides.
                    held_result = None;
                    settled = None;
                    answered_over_jobs = false;
                    settle_deadline = None;
                }
                Some(EngineEvent::InputRejected { reason }) => {
                    tracing::warn!(agent = %ctx.agent.id, %reason, "engine refused a steered message; it waits for the next turn");
                    steering.rewind(ctx.agent.inbox_cursor.max(initial_cursor));
                    // Nothing else owed: the result already in hand is final.
                    if background.is_empty()
                        && let Some(o) = settled.take()
                    {
                        drop(input.take());
                        break o;
                    }
                }
                Some(EngineEvent::Permission { request_id, tool, input: tool_input, side_effect }) => {
                    // Once the turn's end is committed nothing more may run in
                    // it, so a prompt is denied outright: no operator is asked,
                    // and the wind-down is never suspended on an answer.
                    let verdict = match park.as_mut() {
                        Some(park) => {
                            park.refused(&tool);
                            Verdict { allow: false, approved: false, message: Some(TURN_IS_OVER.to_owned()) }
                        }
                        None => {
                            let declared = side_effect.unwrap_or_else(|| side_effect_of(&tool));
                            permission_verdict(
                                runtime,
                                ctx,
                                GateSubject::from_prompt(runtime, ctx, &tool, &tool_input, declared, tool_input["tool_use_id"].as_str())?,
                                cancel,
                                true,
                                native_asker_gone(decisions.as_ref(), &mut run.events, &mut kept),
                            )
                            .await?
                        }
                    };
                    if let Some(tx) = decisions.as_ref() {
                        let _ = tx.send(PermissionDecision {
                            request_id,
                            allow: verdict.allow,
                            message: verdict.message,
                            answer: None,
                        }).await;
                    }
                }
                Some(EngineEvent::Question { request_id, .. }) if park.is_some() => {
                    // An inbox answer would be consumed by a process being stopped; it waits instead.
                    if let Some(tx) = decisions.as_ref() {
                        let _ = tx.send(PermissionDecision {
                            request_id,
                            allow: false,
                            message: Some(TURN_IS_OVER.to_owned()),
                            answer: None,
                        }).await;
                    }
                }
                Some(EngineEvent::Question { request_id, prompt }) => {
                    // Shown as the agent asking; the person's reply is routed back below.
                    runtime.apply(Commit::new().event(ctx.draft(EventKind::AgentMessage {
                        role: MessageRole::Assistant,
                        content: vec![ContentBlock::Text { text: prompt }],
                        invocation: None,
                    })))?;
                    match steering.pending(runtime, ctx)? {
                        // Already answered while the question was being asked.
                        Some(pending) => answer_question(runtime, ctx, decisions.as_ref(), request_id, pending, &mut steering, &engine_cancel).await?,
                        None => question = Some(request_id),
                    }
                }
                Some(EngineEvent::Session { id, model, tools }) => {
                    // Verified at runtime, not just at argv: a renamed or
                    // rejected `--disallowedTools` is a silent bypass otherwise - the runtime would never see a
                    // spawn the CLI ran natively.
                    if let Some(bypassed) = disallowed_native_spawn_tool(engine.kind(), &tools) {
                        runtime.apply(Commit::new().event(ctx.draft(EventKind::Custom {
                            name: "engine.kill_switch_bypassed".into(),
                            payload: json!({ "engine": engine.kind().as_str(), "tool": bypassed }),
                        })))?;
                        // Stop the process itself, the same path a cancel
                        // uses - closing stdin only asks it to exit, and it
                        // may already be running native subagents the
                        // harness cannot see.
                        // Through the park when the turn has one, or its
                        // wind-down would record this runtime kill as the
                        // engine having stopped itself.
                        match park.as_mut() {
                            Some(park) => park.stop_now(&engine_cancel),
                            None => engine_cancel.cancel(),
                        }
                        break EngineOutcome {
                            interrupted: true,
                            is_error: true,
                            error: Some(format!(
                                "the engine still advertises its native spawn tool \
                                 {bypassed:?} despite the kill-switch flag; refusing to run it \
                                 blind to the harness"
                            )),
                            ..Default::default()
                        };
                    }
                    if let Some(note) = missing_harness_tools_note(engine.kind(), &ctx.agent, &tools) {
                        handle_event(
                            runtime,
                            ctx,
                            snapshot,
                            EngineEvent::ProtocolNote(note),
                            &mut state,
                        )?;
                    }
                    handle_event(
                        runtime,
                        ctx,
                        snapshot,
                        EngineEvent::Session { id, model, tools },
                        &mut state,
                    )?
                }
                Some(ev) => {
                    let reply_received = matches!(&ev, EngineEvent::ToolResult { tool_use_id, .. }
                        if park_reply.as_ref().is_some_and(|(name, input)| state.is_bridge_reply(tool_use_id, name, input)));
                    // Under bypassed approvals the engine's own tools never
                    // reach the bridge, so an accounting is the only moment a
                    // native turn's crossing becomes known. Any
                    // event that moved the figure counts, not one variant: a
                    // third-party engine may hang its usage on its messages.
                    let before = ctx.agent.stats.usage;
                    let commits_before = runtime.store.commits();
                    handle_event(runtime, ctx, snapshot, ev, &mut state)?;
                    if reply_received && let Some(park) = park.as_mut() {
                        park_reply = None;
                        park.ask_to_stop(&mut input, stop.as_ref(), runtime.config.engine_park_grace);
                    }
                    subtree.note_own_commits(
                        runtime.store.commits().saturating_sub(commits_before),
                    );
                    if budget_stop.is_none()
                        && ctx.agent.stats.usage != before
                        && let Some(crossed) = budget_crossed(runtime, ctx, &mut subtree)?
                    {
                        // Ends here, without the wind-down the bridge path
                        // gets: the accounting that crossed the grant is the
                        // figure, so there is nothing left to reap - and
                        // anything the engine said next would be work the
                        // agent was no longer granted.
                        // Through the park when the turn has one (see :738-741) -
                        // else `stopped_by` would blame the engine for this stop.
                        match park.as_mut() {
                            Some(park) => park.stop_now(&engine_cancel),
                            None => engine_cancel.cancel(),
                        }
                        let outcome = budget_outcome(&crossed.reason, settled.take());
                        budget_stop = Some(crossed);
                        break outcome;
                    }
                }
                }
            },
            // The park's own timer stopped the process. From here the turn
            // only reaps what the engine measured before it went.
            Some(()) = stop_fired_rx.recv(), if reap_grace.is_none() => {
                reap_grace = Some(ReapGrace::start(engine.kind()));
            }
            // A stopped Codex process without a receipt may still own its thread.
            () = async {
                match reap_grace.as_mut() {
                    Some(grace) => grace.spent().await,
                    None => std::future::pending().await,
                }
            } => {
                tracing::warn!(agent = %ctx.agent.id, "stopped engine did not exit within the reap grace");
                cleanup_expired = true;
                break settled.take().unwrap_or_default();
            }
            // What the engine owed was not answered in time.
            () = tokio::time::sleep_until(settle_deadline.unwrap_or_else(tokio::time::Instant::now)), if settle_deadline.is_some() && released.is_none() => {
                if req_rx.is_empty() {
                    drop(input.take());
                    if let Some(o) = settled.take() {
                        break o;
                    }
                } else {
                    // A request already sent is served first, and reopens the result.
                    settle_deadline = None;
                }
            }
            next = async {
                match released.take() {
                    Some((req, settled)) => Some((req, settled, false)),
                    None => req_rx.recv().await.map(|req| (req, false, true)),
                }
            }, if deferred.is_none() && !behind_events => {
                // The guard below must see every call and result the engine
                // reported before asking, whichever channel was read first.
                let buffered = kept.len() + run.events.len();
                touch_pending = true;
                tool_touch_pending = true;
                // A call after a held result means the engine is still at work.
                if next.is_some() && park.is_none() && reap_grace.is_none() {
                    reopen_held_result(&mut held_result, &mut settled, &mut settle_deadline, &mut answered_over_jobs);
                }
                let next = match next {
                    Some((req, settled, true))
                        if buffered > 0 && super::native_wait::parks_turn(&req.name, &req.input) =>
                    {
                        // Received all the same: no earlier result ends the turn under it.
                        receipt_seen = false;
                        activity_seen = true;
                        events_ahead = buffered;
                        released = Some((req, settled));
                        continue;
                    }
                    Some((req, settled, _)) => Some((req, settled)),
                    None => None,
                };
                events_ahead = 0;
                if let Some((req, settled)) = next {
                    receipt_seen = false;
                    activity_seen = true;
                    acknowledge_native_input(runtime, ctx, initial_input, &mut acknowledge_replay)?;
                    // What the engine spent before it asked is on the record
                    // before whatever the request commits.
                    flush_accounting(runtime, ctx, &mut state.accounting)?;
                    // Codex reports a command only once it started, so a wait
                    // sent in the same batch can arrive first.
                    if !settled
                        && engine.kind() == super::EngineKind::CODEX
                        && background.is_empty()
                        && park.is_none()
                        && native_wait.is_none()
                        && super::native_wait::parks_turn(&req.name, &req.input)
                    {
                        let by = tokio::time::Instant::now() + super::native_wait::JOB_START_SETTLE;
                        deferred = Some((req, by));
                        continue;
                    }
                    if let Some(refusal) = native_wait.as_ref().and_then(|wait| wait.refusal(&req.name, &req.input)) {
                        let _ = req.reply.send((refusal.into(), true));
                        continue;
                    }
                    let name = req.name.clone();
                    // The grant is checked before the engine acts, not after
                    // the turn: discovering the overrun at the end is one
                    // published comment too late.
                    let known = budget_stop.is_some();
                    if !known
                        && let Some(crossed) = budget_crossed(runtime, ctx, &mut subtree)?
                    {
                        budget_stop = Some(crossed);
                    }
                    if let Some(reason) = budget_stop.as_ref().map(|c| c.reason.clone()) {
                        // Read before the reply consumes the request: a
                        // permission prompt is named `permission` but gates
                        // some other tool, whose name is in the payload.
                        let gated = gated_call(&req);
                        let _ = req.reply.send(refusal(&req.name, &reason));
                        record_refused_call(runtime, ctx, &gated, &reason, &mut state)?;
                        // Stop the process too: refusing bridge calls alone
                        // leaves its own tools running past the grant. Through
                        // the park, so the engine is asked in its own verb and
                        // the reap keeps its final usage. The grace is the
                        // window the refusal needs to reach the engine through
                        // the bridge child, which the stop takes with it.
                        if !known
                            && stop_for_crossing(
                                &mut park,
                                ctx.agent.id,
                                REFUSAL_GRACE,
                                &background,
                                &mut input,
                                stop.as_ref(),
                                &engine_cancel,
                                stop_fired_tx.clone(),
                            )
                        {
                            reap_grace = Some(ReapGrace::start(engine.kind()));
                        }
                    } else if stopping(&park) || overdue_reason.is_some() {
                        // The process is being killed. Nothing served now can
                        // reach it, and a mutation would commit for a turn
                        // whose engine is already gone.
                        let _ = req.reply.send((TURN_IS_OVER.to_owned(), true));
                        if let Some(park) = park.as_mut() {
                            park.refused(&name);
                        }
                    } else if let Some(refusal) = parks_under_open_calls(&req, &state, park.is_some(), native_state(&native_wait, &background)) {
                        tracing::info!(agent = %ctx.agent.id, tool = %name, "parking call refused beside open calls of its turn");
                        let _ = req.reply.send((refusal, true));
                    } else {
                        let reply = (engine.kind() == super::EngineKind::CLAUDE_CODE && stop.is_some())
                            .then(|| (req.name.clone(), req.input.clone()));
                        let (tool, tool_input) = (req.name.clone(), req.input.clone());
                        let (arrived, serving) = (req.arrived, std::time::Instant::now());
                        let served =
                            handle_request(runtime, ctx, tool_ctx, req, effects, cancel, park.is_some(), native_state(&native_wait, &background), engine_left(&mut run.events, &mut kept))
                                .await?;
                        super::bridge::log_slow_call(ctx.agent.id, &tool, arrived, serving);
                        if let Served::Ran(Some(result)) = &served {
                            state.remember_bridge_reply(tool, tool_input, result.clone());
                        }
                        if let Served::NativeWait(wait) = served {
                            native_wait = Some(*wait);
                            continue;
                        }
                        if let Some(park) = park.as_mut() {
                            if matches!(served, Served::Refused) {
                                park.refused(&name);
                            }
                        } else if effects.parked() {
                            // Let Claude acknowledge the MCP reply before interrupting;
                            // otherwise it substitutes a spurious user-rejection result.
                            park_reply = reply.filter(|_| !effects.terminal());
                            let started = begin_park(
                                runtime,
                                ctx.agent.id,
                                effects,
                                &background,
                                &mut input,
                                stop.as_ref(),
                                &engine_cancel,
                                stop_fired_tx.clone(),
                                park_reply.is_some(),
                            );
                            if started.killed() {
                                reap_grace = Some(ReapGrace::start(engine.kind()));
                            }
                            park = Some(started);
                        }
                    }
                }
            }
            // Nothing a person sends can reach a turn that is over: an answer
            // handed to a process about to be killed would be consumed and
            // lost, so it stays in the inbox for the next turn. A pending
            // native wait also wakes on a delivery, which may release it.
            msg = bus.recv(), if park.is_none() && (input.is_some() || question.is_some() || native_wait.is_some()) => {
                let delivered = match msg {
                    Ok(BusMessage::Event(ev)) => {
                        ev.agent_id == Some(ctx.agent.id)
                            && matches!(ev.kind, EventKind::InboxDelivered { .. })
                    }
                    // Fell behind the bus; the store still has what arrived.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => true,
                    _ => false,
                };
                if delivered {
                    flush_accounting(runtime, ctx, &mut state.accounting)?;
                    match question.take() {
                        Some(request_id) => match steering.pending(runtime, ctx)? {
                            Some(pending) => answer_question(runtime, ctx, decisions.as_ref(), request_id, pending, &mut steering, &engine_cancel).await?,
                            None => question = Some(request_id),
                        },
                        // The engine is blocked on a held call: its reply
                        // hands over what arrived.
                        None if native_wait.as_ref().is_some_and(|wait| wait.is_held()) => {}
                        // Steering: what arrived goes to the engine at its next
                        // step instead of waiting for this turn to end.
                        None if initial_input.is_none() && !acknowledge_replay => {
                            steer(runtime, ctx, &mut steering, &mut input).await?;
                        }
                        None => {}
                    }
                }
            }
        }
        // A message steered into a quiet hold gets the steering grace to be folded in.
        if held_result == Some(HeldResult::Quiet) && !steering.outstanding.is_empty() {
            held_result = Some(HeldResult::Owed);
            settle_deadline = Some(tokio::time::Instant::now() + STEER_GRACE);
        }
    };
    // A request put back and never decided is told so, not left without a reply.
    if let Some((request, _)) = released.take() {
        let _ = request.reply.send((TURN_IS_OVER.to_owned(), true));
    }
    if let Some(reason) = overdue_reason {
        super::overdue::keep_reason(&mut outcome, reason);
    }
    let class = crate::exhaustion::engine_error_class(outcome.error.as_deref().unwrap_or(""));
    // A refused sign-in may be relaunched too, so it waits for cleanup as well.
    let relaunchable = crate::exhaustion::native_transient(class)
        || class == aether_core::model::ModelErrorClass::Auth;
    let retry_cleanup = outcome.is_error
        && (stalled.is_some() || relaunchable)
        && park.is_none()
        && budget_stop.is_none()
        && !outcome.interrupted;
    if !cleaned_up
        && !cleanup_expired
        && (engine.kind() == super::EngineKind::CODEX || retry_cleanup)
    {
        // A legacy Codex receipt arrives before process exit.
        drop(input.take());
        engine_cancel.cancel();
        let mut cleanup_grace = ReapGrace::start(engine.kind());
        loop {
            let accounting_deadline = state.accounting.deadline();
            tokio::select! {
                () = tokio::time::sleep_until(accounting_deadline.unwrap_or_else(tokio::time::Instant::now)), if accounting_deadline.is_some() => {
                    flush_accounting(runtime, ctx, &mut state.accounting)?;
                }
                () = cancel.cancelled() => {
                    activity_seen = true;
                    break;
                }
                () = cleanup_grace.spent() => {
                    activity_seen = true;
                    tracing::warn!(agent = %ctx.agent.id, "engine did not close its stream within the cleanup grace");
                    break;
                }
                request = req_rx.recv() => if let Some(request) = request {
                    receipt_seen = false;
                    activity_seen = true;
                    let _ = request.reply.send((TURN_IS_OVER.to_owned(), true));
                },
                event = next_event(&mut run.events, &mut kept) => {
                    let Some(event) = event else {
                        cleaned_up = true;
                        break;
                    };
                    if confirms_prompt_delivery(&event) {
                        acknowledge_native_input(runtime, ctx, initial_input, &mut acknowledge_replay)?;
                    }
                    match event {
                        EngineEvent::Done(receipt) => {
                            observe_closing(&receipt, true, steering.sent_up_to, &mut receipt_seen, &mut receipt_input_cursor);
                            activity_seen = true;
                            merge_cleanup_receipt(&mut outcome, receipt);
                        }
                        event => {
                            state.interruption = interruption_cause(runtime, ctx, cancel, park.as_ref(), budget_stop.as_ref());
                            let active = event_has_activity(&event, ctx);
                            receipt_seen &= !event_may_start_request(&event);
                            activity_seen |= active;
                            let usage_before = ctx.agent.stats.usage;
                            handle_event(runtime, ctx, snapshot, event, &mut state)?;
                            if ctx.agent.stats.usage != usage_before
                                && budget_stop.is_none()
                                && let Some(crossed) = budget_crossed(runtime, ctx, &mut subtree)?
                            {
                                budget_stop = Some(crossed);
                            }
                        }
                    }
                }
            }
        }
    }
    outcome.teardown_unconfirmed |= engine.kind() == super::EngineKind::CODEX && !cleaned_up;
    // The turn is over: a timer still counting down would stop a process
    // that is no longer this turn's, and would misreport who stopped it.
    if let Some(park) = park.as_mut() {
        park.disarm();
    }
    flush_accounting(runtime, ctx, &mut state.accounting)?;
    // Aether finished these calls even if the engine died before echoing
    // their replies. Settle them before classifying genuinely unfinished work.
    let pending: Vec<_> = state.calls.keys().cloned().collect();
    for tool_use_id in pending {
        let reply = state
            .calls
            .get(&tool_use_id)
            .and_then(|call| state.bridge_reply(call))
            .cloned();
        if let Some((content, is_error)) = reply {
            handle_event(
                runtime,
                ctx,
                snapshot,
                EngineEvent::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    exit_code: None,
                },
                &mut state,
            )?;
        }
    }
    // The engine masks its stderr by shape only; the values this daemon knows are masked here.
    if let Some(error) = outcome.error.as_mut()
        && let std::borrow::Cow::Owned(clean) = runtime.tool_runtime.redactor().redact(error)
    {
        *error = clean;
    }
    if let Some(cause) =
        interruption_cause(runtime, ctx, cancel, park.as_ref(), budget_stop.as_ref()).or_else(
            || {
                outcome.interrupted.then(|| {
                    outcome
                        .error
                        .as_ref()
                        .filter(|error| !error.trim().is_empty())
                        .cloned()
                        .unwrap_or_else(|| "engine interruption".into())
                })
            },
        )
    {
        let mut commit = Commit::new();
        if outcome.interrupted
            || !state.calls.is_empty()
            || budget_stop.is_some()
            || (cancel.is_cancelled() && outcome.text.is_none())
        {
            crate::tool_interruption::push_turn_note(&mut commit, &ctx.agent, &cause);
        }
        for call in state.calls.values() {
            if crate::tool_interruption::denial_reason(runtime, ctx.agent.id, call.id)?.is_some() {
                continue;
            }
            crate::tool_interruption::record(
                &mut commit,
                &ctx.agent,
                call.id,
                &call.tool,
                &call.input,
                &cause,
            );
        }
        runtime.apply(commit)?;
    }
    let uncommitted = Uncommitted {
        invocation: Some(state.deltas.invocation()),
        content: state.take_partial(),
    };
    // Under the id of a message left uncommitted, if any: its streamed text
    // stays live until the interrupt or failure that ends the turn keeps it.
    runtime
        .bus
        .publish_delta(ctx.agent.id, &mut state.deltas, DeltaKind::TurnFinished);
    let answer_jobs = match (answered_over_jobs, background.is_empty()) {
        (false, _) => crate::turn::AnswerJobs::Idle,
        (true, true) => crate::turn::AnswerJobs::Finished,
        (true, false) => crate::turn::AnswerJobs::Running,
    };
    Ok(DriveResult {
        answer_jobs,
        receipt_seen: receipt_seen
            && !outcome.interrupted
            && steering.sent_up_to <= receipt_input_cursor,
        outcome,
        user_cancelled: cancel.is_cancelled(),
        activity_seen: activity_seen || steering.sent_up_to > inbox_before,
        park,
        priced: state.priced,
        usage_seen: state.usage_seen,
        invoked: state.invoked,
        ran_tools: state.ran_tools,
        compacted: state.compacted,
        progressed: state.progressed,
        usage_before: state.usage_before,
        stream_usage: state.stream_usage,
        request_usage_seen: state.request_usage_seen,
        budget_stop,
        pricing: state.pricing,
        cleaned_up,
        uncommitted,
        stalled,
    })
}

/// Why `req` may not be served now: it would park the turn, which ends the
/// engine's session, under calls of the turn that have no result yet. Only an
/// idle session's call parks; beside jobs or a pending wait it is held.
fn parks_under_open_calls(
    req: &EngineRequest,
    state: &StreamState,
    parked: bool,
    native: super::bridge::Native,
) -> Option<String> {
    let parks = super::native_wait::parks_turn(&req.name, &req.input);
    if !parks || parked || native != super::bridge::Native::Idle {
        return None;
    }
    super::native_wait::open_calls_refusal(&req.name, &state.open_beside(&req.name))
}

/// What native work a bridge call runs beside: a pending wait, jobs, or none.
fn native_state(
    native_wait: &Option<super::native_wait::NativeWait>,
    background: &BTreeSet<String>,
) -> super::bridge::Native {
    use super::bridge::Native;
    match (native_wait.is_some(), background.is_empty()) {
        (true, _) => Native::Waiting,
        (false, false) => Native::Jobs,
        (false, true) => Native::Idle,
    }
}

/// The outstanding calls the tool-call bound applies to: all but those the
/// engine reports as live background processes.
fn bounded_calls<'a>(
    state: &'a StreamState,
    background: &BTreeSet<String>,
) -> Vec<&'a super::events::PendingCall> {
    state
        .calls
        .iter()
        .filter(|(id, _)| !background.contains(*id))
        .map(|(_, call)| call)
        .collect()
}

/// Stop the engine over a native call past the bound. The turn ends
/// interrupted once its stream closes, its open calls closed with the reason.
fn stop_overdue(
    runtime: &Runtime,
    ctx: &TurnCtx,
    engine: super::EngineKind,
    bounded: &[&super::events::PendingCall],
    clock: &super::stall::Watchdog,
    engine_cancel: &CancellationToken,
    input: &mut Option<mpsc::Sender<aether_engine::EngineInput>>,
) -> Result<EngineOutcome> {
    let silent = clock.silent_for();
    tracing::warn!(agent = %ctx.agent.id, silent_secs = silent.as_secs(), calls = bounded.len(), "native tool call past its bound; interrupting the turn");
    let outcome = super::overdue::stop(runtime, ctx, engine, bounded, silent)?;
    debug_assert!(outcome.interrupted && outcome.error.is_some());
    engine_cancel.cancel();
    drop(input.take());
    Ok(outcome)
}

/// The engine's next event, after any an approval wait kept back.
async fn next_event(
    events: &mut mpsc::Receiver<EngineEvent>,
    kept: &mut VecDeque<EngineEvent>,
) -> Option<EngineEvent> {
    match kept.pop_front() {
        Some(event) => Some(event),
        None => events.recv().await,
    }
}

/// Completes once the engine closed its stream or reported its result, so a
/// bridge call's approval cannot outlive it. What arrives meanwhile is kept,
/// in order, for the loop.
async fn engine_left(events: &mut mpsc::Receiver<EngineEvent>, kept: &mut VecDeque<EngineEvent>) {
    let done = |event: &EngineEvent| matches!(event, EngineEvent::Done(_));
    if kept.iter().any(done) {
        return;
    }
    while let Some(event) = events.recv().await {
        let finished = done(&event);
        kept.push_back(event);
        if finished {
            return;
        }
    }
}

/// Completes once a native prompt's answer can no longer reach the engine:
/// it dropped its answer channel, or it left the turn while keeping that open.
async fn native_asker_gone(
    decisions: Option<&mpsc::Sender<PermissionDecision>>,
    events: &mut mpsc::Receiver<EngineEvent>,
    kept: &mut VecDeque<EngineEvent>,
) {
    tokio::select! {
        () = answers_dropped(decisions) => {}
        () = engine_left(events, kept) => {}
    }
}

/// Completes once the engine has dropped the channel its permission answers
/// arrive on; never for an engine that takes answers another way.
async fn answers_dropped(decisions: Option<&mpsc::Sender<PermissionDecision>>) {
    match decisions {
        Some(tx) => tx.closed().await,
        None => std::future::pending().await,
    }
}

fn observe_closing(
    outcome: &EngineOutcome,
    stopped: bool,
    sent: u64,
    seen: &mut bool,
    cursor: &mut u64,
) {
    debug_assert!(
        outcome
            .cost_usd
            .is_none_or(|cost| cost.is_finite() && cost >= 0.0)
    );
    debug_assert!(!outcome.closing_accounting || !outcome.prompt_not_submitted);
    // Once stopped without coverage, no later receipt can prove all output
    // was reported. A receipt already in hand remains valid until new work.
    if outcome.interrupted || (stopped && !*seen) {
        *seen = false;
    } else if outcome.closing_accounting {
        *seen = true;
        *cursor = sent;
    }
}

fn merge_reaped_outcome(held: Option<EngineOutcome>, mut receipt: EngineOutcome) -> EngineOutcome {
    debug_assert!(
        receipt
            .cost_usd
            .is_none_or(|cost| cost.is_finite() && cost >= 0.0)
    );
    debug_assert!(held.as_ref().is_none_or(|o| {
        o.cost_usd
            .is_none_or(|cost| cost.is_finite() && cost >= 0.0)
    }));
    let Some(mut held) = held else {
        return receipt;
    };
    receipt.is_error |= held.is_error;
    receipt.forced |= held.forced;
    receipt.interrupted |= held.interrupted;
    receipt.teardown_unconfirmed |= held.teardown_unconfirmed;
    receipt.error = receipt.error.or(held.error.take());
    if receipt.usage.total_tokens() > 0 || held.usage.total_tokens() == 0 {
        return receipt;
    }
    held.is_error = receipt.is_error;
    held.forced = receipt.forced;
    held.interrupted = receipt.interrupted;
    held.teardown_unconfirmed = receipt.teardown_unconfirmed;
    held.error = receipt.error;
    held
}

fn merge_cleanup_receipt(outcome: &mut EngineOutcome, receipt: EngineOutcome) {
    debug_assert!(outcome.usage.cost_usd.is_finite() && outcome.usage.cost_usd >= 0.0);
    debug_assert!(receipt.usage.cost_usd.is_finite() && receipt.usage.cost_usd >= 0.0);
    raise_to(&mut outcome.usage, receipt.usage);
    outcome.usage.cost_usd = outcome.usage.cost_usd.max(receipt.usage.cost_usd);
    outcome.usage.merge_cost_coverage(receipt.usage);
    outcome.usage.estimated_cost_usd = match (
        outcome.usage.estimated_cost_usd,
        receipt.usage.estimated_cost_usd,
    ) {
        (Some(before), Some(after)) => Some(before.max(after)),
        (before, after) => before.or(after),
    };
    if receipt
        .cost_usd
        .is_some_and(|cost| outcome.cost_usd.is_none_or(|before| cost >= before))
    {
        outcome.cost_usd = receipt.cost_usd;
        outcome.cost_usage = receipt.cost_usage;
    }
    let class = crate::exhaustion::engine_error_class(receipt.error.as_deref().unwrap_or(""));
    if crate::exhaustion::native_suspends(class) {
        outcome.error = receipt.error;
    }
    if receipt.text.as_deref().is_some_and(|text| !text.is_empty()) {
        outcome.text = receipt.text;
    }
    outcome.forced |= receipt.forced;
    outcome.interrupted |= receipt.interrupted;
    outcome.teardown_unconfirmed |= receipt.teardown_unconfirmed;
}

fn interruption_cause(
    runtime: &Runtime,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    park: Option<&Park>,
    budget: Option<&Crossed>,
) -> Option<String> {
    let (stop_reason, request) = runtime
        .sched
        .lock()
        .running
        .get(&ctx.agent.id)
        .map(|running| (running.stop_reason.clone(), running.cancel_request.clone()))
        .unwrap_or_default();
    if let Some(reason) = stop_reason {
        return Some(format!("scheduler stop: {reason}"));
    }
    if let Some(request) = request {
        return Some(format!(
            "agent cancellation: {}",
            request.reason.as_deref().unwrap_or("cancel requested")
        ));
    }
    if runtime.shutdown.is_cancelled() {
        return Some("a system daemon stop or restart, not requested by the user".into());
    }
    if let Some(budget) = budget {
        return Some(format!("budget stop: {}", budget.reason));
    }
    if cancel.is_cancelled() {
        return Some("turn interrupt".into());
    }
    if park.is_some_and(|park| park.stop_requested || park.killed()) {
        return Some("harness ended the turn".into());
    }
    None
}

#[cfg(test)]
mod receipt_tests {
    use super::*;

    #[test]
    fn only_cost_gap_metadata_leaves_a_run_unanswered() {
        let mut gap = Usage::default();
        gap.mark_cost_gap(aether_core::model::CostGap::Unreported);
        let mut run = super::super::execution::test_run();
        run.usage_seen = true;
        run.stream_usage = gap;
        assert!(is_cost_gap_only(gap));
        assert!(run.unanswered());
        for usage in [
            Usage {
                input_tokens: 1,
                ..gap
            },
            Usage {
                reasoning_tokens: Some(1),
                ..gap
            },
            Usage {
                cost_usd: 1.0,
                ..gap
            },
            Usage {
                estimated_cost_usd: Some(1.0),
                ..gap
            },
            Usage {
                cost_gap: Some(aether_core::model::CostGap::Interrupted),
                ..gap
            },
            Usage::default(),
        ] {
            run.stream_usage = usage;
            assert!(!is_cost_gap_only(usage));
            assert!(!run.unanswered());
        }
    }

    #[test]
    fn cleanup_keeps_cost_counters_paired_with_the_selected_dollar_receipt() {
        let mut outcome = EngineOutcome {
            cost_usd: Some(1.0),
            ..EngineOutcome::default()
        };
        let covered = Usage {
            input_tokens: 200,
            ..Usage::default()
        };
        merge_cleanup_receipt(
            &mut outcome,
            EngineOutcome {
                cost_usd: Some(2.0),
                cost_usage: Some(Box::new(covered)),
                ..EngineOutcome::default()
            },
        );
        assert_eq!(outcome.cost_usd, Some(2.0));
        assert_eq!(outcome.cost_usage.as_deref(), Some(&covered));
        merge_cleanup_receipt(
            &mut outcome,
            EngineOutcome {
                cost_usd: Some(1.0),
                cost_usage: Some(Box::default()),
                ..EngineOutcome::default()
            },
        );
        assert_eq!(outcome.cost_usd, Some(2.0));
        assert_eq!(outcome.cost_usage.as_deref(), Some(&covered));
    }

    #[test]
    fn synthetic_done_cannot_establish_or_replace_closing_accounting() {
        let mut seen = false;
        let mut cursor = 0;
        observe_closing(&EngineOutcome::default(), false, 7, &mut seen, &mut cursor);
        assert!(!seen);
        assert_eq!(cursor, 0);
        observe_closing(
            &EngineOutcome {
                closing_accounting: true,
                ..Default::default()
            },
            false,
            7,
            &mut seen,
            &mut cursor,
        );
        observe_closing(&EngineOutcome::default(), false, 9, &mut seen, &mut cursor);
        assert!(seen);
        assert_eq!(cursor, 7, "synthetic outcomes cannot cover newer input");
    }

    #[test]
    fn interrupted_outcome_never_counts_as_closing_accounting() {
        let mut seen = true;
        let mut cursor = 7;
        observe_closing(
            &EngineOutcome {
                closing_accounting: true,
                interrupted: true,
                ..Default::default()
            },
            false,
            9,
            &mut seen,
            &mut cursor,
        );
        assert!(!seen);
        assert_eq!(cursor, 7);
    }

    #[test]
    fn only_an_unreported_cost_marker_uncovers_a_held_receipt() {
        let mut gap = Usage::default();
        gap.mark_cost_gap(aether_core::model::CostGap::Unreported);
        assert!(uncovers_held_receipt(&EngineEvent::UsageDelta {
            usage: gap
        }));
        assert!(!event_may_start_request(&EngineEvent::UsageDelta {
            usage: gap
        }));
        let counted = Usage {
            input_tokens: 5,
            ..gap
        };
        assert!(!uncovers_held_receipt(&EngineEvent::UsageDelta {
            usage: counted
        }));
        let priced = Usage {
            input_tokens: 5,
            ..Usage::default()
        };
        assert!(!uncovers_held_receipt(&EngineEvent::UsageDelta {
            usage: priced
        }));
    }

    #[test]
    fn receipts_after_an_uncovered_stop_cannot_restore_coverage() {
        let mut seen = false;
        let mut cursor = 0;
        let receipt = EngineOutcome {
            closing_accounting: true,
            ..Default::default()
        };
        for _ in 0..2 {
            observe_closing(&receipt, true, 7, &mut seen, &mut cursor);
            assert!(!seen);
            assert_eq!(cursor, 0);
        }
    }

    #[test]
    fn a_stop_preserves_a_receipt_already_seen() {
        let mut seen = false;
        let mut cursor = 0;
        let receipt = EngineOutcome {
            closing_accounting: true,
            ..Default::default()
        };
        observe_closing(&receipt, false, 7, &mut seen, &mut cursor);
        observe_closing(&receipt, true, 7, &mut seen, &mut cursor);
        assert!(seen);
        assert_eq!(cursor, 7);
    }
}
