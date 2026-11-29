use super::*;
use aether_core::agent::AgentConfig;
use serde_json::{Value, json};

async fn worker(
    agent_check: bool,
    daemon_check: bool,
) -> (Arc<Runtime>, TurnCtx, AgentId, tempfile::TempDir) {
    let (runtime, dir) = crate::test_runtime(|config| config.completion_check = daemon_check).await;
    runtime.shutdown().await;
    let (creator, _) = runtime
        .create_agent(
            CreateAgentSpec {
                role: "creator".into(),
                ..Default::default()
            },
            Actor::user(),
        )
        .unwrap();
    let (agent, _) = runtime
        .create_agent(
            CreateAgentSpec {
                role: "worker".into(),
                objective: Some("Update the guide. Do not run tests.".into()),
                start: true,
                config: Some(AgentConfig {
                    completion_check: agent_check,
                    ..Default::default()
                }),
                ..Default::default()
            },
            Actor::agent(creator.id),
        )
        .unwrap();
    let (ctx, _) = begin_turn(&runtime, agent.id, &CancellationToken::new())
        .unwrap()
        .unwrap();
    assert_eq!(ctx.agent.config.completion_check, agent_check);
    assert_eq!(stored_task(&runtime, &ctx).status, TaskStatus::Active);
    (runtime, ctx, creator.id, dir)
}

fn stored_task(runtime: &Runtime, ctx: &TurnCtx) -> Task {
    runtime
        .store
        .task(ctx.task.as_ref().unwrap().id)
        .unwrap()
        .unwrap()
}

fn prose(runtime: &Runtime, ctx: &TurnCtx, text: &str, source: CompletionSource) -> Next {
    let response = ModelResponse {
        content: vec![ContentBlock::text(text)],
        ..Default::default()
    };
    prose_only_next(runtime, ctx, &response, false, source).unwrap()
}

async fn claim(
    runtime: &Arc<Runtime>,
    ctx: &mut TurnCtx,
    effects: &mut ToolEffects,
    structured: Option<Value>,
) -> ToolOutcome {
    apply_action(
        runtime,
        ctx,
        HarnessAction::CompleteTask {
            summary: "Guide updated.".into(),
            artifacts: vec![],
            structured,
        },
        effects,
        false,
    )
    .await
    .unwrap()
}

fn report() -> Value {
    json!({
        "deliverable": "docs/guide.md",
        "completion_check": {
            "requirements": [{
                "requirement": "Update the guide",
                "implementation": "Documented the configuration",
                "verification": "verified",
                "evidence": "Read the final guide and confirmed it covers the default and opt-in."
            }, {
                "requirement": "Respect the test restriction",
                "implementation": "Used document inspection only",
                "verification": "not_required",
                "evidence": "The task expressly prohibits running tests."
            }],
            "last_check": {
                "status": "passed",
                "result": "Read the final guide and checked both configuration examples."
            }
        }
    })
}

fn follow_up(runtime: &Runtime, ctx: &TurnCtx, creator: AgentId) -> TurnCtx {
    assert_eq!(stored_task(runtime, ctx).status, TaskStatus::Active);
    assert!(runtime.store.inbox(creator, 0).unwrap().is_empty());
    let items = runtime.store.inbox(ctx.agent.id, 0).unwrap();
    let [item] = items.as_slice() else {
        panic!("expected one completion-check wake, got {items:?}");
    };
    let InboxKind::Wake { reason } = &item.kind else {
        panic!("expected a wake, got {:?}", item.kind);
    };
    assert!(reason.starts_with(&format!(
        "Completion check for task {}: ",
        ctx.task.as_ref().unwrap().id
    )));
    assert!(reason.contains("Respect all task restrictions on tests and tools"));
    finish(runtime, ctx, Next::Ready).unwrap();
    let (mut next, _) = begin_turn(runtime, ctx.agent.id, &CancellationToken::new())
        .unwrap()
        .unwrap();
    next.agent.inbox_cursor = item.seq;
    next
}

#[tokio::test]
async fn completion_check_off_keeps_the_existing_api_nudge_and_result() {
    let (runtime, ctx, _, _dir) = worker(false, false).await;
    let task = ctx.task.as_ref().unwrap();
    let source = CompletionSource::ApiResponse;
    assert!(matches!(prose(&runtime, &ctx, "done", source), Next::Ready));
    let inbox = runtime.store.inbox(ctx.agent.id, 0).unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(
        inbox[0].kind,
        InboxKind::Wake {
            reason: format!(
                "Your task {} is still active. Call `complete_task` with a summary if it is done, `fail_task` if it cannot be done, or keep working.",
                task.id
            )
        }
    );
    assert!(
        matches!(prose(&runtime, &ctx, "done", source), Next::Completed(Some(summary)) if summary == "done")
    );
    assert_eq!(
        stored_task(&runtime, &ctx).result(),
        Some(&TaskResult::summary("done"))
    );
}

#[tokio::test]
async fn completion_check_off_keeps_the_explicit_tool_reply_and_result() {
    let (runtime, mut ctx, creator, _dir) = worker(false, false).await;
    let mut effects = ToolEffects::default();
    let reply = claim(&runtime, &mut ctx, &mut effects, None).await;
    let task = stored_task(&runtime, &ctx);
    assert_eq!(
        reply,
        ToolOutcome::ok(format!("Task {} completed. {TURN_ENDS_HERE}", task.id))
    );
    assert!(
        matches!(effects.next, Some(Next::Completed(Some(summary))) if summary == "Guide updated.")
    );
    assert!(runtime.store.inbox(ctx.agent.id, 0).unwrap().is_empty());
    let notices = runtime.store.inbox(creator, 0).unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0].kind,
        InboxKind::TaskCompleted {
            task: task.id,
            result: TaskResult::summary("Guide updated."),
        }
    );
}

#[tokio::test]
async fn completion_check_api_prose_accepts_evidence_and_preserves_the_result() {
    let (runtime, ctx, creator, _dir) = worker(true, false).await;
    let source = CompletionSource::ApiResponse;
    assert!(matches!(prose(&runtime, &ctx, "done", source), Next::Ready));
    let next = follow_up(&runtime, &ctx, creator);
    let result = report();
    let answer = json!({"summary": "Guide updated.", "structured": result}).to_string();
    assert!(
        matches!(prose(&runtime, &next, &answer, source), Next::Completed(Some(summary)) if summary == "Guide updated.")
    );
    assert_eq!(
        stored_task(&runtime, &next).result().unwrap().structured,
        Some(result)
    );
    assert_eq!(runtime.store.inbox(ctx.agent.id, 0).unwrap().len(), 1);
}

#[tokio::test]
async fn completion_check_explicit_retry_waits_for_the_single_follow_up() {
    let (runtime, mut ctx, creator, _dir) = worker(false, true).await;
    let mut effects = ToolEffects::default();
    let result = report();
    let first = claim(&runtime, &mut ctx, &mut effects, Some(result.clone())).await;
    assert!(!first.is_error && first.content.contains("stays open"));
    assert!(effects.parked());
    assert!(matches!(effects.next, Some(Next::Ready)));
    let retry = claim(&runtime, &mut ctx, &mut effects, Some(result.clone())).await;
    assert_eq!(retry, first);

    let mut next = follow_up(&runtime, &ctx, creator);
    let mut effects = ToolEffects::default();
    let reply = claim(&runtime, &mut next, &mut effects, Some(result.clone())).await;
    assert!(!reply.is_error && reply.content.contains("completed"));
    assert!(effects.terminal());
    assert_eq!(
        stored_task(&runtime, &next).result().unwrap().structured,
        Some(result)
    );
    assert_eq!(runtime.store.inbox(ctx.agent.id, 0).unwrap().len(), 1);
}

#[tokio::test]
async fn completion_check_fails_the_task_when_an_applicable_check_still_fails() {
    let (runtime, ctx, creator, _dir) = worker(true, false).await;
    let source = CompletionSource::NativeTurn(AnswerJobs::Idle);
    assert!(matches!(prose(&runtime, &ctx, "done", source), Next::Ready));
    let mut next = follow_up(&runtime, &ctx, creator);
    let mut result = report();
    result["completion_check"]["last_check"] = json!({
        "status": "failed", "result": "The guide is missing an example."
    });
    let mut effects = ToolEffects::default();
    let reply = claim(&runtime, &mut next, &mut effects, Some(result.clone())).await;
    assert!(!reply.is_error && reply.content.contains("marked failed"));
    assert!(
        matches!(effects.next, Some(Next::Failed(ref error)) if error.contains("last relevant check failed"))
    );
    let task = stored_task(&runtime, &next);
    let TaskStatus::Failed { error, structured } = task.status else {
        panic!("expected an incomplete result");
    };
    assert!(error.starts_with("Incomplete completion check:"));
    assert_eq!(structured.as_ref(), Some(&result));
    let notices = runtime.store.inbox(creator, 0).unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0].kind,
        InboxKind::TaskFailed {
            task: task.id,
            error,
            structured
        }
    );
    assert_eq!(runtime.store.inbox(ctx.agent.id, 0).unwrap().len(), 1);
}

#[tokio::test]
async fn completion_check_fails_a_silent_follow_up_without_another_wake() {
    let (runtime, mut ctx, creator, _dir) = worker(true, false).await;
    let reply = claim(&runtime, &mut ctx, &mut ToolEffects::default(), None).await;
    assert!(!reply.is_error);
    let next = follow_up(&runtime, &ctx, creator);
    let source = CompletionSource::NativeTurn(AnswerJobs::Idle);
    assert!(
        matches!(prose(&runtime, &next, "", source), Next::Failed(error) if error.starts_with("Incomplete completion check:"))
    );
    assert!(matches!(
        stored_task(&runtime, &next).status,
        TaskStatus::Failed { .. }
    ));
    assert_eq!(runtime.store.inbox(ctx.agent.id, 0).unwrap().len(), 1);
}
