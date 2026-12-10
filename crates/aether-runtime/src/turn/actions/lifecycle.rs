use super::*;

struct SettleVerb {
    imperative: &'static str,
    past: &'static str,
    no_task: &'static str,
}

/// The caller's task, reloaded under `hold`, if it can still be settled.
fn open_task(
    runtime: &Arc<Runtime>,
    ctx: &TurnCtx,
    effects: &ToolEffects,
    _hold: &CommitHold,
    verb: SettleVerb,
) -> Result<std::result::Result<Task, ToolOutcome>> {
    let task = match ctx.task.as_ref() {
        // `structured.task_less` lets a client mark this
        // informational row distinctly instead of a bare green
        // "succeeded" (the outcome is genuinely not an error).
        None => {
            return Ok(Err(ToolOutcome {
                structured: Some(serde_json::json!({"task_less": true})),
                ..ToolOutcome::ok(verb.no_task)
            }));
        }
        Some(task) => runtime
            .store
            .task(task.id)?
            .ok_or_else(|| RuntimeError::NotFound(task.id.to_string()))?,
    };
    if task.status.is_terminal() {
        return Ok(Err(ToolOutcome::error(format!(
            "Task {} is already {} and cannot be {} again.",
            task.id,
            task.status.kind(),
            verb.past
        ))));
    }
    // Only the path that really settles the task is refused. A long_lived
    // agent's settle parks it on Inbox, so the question's own park holds.
    if let Some(question) = effects.last_asked()
        && !ctx.agent.config.long_lived
    {
        return Ok(Err(ToolOutcome::error(still_asking(
            verb.imperative,
            verb.past,
            question,
        ))));
    }
    Ok(Ok(task))
}

/// A long_lived agent parks on Inbox instead of ending. Merged, not
/// assigned: an ask_user earlier in the batch may have recorded that wait.
fn end_or_park(ctx: &TurnCtx, effects: &mut ToolEffects, next: Next) {
    if ctx.agent.config.long_lived {
        merge_wait(effects, WaitCondition::Inbox);
    } else {
        effects.next = Some(next);
    }
}

fn foreign_artifacts_refusal(
    runtime: &Arc<Runtime>,
    ctx: &TurnCtx,
    artifacts: &[ArtifactId],
) -> Result<Option<ToolOutcome>> {
    let Some(id) = first_artifact_outside_scope(runtime, ctx.agent.id, artifacts)? else {
        return Ok(None);
    };
    Ok(Some(ToolOutcome::error(format!(
        "complete_task.artifacts contains artifact `{id}` you did not produce: only \
         artifacts from you or your descendants can be attached. Use the artifact id \
         returned when it was stored."
    ))))
}

/// The caller's direct children that have not ended and are not being
/// cancelled: a requested cancellation settles a child as far as its parent goes.
pub(crate) fn live_children(runtime: &Runtime, parent: AgentId) -> Result<Vec<AgentId>> {
    let children = runtime.store.agents(&aether_store::AgentFilter {
        parent: Some(parent),
        ..Default::default()
    })?;
    debug_assert!(children.iter().all(|child| child.parent == Some(parent)));
    let cancelling = crate::cancellation::requested(runtime)?;
    Ok(children
        .into_iter()
        .filter(|child| !child.status.is_terminal() && !cancelling.contains(&child.id))
        .map(|child| child.id)
        .collect())
}

/// Refuses completion while children are live, naming them. Checked again
/// under the completion's hold, so a child created or reopened meanwhile counts.
fn live_children_refusal(runtime: &Runtime, parent: AgentId) -> Result<Option<ToolOutcome>> {
    let live = live_children(runtime, parent)?;
    if live.is_empty() {
        return Ok(None);
    }
    debug_assert!(!live.contains(&parent), "an agent is not its own child");
    let names = live.iter().map(ToString::to_string).collect::<Vec<_>>();
    Ok(Some(ToolOutcome::error(format!(
        "complete_task refused: live children {}. Wait for them, cancel them, or pass \
         cancel_children: true.",
        names.join(", ")
    ))))
}

/// Cancels the caller's live children, as `cancel_children` asks. A child
/// mid-turn is cancelled cooperatively: its request is durable once this returns.
fn cancel_live_children(runtime: &Arc<Runtime>, ctx: &TurnCtx) -> Result<()> {
    for child in live_children(runtime, ctx.agent.id)? {
        debug_assert_ne!(child, ctx.agent.id, "an agent is not its own child");
        runtime.cancel_agent(
            child,
            Some("its parent completed its task".into()),
            ctx.base_actor.clone(),
        )?;
    }
    Ok(())
}

const COMPLETE_VERB: SettleVerb = SettleVerb {
    imperative: "complete",
    past: "completed",
    no_task: NO_ACTIVE_TASK_TO_COMPLETE,
};

/// Why `complete_task` cannot settle the caller's task, before any child is
/// cancelled for it: a refused completion cancels nothing.
fn completion_refusal(
    runtime: &Arc<Runtime>,
    ctx: &TurnCtx,
    effects: &ToolEffects,
    artifacts: &[ArtifactId],
) -> Result<Option<ToolOutcome>> {
    if let Some(refusal) = foreign_artifacts_refusal(runtime, ctx, artifacts)? {
        return Ok(Some(refusal));
    }
    let hold = runtime.hold();
    Ok(open_task(runtime, ctx, effects, &hold, COMPLETE_VERB)?.err())
}

fn complete_task(
    runtime: &Arc<Runtime>,
    ctx: &mut TurnCtx,
    effects: &mut ToolEffects,
    summary: String,
    artifacts: Vec<ArtifactId>,
    structured: Option<serde_json::Value>,
    cancel_children: bool,
) -> Result<ToolOutcome> {
    if let Some(refusal) = completion_refusal(runtime, ctx, effects, &artifacts)? {
        return Ok(refusal);
    }
    if cancel_children {
        cancel_live_children(runtime, ctx)?;
    }
    let hold = runtime.hold();
    let mut task = match open_task(runtime, ctx, effects, &hold, COMPLETE_VERB)? {
        Ok(task) => task,
        Err(refusal) => return Ok(refusal),
    };
    if let Some(refusal) = live_children_refusal(runtime, ctx.agent.id)? {
        return Ok(refusal);
    }
    let result = TaskResult {
        summary,
        artifacts,
        structured,
        ended_without_completion: false,
    };
    mark_completed(&mut task, result.clone(), now())?;
    let mut commit = Commit::new()
        .event(ctx.draft(EventKind::TaskCompleted {
            result: result.clone(),
        }))
        .mutate(Mutation::UpsertTask(task.clone()));
    runtime.notify_task_creator(
        &hold,
        &mut commit,
        &task,
        InboxKind::TaskCompleted {
            task: task.id,
            result: result.clone(),
            agent: Some(ctx.agent.id),
        },
        ctx.base_actor.clone(),
    )?;
    runtime.apply_held(hold, commit)?;
    ctx.task = Some(task.clone());
    end_or_park(ctx, effects, Next::Completed(Some(result.summary.clone())));
    Ok(ToolOutcome::ok(format!(
        "Task {} completed. {TURN_ENDS_HERE}",
        task.id
    )))
}

fn fail_task(
    runtime: &Arc<Runtime>,
    ctx: &mut TurnCtx,
    effects: &mut ToolEffects,
    error: String,
    structured: Option<serde_json::Value>,
) -> Result<ToolOutcome> {
    let hold = runtime.hold();
    let mut task = match open_task(
        runtime,
        ctx,
        effects,
        &hold,
        SettleVerb {
            imperative: "fail",
            past: "failed",
            no_task: NO_ACTIVE_TASK_TO_FAIL,
        },
    )? {
        Ok(task) => task,
        Err(refusal) => return Ok(refusal),
    };
    task.transition(
        TaskStatus::Failed {
            error: error.clone(),
            structured: structured.clone(),
        },
        now(),
    )?;
    let mut commit = Commit::new()
        .event(ctx.draft(EventKind::TaskFailed {
            error: error.clone(),
            structured: structured.clone(),
        }))
        .mutate(Mutation::UpsertTask(task.clone()));
    runtime.notify_task_creator(
        &hold,
        &mut commit,
        &task,
        InboxKind::TaskFailed {
            task: task.id,
            error: error.clone(),
            structured,
        },
        ctx.base_actor.clone(),
    )?;
    runtime.apply_held(hold, commit)?;
    ctx.task = Some(task.clone());
    end_or_park(ctx, effects, Next::Failed(error));
    Ok(ToolOutcome::ok(format!(
        "Task {} marked failed. {TURN_ENDS_HERE}",
        task.id
    )))
}

fn wait_for(
    runtime: &Arc<Runtime>,
    ctx: &TurnCtx,
    effects: &mut ToolEffects,
    condition: WaitCondition,
) -> Result<ToolOutcome> {
    if let Some(error) = validate_wait(runtime, ctx, &condition, false)? {
        return Ok(error);
    }
    merge_wait(effects, condition);
    Ok(ToolOutcome::ok(format!(
        "Waiting. {TURN_ENDS_HERE} You will be woken with the results when the \
         condition is met."
    )))
}

fn request_checkpoint(runtime: &Arc<Runtime>, ctx: &TurnCtx, reason: &str) -> Result<ToolOutcome> {
    let hold = runtime.hold();
    if matches!(
        compaction_pending(runtime, ctx.agent.id)?,
        Some(CompactionTrigger::Handoff { .. })
    ) {
        return Ok(ToolOutcome::ok(format!(
            "Checkpoint already requested for the model handoff ({reason})."
        )));
    }
    runtime.apply_held(
        hold,
        Commit::new().event(ctx.draft(EventKind::CompactionRequested {
            trigger: CompactionTrigger::Explicit {
                by: ctx.base_actor.clone(),
            },
        })),
    )?;
    Ok(ToolOutcome::ok(format!(
        "Checkpoint requested ({reason}). It will be built before your next turn."
    )))
}

fn ask_user(
    runtime: &Arc<Runtime>,
    ctx: &TurnCtx,
    effects: &mut ToolEffects,
    question: String,
) -> Result<ToolOutcome> {
    // Every question is recorded: none is refused for what else the turn did.
    let seq = record_question(runtime, ctx, &question)?;
    let earlier = effects.asked.len();
    effects.record_question(seq, question);
    let alongside = match earlier {
        0 => String::new(),
        n => format!(" It waits on its own answer beside the {n} asked before it."),
    };
    // An approval wait is never interrupted by the reply, so the answer is
    // read once the approval is settled.
    if !effects.pending_approvals.is_empty() {
        return Ok(ToolOutcome::ok(format!(
            "Question recorded for the operator to see, as question {seq}.{alongside} \
             Another call in this turn waits for the operator's approval first: once it \
             is settled, the answer is in your inbox, or wait_for to hear it."
        )));
    }
    // The settlement is committed; the agent stays alive to hear the answer.
    let settled = effects.terminal();
    if settled {
        effects.next = None;
    }
    // Merged, not assigned: a wait this turn already recorded (say a
    // `delegate` it is waiting on) still has to be honoured.
    merge_wait(effects, WaitCondition::Inbox);
    debug_assert!(!effects.terminal(), "a question keeps its asker alive");
    let kept = if settled {
        " Your task is already settled; you stay alive to hear the answer."
    } else {
        ""
    };
    Ok(ToolOutcome::ok(format!(
        "Question recorded for the operator to see, as question {seq}.{alongside}{kept} \
         {TURN_ENDS_HERE} {ANSWER_WAKES}"
    )))
}

/// Record `question` as its own `question.asked`; its seq is its identity.
fn record_question(runtime: &Arc<Runtime>, ctx: &TurnCtx, question: &str) -> Result<u64> {
    let recorded = runtime.apply(Commit::new().event(ctx.draft(EventKind::QuestionAsked {
        question: question.to_owned(),
    })))?;
    let asked = recorded
        .iter()
        .find(|event| matches!(event.kind, EventKind::QuestionAsked { .. }))
        .ok_or_else(|| RuntimeError::Invalid("the question was not recorded".into()))?;
    debug_assert_eq!(recorded.len(), 1, "a question is recorded alone");
    Ok(asked.seq)
}

/// Task settlement, waiting, checkpoints and operator questions.
pub(super) fn apply(
    runtime: &Arc<Runtime>,
    ctx: &mut TurnCtx,
    effects: &mut ToolEffects,
    action: HarnessAction,
) -> Result<ToolOutcome> {
    match action {
        HarnessAction::CompleteTask {
            summary,
            artifacts,
            structured,
            cancel_children,
        } => complete_task(
            runtime,
            ctx,
            effects,
            summary,
            artifacts,
            structured,
            cancel_children,
        ),
        HarnessAction::FailTask { error, structured } => {
            fail_task(runtime, ctx, effects, error, structured)
        }
        HarnessAction::WaitFor { condition } => wait_for(runtime, ctx, effects, condition),
        HarnessAction::RequestCheckpoint { reason } => request_checkpoint(runtime, ctx, &reason),
        HarnessAction::AskUser { question } => ask_user(runtime, ctx, effects, question),
        other => unreachable!("not a lifecycle action: {other:?}"),
    }
}
