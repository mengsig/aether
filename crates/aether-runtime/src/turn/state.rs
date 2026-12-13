use super::*;

/// The agent row a turn writes: the stored row, with the turn's own progress
/// laid over it.
///
/// A turn holds a snapshot taken when it started, so everything a person can
/// change while it runs - the model, the config, the scope, a pause, and the
/// engine session a model change clears - has to come from the store, or the
/// turn writes the operator's decision back away. Status, stats, cursor, the
/// engine session's own counters and the context it built are the turn's own,
/// and nothing else writes them - except a terminal status, which is never
/// written back over.
///
/// The hold is what makes that true: `UpsertAgent` replaces every column, so
/// the read and the commit that writes it back have to be one step. Taking it
/// as an argument makes the compiler carry the requirement to the call sites,
/// the way `push_inbox` does.
pub(crate) fn agent_row(runtime: &Runtime, ctx: &TurnCtx, _hold: &CommitHold<'_>) -> Result<Agent> {
    let mut agent = runtime
        .store
        .agent(ctx.agent.id)?
        .ok_or_else(|| RuntimeError::NotFound(ctx.agent.id.to_string()))?;
    // Something else ended it while the turn ran (a budget, a cancel): that
    // decision stands, exactly as `finish` honors it. Writing the turn's live
    // status back would revive the agent and lose the reason it was stopped
    // for - the spend below is still the turn's own and is written either way.
    if !agent.status.is_terminal() {
        agent.status = ctx.agent.status.clone();
        agent.status_since = ctx.agent.status_since;
    }
    agent.current_task = ctx.agent.current_task;
    agent.inbox_cursor = ctx.agent.inbox_cursor;
    agent.checkpoint = ctx.agent.checkpoint;
    agent.stats = ctx.agent.stats.clone();
    agent.resume_wait.clone_from(&ctx.agent.resume_wait);
    // Tagged with the session it was read from, so a session the store
    // cleared or replaced meanwhile cannot be billed against these counters.
    agent.engine_usage.clone_from(&ctx.agent.engine_usage);
    // Same rule, same reason: the digests are tagged with the session they
    // were sent on, so a replaced session cannot gate the next turn.
    agent.engine_sent.clone_from(&ctx.agent.engine_sent);
    agent.updated_at = ctx.agent.updated_at;
    Ok(agent)
}

/// [`agent_row`] for the two points where the turn itself owns the session:
/// one the engine just opened, and one it refused to resume.
///
/// Only for the engine the agent is still on, unless a handoff is pending.
/// Different explicit models within one native engine share its session;
/// a cross-engine move or a reset to the native default needs a checkpoint.
pub(crate) fn agent_row_with_session(
    runtime: &Runtime,
    ctx: &TurnCtx,
    hold: &CommitHold<'_>,
) -> Result<Agent> {
    let mut agent = agent_row(runtime, ctx, hold)?;
    let same_engine = runtime.engine_of(&ctx.agent.model).is_some()
        && runtime.engine_of(&ctx.agent.model) == runtime.engine_of(&agent.model);
    let handoff_pending = matches!(
        compaction_pending(runtime, agent.id)?,
        Some(CompactionTrigger::Handoff { .. })
    );
    if (agent.model == ctx.agent.model || same_engine) && !handoff_pending {
        agent.engine_session.clone_from(&ctx.agent.engine_session);
    }
    Ok(agent)
}

/// Record the turn's end and act on it, in one go; the turn itself waits out
/// a locked database between the two (`execute`).
#[cfg(test)]
pub(super) fn finish(runtime: &Runtime, ctx: &TurnCtx, next: Next) -> Result<()> {
    match record_end(runtime, ctx, next)? {
        Some(ended) => after_end(runtime, ctx, ended),
        None => Ok(()),
    }
}

/// What a recorded end leaves to do once it is durable.
pub(super) struct Ended {
    reap: Option<crate::commands::PendingReap>,
    bench: Option<(String, BlockReason)>,
    cancelled: bool,
}

/// Commit the turn's end: the agent's next status, the lease released. One
/// atomic commit with no effect until it lands, so a refused one can simply
/// be recorded again. `None` when the turn's end is not this turn's to write.
pub(super) fn record_end(runtime: &Runtime, ctx: &TurnCtx, next: Next) -> Result<Option<Ended>> {
    // Above the read: the whole row is written back below, so an `update_agent`
    // landing between the two would be silently reverted.
    let hold = runtime.hold();
    let mut agent = runtime
        .store
        .agent(ctx.agent.id)?
        .ok_or_else(|| RuntimeError::NotFound(ctx.agent.id.to_string()))?;
    // Something else ended it while the turn ran (a budget, a cancel): that
    // decision stands.
    if agent.status.is_terminal() || agent.generation != ctx.agent.generation {
        return Ok(None);
    }
    let at = now();
    // Whatever happens next, the interrupted wait was either restored
    // explicitly below or superseded by the agent's own decision.
    agent.resume_wait = None;
    let invocation = latest_invocation_id(runtime, ctx.agent.id)?;
    let mut commit = Commit::new();
    let mut reap = None;
    let mut bench = None;
    let (next, implicit) =
        prepare_implicit_completion(runtime, &hold, &mut commit, &agent, ctx, next)?;
    let cancelled = matches!(next, Next::Cancelled(_));
    // Asked for while the turn ran: fold now rather than at the next message.
    let owed_by = match compaction_pending(runtime, ctx.agent.id)? {
        Some(CompactionTrigger::Explicit { by }) => Some(by),
        _ => None,
    };
    match next {
        Next::Ready => {
            agent.transition(AgentStatus::Ready, at)?;
            commit.push_mutation(Mutation::ClearLease(agent.id));
            commit.push_event(ctx.draft(EventKind::LeaseReleased));
            push_turn_completed(&mut commit, ctx, invocation, AgentStatusKind::Ready, at);
            commit.push_mutation(Mutation::UpsertAgent(agent));
        }
        Next::Waiting(condition) => {
            let condition = match runtime.config.wait_timeout {
                Some(timeout) => condition.with_deadline(deadline_after(timeout)),
                None => condition,
            };
            agent.transition(
                AgentStatus::Waiting {
                    condition: condition.clone(),
                },
                at,
            )?;
            commit.push_mutation(Mutation::ClearLease(agent.id));
            commit.push_event(ctx.draft(EventKind::LeaseReleased));
            commit.push_event(ctx.draft(EventKind::AgentWaiting { condition }));
            push_turn_completed(&mut commit, ctx, invocation, AgentStatusKind::Waiting, at);
            match owed_by {
                Some(by) => runtime.ready_for_compaction(&hold, &mut commit, &mut agent, by)?,
                None => commit.push_mutation(Mutation::UpsertAgent(agent)),
            }
        }
        Next::Completed(summary) => {
            push_turn_completed(&mut commit, ctx, invocation, AgentStatusKind::Completed, at);
            reap = Some(runtime.terminate_agent_with_result(
                &hold,
                &mut commit,
                agent,
                AgentStatus::Completed { summary },
                ctx.base_actor.clone(),
                implicit,
            )?);
        }
        Next::ImplicitlyCompleted { .. } => unreachable!("implicit completion was prepared"),
        Next::Failed(error) => {
            push_turn_completed(&mut commit, ctx, invocation, AgentStatusKind::Failed, at);
            reap = Some(runtime.terminate_agent(
                &hold,
                &mut commit,
                agent,
                AgentStatus::Failed { error },
                ctx.base_actor.clone(),
            )?);
        }
        Next::Interrupted => {
            let condition = WaitCondition::Inbox;
            agent.transition(
                AgentStatus::Waiting {
                    condition: condition.clone(),
                },
                at,
            )?;
            commit.push_mutation(Mutation::ClearLease(agent.id));
            commit.push_event(ctx.draft(EventKind::LeaseReleased));
            commit.push_event(ctx.draft(EventKind::AgentInterrupted { turn: ctx.turn }));
            commit.push_event(ctx.draft(EventKind::AgentWaiting { condition }));
            push_turn_completed(&mut commit, ctx, invocation, AgentStatusKind::Waiting, at);
            // An operator stop stands: an owed fold waits for the next turn.
            commit.push_mutation(Mutation::UpsertAgent(agent));
        }
        Next::Suspended(cause) => {
            // §5 fence: only a turn whose row is still Running suspends it. A
            // replay or a racing attempt sees Blocked and writes nothing, so
            // the ancestors are told once and the episode keeps its schedule.
            if agent.status.kind() != AgentStatusKind::Running {
                return Ok(None);
            }
            let suspension = crate::exhaustion::plan(runtime, &agent, &cause)?;
            agent.transition(
                AgentStatus::Blocked {
                    reason: suspension.reason.clone(),
                },
                at,
            )?;
            commit.push_mutation(Mutation::ClearLease(agent.id));
            commit.push_event(ctx.draft(EventKind::LeaseReleased));
            commit.push_event(ctx.draft(EventKind::AgentBlocked {
                reason: suspension.reason.describe(),
                dependency: None,
            }));
            crate::exhaustion::record(
                runtime,
                &hold,
                &mut commit,
                &agent,
                &cause,
                &suspension,
                &ctx.base_actor,
            )?;
            push_turn_completed(&mut commit, ctx, invocation, AgentStatusKind::Blocked, at);
            commit.push_mutation(Mutation::UpsertAgent(agent));
            bench = Some((cause.model.provider.clone(), suspension.reason));
        }
        Next::Cancelled(reason) => {
            let request = runtime
                .sched
                .lock()
                .running
                .get(&ctx.agent.id)
                .and_then(|running| running.cancel_request.clone());
            // Only the daemon stopping ended the turn: leave it Running under
            // its lease, as a crash would, so the next start recovers it.
            if request.is_none() && runtime.shutdown.is_cancelled() {
                return Ok(None);
            }
            let (by, reason) = request.map_or((Actor::System, reason), |request| {
                (request.by, request.reason)
            });
            push_turn_completed(&mut commit, ctx, invocation, AgentStatusKind::Cancelled, at);
            reap = Some(runtime.terminate_agent(
                &hold,
                &mut commit,
                agent,
                AgentStatus::Cancelled { reason },
                by,
            )?);
        }
    }
    runtime.apply_held(hold, commit)?;
    Ok(Some(Ended {
        reap,
        bench,
        cancelled,
    }))
}

fn prepare_implicit_completion(
    runtime: &Runtime,
    hold: &CommitHold<'_>,
    commit: &mut Commit,
    agent: &Agent,
    ctx: &TurnCtx,
    next: Next,
) -> Result<(Next, Option<aether_core::task::TaskResult>)> {
    let Next::ImplicitlyCompleted {
        task,
        result,
        stale_receipt,
    } = next
    else {
        return Ok((next, None));
    };
    assert!(
        result.ended_without_completion,
        "a prose result is marked implicit"
    );
    debug_assert!(!agent.status.is_terminal());
    debug_assert_eq!(agent.id, ctx.agent.id);
    if agent.current_task != Some(task)
        || !runtime
            .store
            .task(task)?
            .is_some_and(|task| !task.status.is_terminal())
    {
        return Ok((Next::Waiting(WaitCondition::Inbox), None));
    }
    // A closing receipt may repeat prose from before the engine accepted its latest input.
    if stale_receipt
        || ((ctx.user_reply_pending || ctx.reply_given_unrecorded)
            && reply_obligation::load(runtime, agent.id)?)
    {
        runtime.push_inbox(
            hold,
            commit,
            agent,
            InboxKind::Wake {
                reason: "The latest inbox message still needs a reply. Respond in visible assistant text."
                    .into(),
            },
            Actor::System,
        )?;
        return Ok((Next::Ready, None));
    }
    // A delivery accepted before this commit must reach the worker if it has another turn.
    if agent.config.max_turns.is_none_or(|max| ctx.turn < max)
        && crate::scheduler::has_unread_inbox(runtime, agent)?
    {
        return Ok((Next::Ready, None));
    }
    if agent.config.long_lived {
        return Ok((Next::Waiting(WaitCondition::Inbox), None));
    }
    Ok((Next::Completed(Some(result.summary.clone())), Some(result)))
}

/// The turn's `agent.turn_completed`, then at once the event that says it
/// ended on an unanswered tool error, so a host finds the two together.
fn push_turn_completed(
    commit: &mut Commit,
    ctx: &TurnCtx,
    invocation: Option<InvocationId>,
    next: AgentStatusKind,
    at: Timestamp,
) {
    commit.push_event(ctx.draft(EventKind::AgentTurnCompleted {
        turn: ctx.turn,
        invocation,
        next,
    }));
    if let Some(failed) = &ctx.unanswered_tool_error {
        commit.push_event(ctx.draft(failed.turn_ended(ctx, at)));
    }
}

/// The steps that follow a durable end: reaping, benching a spent provider,
/// and repeating a cancellation down the tree.
pub(super) fn after_end(runtime: &Runtime, ctx: &TurnCtx, ended: Ended) -> Result<()> {
    let Ended {
        reap,
        bench,
        cancelled,
    } = ended;
    // Only once the agent is durably terminal: its processes outlive nothing.
    if let Some(reap) = reap {
        runtime.reap_ended_agent(reap);
    }
    // Only once the suspension is durable: the bench holds every other agent
    // off a spent provider until this one has probed it. A longer hold already
    // on the provider stands - `backoff` keeps the later expiry - and the probe
    // then waits behind it, which costs time but never gives the agent up.
    if let Some((
        provider,
        BlockReason::Exhausted {
            class, next_probe, ..
        },
    )) = bench
    {
        let wait = (next_probe - aether_core::time::now())
            .to_std()
            .unwrap_or_default();
        crate::scheduler::backoff(
            runtime,
            &provider,
            format!("{} from the provider", class.as_str()),
            wait,
        )?;
    }
    if (cancelled || ctx.hard_cancel.is_cancelled()) && !runtime.shutdown.is_cancelled() {
        // Repeat after this turn settles. The durable cancellation journal
        // retains the request if any descendant is still running or this walk
        // fails. A daemon shutdown alone must not cancel otherwise idle children.
        let by = runtime
            .sched
            .lock()
            .running
            .get(&ctx.agent.id)
            .and_then(|running| {
                running
                    .cancel_request
                    .as_ref()
                    .map(|request| request.by.clone())
            })
            .unwrap_or(Actor::System);
        runtime.cancel_live_children(ctx.agent.id, by)?;
    }
    Ok(())
}

/// The link that answered ends the exhaustion episode it was in, if any. A
/// fallback answering ends nothing: the episode belongs to the spent link.
/// Committed with the invocation that answered, under the same hold,
/// and only for the first completed invocation on that link. `pub(crate)`: the
/// engine path commits its own invocations. Returns the provider whose refused
/// sign-in this answer ends and when: the caller settles it once the commit
/// landed, so a commit rebuilt after contention decides the same again.
/// `answered_at` is when the answer was read, before any wait for the hold,
/// so a refusal recorded during that wait is newer than it.
pub(crate) fn close_exhaustion_episode(
    runtime: &Runtime,
    ctx: &mut TurnCtx,
    hold: &CommitHold<'_>,
    commit: &mut Commit,
    answered: &ModelRef,
    answered_at: Timestamp,
) -> Result<Option<(String, Timestamp)>> {
    if ctx.recovery_checked_for.as_ref() == Some(answered) {
        return Ok(None);
    }
    ctx.recovery_checked_for = Some(answered.clone());
    let refused = record_auth_answer(runtime, ctx, commit, &answered.provider, answered_at)?;
    let Some(provider) = crate::exhaustion::record_recovery(
        runtime,
        hold,
        commit,
        &ctx.agent,
        answered,
        &ctx.base_actor,
    )?
    else {
        // A turn outside the episode answered: the sign-in works for the
        // agents suspended on it as well.
        if let Some((provider, _)) = &refused {
            crate::scheduler::provider_recovered_by_probe(
                runtime,
                hold,
                commit,
                provider,
                ctx.agent.id,
            )?;
        }
        return Ok(refused);
    };
    // The claim guarded a provider that had said no; it has now said yes, so
    // the rest of this turn is no reason to keep everyone else waiting.
    crate::scheduler::release_probe_claim_of(&mut runtime.sched.lock(), ctx.agent.id);
    // Everyone else parked on this provider may try now; the tick still lets
    // them through one at a time.
    crate::scheduler::provider_recovered_by_probe(runtime, hold, commit, &provider, ctx.agent.id)?;
    Ok(refused)
}

/// When `provider` was known to refuse its sign-in, record durably that it
/// answered, and that a credentials bench on it ends. Changes no state.
/// The record names no run: expiring the answering run's history keeps it.
fn record_auth_answer(
    runtime: &Runtime,
    ctx: &TurnCtx,
    commit: &mut Commit,
    provider: &str,
    at: Timestamp,
) -> Result<Option<(String, Timestamp)>> {
    debug_assert!(!provider.is_empty(), "an answer names its provider");
    debug_assert!(at <= now(), "an answer is read before it is recorded");
    if runtime.provider_auth(provider)?.is_none() {
        return Ok(None);
    }
    let fence = aether_core::event::EventDraft::new(
        aether_core::event::Actor::Scheduler,
        EventKind::Custom {
            name: crate::scheduler::auth_answered_event(provider),
            payload: serde_json::json!({
                "provider": provider,
                "kind": aether_core::agent::PROVIDER_AUTH,
                "at": at,
                "agent": ctx.agent.id,
            }),
        },
    );
    debug_assert!(
        fence.run.is_none(),
        "run history expiry must not take the fence"
    );
    commit.push_event(fence);
    if crate::scheduler::credentials_benched(runtime, provider) {
        commit.push_event(aether_core::event::EventDraft::new(
            aether_core::event::Actor::Scheduler,
            EventKind::ProviderRecovered {
                provider: provider.to_owned(),
            },
        ));
    }
    Ok(Some((provider.to_owned(), at)))
}

pub(super) fn deadline_after(wait: Duration) -> Timestamp {
    now() + chrono::Duration::from_std(wait).unwrap_or_else(|_| chrono::Duration::zero())
}
