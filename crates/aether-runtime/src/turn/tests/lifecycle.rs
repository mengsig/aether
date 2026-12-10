use super::*;
use crate::turn::context::lineage;

#[test]
fn only_direct_user_inbox_messages_require_a_reply() {
    use aether_core::id::{InboxItemId, MessageId};
    use aether_core::inbox::{InboxItem, InboxKind};

    let recipient = AgentId::new();
    let item = |from| InboxItem {
        id: InboxItemId::new(),
        agent_id: recipient,
        seq: 1,
        kind: InboxKind::Message {
            message_id: MessageId::new(),
            from,
            content: vec![ContentBlock::Text {
                text: "status?".into(),
            }],
        },
        delivered_at: now(),
    };
    assert!(has_direct_user_message(&[item(Actor::user())]));
    assert!(has_direct_user_message(&[item(Actor::Client {
        id: "api".into()
    })]));
    assert!(!has_direct_user_message(&[item(Actor::agent(
        AgentId::new()
    ))]));
}

#[test]
fn only_user_messages_up_to_the_cursor_create_an_obligation() {
    use crate::turn::reply_obligation::consumed_user_message;
    use aether_core::id::{InboxItemId, MessageId};
    use aether_core::inbox::{InboxItem, InboxKind};

    let item = |seq, from| InboxItem {
        id: InboxItemId::new(),
        agent_id: AgentId::new(),
        seq,
        kind: InboxKind::Message {
            message_id: MessageId::new(),
            from,
            content: vec![ContentBlock::Text { text: "hi".into() }],
        },
        delivered_at: now(),
    };
    let queue = [
        item(1, Actor::agent(AgentId::new())),
        item(2, Actor::user()),
    ];
    assert!(!consumed_user_message(&queue, 1));
    assert!(consumed_user_message(&queue, 2));
}

#[tokio::test]
async fn reply_obligation_survives_a_restart_until_the_reply_is_written() {
    use crate::turn::reply_obligation::{self, owed_draft};

    let (mut harness, _dir) = ComposeHarness::new().await;
    let agent = harness.ctx.agent.id;
    assert!(!reply_obligation::load(&harness.runtime, agent).expect("empty log"));

    let owed = owed_draft(&harness.ctx, 1);
    harness
        .runtime
        .store
        .commit(Commit::new().event(owed))
        .expect("record the debt");
    assert!(reply_obligation::load(&harness.runtime, agent).expect("owed"));

    harness.ctx.user_reply_pending = true;
    reply_obligation::answer(&mut harness.ctx);
    assert!(!harness.ctx.user_reply_pending);
    assert!(
        reply_obligation::load(&harness.runtime, agent).expect("not yet committed"),
        "an answer in memory alone must not clear the durable debt"
    );
    let given = reply_obligation::take_given_draft(&mut harness.ctx).expect("unrecorded answer");
    assert!(reply_obligation::take_given_draft(&mut harness.ctx).is_none());
    harness
        .runtime
        .store
        .commit(Commit::new().event(given))
        .expect("record the reply");
    assert!(!reply_obligation::load(&harness.runtime, agent).expect("given"));
}

#[tokio::test]
async fn a_new_user_input_voids_an_earlier_unrecorded_answer() {
    use crate::turn::reply_obligation::{answer, owe, take_given_draft};

    let (mut harness, _dir) = ComposeHarness::new().await;
    let ctx = &mut harness.ctx;
    ctx.user_reply_pending = true;
    answer(ctx);
    assert!(ctx.reply_given_unrecorded);
    owe(ctx, false);
    assert!(
        ctx.reply_given_unrecorded,
        "a non-user input changes nothing"
    );
    owe(ctx, true);
    assert!(ctx.user_reply_pending);
    assert!(take_given_draft(ctx).is_none());
}

#[tokio::test]
async fn direct_user_question_requires_visible_reply_before_waiting() {
    let (mut harness, _dir) = ComposeHarness::new().await;
    let (sender, _) = harness
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "lead".into(),
                start: true,
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("live sender");
    let condition = WaitCondition::MessageFrom { agent: sender.id };
    assert!(
        validate_wait(&harness.runtime, &harness.ctx, &condition, false)
            .expect("validate ordinary wait")
            .is_none()
    );

    harness.ctx.user_reply_pending = true;
    let refusal = validate_wait(&harness.runtime, &harness.ctx, &condition, false)
        .expect("validate wait after user message")
        .expect("must require an answer");
    assert!(refusal.is_error);
    assert!(refusal.content.contains("Reply in visible assistant text"));

    harness.ctx.user_reply_pending = false;
    assert!(
        validate_wait(&harness.runtime, &harness.ctx, &condition, false)
            .expect("validate wait after reply")
            .is_none()
    );
}

/// Waiting on your own task (or own messages) can never end: it is refused at
/// once, while a child's task in the same call shape still waits.
#[tokio::test]
async fn wait_for_refuses_the_callers_own_task_but_not_a_childs() {
    let (mut harness, _dir) = ComposeHarness::new().await;
    let me = harness.ctx.agent.id;
    let own = harness
        .runtime
        .create_task(
            crate::CreateTaskSpec {
                objective: "my own work".into(),
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("own task");
    harness.ctx.agent.current_task = Some(own.id);
    let (_child, child_task) = harness
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "worker".into(),
                parent: Some(me),
                objective: Some("child work".into()),
                config: Some(aether_core::agent::AgentConfig {
                    effort: Some(aether_core::model::Effort::Low),
                    ..Default::default()
                }),
                start: false,
                ..Default::default()
            },
            Actor::agent(me),
        )
        .expect("child");
    let child_task = child_task.expect("child task").id;
    let validate = |condition: &WaitCondition| {
        validate_wait(&harness.runtime, &harness.ctx, condition, false).expect("validate")
    };

    let refusal =
        validate(&WaitCondition::any_task([child_task, own.id])).expect("own task must be refused");
    assert!(refusal.is_error);
    assert!(
        refusal.content.contains(&own.id.to_string()),
        "{}",
        refusal.content
    );
    assert!(refusal.content.contains("cannot wait for your own task"));
    assert!(refusal.content.contains("complete_task"));

    assert!(
        validate(&WaitCondition::all_tasks([child_task])).is_none(),
        "a child's task still waits"
    );

    let refusal = validate(&WaitCondition::MessageFrom { agent: me })
        .expect("message_from self must be refused");
    assert!(refusal.is_error);
    assert!(
        refusal.content.contains("message from yourself"),
        "{}",
        refusal.content
    );
}

/// An ancestor's task waits on the caller's own work: waiting on it is refused
/// at once, naming whose task it is.
#[tokio::test]
async fn wait_for_refuses_an_ancestors_task() {
    let (mut harness, _dir) = ComposeHarness::new().await;
    let me = harness.ctx.agent.id;
    let (parent, parent_task) = harness
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "lead".into(),
                objective: Some("lead the work".into()),
                start: false,
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("parent");
    let parent_task = parent_task.expect("parent task").id;
    let mut stored = harness.runtime.store.agent(me).expect("read").expect("me");
    stored.parent = Some(parent.id);
    harness
        .runtime
        .store
        .commit(aether_store::Commit::new().mutate(aether_store::Mutation::UpsertAgent(stored)))
        .expect("link to parent");
    harness.ctx.agent.parent = Some(parent.id);

    let refusal = validate_wait(
        &harness.runtime,
        &harness.ctx,
        &WaitCondition::Task { id: parent_task },
        false,
    )
    .expect("validate")
    .expect("an ancestor's task must be refused");
    assert!(refusal.is_error);
    assert!(
        refusal
            .content
            .contains(&format!("the task of your parent `{}`", parent.id)),
        "{}",
        refusal.content
    );
    assert!(
        refusal
            .content
            .contains("cannot finish while you wait on it")
    );
}

fn park_for_test(runtime: &Runtime, id: AgentId, condition: WaitCondition) {
    let mut agent = runtime.store.agent(id).expect("read").expect("agent");
    agent.status = aether_core::agent::AgentStatus::Waiting { condition };
    runtime
        .store
        .commit(aether_store::Commit::new().mutate(aether_store::Mutation::UpsertAgent(agent)))
        .expect("park");
}

/// A child may ask a parent that waits on its task: `wait_for` accepts it and
/// the next pass wakes the parent to answer, while the parent's re-wait is refused.
#[tokio::test]
async fn a_child_asking_a_parent_that_waits_on_it_wakes_the_parent() {
    let (mut harness, _dir) = ComposeHarness::new().await;
    let runtime = harness.runtime.clone();
    runtime.shutdown.cancel();
    let spec = |parent| CreateAgentSpec {
        role: "worker".into(),
        parent,
        objective: Some("work".into()),
        start: false,
        config: Some(aether_core::agent::AgentConfig {
            effort: Some(aether_core::model::Effort::Low),
            ..Default::default()
        }),
        ..Default::default()
    };
    let (parent, parent_task) = runtime
        .create_agent(spec(None), Actor::user())
        .expect("parent");
    let (child, child_task) = runtime
        .create_agent(spec(Some(parent.id)), Actor::agent(parent.id))
        .expect("child");
    let child_task = child_task.expect("child task");
    let awaiting = WaitCondition::Task { id: child_task.id };
    park_for_test(&runtime, parent.id, awaiting.clone());
    harness.ctx.agent = child.clone();
    harness.ctx.task = Some(child_task);

    let ask = WaitCondition::MessageFrom { agent: parent.id };
    let refusal = validate_wait(&runtime, &harness.ctx, &ask, false).expect("validate");
    assert!(refusal.is_none(), "{:?}", refusal.map(|r| r.content));
    park_for_test(&runtime, child.id, ask);
    crate::scheduler::tick(&runtime).expect("tick");

    let notes: Vec<String> = runtime
        .store
        .inbox(parent.id, 0)
        .expect("inbox")
        .into_iter()
        .filter_map(|item| match item.kind {
            InboxKind::Wake { reason } => Some(reason),
            _ => None,
        })
        .collect();
    let asks = format!("{} waits for a message from {}", child.id, parent.id);
    assert!(notes.iter().any(|note| note.contains(&asks)), "{notes:?}");

    harness.ctx.agent = runtime
        .store
        .agent(parent.id)
        .expect("read")
        .expect("parent");
    harness.ctx.task = parent_task;
    let refusal = validate_wait(&runtime, &harness.ctx, &awaiting, false)
        .expect("validate")
        .expect("the parent's re-wait closes the cycle");
    assert!(
        refusal.content.contains("This wait would never end"),
        "{}",
        refusal.content
    );
}

/// Stored parent links are data, not a guarantee: a chain deeper than the
/// bound, a cycle or a dangling link must all end the walk.
#[test]
fn the_memory_lineage_is_bounded_and_survives_cycles_and_dangling_links() {
    let ids: Vec<AgentId> = (0..12).map(|_| AgentId::new()).collect();
    let parent_in = |links: Vec<(AgentId, AgentId)>| {
        let links: BTreeMap<AgentId, AgentId> = links.into_iter().collect();
        move |id: AgentId| Ok::<_, std::convert::Infallible>(links.get(&id).copied())
    };
    // A chain ids[0] <- ids[1] <- ... : nearest first, cut at the bound.
    let chain = parent_in(ids.windows(2).map(|w| (w[1], w[0])).collect());
    let walked = lineage(ids[11], Some(ids[10]), chain).expect("walk");
    assert_eq!(walked.len(), aether_memory::MAX_LINEAGE);
    assert_eq!(walked[0], ids[10]);
    assert_eq!(walked[aether_memory::MAX_LINEAGE - 1], ids[3]);

    // a -> b -> c -> a: each ancestor once, never the agent itself.
    let (a, b, c) = (ids[0], ids[1], ids[2]);
    let walked = lineage(a, Some(b), parent_in(vec![(b, c), (c, a)])).expect("walk");
    assert_eq!(walked, vec![b, c]);
    let walked = lineage(a, Some(b), parent_in(vec![(b, c), (c, b)])).expect("walk");
    assert_eq!(walked, vec![b, c]);

    // A parent that is not stored ends the walk at itself.
    let walked = lineage(a, Some(b), parent_in(vec![])).expect("walk");
    assert_eq!(walked, vec![b]);
    assert!(
        lineage(a, None, parent_in(vec![]))
            .expect("walk")
            .is_empty()
    );

    // A failed lookup is the caller's to handle, not a shorter lineage.
    let failed = lineage(a, Some(b), |_| Err("store is down"));
    assert_eq!(failed, Err("store is down"));
}

/// A bare `Inbox` wait is exempt from `with_deadline`'s wait_timeout; a
/// naive merge into `All { [Inbox, Inbox] }` would lose that exemption
/// and park a long_lived agent for 30 minutes instead of indefinitely.
#[test]
fn merging_the_same_wait_condition_twice_stays_singular() {
    let mut effects = ToolEffects::default();
    merge_wait(&mut effects, WaitCondition::Inbox);
    merge_wait(&mut effects, WaitCondition::Inbox);
    let Some(Next::Waiting(condition)) = &effects.next else {
        panic!("expected a wait, got {:?}", effects.next);
    };
    assert_eq!(*condition, WaitCondition::Inbox);
}

/// Two different conditions still combine: only an exact repeat collapses.
#[test]
fn merging_distinct_wait_conditions_combines_them() {
    let mut effects = ToolEffects::default();
    let agent = AgentId::new();
    merge_wait(&mut effects, WaitCondition::Inbox);
    merge_wait(&mut effects, WaitCondition::MessageFrom { agent });
    let Some(Next::Waiting(condition)) = &effects.next else {
        panic!("expected a wait, got {:?}", effects.next);
    };
    assert_eq!(
        *condition,
        WaitCondition::All {
            of: vec![WaitCondition::Inbox, WaitCondition::MessageFrom { agent }],
        }
    );
}

/// A settle after a park is admitted only for a `long_lived`
/// agent, whose complete/fail parks it on `Inbox` rather than ending it.
/// `next` is set to the `Waiting` a real park always leaves behind -
/// `admits_after_park` is only ever consulted once `parked()` is true.
#[test]
fn admits_after_park_settles_only_for_long_lived_agents() {
    let effects = ToolEffects {
        next: Some(Next::Waiting(WaitCondition::Inbox)),
        ..Default::default()
    };
    let complete = HarnessAction::CompleteTask {
        summary: "done".into(),
        artifacts: Vec::new(),
        structured: None,
        cancel_children: false,
    };
    let fail = HarnessAction::FailTask {
        error: "nope".into(),
        structured: None,
    };
    assert!(effects.admits_after_park(&complete, true));
    assert!(effects.admits_after_park(&fail, true));
    assert!(!effects.admits_after_park(&complete, false));
    assert!(!effects.admits_after_park(&fail, false));
}

/// The turn's *first* question merges into whatever wait already
/// parked it - an ordinary `WaitFor`/delegate-wait, or a long_lived
/// settle's `Inbox` - on both the batch path (`apply_action`, exercised
/// by the engine-bridge integration tests) and this classification
/// helper the engine bridge consults before ever reaching `apply_action`.
#[test]
fn admits_after_park_admits_the_first_ask_user_as_a_merging_wait() {
    let ask = HarnessAction::AskUser {
        question: "which one?".into(),
    };
    let after_wait_for = ToolEffects {
        next: Some(Next::Waiting(WaitCondition::Inbox)),
        ..Default::default()
    };
    assert!(after_wait_for.admits_after_park(&ask, false));
    let after_long_lived_settle = ToolEffects {
        next: Some(Next::Waiting(WaitCondition::Inbox)),
        ..Default::default()
    };
    assert!(after_long_lived_settle.admits_after_park(&ask, true));
}

/// A second question is admitted regardless of `long_lived`: it is its own
/// question, waiting on its own answer.
#[test]
fn admits_after_park_admits_a_second_ask_user() {
    let effects = ToolEffects {
        next: Some(Next::Waiting(WaitCondition::Inbox)),
        asked: vec![(7, "already asked".into())],
        ..Default::default()
    };
    let ask = HarnessAction::AskUser {
        question: "again?".into(),
    };
    assert!(effects.admits_after_park(&ask, true));
    assert!(effects.admits_after_park(&ask, false));
}

/// Only the questions answered inside the turn are forgotten; the rest keep
/// guarding the settle under their own seq.
#[test]
fn questions_answered_keeps_each_open_question() {
    let mut effects = ToolEffects::default();
    effects.record_question(3, "first?".into());
    effects.record_question(9, "second?".into());
    let answered = effects.questions_answered(|seq| seq == 9);
    assert_eq!(answered, [3]);
    assert_eq!(effects.asked_seqs(), [9]);
    assert_eq!(effects.last_asked(), Some("second?"));
}

/// No small guard blocks a question: a pending approval, or a settle that
/// already ended the turn, still admits it.
#[test]
fn admits_after_park_admits_ask_user_beside_approvals_and_settles() {
    let ask = HarnessAction::AskUser {
        question: "ok?".into(),
    };
    let approving = ToolEffects {
        next: Some(Next::Waiting(WaitCondition::Inbox)),
        pending_approvals: vec![ApprovalId::new()],
        ..Default::default()
    };
    let completed = ToolEffects {
        next: Some(Next::Completed(None)),
        ..Default::default()
    };
    let failed = ToolEffects {
        next: Some(Next::Failed("nope".into())),
        ..Default::default()
    };
    for effects in [approving, completed, failed] {
        assert!(effects.admits_after_park(&ask, false), "{:?}", effects.next);
        assert!(effects.admits_after_park(&ask, true), "{:?}", effects.next);
    }
}

/// The entry in `sched.running` *is* the concurrency slot, so it has to
/// leave with the frame that owns it - not from a tail statement an
/// unwind skips. `run`'s `catch_unwind` is the second line of defence;
/// this covers the guard on its own.
#[tokio::test]
async fn an_unwinding_turn_takes_its_engine_slot_with_it() {
    let (runtime, _config_dir) =
        crate::test_runtime(|c| c.max_concurrent_engine_turns = Some(1)).await;
    let agent = AgentId::new();
    runtime.sched.lock().running.insert(
        agent,
        crate::RunningTurn {
            task: None,
            cancel: CancellationToken::new(),
            cancel_request: None,
            stop_reason: None,
            interrupt: CancellationToken::new(),
            addressed: false,
            provider: "claude-code".into(),
            engine: true,
            on_provider: true,
        },
    );
    assert_eq!(runtime.sched.lock().on_engine(), 1, "the slot is held");
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _slot = RunningSlot {
            runtime: runtime.clone(),
            agent,
        };
        panic!("the turn panicked");
    }));
    assert!(unwound.is_err(), "the panic must stay visible");
    assert!(
        !runtime.sched.lock().running.contains_key(&agent),
        "the slot outlived the frame that owned it"
    );
    assert_eq!(runtime.sched.lock().on_engine(), 0);
}

/// After a wait parks the turn, a batched sibling that starts work or
/// delivers an effect is refused; read-only calls still answer.
#[test]
fn admits_after_park_refuses_effects_and_admits_reads() {
    use aether_core::id::ScheduleId;
    use aether_core::model::{Effort, ModelRef};
    use aether_core::schedule::ScheduleAction;
    use aether_tools::WorkspaceMode;

    let effects = ToolEffects {
        next: Some(Next::Waiting(WaitCondition::Inbox)),
        ..Default::default()
    };
    let delegate = |wait| HarnessAction::Delegate {
        role: "worker".into(),
        name: None,
        objective: "do it".into(),
        instructions: None,
        model: ModelRef::new("p", "m"),
        fallbacks: Vec::new(),
        effort: Effort::Low,
        scope: None,
        workspace_mode: WorkspaceMode::Shared,
        wait,
        leaf: false,
        host_context: None,
        idempotency: None,
        reason: None,
        references: Vec::new(),
        inherit_references: false,
    };
    let refused = [
        delegate(false),
        HarnessAction::SendMessage {
            to: AgentId::new(),
            content: "hi".into(),
            subtree: false,
        },
        HarnessAction::UpdateSchedule {
            id: ScheduleId::new(),
            action: ScheduleAction::Pause,
        },
        HarnessAction::IntegrateWorkspace {
            child: AgentId::new(),
        },
    ];
    for action in &refused {
        assert!(!effects.admits_after_park(action, false), "{action:?}");
        assert!(!effects.admits_after_park(action, true), "{action:?}");
    }
    let admitted = [
        delegate(true),
        HarnessAction::InspectState,
        HarnessAction::ListAgents {
            after: None,
            limit: 5,
        },
        HarnessAction::ListSchedules { id: None },
    ];
    for action in &admitted {
        assert!(effects.admits_after_park(action, false), "{action:?}");
    }
}
