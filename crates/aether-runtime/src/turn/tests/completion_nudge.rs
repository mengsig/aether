//! A worker with live children gets one completion reminder. Its first
//! prose-only answer after delivery completes the task implicitly.
use super::prose_structured::{consume_batch, end_in_prose, worker_turn};
use super::*;
use aether_context::render::inbox_message;
use aether_core::attachment::{AttachmentId, AttachmentRef, MAX_IMAGES_PER_MESSAGE};
use aether_core::id::MessageId;

const NUDGE: &str = "you have not completed it";

fn add_live_child(runtime: &Runtime, ctx: &TurnCtx) -> AgentId {
    let (child, task) = runtime
        .create_agent(
            CreateAgentSpec {
                parent: Some(ctx.agent.id),
                start: true,
                config: Some(aether_core::agent::AgentConfig {
                    effort: Some(aether_core::model::Effort::Low),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Actor::agent(ctx.agent.id),
        )
        .expect("create live child");
    assert!(!child.status.is_terminal());
    assert!(task.is_none());
    child.id
}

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

fn creator_prompt(runtime: &Runtime, creator: AgentId) -> String {
    let inbox = runtime.store.inbox(creator, 0).unwrap();
    inbox_message(&inbox, None)
        .0
        .expect("creator's inbox prompt")
        .text()
}

#[tokio::test]
async fn a_prose_only_end_gets_one_nudge_and_the_turn_continues() {
    let (runtime, ctx, _creator, _dir) = worker_turn().await;
    add_live_child(&runtime, &ctx);
    // Even prose that claims to be finished is nudged: no text is read.
    let next = end_in_prose(&runtime, &ctx, "All done, everything passes.");
    assert!(matches!(next, Next::Ready), "{next:?}");
    assert_eq!(nudges(&runtime, ctx.agent.id), 1);
    let task = stored_task(&runtime, &ctx);
    assert!(!task.status.is_terminal());
    let marker = runtime
        .store
        .latest_agent_custom_event(ctx.agent.id, "task.completion_reminder")
        .unwrap()
        .expect("durable reminder");
    assert_eq!(marker.task_id, Some(task.id));
    let EventKind::Custom { payload, .. } = marker.kind else {
        panic!("expected a reminder marker");
    };
    let reminder_seq = runtime.store.inbox_last_seq(ctx.agent.id).unwrap();
    assert_eq!(payload["inbox_seq"].as_u64(), Some(reminder_seq));
}

#[tokio::test]
async fn a_terminal_child_does_not_trigger_a_completion_reminder() {
    let (runtime, ctx, _creator, _dir) = worker_turn().await;
    let child = add_live_child(&runtime, &ctx);
    runtime.cancel_agent(child, None, Actor::user()).unwrap();
    assert!(
        runtime
            .store
            .agent(child)
            .unwrap()
            .unwrap()
            .status
            .is_terminal()
    );

    let next = end_in_prose(&runtime, &ctx, "The work is done.");
    assert!(matches!(next, Next::ImplicitlyCompleted { .. }), "{next:?}");
    assert_eq!(nudges(&runtime, ctx.agent.id), 0);
}

#[tokio::test]
async fn a_second_prose_only_end_completes_the_task_marked_implicit() {
    let (runtime, mut ctx, creator, _dir) = worker_turn().await;
    add_live_child(&runtime, &ctx);
    let first = end_in_prose(&runtime, &ctx, "I can't finish yet, continuing next.");
    assert!(matches!(first, Next::Ready), "{first:?}");
    assert!(consume_batch(&runtime, &mut ctx).contains(NUDGE));
    let second = end_in_prose(&runtime, &ctx, "Stopped here.");
    assert!(
        matches!(second, Next::ImplicitlyCompleted { .. }),
        "{second:?}"
    );
    assert!(!stored_task(&runtime, &ctx).status.is_terminal());
    assert!(
        !runtime
            .store
            .inbox(creator, 0)
            .unwrap()
            .iter()
            .any(|item| matches!(item.kind, InboxKind::TaskCompleted { .. }))
    );
    finish(&runtime, &ctx, second).expect("finish turn");
    assert_eq!(nudges(&runtime, ctx.agent.id), 1, "never nudged twice");
    let task = stored_task(&runtime, &ctx);
    let result = task.result().expect("completed").clone();
    assert!(result.ended_without_completion);
    assert_eq!(result.summary, "Stopped here.");
    let record = serde_json::to_value(&task).unwrap();
    assert_eq!(
        record["status"]["result"]["ended_without_completion"], true,
        "{record}"
    );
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
    assert!(delivered.ended_without_completion, "the creator can tell");
    let prompt = creator_prompt(&runtime, creator);
    assert!(prompt.contains("completed implicitly"), "{prompt}");
    assert!(prompt.contains("Stopped here."), "{prompt}");
}

#[tokio::test]
async fn an_explicit_complete_task_is_never_nudged() {
    let (runtime, mut ctx, creator, _dir) = worker_turn().await;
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
    assert!(!result.ended_without_completion);
    let record = serde_json::to_value(&task).unwrap();
    assert!(
        record["status"]["result"]
            .get("ended_without_completion")
            .is_none(),
        "{record}"
    );
    let prompt = creator_prompt(&runtime, creator);
    assert!(
        prompt.contains("completed: Reviewed; no findings."),
        "{prompt}"
    );
    assert!(!prompt.contains("completed implicitly"), "{prompt}");
    finish(
        &runtime,
        &ctx,
        effects.next.expect("explicit completion ends the worker"),
    )
    .unwrap();
    let ended = runtime.store.agent(ctx.agent.id).unwrap().unwrap();
    assert_eq!(
        ended.status.kind(),
        aether_core::agent::AgentStatusKind::Completed
    );
    assert!(
        runtime
            .send_message(
                ctx.agent.id,
                vec![ContentBlock::text("Go on.")],
                Actor::agent(creator)
            )
            .is_err()
    );
    assert_eq!(runtime.store.agent(ctx.agent.id).unwrap().unwrap(), ended);
}

#[tokio::test]
async fn completion_nudge_waits_for_the_inbox_batch_that_contains_it() {
    let (runtime, mut ctx, creator, _dir) = worker_turn().await;
    add_live_child(&runtime, &ctx);
    let hold = runtime.hold();
    let mut commit = Commit::new();
    let image = ContentBlock::ImageRef(AttachmentRef {
        id: AttachmentId::of(b"pixels"),
        media_type: "image/png".into(),
        size_bytes: 1,
        name: None,
    });
    for text in ["first images", "second images"] {
        let mut content = vec![ContentBlock::text(text)];
        content.extend(std::iter::repeat_n(image.clone(), MAX_IMAGES_PER_MESSAGE));
        runtime
            .push_inbox(
                &hold,
                &mut commit,
                &ctx.agent,
                InboxKind::Message {
                    message_id: MessageId::new(),
                    from: Actor::agent(creator),
                    content,
                },
                Actor::agent(creator),
            )
            .unwrap();
    }
    runtime.apply_held(hold, commit).unwrap();
    assert!(matches!(
        end_in_prose(&runtime, &ctx, "Initial report."),
        Next::Ready
    ));
    let first_batch = consume_batch(&runtime, &mut ctx);
    assert!(first_batch.contains("first images") && !first_batch.contains(NUDGE));
    let next = end_in_prose(&runtime, &ctx, "I saw the first images.");
    assert!(matches!(next, Next::Ready), "{next:?}");
    assert!(!stored_task(&runtime, &ctx).status.is_terminal());
    assert_eq!(nudges(&runtime, ctx.agent.id), 1);
    let second_batch = consume_batch(&runtime, &mut ctx);
    assert!(second_batch.contains("second images") && second_batch.contains(NUDGE));
    let next = end_in_prose(&runtime, &ctx, "Final report.");
    assert!(matches!(next, Next::ImplicitlyCompleted { .. }), "{next:?}");
    finish(&runtime, &ctx, next).expect("finish turn");
    assert_eq!(
        stored_task(&runtime, &ctx).result().unwrap().summary,
        "Final report."
    );
}

/// The reminder v1.5.1 queued, before reminders had a marker event.
const V1_5_1_REMINDER: &str = "Your task <task> is still active. Call `complete_task` with a summary if it is done, `fail_task` if it cannot be done, or keep working.";
/// The reminder the release after it queued, still without a marker event.
const PRE_MARKER_REMINDER: &str = "Your task <task> is still active: you have not completed it. Finish the work and call `complete_task` with a summary, or `fail_task` if you are blocked. Ending another turn without either records your final answer as the result.";

#[tokio::test]
async fn completion_nudge_recognizes_a_v1_5_1_reminder() {
    a_legacy_reminder_is_recognized(V1_5_1_REMINDER).await;
}

#[tokio::test]
async fn completion_nudge_recognizes_a_pre_marker_reminder() {
    a_legacy_reminder_is_recognized(PRE_MARKER_REMINDER).await;
}

/// A reminder an older release left in the inbox, with no marker event, is
/// the task's one reminder: the answer after it completes the task.
async fn a_legacy_reminder_is_recognized(wording: &str) {
    let (runtime, mut ctx, _creator, _dir) = worker_turn().await;
    add_live_child(&runtime, &ctx);
    let task = stored_task(&runtime, &ctx);
    let reason = wording.replace("<task>", &task.id.to_string());
    assert!(reason.contains(&task.id.to_string()), "{reason}");
    let hold = runtime.hold();
    let mut commit = Commit::new();
    let item = runtime
        .push_inbox(
            &hold,
            &mut commit,
            &ctx.agent,
            InboxKind::Wake {
                reason: reason.clone(),
            },
            Actor::System,
        )
        .unwrap();
    runtime.apply_held(hold, commit).unwrap();
    let next = end_in_prose(&runtime, &ctx, "The reminder is still queued.");
    assert!(matches!(next, Next::Ready), "{next:?}");
    assert_eq!(
        runtime.store.inbox_last_seq(ctx.agent.id).unwrap(),
        item.seq
    );
    assert!(consume_batch(&runtime, &mut ctx).contains(&reason));
    let next = end_in_prose(&runtime, &ctx, "Final report.");
    assert!(matches!(next, Next::ImplicitlyCompleted { .. }), "{next:?}");
    finish(&runtime, &ctx, next).expect("finish turn");
    // No second reminder was queued beside the upgraded one.
    assert_eq!(
        runtime.store.inbox_last_seq(ctx.agent.id).unwrap(),
        item.seq
    );
    assert!(
        runtime
            .store
            .latest_agent_custom_event(ctx.agent.id, "task.completion_reminder")
            .unwrap()
            .is_none(),
        "the legacy reminder has no marker"
    );
}
