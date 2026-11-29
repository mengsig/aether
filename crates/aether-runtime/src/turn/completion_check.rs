use serde_json::Value;

use super::*;

const GUIDANCE: &str = "Your completion claim left the task open for one follow-up. Review the \
original request and its instructions. For each material requirement, report what you implemented, \
its verification status, and specific evidence. Include the last relevant check and its outcome. \
Respect all task restrictions on tests and tools. Use permitted evidence and fix any gaps you can \
in this continuation. If anything is still missing or failing, report what remains incomplete.\n\n\
To claim completion, add `completion_check` to the `structured` object alongside any required \
result fields. If finishing with a reply, use a JSON object with `summary` and `structured`. \
In `completion_check`, provide `requirements` (a list of objects with `requirement`, \
`implementation`, `verification` set to `verified` or `not_required`, and `evidence`), and \
`last_check` (an object with `status` set to `passed` or `not_applicable`, and `result`). \
Explain every `not_required` or `not_applicable` entry using the task's instructions or scope.";

pub(super) enum Decision {
    Proceed,
    Continue,
    Incomplete(&'static str),
}

pub(super) fn enabled(runtime: &Runtime, ctx: &TurnCtx) -> bool {
    runtime.config.completion_check || ctx.agent.config.completion_check
}

fn wake_prefix(task: &Task) -> String {
    format!("Completion check for task {}: ", task.id)
}

fn wake_seq(runtime: &Runtime, ctx: &TurnCtx, prefix: &str) -> Result<Option<u64>> {
    debug_assert!(prefix.starts_with("Completion check for task "));
    Ok(runtime
        .store
        .inbox(ctx.agent.id, 0)?
        .into_iter()
        .find_map(|item| match item.kind {
            InboxKind::Wake { reason } if reason.starts_with(prefix) => Some(item.seq),
            _ => None,
        }))
}

pub(super) fn was_requested(runtime: &Runtime, ctx: &TurnCtx, task: &Task) -> Result<bool> {
    Ok(wake_seq(runtime, ctx, &wake_prefix(task))?.is_some())
}

/// The durable wake is also the per-task fence against another follow-up.
pub(super) fn before_settle(
    runtime: &Runtime,
    ctx: &TurnCtx,
    hold: &CommitHold<'_>,
    commit: &mut Commit,
    task: &Task,
    result: &TaskResult,
) -> Result<Decision> {
    if !enabled(runtime, ctx) {
        return Ok(Decision::Proceed);
    }
    debug_assert_eq!(task.owner, Some(ctx.agent.id));
    debug_assert!(!task.status.is_terminal());
    let prefix = wake_prefix(task);
    if let Some(seq) = wake_seq(runtime, ctx, &prefix)? {
        if seq > ctx.agent.inbox_cursor {
            return Ok(Decision::Continue);
        }
        return Ok(evidence_gap(result.structured.as_ref())
            .map_or(Decision::Proceed, Decision::Incomplete));
    }
    runtime.push_inbox(
        hold,
        commit,
        &ctx.agent,
        InboxKind::Wake {
            reason: format!("{prefix}{GUIDANCE}"),
        },
        Actor::System,
    )?;
    Ok(Decision::Continue)
}

fn has_text(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.trim().is_empty())
}

fn verified_requirement(row: &Value) -> bool {
    has_text(&row["requirement"])
        && has_text(&row["implementation"])
        && matches!(
            row["verification"].as_str(),
            Some("verified" | "not_required")
        )
        && has_text(&row["evidence"])
}

fn evidence_gap(structured: Option<&Value>) -> Option<&'static str> {
    let Some(report) = structured.and_then(|value| value.get("completion_check")) else {
        return Some("the follow-up did not include a completion check report");
    };
    if !report["requirements"]
        .as_array()
        .is_some_and(|rows| !rows.is_empty() && rows.iter().all(verified_requirement))
    {
        return Some("a material requirement is missing implementation or verification evidence");
    }
    let last = &report["last_check"];
    if !matches!(last["status"].as_str(), Some("passed" | "not_applicable"))
        || !has_text(&last["result"])
    {
        return Some("the last relevant check failed or has no result");
    }
    None
}

pub(super) fn incomplete(reason: &str, summary: &str) -> String {
    let mut error = format!("Incomplete completion check: {reason}.");
    if !summary.trim().is_empty() {
        error.push_str(" Follow-up summary: ");
        error.push_str(summary);
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn each_requirement_needs_specific_evidence() {
        let mut report = json!({
            "completion_check": {
                "requirements": [{
                    "requirement": "Reply with a summary",
                    "implementation": "Summarized the supplied text",
                    "verification": "not_required",
                    "evidence": "The request only required a direct reply."
                }],
                "last_check": {
                    "status": "not_applicable",
                    "result": "No external check applies to the supplied text."
                }
            }
        });
        assert_eq!(evidence_gap(Some(&report)), None);
        report["completion_check"]["requirements"][0]["evidence"] = json!(" ");
        assert_eq!(
            evidence_gap(Some(&report)),
            Some("a material requirement is missing implementation or verification evidence")
        );
    }
}
