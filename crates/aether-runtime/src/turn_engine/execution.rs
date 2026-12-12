//! Native engine execution.
use super::lost_session;
use super::outcome::{engine_failure_text, record_engine_incident};
use super::steering::PendingInbox;
use super::{
    Actor, AgentFilter, ApprovalRequest, Arc, CancellationToken, Commit, CompletionSource,
    ContentBlock, ContextInputs, DriveResult, EngineKind, EngineLink, EngineTurn, EngineTurnGuard,
    EngineTurnHandle, EngineVerdict, EventKind, McpBridge, MessageRole, ModelResponse, Mutation,
    Next, PROTOCOL_NOTE_EVENT, ResolvedModel, Result, Runtime, RuntimeError, SHRUNK_CLOSING_USAGE,
    SubtreeUsage, Task, TaskFilter, ToolEffects, ToolSpec, TurnCtx, Uncommitted, Usage,
    budget_crossed, contract, drive, engine_kind, engine_verdict, json, mpsc, names_exhaustion,
    now, prose_only_next, raise_to, recompute_snapshot_accounting, record_engine_failure,
    record_park, record_unanswered_prompt, tool_context,
};

/// Why a parked turn's uncommitted partial was cut.
const PARKED_PARTIAL: &str = "stopped after the turn ended";

pub(crate) async fn execute(
    runtime: &Arc<Runtime>,
    ctx: &mut TurnCtx,
    resolved: &ResolvedModel,
    model: &aether_core::model::ModelRef,
    cancel: CancellationToken,
    refused_input: &mut Option<PendingInbox>,
) -> Result<EngineLink> {
    let Some(kind) = engine_kind(resolved.provider.protocol) else {
        return Err(RuntimeError::Internal("not an engine provider".into()));
    };
    let mut pending_replay = lost_session::read_replay(runtime, ctx.agent.id)?;
    if let Some(detail) = lost_session::missing_submission_thread(ctx, pending_replay.as_ref()) {
        return Ok(EngineLink::Done(Next::NeedsInspection(detail)));
    }
    let verifying_replay = pending_replay
        .as_ref()
        .is_some_and(|p| p.submission.is_some());
    let preflight_failed = |reason: String| {
        EngineLink::Done(if verifying_replay {
            Next::NeedsInspection(format!("{} {reason}", lost_session::REPLAY_UNCERTAIN))
        } else {
            Next::Failed(reason)
        })
    };
    // An engine found unusable is probed again, and waited for, here.
    let engine = match super::availability::wait_for_engine(
        runtime,
        ctx,
        kind,
        &resolved.provider.id,
        &cancel,
    )
    .await?
    {
        super::availability::Availability::Ready(engine) => engine,
        super::availability::Availability::Unavailable(reason) => {
            return Ok(preflight_failed(reason));
        }
        super::availability::Availability::Cancelled => {
            return Ok(EngineLink::Done(Next::Cancelled(Some("cancelled".into()))));
        }
    };
    if let Some(reason) = ungated_refusal(runtime, &ctx.agent, engine.as_ref()) {
        return Ok(preflight_failed(reason));
    }
    let Some(bridge) = runtime.config.bridge.clone() else {
        return Ok(preflight_failed(
            "engine bridge is not configured on this daemon".into(),
        ));
    };
    if pending_replay.is_some() && !verifying_replay {
        ctx.agent.engine_session = None;
        ctx.agent.engine_sent = None;
    }
    // Long-lived agents keep a settled task as `current_task`, so only a
    // settlement made during this turn may outrank a late provider failure.
    let task_open_at_start = ctx
        .task
        .as_ref()
        .is_some_and(|task| !task.status.is_terminal());

    // ---- context: same inputs as the model path; the engine keeps its own
    // history, so the snapshot records what we sent, not what it saw. ----
    let children = runtime.store.agents(&AgentFilter {
        parent: Some(ctx.agent.id),
        ..Default::default()
    })?;
    let child_tasks: Vec<Task> = runtime
        .store
        .tasks(&TaskFilter {
            run: Some(ctx.agent.run),
            ..Default::default()
        })?
        .into_iter()
        .filter(|t| t.creator == Actor::agent(ctx.agent.id))
        .collect();
    let queued_inbox = runtime.store.inbox(ctx.agent.id, ctx.agent.inbox_cursor)?;
    let refused = refused_input.take().filter(|_| pending_replay.is_none());
    debug_assert!(
        refused
            .as_ref()
            .is_none_or(|input| input.up_to <= ctx.agent.inbox_cursor)
    );
    let retrying_refused = refused.is_some();
    // Keep new messages queued behind a replay check or a refused request.
    let pending_inbox = if verifying_replay || retrying_refused {
        &[]
    } else {
        aether_context::render::deliverable_prefix(&queued_inbox)
    };
    ctx.user_reply_pending |= crate::turn::has_direct_user_message(pending_inbox);
    let pending_approvals: Vec<ApprovalRequest> = runtime
        .store
        .pending_approvals()?
        .into_iter()
        .filter(|a| a.agent_id == ctx.agent.id)
        .collect();
    // A handoff onto this engine owes a checkpoint: the previous model's
    // context is folded here, before the engine is told anything.
    let mut checkpoint = runtime.store.latest_checkpoint(ctx.agent.id)?;
    if pending_replay.is_none()
        && let Some(trigger) = crate::turn::compaction_pending_for_turn(runtime, ctx)?
        && let Some(fresh) = crate::turn::compact(
            runtime,
            ctx,
            trigger,
            checkpoint.as_ref(),
            &child_tasks,
            &cancel,
        )
        .await?
    {
        checkpoint = Some(fresh);
    }
    // Claude Code records the system prompt on a conversation's first request
    // and reuses it verbatim on every resume (`--system-prompt-snapshot`,
    // default on), so a resumed turn cannot update it - the per-agent layers
    // reach the model only through the user turn (ARCHITECTURE.md 8).
    // Carry the checkpoint into every turn's inputs; `prepare_user_prompt`
    // decides whether the session has already been sent this exact text.
    let carried = checkpoint.clone();
    // The engine is sent only the new message and resumes its own history, so
    // the snapshot's tail starts at the checkpoint, as on the API path.
    let transcript_after = carried.as_ref().map(|c| c.provenance.to_seq).unwrap_or(0);
    let transcript = runtime.store.transcript(ctx.agent.id, transcript_after)?;
    // Both engines receive memory in the user turn, digest-gated like the
    // assignment. Rank on the task objective: per-message ranking would
    // reorder and resend the layer almost every turn. Memory relevant to a later message
    // but not to the objective is not surfaced mid-session.
    let memories = crate::turn::retrieve_memories(runtime, ctx, &[], &resolved.model.capabilities)?;
    let memory_records: Vec<_> = memories.injected.iter().map(|m| m.record.clone()).collect();
    let notes = crate::notes::digest(runtime, ctx.agent.id)?;
    let tools: Vec<ToolSpec> = runtime.engine_tool_specs(&ctx.agent);
    let adapter = engine.adapter();
    // The assembler reads the model and effort off the agent; on a fallback link
    // they are this attempt's, not a change to the agent's config.
    let mut agent_for_link = ctx.agent.clone();
    model.clone_into(&mut agent_for_link.model);
    agent_for_link.config.effort = resolved.model.effort_for(ctx.agent.config.effort);
    let profile = runtime.model_profile(resolved);
    let parent = crate::turn::waiting::load_parent(runtime, &ctx.agent)?;
    let context_inputs = ContextInputs {
        agent: &agent_for_link,
        task: ctx.task.as_ref(),
        parent: parent.as_ref(),
        children: &children,
        child_tasks: &child_tasks,
        pending_inbox,
        pending_approvals: &pending_approvals,
        checkpoint: carried.as_ref(),
        transcript: &transcript,
        memories: &memory_records,
        notes: &notes.notes,
        notes_omitted: notes.omitted,
        interruption_notes: "",
        tools,
        model_profile: profile.as_deref(),
        engine_policy: None,
        capabilities: &resolved.model.capabilities,
        adapter: &adapter,
        attachment_dir: runtime.attachment_dir(),
        turn: ctx.turn,
        now: now(),
    };
    let ablation = runtime.parity_ablation;
    let status = aether_context::render::engine_runtime_state(&context_inputs);
    let resume_notes = crate::tool_interruption::resume_notes(runtime, ctx.agent.id)?;
    let assembled = runtime.context.assemble_for_engine(context_inputs);
    let mut status = if ablation.keeps_runtime_status(assembled.synthesized_task_message) {
        status
    } else {
        String::new()
    };
    status.push_str(&resume_notes);
    let mut initial_input =
        lost_session::submitted_inbox(runtime, ctx, pending_replay.as_ref())?.or(refused);
    let stage_inbox = pending_replay.is_some()
        || (kind == EngineKind::CODEX && ctx.agent.engine_session.is_some());
    // Retained Claude input is committed before dispatch but tracked for live fallback.
    let retained_claude = kind == EngineKind::CLAUDE_CODE && ctx.agent.engine_session.is_some();
    if (stage_inbox || retained_claude) && !verifying_replay && !retrying_refused {
        debug_assert!(initial_input.is_none());
        initial_input = PendingInbox::from_assembled(&assembled, pending_inbox);
        debug_assert!(
            initial_input
                .as_ref()
                .is_none_or(|input| input.up_to > ctx.agent.inbox_cursor)
        );
    }
    let defer_current = stage_inbox && assembled.consumed_up_to.is_some();
    let mut snapshot = assembled.snapshot;
    snapshot.memory_retrieval = memories.trace.clone();
    // Explicit (or model-default) effort is independent of registry capability
    // flags. None records that the native harness chooses, not an assumed value.
    snapshot.params.effort = agent_for_link.config.effort;
    snapshot.params.effort_requested = ctx.agent.config.effort;
    snapshot.params.effort_effective = resolved
        .provider
        .protocol
        .effective_effort(&resolved.model.capabilities, snapshot.params.effort);
    if let Some(layer) = snapshot
        .layers
        .iter_mut()
        .find(|layer| layer.kind == aether_core::snapshot::LayerKind::RuntimeState)
    {
        layer.text = Some(status);
    }
    let current_user = if retrying_refused {
        initial_input.as_ref().map(|input| &input.message)
    } else {
        assembled.new_user_message.as_ref()
    };
    let message = if assembled.synthesized_task_message && !retrying_refused {
        // The hoisted assignment already carries the complete objective.
        // Use provenance, never text matching, to distinguish real user input.
        String::new()
    } else {
        current_user
            .map(|m| m.text())
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| "Continue with your task.".into())
    };
    let message_images = current_user
        .map(|message| runtime.engine_images(message))
        .unwrap_or_default();
    // A retained session already holds what it was sent, so an unchanged
    // task or checkpoint is not repeated into it; the nonce marks this
    // turn's harness blocks as unforgeable by earlier-written content.
    let nonce = ulid::Ulid::generate().to_string();
    let replay_image_count = message_images.len()
        + assembled
            .reference_turn
            .and_then(|at| snapshot.messages.get(at))
            .map_or(0, |message| {
                message
                    .content
                    .iter()
                    .filter(|block| matches!(block, ContentBlock::ImageRef(_)))
                    .count()
            });
    // Sent only if the engine loses its session: then the fresh one replays it.
    let (history, reference_turn) = match assembled.native_history_before_trim {
        Some(history) => (history, None),
        None => (
            std::mem::take(&mut snapshot.messages),
            assembled.reference_turn,
        ),
    };
    let mut replay =
        contract::Replay::from_tail(history, reference_turn, current_user).with_tool_ids();
    let prepared = contract::prepare_user_prompt(
        &mut snapshot,
        &message,
        contract::HoistPlan {
            retained: ctx.agent.engine_sent_layers(),
            nonce: &nonce,
        },
    );
    let network_access = ctx.agent.scope.network == aether_core::agent::NetworkPolicy::Allowed;
    let bypass_permissions = ctx.agent.config.approval.require_for.is_empty();
    let network_note = if kind == EngineKind::CODEX {
        aether_engine::codex_app::fresh_turn_network_note(network_access, bypass_permissions)
    } else {
        None
    };
    let replay_limit = replay_prompt_byte_limit(
        &snapshot,
        resolved.model.capabilities.context_window,
        replay_image_count,
        network_note,
    );
    let prompt = if let Some(pending) = pending_replay.as_ref().filter(|p| p.submission.is_none()) {
        let replacement = prepared.replacement_prompt(&mut replay, replay_limit);
        if pending.report_teardown
            && let Some(session) = pending.lost_session.as_deref()
        {
            lost_session::report_teardown_replay(runtime, ctx, session, &replay)?;
        }
        contract::resend_everything(&mut snapshot, &prepared, replacement)
            .unwrap_or_else(|| prepared.prompt.clone())
    } else {
        prepared.prompt.clone()
    };
    let vision = resolved.model.capabilities.vision;
    let images = with_reference_images(runtime, ctx, &snapshot, vision, message_images);
    recompute_snapshot_accounting(&mut snapshot);
    let mut commit = Commit::new()
        .event(ctx.draft(EventKind::SnapshotCreated {
            snapshot: snapshot.id,
            turn: ctx.turn,
            model: snapshot.model.clone(),
            token_estimate: snapshot.token_estimate,
            layers: snapshot.layers.clone(),
        }))
        .mutate(Mutation::PutSnapshot(snapshot.clone()));
    if !defer_current
        && !retrying_refused
        && let Some(user) = current_user
    {
        commit.push_event(ctx.draft(EventKind::AgentMessage {
            role: MessageRole::User,
            content: user.content.clone(),
            invocation: None,
        }));
    }
    if !defer_current && let Some(up_to) = assembled.consumed_up_to {
        ctx.agent.inbox_cursor = up_to;
        ctx.agent.updated_at = now();
        commit.push_event(ctx.draft(EventKind::InboxConsumed {
            up_to,
            items: assembled.consumed_inbox.clone(),
        }));
        if crate::turn::reply_obligation::consumed_user_message(&queued_inbox, up_to) {
            commit.push_event(crate::turn::reply_obligation::owed_draft(ctx, up_to));
        }
    }
    // Scoped: the hold is not `Send`. `agent_row` and `touch` read rows this
    // commit writes back, so both run under it.
    {
        let hold = runtime.hold();
        if !defer_current && assembled.consumed_up_to.is_some() {
            commit.push_mutation(Mutation::UpsertAgent(crate::turn::agent_row(
                runtime, ctx, &hold,
            )?));
        }
        if !snapshot.memory_ids.is_empty() {
            let touched = runtime.memory.touch(&hold, &snapshot.memory_ids)?;
            commit.mutations.extend(touched.mutations);
        }
        commit
            .mutations
            .extend(runtime.memory_holdout_log(&memories, crate::turn::holdout_unit(ctx)));
        runtime.apply_held(hold, commit)?;
    }

    let system_prompt = contract::system_prompt(&snapshot);
    let tool_ctx = Arc::new(tool_context(runtime, ctx));
    let mut turn = EngineTurn {
        redactor: runtime.tool_runtime.redactor().clone(),
        prompt,
        images,
        system_prompt,
        session: ctx.agent.engine_session.clone(),
        session_usage: ctx.agent.engine_session_usage(),
        session_model_usage: ctx
            .agent
            .engine_usage
            .as_ref()
            .filter(|usage| Some(&usage.session) == ctx.agent.engine_session.as_ref())
            .and_then(|usage| usage.models.clone()),
        new_session_id: aether_engine::new_session_id(),
        session_recorder: None,
        model: Some(resolved.model.id.clone()),
        // Launch the same explicit override (or omission) the ledger recorded.
        effort: snapshot.params.effort_effective,
        cwd: tool_ctx.cwd.clone(),
        extra_dirs: ctx.agent.scope.allowed_paths.clone(),
        hidden_env: runtime.tools.engine_hidden_env().to_vec(),
        tool_hidden_env: runtime.tools.hidden_env().to_vec(),
        // No approval requirements at all means the engine may run freely.
        summary_only: false,
        compact_session: false,
        // The threshold the context bar counts down to is where the engine folds.
        // A model threshold at the window is the engine's own default; an
        // agent's, capped at the window, is still passed.
        auto_compact_tokens: resolved
            .model
            .capabilities
            .compaction_tokens
            .filter(|tokens| {
                ctx.agent.config.compaction_tokens.is_some()
                    || *tokens < resolved.model.capabilities.context_window
            }),
        lean_host_context: ctx.agent.config.host_context.is_lean(),
        network_access,
        bypass_permissions,
        temp_dir: None,
        build_env: Vec::new(),
        mcp: None,
    };
    ablation.apply(&mut turn);

    let mut effects = ToolEffects::default();
    // The last context size the engine reported, from the turn before this
    // one - `record_context_usage` only overwrites it once this turn reports
    // its own, so it is still last turn's figure here.
    let context_before_turn = ctx.agent.stats.context_tokens;
    let mut backoff = super::transient::Backoff::new(
        runtime.config.engine_transient_retry_window,
        runtime.config.engine_transient_retry_floor,
    );
    let mut auth_retry = super::auth_retry::AuthRetry::new(
        runtime.config.engine_auth_retries,
        runtime.config.engine_auth_retry_floor,
    );
    let mut gave_up = None;
    // The final run was billed before its backoff; billing it again below
    // would count it twice.
    let mut run_settled = false;
    let mut subtree = SubtreeUsage::default();
    // What the next attempt is sent; a recheck wraps it, never itself.
    let mut pending_prompt = turn.prompt.clone();
    // An earlier attempt of this turn reached the model, so its session holds
    // the prompt: it may only be continued, never sent the prompt again.
    let mut resumed_after_failure = false;
    let mut earlier_tools = false;
    // A fold replaced what the session held, the pictures included.
    let mut folded_this_turn = false;
    let mut recovered_session = false;
    let mut replay_inspection;
    let mut stalls = 0u32;
    let mut run = loop {
        if cancel.is_cancelled() {
            return Ok(EngineLink::Done(Next::Cancelled(Some("cancelled".into()))));
        }
        let token = crate::engine_access::mint_engine_token();
        turn.mcp = ablation
            .keeps_mcp(turn.network_access, turn.bypass_permissions)
            .then(|| McpBridge {
                command: bridge.command.clone(),
                args: vec![
                    "--socket".into(),
                    bridge.socket.to_string_lossy().into_owned(),
                    "mcp-bridge".into(),
                    "--agent".into(),
                    ctx.agent.id.to_string(),
                    "--token".into(),
                    token.clone(),
                ],
            });
        turn.temp_dir = crate::turn::agent_temp_dir(runtime, ctx.agent.id)?;
        turn.build_env = crate::build_cache::prepare(runtime, &ctx.agent)?;
        let staged_input = initial_input
            .as_ref()
            .filter(|input| input.up_to > ctx.agent.inbox_cursor);
        turn.session_recorder = Some(
            match lost_session::recorder(
                runtime,
                ctx,
                pending_replay.as_ref(),
                kind,
                &turn.prompt,
                staged_input,
            ) {
                Ok(recorder) => recorder,
                Err(aether_engine::EngineError::StaleReplaySelection) => {
                    return Ok(EngineLink::Done(Next::Ready));
                }
                Err(error) => return Err(RuntimeError::Internal(error.to_string())),
            },
        );
        let (req_tx, mut req_rx) = mpsc::channel(16);
        let registered = EngineTurnGuard::register(
            runtime,
            ctx.agent.id,
            EngineTurnHandle { token, tx: req_tx },
        );
        let tracking_input =
            pending_replay.is_some() || (kind == EngineKind::CODEX && staged_input.is_some());
        let checking_submission = pending_replay
            .as_ref()
            .is_some_and(|p| p.submission.is_some());
        let mut run = drive(
            runtime,
            ctx,
            engine.as_ref(),
            turn.clone(),
            &snapshot,
            &tool_ctx,
            &mut req_rx,
            &mut effects,
            resolved,
            &cancel,
            &mut initial_input,
            tracking_input && !checking_submission,
        )
        .await?;
        let pending_request = !req_rx.is_empty();
        drop(registered);
        drop(req_rx);
        // The provider answered, so whatever failed earlier is over: the stall
        // count bounds consecutive stalls, the window one outage (MAX_RECOVERIES).
        if run.progressed {
            stalls = 0;
            backoff.recovered();
        }
        // A refused sign-in or spent plan the stalled engine named on its way
        // out is the cause, not the silence: suspend on it, never retry it.
        let named =
            crate::exhaustion::engine_error_class(run.outcome.error.as_deref().unwrap_or(""));
        if run.stalled.is_some() && crate::exhaustion::native_suspends(named) {
            run.stalled = None;
        }
        let class = match run.stalled {
            Some(_) => super::ModelErrorClass::Timeout,
            None => crate::exhaustion::engine_error_class(
                run.outcome.error.as_deref().unwrap_or("unknown error"),
            ),
        };
        if tracking_input {
            pending_replay =
                lost_session::after_run(runtime, ctx, &run, pending_replay.as_ref(), class)?;
        }
        replay_inspection =
            lost_session::inspect_uncertain_submission(runtime, &run, pending_replay.as_ref());
        let verify_after_retry = !checking_submission
            && pending_replay
                .as_ref()
                .is_some_and(|p| p.lost_session.is_none())
            && crate::exhaustion::native_transient(class);
        // A crossed grant is not a lost session: retrying would spend past a
        // budget that is already gone. Nor is a transient failure to reopen
        // it: that session still holds its context and is waited out below.
        if run.park.is_none()
            && run.budget_stop.is_none()
            && !cancel.is_cancelled()
            && !run.outcome.interrupted
            && run.outcome.session_lost
            && !crate::exhaustion::native_suspends(class)
            && !crate::exhaustion::native_transient(class)
            && run.unanswered()
            && !pending_request
            && !recovered_session
            && replay_inspection.is_none()
            && !resumed_after_failure
            && (!run.outcome.teardown_unconfirmed || run.outcome.prompt_not_submitted)
            && let Some(session) = turn.session.as_deref()
        {
            recovered_session = true;
            let replacement = prepared.replacement_prompt(&mut replay, replay_limit);
            pending_replay =
                lost_session::replace(runtime, ctx, kind, session, &run.outcome, &replay)?;
            if kind == EngineKind::CODEX && pending_replay.is_none() {
                run.outcome.interrupted = true;
                run.outcome.error =
                    Some("Codex replay deferred because the model chain or session changed".into());
                break run;
            }
            turn.session = None;
            turn.session_usage = Usage::default();
            turn.session_model_usage = None;
            // The refused session retained nothing, so anything left out of
            // this prompt because it already held it must go in after all.
            // The snapshot is rewritten to what is really sent, its tail and
            // token_estimate recomputed over the rewritten messages, and the
            // `SnapshotCreated` re-announced so a store rebuilt from events
            // matches the stored row instead of the trimmed turn's record.
            if let Some(prompt) = contract::resend_everything(&mut snapshot, &prepared, replacement)
            {
                turn.prompt = prompt;
                let message_images = std::mem::take(&mut turn.images);
                turn.images =
                    with_reference_images(runtime, ctx, &snapshot, vision, message_images);
                pending_prompt.clone_from(&turn.prompt);
                recompute_snapshot_accounting(&mut snapshot);
                runtime.apply(
                    Commit::new()
                        .event(ctx.draft(EventKind::SnapshotCreated {
                            snapshot: snapshot.id,
                            turn: ctx.turn,
                            model: snapshot.model.clone(),
                            token_estimate: snapshot.token_estimate,
                            layers: snapshot.layers.clone(),
                        }))
                        .mutate(Mutation::PutSnapshot(snapshot.clone())),
                )?;
            }
            continue;
        }
        if run.outcome.teardown_unconfirmed {
            lost_session::fence(runtime, ctx, pending_replay.as_ref())?;
        }
        if run.outcome.stale_replay_selection && !cancel.is_cancelled() {
            debug_assert!(run.outcome.prompt_not_submitted);
            debug_assert!(
                pending_replay
                    .as_ref()
                    .is_none_or(|p| p.submission.is_none())
            );
            return Ok(EngineLink::Done(Next::Ready));
        }
        if replay_inspection.is_some() && !verify_after_retry {
            break run;
        }
        if run.stalled.is_none() {
            super::stall::clear_problem(runtime, ctx);
        }
        if let Some(silent) = run.stalled {
            stalls += 1;
            super::stall::record(
                runtime,
                ctx,
                engine.kind(),
                &resolved.model.id,
                silent,
                stalls,
            )?;
            if stalls > super::stall::MAX_RETRIES {
                gave_up = Some(super::stall::gave_up(silent, stalls));
                break run;
            }
        }
        if run.outcome.teardown_unconfirmed {
            break run;
        }
        let auth = auth_retry.applies(runtime, &ctx.agent, engine.kind(), model, class)?;
        let session_known = ctx.agent.engine_session.is_some();
        let retry = if auth {
            super::transient::retry_run(
                &run,
                true,
                pending_request,
                cancel.is_cancelled(),
                session_known,
            )
        } else {
            super::transient::retry_for(
                &run,
                class,
                pending_request,
                cancel.is_cancelled(),
                session_known,
            )
        };
        let resume = match retry {
            super::transient::Retry::No => break run,
            super::transient::Retry::Unconfirmed => {
                gave_up = Some(super::transient::UNCONFIRMED_CLEANUP.to_owned());
                break run;
            }
            super::transient::Retry::Resume(super::transient::Resume::Continue)
                if initial_input.is_some() =>
            {
                super::transient::Resume::Recheck
            }
            super::transient::Retry::Resume(resume) => resume,
        };
        let auth_delay = if auth {
            let Some(delay) = auth_retry.next_delay() else {
                gave_up = Some(auth_retry.gave_up());
                break run;
            };
            Some(delay)
        } else {
            backoff.failed();
            if backoff.spent() {
                gave_up = Some(backoff.gave_up(class));
                break run;
            }
            None
        };
        // Billed before the wait, so a grant its closing receipt crossed ends
        // the turn here instead of authorizing another launch.
        if !run.unanswered() {
            settle_usage(runtime, ctx, &run)?;
            run_settled = true;
        }
        if let Some(crossed) = budget_crossed(runtime, ctx, &mut subtree)? {
            run.budget_stop = Some(crossed);
            break run;
        }
        let error = engine_failure_text(engine.kind(), run.outcome.error.as_deref());
        // Not this run's partial: a retry streams anew, and only the terminal record keeps one.
        record_engine_failure(
            runtime,
            ctx,
            &snapshot,
            &error,
            class,
            true,
            Uncommitted::default(),
        )?;
        if let Some(delay) = auth_delay {
            let provider = &resolved.provider.id;
            match super::auth_retry::wait(
                runtime,
                ctx,
                &auth_retry,
                provider,
                &error,
                delay,
                &cancel,
            )
            .await?
            {
                super::auth_retry::Waited::Relaunch => {}
                super::auth_retry::Waited::Cancelled => break run,
                super::auth_retry::Waited::Refused => {
                    gave_up = Some(auth_retry.refused_elsewhere());
                    break run;
                }
            }
        } else {
            let failure = super::transient::Failure {
                engine: engine.kind(),
                class,
                error: &error,
                resume,
            };
            match super::transient::wait(runtime, ctx, &failure, &mut backoff, &cancel).await? {
                super::transient::Waited::Ready => {}
                super::transient::Waited::Cancelled => break run,
                // Its retryable record stands; the terminal one below records
                // the decision to stop, which ancestors are notified from.
                super::transient::Waited::WindowSpent => {
                    gave_up = Some(backoff.gave_up(class));
                    break run;
                }
            }
        }
        // Descendants may have spent while this turn waited.
        if let Some(crossed) = budget_crossed(runtime, ctx, &mut subtree)? {
            run.budget_stop = Some(crossed);
            break run;
        }
        if verify_after_retry {
            // Re-enter through the saved-prompt verifier with the original input still staged.
            return Ok(EngineLink::Done(Next::Ready));
        }
        earlier_tools |= run.ran_tools;
        folded_this_turn |= run.compacted;
        match resume {
            super::transient::Resume::Replay => {}
            super::transient::Resume::Continue => {
                resumed_after_failure = true;
                pending_prompt = super::transient::continuation_note(class);
                turn.prompt.clone_from(&pending_prompt);
                // The session holds the message's images with its prompt.
                turn.images.clear();
            }
            super::transient::Resume::Recheck => {
                resumed_after_failure = true;
                turn.prompt = super::transient::recheck_note(class, &pending_prompt);
            }
        }
        run_settled = false;
        if pending_replay.is_some() {
            turn.session = None;
        } else {
            turn.session.clone_from(&ctx.agent.engine_session);
        }
        if turn.session.is_none() {
            // Nothing reported a session, so nothing in one can be lost; a
            // fresh id keeps a half-created one from colliding with the retry.
            turn.new_session_id = aether_engine::new_session_id();
        }
        turn.session_usage = ctx.agent.engine_session_usage();
        turn.session_model_usage = ctx
            .agent
            .engine_usage
            .as_ref()
            .filter(|usage| Some(&usage.session) == turn.session.as_ref())
            .and_then(|usage| usage.models.clone());
    };
    // A sharp context drop between turns is a cheap signal that the engine's
    // own compaction replaced retained turns with a summary -
    // not a proof, but enough to make the next turn resend everything.
    const CONTEXT_DROP_RATIO: u64 = 2;
    let context_likely_compacted = matches!(
        (context_before_turn, ctx.agent.stats.context_tokens),
        (Some(before), Some(after)) if before > 0 && after < before / CONTEXT_DROP_RATIO
    );
    // The prompt reached the engine, so the session now holds these layers -
    // unless the check above says its own compaction likely discarded them.
    // Tagged with the session: one the engine replaced retains none of them.
    ctx.agent.engine_sent =
        match context_likely_compacted
            || folded_this_turn
            || run.compacted
            || (run.outcome.is_error && run.unanswered())
        {
            true => None,
            false => ctx.agent.engine_session.clone().map(|session| {
                aether_core::agent::EngineSentLayers {
                    session,
                    layers: prepared.sent,
                }
            }),
        };
    if !run_settled {
        settle_usage(runtime, ctx, &run)?;
    }
    // Giving up reports the outage, but a grant the settled receipts or the
    // subtree crossed meanwhile still ends the agent as a budget stop.
    if gave_up.is_some()
        && run.budget_stop.is_none()
        && let Some(crossed) = budget_crossed(runtime, ctx, &mut subtree)?
    {
        run.budget_stop = Some(crossed);
    }
    // A cost-gap-only delta is receipt metadata, not evidence the model ran.
    let no_usage = !run.usage_seen || super::driver::is_cost_gap_only(run.stream_usage);
    let DriveResult {
        outcome,
        park,
        invoked,
        ran_tools,
        budget_stop,
        uncommitted,
        stalled,
        answer_jobs,
        ..
    } = run;

    // A grant crossed while the turn ran ends the agent through the same path
    // the scheduler's sweep uses: the `budget.exceeded` event, the live
    // subtree cancelled with it, and a terminal status naming the budget -
    // never an engine failure, and never a bare cancel.
    // One decision, so the precedence cannot be split apart at a rebase.
    // A turn whose end a harness action already recorded reports that end,
    // not the cancel its own stop raised.
    let next = effects.next.take();
    // Every harness action that sets `effects.next` starts a park with it
    // (`ToolEffects::parked()` gates `start_park` in `drive`); a `Next` with
    // no park to carry it would fall through and drop the turn's own decision.
    debug_assert!(
        next.is_none() || park.is_some(),
        "a harness action recorded a Next without a park to carry it"
    );
    let hard_exhaustion = outcome.error.as_deref().is_some_and(names_exhaustion);
    match engine_verdict(budget_stop, park, next, cancel.is_cancelled()) {
        EngineVerdict::Budget(crossed, park) => {
            // Cut where it stood, like the sweep's stop: kept the same way.
            super::outcome::record_engine_cancelled(
                runtime,
                ctx,
                &snapshot,
                engine.kind(),
                outcome.error.as_deref(),
                uncommitted,
            )?;
            // The recorded end is gone - the budget stop is terminal - but
            // the wind-down still happened, and an engine that ignored it is
            // exactly what this event is for.
            if let Some(park) = park {
                record_park(runtime, ctx, engine.kind(), &park, &outcome)?;
            }
            crate::scheduler::stop_for_budget(
                runtime,
                ctx.agent.id,
                crossed.usage,
                &crossed.reason,
                // The turn found it, not the sweep; the ledger says which.
                Actor::Agent { id: ctx.agent.id },
            )?;
            return Ok(EngineLink::Done(Next::Failed(crossed.reason)));
        }
        EngineVerdict::Parked(park, next) => {
            record_park(runtime, ctx, engine.kind(), &park, &outcome)?;
            let settled_this_turn = task_open_at_start
                && ctx
                    .task
                    .as_ref()
                    .is_some_and(|task| task.status.is_terminal());
            let decided = matches!(
                next,
                Next::Completed(_)
                    | Next::ImplicitlyCompleted { .. }
                    | Next::Failed(_)
                    | Next::Cancelled(_)
            );
            // A late hard exhaustion overrides only an open decision (a wait).
            if !hard_exhaustion || decided || settled_this_turn || cancel.is_cancelled() {
                // Said after the turn's end was decided: the operator's to see,
                // never part of that decision or of model history.
                super::outcome::record_engine_partial(
                    runtime,
                    ctx,
                    &snapshot,
                    PARKED_PARTIAL,
                    uncommitted,
                )?;
                if hard_exhaustion {
                    record_engine_incident(
                        runtime,
                        ctx,
                        &snapshot,
                        engine.kind(),
                        outcome.error.as_deref(),
                    )?;
                }
                return Ok(EngineLink::Done(next));
            }
        }
        EngineVerdict::Cancelled => {
            super::outcome::record_engine_cancelled(
                runtime,
                ctx,
                &snapshot,
                engine.kind(),
                outcome.error.as_deref(),
                uncommitted,
            )?;
            return Ok(EngineLink::Done(Next::Cancelled(Some("cancelled".into()))));
        }
        EngineVerdict::Ran => {}
    }
    if let Some(detail) = replay_inspection {
        super::outcome::record_engine_partial(runtime, ctx, &snapshot, &detail, uncommitted)?;
        return Ok(EngineLink::Done(Next::NeedsInspection(detail)));
    }
    if outcome.interrupted && !hard_exhaustion {
        let next = super::outcome::record_engine_interrupted(
            runtime,
            ctx,
            &snapshot,
            engine.kind(),
            outcome.error.as_deref(),
            uncommitted,
        )?;
        return Ok(EngineLink::Done(next));
    }
    if outcome.is_error || hard_exhaustion {
        let mut error = engine_failure_text(engine.kind(), outcome.error.as_deref());
        if let Some(gave_up) = gave_up {
            error = format!("{error} ({gave_up})");
        }
        let class = match stalled {
            Some(_) => super::ModelErrorClass::Timeout,
            None => crate::exhaustion::engine_error_class(
                outcome.error.as_deref().unwrap_or("unknown error"),
            ),
        };
        record_engine_failure(runtime, ctx, &snapshot, &error, class, false, uncommitted)?;
        // The failure is recorded, but the agent idles until spoken to: a
        // message resumes the session, where a failed agent is gone for good.
        if stalled.is_some() {
            return Ok(EngineLink::Done(Next::Interrupted));
        }
        if crate::exhaustion::native_suspends(class) {
            *refused_input = initial_input.filter(|input| input.up_to <= ctx.agent.inbox_cursor);
            return Ok(EngineLink::Exhausted { class, error });
        }
        return Ok(EngineLink::Done(Next::Failed(error)));
    }
    // Nothing said and nothing billed: the model never saw the prompt. The
    // blank reply below then counts as a silent turn, never as an answer.
    let blank = outcome.text.as_deref().is_none_or(|t| t.trim().is_empty());
    if blank && !resumed_after_failure && !invoked && no_usage && outcome.usage.total_tokens() == 0
    {
        record_unanswered_prompt(runtime, ctx, engine.kind(), &snapshot)?;
    }
    // `effects.next` was taken above (`next`) and never reassigned since, so
    // it is always `None` here - handled by the `match` above, not here.
    let response = ModelResponse {
        content: outcome
            .text
            .map(|t| vec![ContentBlock::Text { text: t }])
            .unwrap_or_default(),
        ..Default::default()
    };
    // The CLI runs tools inside the turn, so one that worked is no idle turn
    // even when its final message is blank.
    prose_only_next(
        runtime,
        ctx,
        &response,
        ran_tools || earlier_tools,
        CompletionSource::NativeTurn(answer_jobs),
    )
    .map(EngineLink::Done)
}

/// Why `agent` must not run on `engine`: its approval policy gates calls,
/// and the engine detected now cannot ask before acting (Codex exec mode).
/// A CLI replaced since the agent was admitted must not drop its approvals.
fn ungated_refusal(
    runtime: &Runtime,
    agent: &aether_core::agent::Agent,
    engine: &dyn aether_engine::Engine,
) -> Option<String> {
    if runtime.config.yolo || agent.config.approval.is_yolo() || engine.gates_permissions() {
        return None;
    }
    debug_assert!(!agent.config.approval.require_for.is_empty());
    Some(format!(
        "{} now runs as {}, which cannot ask before acting, and this agent's approval \
         policy requires approvals; install a CLI that can (for Codex, one with app-server \
         support), or turn approvals off with `aether set {} --approval none`, then retry \
         with `aether wake {}`",
        engine.kind().as_str(),
        engine.adapter(),
        agent.id,
        agent.id,
    ))
}

/// Fold one engine run's closing totals into the agent's usage and commit it.
/// Each run reconciles only its own provisional, streamed accounting.
pub(super) fn settle_usage(
    runtime: &Arc<Runtime>,
    ctx: &mut TurnCtx,
    run: &DriveResult,
) -> Result<()> {
    ctx.agent.stats.turns = ctx.agent.stats.turns.max(ctx.turn);
    ctx.agent.stats.last_turn_at = Some(now());
    let reconciled;
    if let Some((before, turn_before)) = run.usage_before {
        let final_usage = closing_usage(runtime, ctx, run)?;
        reconciled = true;
        ctx.agent.stats.usage = before;
        ctx.turn_usage = turn_before;
        ctx.add_usage(final_usage);
        debug_assert!(ctx.agent.stats.usage.total_tokens() >= before.total_tokens());
        debug_assert!(ctx.agent.stats.usage.cost_usd >= before.cost_usd);
    } else {
        let fallback = fallback_usage(run);
        reconciled = fallback != Usage::default();
        ctx.add_usage(fallback);
    }
    ctx.agent.updated_at = now();
    let hold = runtime.hold();
    let row = crate::turn::agent_row(runtime, ctx, &hold)?;
    let mut commit = Commit::new().mutate(Mutation::UpsertAgent(row));
    if reconciled {
        commit.push_event(ctx.usage_record(Some(aether_core::model::Billing::Subscription)));
    }
    runtime.apply_held_through_lock(hold, commit, ctx.agent.id, "the turn's closing usage")?;

    Ok(())
}

/// Closing receipts cover failures, but caller cancellation can abort unreported output.
fn interrupted_accounting(run: &DriveResult) -> bool {
    (!run.receipt_seen || run.user_cancelled)
        && !(run.outcome.prompt_not_submitted && run.unanswered())
}

fn fallback_usage(run: &DriveResult) -> Usage {
    debug_assert!(
        run.usage_before.is_none(),
        "fallback has no streamed baseline"
    );
    debug_assert!(run.outcome.cost_usd.is_none_or(|cost| cost >= 0.0));
    let unsubmitted = run.outcome.prompt_not_submitted && run.unanswered();
    let mut usage = Usage::default();
    if !run.usage_seen && run.outcome.usage.total_tokens() > 0 {
        usage = run.outcome.usage;
        let coverage = usage;
        run.pricing.apply(&mut usage);
        if !coverage.cost_complete {
            usage.set_cost(None);
            usage.cost_gap = coverage
                .cost_gap
                .or(Some(aether_core::model::CostGap::Unreported));
        }
        if let Some(cost) = run.outcome.cost_usd {
            usage.estimated_cost_usd = None;
            usage.set_cost(Some(cost));
        }
    } else if !run.priced && !unsubmitted {
        if run.outcome.cost_usd.is_some() {
            usage += Usage::cost_only(run.outcome.cost_usd);
        } else if !run.usage_seen && fallback_has_work(run) {
            usage.mark_cost_gap(aether_core::model::CostGap::Unreported);
        }
    }
    if interrupted_accounting(run) {
        usage.mark_cost_gap(aether_core::model::CostGap::Interrupted);
    }
    usage
}

fn fallback_has_work(run: &DriveResult) -> bool {
    run.invoked
        || !run.outcome.usage.cost_complete
        || run.ran_tools
        || run
            .outcome
            .text
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
        || run
            .outcome
            .usage
            .reasoning_tokens
            .is_some_and(|tokens| tokens > 0)
}

/// Reconcile closing counters and cost against this run's streamed accounting.
fn closing_usage(runtime: &Arc<Runtime>, ctx: &TurnCtx, run: &DriveResult) -> Result<Usage> {
    debug_assert!(
        run.usage_before.is_some(),
        "reconciliation needs a run baseline"
    );
    debug_assert!(run.usage_seen, "the baseline belongs to streamed usage");
    let mut usage = if run.outcome.usage.total_tokens() > 0 {
        run.outcome.usage
    } else {
        run.stream_usage
    };
    let closing_tokens = usage.total_tokens();
    // The engine is untrusted: a closing receipt below the stream must not
    // shrink a turn back under a grant it already crossed.
    let raised = raise_to(&mut usage, run.stream_usage);
    let cost_shortfall = price_closing_usage(&mut usage, run, raised);
    let missing = closing_shortfall_description(usage, closing_tokens, cost_shortfall);
    if interrupted_accounting(run) {
        usage.mark_cost_gap(aether_core::model::CostGap::Interrupted);
    }
    if raised {
        let note = format!("{SHRUNK_CLOSING_USAGE}; {missing}");
        tracing::warn!(agent = %ctx.agent.id, "{note}");
        runtime.apply(Commit::new().event(ctx.draft(EventKind::Custom {
            name: PROTOCOL_NOTE_EVENT.into(),
            payload: json!({ "note": note }),
        })))?;
    }
    Ok(usage)
}

fn price_closing_usage(usage: &mut Usage, run: &DriveResult, raised: bool) -> bool {
    debug_assert!(run.usage_seen);
    debug_assert!(run.outcome.cost_usage.is_none() || run.outcome.cost_usd.is_some());
    let billed = run.outcome.cost_usd.or_else(|| {
        run.stream_usage
            .cost_complete
            .then_some(run.stream_usage.cost_usd)
    });
    usage.set_cost(billed);
    // Preserve request estimates; merged counters cannot select prompt tiers.
    usage.estimated_cost_usd = match billed {
        Some(_) => None,
        None if run.request_usage_seen => run.pricing.request_estimate_of(usage, &run.stream_usage),
        None => run.pricing.estimate_of(usage),
    };
    if billed.is_none() {
        floor_unbilled_cost(usage, run);
    } else if run.outcome.cost_usd.is_none() {
        usage.cost_basis = run.stream_usage.cost_basis;
    } else if raised {
        let covered = closing_cost_coverage(*usage, run);
        return run.pricing.price_closing_shortfall(usage, &covered);
    }
    true
}

/// Without a dollar receipt, the stream's dollars plus base-rate prices for
/// closing tokens it never carried are a floor; the cost gap stays.
fn floor_unbilled_cost(usage: &mut Usage, run: &DriveResult) {
    use aether_core::model::CostBasis;
    let streamed = run.stream_usage;
    debug_assert!(run.outcome.cost_usd.is_none() && !streamed.cost_complete);
    debug_assert!(!usage.cost_complete && usage.cost_usd == 0.0);
    let unstreamed = run.pricing.unstreamed_cost(usage, &streamed);
    usage.cost_usd = streamed.cost_usd + unstreamed;
    usage.cost_gap = streamed
        .cost_gap
        .or(Some(aether_core::model::CostGap::Unreported));
    usage.cost_basis = match (usage.estimated_cost_usd, unstreamed > 0.0) {
        (Some(_), _) => CostBasis::ListPrice,
        (None, false) => streamed.cost_basis,
        (None, true) if streamed.cost_usd == 0.0 => CostBasis::ListPrice,
        (None, true) => streamed.cost_basis.combine(CostBasis::ListPrice),
    };
}

fn closing_cost_coverage(total: Usage, run: &DriveResult) -> Usage {
    let closing = run.outcome.usage;
    let Some(covered) = run.outcome.cost_usage.as_deref() else {
        debug_assert!(
            total.input_tokens >= closing.input_tokens
                && total.output_tokens >= closing.output_tokens
                && total.cache_read_tokens >= closing.cache_read_tokens
                && total.cache_write_tokens >= closing.cache_write_tokens
                && total.cache_write_1h_tokens >= closing.cache_write_1h_tokens
                && total.reasoning_tokens.unwrap_or(0) >= closing.reasoning_tokens.unwrap_or(0),
            "the raised closing counters must cover the receipt"
        );
        return closing;
    };
    debug_assert!(run.outcome.cost_usd.is_some());
    debug_assert!(covered.cache_write_1h_tokens <= covered.cache_write_tokens);
    let mut coverage = *covered;
    // Both receipts prove coverage; neither can make the other's tokens unpriced.
    raise_to(&mut coverage, closing);
    coverage
}

fn closing_shortfall_description(
    usage: Usage,
    closing_tokens: u64,
    cost_shortfall: bool,
) -> &'static str {
    debug_assert!(usage.total_tokens() >= closing_tokens);
    debug_assert!(usage.cost_complete || usage.cost_gap.is_some());
    if usage.total_tokens() == closing_tokens {
        "only reasoning detail was missing, the cost is unaffected"
    } else if !cost_shortfall {
        "the cumulative dollar receipt covers the streamed usage"
    } else if usage.cost_complete {
        "the missing part is priced from the stream"
    } else {
        "the missing part is left out of the billed cost"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_coverage_does_not_reprice_closing_tokens_that_never_streamed() {
        let mut run = test_run();
        run.outcome.cost_usd = Some(0.05);
        run.outcome.usage = Usage {
            input_tokens: 200,
            output_tokens: 10,
            ..Usage::default()
        };
        run.stream_usage = Usage {
            input_tokens: 100,
            output_tokens: 20,
            ..Usage::default()
        };
        run.outcome.cost_usage = Some(Box::new(run.stream_usage));
        let mut total = run.outcome.usage;
        assert!(raise_to(&mut total, run.stream_usage));
        let coverage = closing_cost_coverage(total, &run);
        assert_eq!(coverage.input_tokens, 200);
        assert_eq!(coverage.output_tokens, 20);
        assert_eq!(coverage.total_tokens(), total.total_tokens());
    }

    #[test]
    fn a_previous_receipt_keeps_its_dollars_without_covering_later_activity() {
        let mut run = DriveResult {
            outcome: aether_engine::EngineOutcome {
                cost_usd: Some(2.0),
                usage: Usage {
                    input_tokens: 17,
                    ..Usage::default()
                },
                ..Default::default()
            },
            receipt_seen: false,
            activity_seen: true,
            ..test_run()
        };
        let partial = fallback_usage(&run);
        assert_eq!(partial.cost_usd, 2.0);
        assert_eq!(partial.total_tokens(), 17);
        assert_eq!(
            partial.cost_gap,
            Some(aether_core::model::CostGap::Interrupted)
        );
        assert!(!partial.cost_complete);
        run.receipt_seen = true;
        let complete = fallback_usage(&run);
        assert_eq!(complete.cost_usd, partial.cost_usd);
        assert_eq!(complete.total_tokens(), partial.total_tokens());
        assert!(complete.cost_complete);
        assert_eq!(complete.cost_gap, None);
    }

    #[tokio::test]
    async fn an_interrupted_mixed_stream_keeps_its_known_dollars() {
        let (runtime, _dir) = crate::test_runtime(|_| {}).await;
        let mut ctx = super::super::tests::started_agent_ctx(&runtime).await;
        let before = (ctx.agent.stats.usage, ctx.turn_usage);
        let mut stream = Usage {
            input_tokens: 17,
            cost_usd: 2.0,
            ..Usage::default()
        };
        stream.mark_cost_gap(aether_core::model::CostGap::Unpriced);
        ctx.add_usage(stream);
        let run = DriveResult {
            receipt_seen: false,
            activity_seen: true,
            priced: true,
            usage_seen: true,
            usage_before: Some(before),
            stream_usage: stream,
            ..test_run()
        };
        settle_usage(&runtime, &mut ctx, &run).unwrap();
        assert_eq!(ctx.turn_usage.cost_usd, 2.0);
        assert_eq!(ctx.turn_usage.total_tokens(), 17);
        assert_eq!(
            ctx.turn_usage.cost_gap,
            Some(aether_core::model::CostGap::Mixed)
        );
        assert!(ctx.agent.stats.usage.cost_usd >= before.0.cost_usd + 2.0);
        assert!(ctx.agent.stats.usage.total_tokens() >= before.0.total_tokens() + 17);
        runtime.shutdown().await;
    }
}

#[cfg(test)]
mod fallback_regressions {
    use super::*;

    #[test]
    fn never_invoked_empty_run_stays_complete() {
        let usage = fallback_usage(&test_run());
        assert!(usage.cost_complete);
        assert_eq!(usage, Usage::default());
    }

    #[test]
    fn done_only_tokens_use_the_billed_rate() {
        let mut run = test_run();
        run.outcome.usage.input_tokens = 100;
        run.pricing.billed = Some(aether_core::model::ModelCost {
            input_per_mtok: 2.0,
            output_per_mtok: 4.0,
            cache_read_per_mtok: 0.0,
            cache_write_per_mtok: 0.0,
            cache_write_1h_per_mtok: None,
            above_threshold: None,
        });
        let usage = fallback_usage(&run);
        assert!(usage.cost_complete);
        assert_eq!(usage.cost_usd, 0.0002);
        assert_eq!(usage.estimated_cost_usd, None);
    }

    #[test]
    fn done_only_text_without_usage_is_unreported() {
        let mut run = test_run();
        run.outcome.text = Some("answer".into());
        let usage = fallback_usage(&run);
        assert_eq!(
            usage.cost_gap,
            Some(aether_core::model::CostGap::Unreported)
        );
        assert!(!usage.cost_complete);
        assert_eq!(usage.total_tokens(), 0);
    }

    #[test]
    fn inexact_done_only_counters_stay_unreported() {
        let mut run = test_run();
        run.outcome.usage.input_tokens = 100;
        run.outcome.usage.cost_complete = false;
        run.pricing.billed = Some(aether_core::model::ModelCost {
            input_per_mtok: 2.0,
            ..Default::default()
        });
        let usage = fallback_usage(&run);
        assert_eq!(
            usage.cost_gap,
            Some(aether_core::model::CostGap::Unreported)
        );
        assert!(!usage.cost_complete);
        assert_eq!(usage.cost_usd, 0.0);
    }

    #[test]
    fn interrupted_unpriced_fallback_combines_both_gaps() {
        let mut run = test_run();
        run.receipt_seen = false;
        run.invoked = true;
        run.outcome.usage.input_tokens = 100;
        let usage = fallback_usage(&run);
        assert_eq!(usage.cost_gap, Some(aether_core::model::CostGap::Mixed));
        assert_eq!(usage.total_tokens(), 100);
    }
}

#[cfg(test)]
pub(super) fn test_run() -> DriveResult {
    DriveResult {
        outcome: aether_engine::EngineOutcome::default(),
        receipt_seen: true,
        user_cancelled: false,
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
        pricing: super::TurnPricing::default(),
        cleaned_up: true,
        uncommitted: Uncommitted::default(),
        stalled: None,
        answer_jobs: crate::turn::AnswerJobs::Idle,
    }
}

fn replay_prompt_byte_limit(
    snapshot: &aether_core::snapshot::InvocationSnapshot,
    context_window: u32,
    image_count: usize,
    network_note: Option<&str>,
) -> usize {
    use aether_context::estimate::TokenEstimator;
    use aether_core::snapshot::LayerKind;

    let fixed_tokens = snapshot
        .layers
        .iter()
        .filter(|layer| layer.kind != LayerKind::RecentTail)
        .fold(0_u32, |total, layer| total.saturating_add(layer.tokens));
    debug_assert!(snapshot.layers.iter().all(|layer| layer.text.is_none()));
    debug_assert!(snapshot.params.max_output_tokens.is_some());
    // Only the Codex app-server adds a separate text item to the fresh prompt.
    let network_tokens = network_note.map_or(0, |note| TokenEstimator.text(note) + 4);
    let text_tokens = context_window
        .saturating_sub(snapshot.params.max_output_tokens.unwrap_or_default())
        .saturating_sub(fixed_tokens)
        .saturating_sub(network_tokens)
        .saturating_sub(TokenEstimator.stored_image_tokens(image_count))
        .saturating_sub(4);
    TokenEstimator.text_byte_budget(text_tokens)
}

/// Prepend the task's reference images when sending its assignment. A session
/// that retains the assignment already holds them.
fn with_reference_images(
    runtime: &Runtime,
    ctx: &TurnCtx,
    snapshot: &aether_core::snapshot::InvocationSnapshot,
    vision: bool,
    message_images: Vec<aether_engine::EngineImage>,
) -> Vec<aether_engine::EngineImage> {
    use aether_core::snapshot::{LayerKind, LayerPlacement};
    let assignment_sent = snapshot.layers.iter().any(|layer| {
        layer.kind == LayerKind::RoleTask && layer.placement == LayerPlacement::UserTurn
    });
    if !vision || !assignment_sent {
        return message_images;
    }
    let mut images = runtime.reference_engine_images(ctx.task.as_ref());
    // A resend keeps what was already queued; a reference is never sent twice.
    images.retain(|image| !message_images.contains(image));
    let references = images.len();
    images.extend(message_images);
    debug_assert!(references <= aether_core::reference::MAX_REFERENCE_IMAGES);
    images
}
