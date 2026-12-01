//! A worker's prose-only end is reminded once, decided by the missing
//! `complete_task` call alone; the next such end completes the task, marked
//! implicit.
use super::prose_structured::{end_in_prose, worker_turn};
use super::*;

const NUDGE: &str = "you have not completed it";

fn nudges(runtime: &Runtime, agent: AgentId) -> usize {
    runtime
        .store
        .inbox(agent, 0)
        .unwrap()
        .into_iter()
        .filter(|item| matches!(&item.kind, InboxKind::Wake { reason } if reason.contains(NUDGE)))
        .count()
}

fn stored_task(runtime: &Runtime, ctx: &TurnCtx) -> Task {
    runtime
        .store
        .task(ctx.task.as_ref().expect("a worker has a task").id)
        .unwrap()
        .expect("stored task")
}

#[tokio::test]
async fn a_prose_only_end_gets_one_nudge_and_the_turn_continues() {
    let (runtime, ctx, _creator, _dir) = worker_turn().await;
    // Even prose that claims to be finished is nudged: no text is read.
    let next = end_in_prose(&runtime, &ctx, "All done, everything passes.");
    assert!(matches!(next, Next::Ready), "{next:?}");
    assert_eq!(nudges(&runtime, ctx.agent.id), 1);
    assert!(!stored_task(&runtime, &ctx).status.is_terminal());
}

#[tokio::test]
async fn a_second_prose_only_end_completes_the_task_marked_implicit() {
    let (runtime, ctx, creator, _dir) = worker_turn().await;
    let first = end_in_prose(&runtime, &ctx, "I can't finish yet, continuing next.");
    assert!(matches!(first, Next::Ready), "{first:?}");
    let second = end_in_prose(&runtime, &ctx, "Stopped here.");
    assert!(matches!(second, Next::Completed(_)), "{second:?}");
    finish(&runtime, &ctx, second).expect("finish turn");
    assert_eq!(nudges(&runtime, ctx.agent.id), 1, "never nudged twice");
    let task = stored_task(&runtime, &ctx);
    let result = task.result().expect("completed").clone();
    assert!(result.implicit);
    assert_eq!(result.summary, "Stopped here.");
    let record = serde_json::to_value(&task).unwrap();
    assert_eq!(record["status"]["result"]["implicit"], true, "{record}");
    let delivered = runtime
        .store
        .inbox(creator, 0)
        .unwrap()
        .into_iter()
        .find_map(|item| match item.kind {
            InboxKind::TaskCompleted { result, .. } => Some(result),
            _ => None,
        })
        .expect("the creator hears of the completion");
    assert!(delivered.implicit, "the creator can tell");
}

#[tokio::test]
async fn an_explicit_complete_task_is_never_nudged() {
    let (runtime, mut ctx, _creator, _dir) = worker_turn().await;
    let mut effects = ToolEffects::default();
    let outcome = apply_action(
        &runtime,
        &mut ctx,
        HarnessAction::CompleteTask {
            summary: "Reviewed; no findings.".into(),
            artifacts: vec![],
            structured: None,
        },
        &mut effects,
        false,
    )
    .await
    .expect("complete task");
    assert!(!outcome.is_error, "{}", outcome.content);
    // The engine's closing prose after the call is no second answer.
    let next = end_in_prose(&runtime, &ctx, "Reviewed; no findings.");
    assert!(!matches!(next, Next::Ready), "{next:?}");
    assert_eq!(nudges(&runtime, ctx.agent.id), 0);
    let task = stored_task(&runtime, &ctx);
    let result = task.result().expect("completed");
    assert!(!result.implicit);
    let record = serde_json::to_value(&task).unwrap();
    assert!(
        record["status"]["result"].get("implicit").is_none(),
        "{record}"
    );
}
