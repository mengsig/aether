//! Task completion, idle replies, and bounded unanswered-turn recovery.

use std::collections::BTreeSet;

use aether_core::agent::WaitCondition;
use aether_core::event::{Actor, EventKind};
use aether_core::id::AgentId;
use aether_core::inbox::InboxKind;
use aether_core::model::ModelResponse;
use aether_core::task::{Task, TaskResult, TaskStatus, TaskStatusKind};
use aether_core::time::Timestamp;
use aether_store::{AgentFilter, Commit};

use super::{Next, TurnCtx};
use crate::{Result, Runtime, RuntimeError};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompletionSource {
    ApiResponse,
    NativeTurn(AnswerJobs),
}

/// The native background jobs of the turn whose final answer this is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AnswerJobs {
    /// No job was running when the engine gave its answer.
    Idle,
    /// The answer came while jobs ran; they finished, and the engine never
    /// answered again.
    Finished,
    /// Jobs were still running when the turn ended.
    Running,
}

/// How many job-specific wakes a task can get before the usual completion
/// reminder applies.
const MAX_JOB_WAKES: usize = 2;
const COMPLETION_REMINDER: &str = "task.completion_reminder";

/// Settle a one-shot worker's prose, with a reminder for agents still coordinating children.
/// `ran_tools` says whether this turn called tools before the final reply.
pub(crate) fn prose_only_next(
    runtime: &Runtime,
    ctx: &TurnCtx,
    response: &ModelResponse,
    ran_tools: bool,
    source: CompletionSource,
) -> Result<Next> {
    // Woken early from a wait and merely replied: go back to waiting.
    if let Some(interrupted) = ctx.agent.resume_wait.clone() {
        debug_assert!(ctx.resume_since <= ctx.agent.inbox_cursor);
        let reads = (ctx.agent.id, ctx.resume_since);
        // Parts met since it began stay met, though the turn moved the cursor past them.
        if let Some(rest) = crate::wait::unmet_part(runtime, reads, &interrupted)? {
            return Ok(Next::Waiting(rest));
        }
    }
    let Some(task) = ctx.task.as_ref().filter(|t| !t.status.is_terminal()) else {
        return Ok(Next::Waiting(WaitCondition::Inbox));
    };
    let summary = response.text();
    // Nothing said is no answer: never a result, and never the nudged reply.
    if summary.trim().is_empty() {
        if ctx.agent.config.long_lived {
            return Ok(Next::Waiting(WaitCondition::Inbox));
        }
        return silent_turn(runtime, ctx, task, ran_tools);
    }
    if let CompletionSource::NativeTurn(jobs) = source
        && jobs != AnswerJobs::Idle
    {
        if ctx.agent.config.long_lived {
            return Ok(Next::Waiting(WaitCondition::Inbox));
        }
        if let Some(next) = wake_for_jobs(runtime, ctx, task, jobs)? {
            return Ok(next);
        }
    }
    if let Some(next) = next_after_completion_reminder(runtime, ctx, task)? {
        return Ok(next);
    }
    let stale_receipt = matches!(source, CompletionSource::NativeTurn(_))
        && ctx
            .prose_after_steer
            .as_ref()
            .is_some_and(|reply| reply.trim() != summary.trim());
    Ok(complete_from_prose(task, summary, stale_receipt))
}

/// Wake for a pending reminder, or park an agent configured to stay alive.
fn next_after_completion_reminder(
    runtime: &Runtime,
    ctx: &TurnCtx,
    task: &Task,
) -> Result<Option<Next>> {
    debug_assert_eq!(task.owner, Some(ctx.agent.id));
    debug_assert!(!task.status.is_terminal());
    let hold = runtime.hold();
    if stored_task_is_terminal(runtime, task)? {
        return Ok(None);
    }
    let agent = runtime
        .store
        .agent(ctx.agent.id)?
        .ok_or_else(|| RuntimeError::NotFound(ctx.agent.id.to_string()))?;
    let long_lived = agent.config.long_lived;
    let after_reminder = long_lived.then_some(Next::Waiting(WaitCondition::Inbox));
    if agent.config.max_turns.is_some_and(|max| ctx.turn >= max)
        || (!long_lived && !has_live_children(runtime, agent.id)?)
    {
        return Ok(after_reminder);
    }
    if let Some(seq) = completion_reminder_seq(runtime, ctx, task)? {
        return Ok(if seq > ctx.agent.inbox_cursor {
            Some(Next::Ready)
        } else {
            after_reminder
        });
    }

    let mut commit = Commit::new();
    let item = runtime.push_inbox(
        &hold,
        &mut commit,
        &agent,
        InboxKind::Wake {
            reason: completion_nudge(task, long_lived),
        },
        Actor::System,
    )?;
    debug_assert!(item.seq > ctx.agent.inbox_cursor);
    let mut marker = ctx.draft(EventKind::Custom {
        name: COMPLETION_REMINDER.into(),
        payload: serde_json::json!({ "inbox_seq": item.seq }),
    });
    debug_assert_eq!(marker.task_id, Some(task.id));
    marker.actor = Actor::System;
    commit.push_event(marker);
    runtime.apply_held(hold, commit)?;
    Ok(Some(Next::Ready))
}

fn has_live_children(runtime: &Runtime, parent: AgentId) -> Result<bool> {
    let filter = AgentFilter {
        parent: Some(parent),
        live_only: true,
        ..Default::default()
    };
    let page = runtime.store.agents_page(&filter, None, 1)?;
    debug_assert!(page.agents.len() <= 1);
    debug_assert!(
        page.agents
            .iter()
            .all(|child| child.parent == Some(parent) && !child.status.is_terminal())
    );
    Ok(page.next_after.is_some() || !page.agents.is_empty())
}

fn completion_reminder_seq(runtime: &Runtime, ctx: &TurnCtx, task: &Task) -> Result<Option<u64>> {
    if let Some(event) = runtime
        .store
        .latest_agent_custom_event(ctx.agent.id, COMPLETION_REMINDER)?
        && event.task_id == Some(task.id)
    {
        debug_assert_eq!(event.agent_id, Some(ctx.agent.id));
        debug_assert_eq!(event.actor, Actor::System);
        let seq = match event.kind {
            EventKind::Custom { payload, .. } => payload["inbox_seq"].as_u64(),
            _ => None,
        };
        return seq.filter(|&seq| seq > 0).map(Some).ok_or_else(|| {
            RuntimeError::Internal(format!(
                "completion reminder {} lacks an inbox sequence",
                event.id
            ))
        });
    }

    // A reminder queued before the marker existed is known by its wording alone.
    let legacy = legacy_completion_nudges(task);
    Ok(runtime
        .store
        .inbox(ctx.agent.id, 0)?
        .into_iter()
        .find_map(|item| match item.kind {
            InboxKind::Wake { reason } if legacy.contains(&reason) => Some(item.seq),
            _ => None,
        }))
}

/// The reminders releases sent before each one had a marker event, word for
/// word: v1.5.1's, then the one after it. Never derived from
/// [`completion_nudge`], whose wording is free to change.
fn legacy_completion_nudges(task: &Task) -> [String; 2] {
    let v1_5_1 = format!(
        "Your task {} is still active. Call `complete_task` with a summary if it is done, `fail_task` if it cannot be done, or keep working.",
        task.id
    );
    let pre_marker = format!(
        "Your task {} is still active: you have not completed it. Finish the work and call `complete_task` with a summary, or `fail_task` if you are blocked. Ending another turn without either records your final answer as the result.",
        task.id
    );
    [v1_5_1, pre_marker]
}

/// Names its task, so a nudge sent while working on an earlier one never
/// counts as this task's.
fn completion_nudge(task: &Task, long_lived: bool) -> String {
    let mut notice = format!(
        "Your task {} is still active: you have not completed it. Finish the work and call \
         `complete_task` with a summary, or `fail_task` if you are blocked.",
        task.id
    );
    if !long_lived {
        notice.push_str(
            " Ending another turn without either records your final answer as the result.",
        );
    }
    notice
}

/// The stored copy settled while the turn ran (a cancel, a budget stop):
/// nothing is left to remind the agent of.
fn stored_task_is_terminal(runtime: &Runtime, task: &Task) -> Result<bool> {
    let stored = runtime
        .store
        .task(task.id)?
        .ok_or_else(|| RuntimeError::NotFound(task.id.to_string()))?;
    debug_assert_eq!(stored.id, task.id, "the store returns the task asked for");
    Ok(stored.status.is_terminal())
}

/// Names its task and how many such wakes it has had, so the bound counts
/// this task's wakes only.
fn job_wake_notice(task: &Task, wake: usize) -> String {
    format!(
        "Your last turn on task {} ended while native background jobs you started were still \
         running, before you reported their result (reminder {wake} of {MAX_JOB_WAKES}), so the \
         task stays open. Wait for each job that is still running, or rerun it in the foreground \
         if it is gone, then report your result with `complete_task` or `fail_task`. Do not end \
         a turn while a check you depend on still runs.",
        task.id
    )
}

/// Wake after a reply given over native jobs: now if finished, later if running.
/// After [`MAX_JOB_WAKES`], return `None` to apply the ordinary reminder policy.
fn wake_for_jobs(
    runtime: &Runtime,
    ctx: &TurnCtx,
    task: &Task,
    jobs: AnswerJobs,
) -> Result<Option<Next>> {
    debug_assert!(jobs != AnswerJobs::Idle, "an idle answer needs no wake");
    debug_assert!(
        !ctx.agent.config.long_lived,
        "a long-lived agent keeps waiting"
    );
    // Settled while the turn ran (a cancel): nothing is left to wake for, and
    // `complete_from_prose` leaves such a task as it is.
    if stored_task_is_terminal(runtime, task)? {
        return Ok(None);
    }
    let reasons = wake_reasons(runtime, ctx.agent.id)?;
    let sent = (1..=MAX_JOB_WAKES)
        .take_while(|wake| reasons.contains(&job_wake_notice(task, *wake)))
        .count();
    if sent >= MAX_JOB_WAKES {
        tracing::info!(task = %task.id, "native job wakes exhausted; applying completion reminder policy");
        return Ok(None);
    }
    push_wake(runtime, ctx, job_wake_notice(task, sent + 1))?;
    Ok(Some(match jobs {
        AnswerJobs::Running => Next::Waiting(WaitCondition::Deadline {
            at: super::state::deadline_after(runtime.config.native_job_wake_after),
        }),
        AnswerJobs::Finished | AnswerJobs::Idle => Next::Ready,
    }))
}

/// Names the turn as well, so the run of silent turns before this one can
/// be counted back one turn at a time.
fn silent_turn_notice(task: &Task, turn: u32) -> String {
    format!(
        "Your turn {turn} on task {} ended without an answer. Call `complete_task` with a summary if it is done, `fail_task` if it cannot be done, or keep working.",
        task.id
    )
}

/// A worker's turn ended without a word. Wake it again with a notice, and
/// fail the task once as many turns in a row as the failure limit said nothing.
/// A turn that ran tools did work, so it starts a new run rather than extending one.
fn silent_turn(runtime: &Runtime, ctx: &TurnCtx, task: &Task, ran_tools: bool) -> Result<Next> {
    debug_assert!(!task.status.is_terminal(), "a closed task has no turns");
    let limit = runtime.config.max_consecutive_failures;
    let earlier = if ran_tools {
        0
    } else {
        let reasons = wake_reasons(runtime, ctx.agent.id)?;
        (1..limit)
            .map_while(|back| ctx.turn.checked_sub(back))
            .take_while(|turn| reasons.contains(&silent_turn_notice(task, *turn)))
            .count()
    };
    let streak = u32::try_from(earlier).unwrap_or(u32::MAX).saturating_add(1);
    if streak >= limit {
        return Ok(Next::Failed(format!(
            "{streak} turns in a row on task {} ended without an answer",
            task.id
        )));
    }
    push_wake(runtime, ctx, silent_turn_notice(task, ctx.turn))?;
    Ok(Next::Ready)
}

/// Every wake reason this agent has been sent.
fn wake_reasons(runtime: &Runtime, agent: AgentId) -> Result<BTreeSet<String>> {
    Ok(runtime
        .store
        .inbox(agent, 0)?
        .into_iter()
        .filter_map(|item| match item.kind {
            InboxKind::Wake { reason } => Some(reason),
            _ => None,
        })
        .collect())
}

fn push_wake(runtime: &Runtime, ctx: &TurnCtx, reason: String) -> Result<()> {
    let hold = runtime.hold();
    let mut commit = Commit::new();
    runtime.push_inbox(
        &hold,
        &mut commit,
        &ctx.agent,
        InboxKind::Wake { reason },
        Actor::System,
    )?;
    runtime.apply_held(hold, commit)?;
    Ok(())
}

/// Completes the stored copy of the turn's task. Still Assigned or Blocked
/// there, it is the task this turn works, so it is activated first.
pub(crate) fn mark_completed(task: &mut Task, result: TaskResult, at: Timestamp) -> Result<()> {
    if matches!(
        task.status.kind(),
        TaskStatusKind::Assigned | TaskStatusKind::Blocked
    ) {
        task.transition(TaskStatus::Active, at)?;
    }
    task.transition(TaskStatus::Completed { result }, at)?;
    Ok(())
}

/// Prepare the task result for the same commit that ends the worker.
fn complete_from_prose(task: &Task, summary: String, stale_receipt: bool) -> Next {
    debug_assert!(
        !summary.trim().is_empty(),
        "a blank reply is never a result"
    );
    debug_assert!(!task.status.is_terminal(), "only an open task can complete");
    Next::ImplicitlyCompleted {
        task: task.id,
        stale_receipt,
        result: TaskResult {
            ended_without_completion: true,
            ..super::prose_result::prose_result(summary)
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aether_core::id::RunId;
    use aether_core::time::now;
    #[test]
    fn completion_activates_stored_assigned_and_blocked_tasks() {
        for status in [
            TaskStatus::Assigned,
            TaskStatus::Blocked {
                reason: "waiting for turn".into(),
                dependency: None,
            },
        ] {
            let at = now();
            let mut task = Task::new("stored task", Actor::user(), RunId::new(), at);
            task.status = status;
            mark_completed(&mut task, TaskResult::summary("finished"), at).unwrap();
            assert_eq!(
                task.status,
                TaskStatus::Completed {
                    result: TaskResult::summary("finished")
                }
            );
            assert_eq!(task.updated_at, at);
        }
    }
    #[test]
    fn completion_still_refuses_queued_and_terminal_tasks() {
        for status in [
            TaskStatus::Queued,
            TaskStatus::Completed {
                result: TaskResult::summary("original"),
            },
        ] {
            let at = now();
            let mut task = Task::new("stored task", Actor::user(), RunId::new(), at);
            task.status = status.clone();
            assert!(mark_completed(&mut task, TaskResult::summary("replacement"), at).is_err());
            assert_eq!(task.status, status);
        }
    }
}
