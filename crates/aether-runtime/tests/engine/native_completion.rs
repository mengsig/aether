use super::*;

#[tokio::test]
async fn a_long_lived_native_agent_keeps_its_task_open_after_a_reply() {
    let h = harness(Reply::OneTurn).await;
    let (agent, task) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "assistant".into(),
                objective: Some("Discuss the task".into()),
                start: true,
                config: Some(AgentConfig {
                    long_lived: true,
                    approval: ApprovalPolicy::none(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("create");
    wait_for(h.store.as_ref(), agent.id, |a| {
        a.stats.turns == 1 && a.status.kind() == AgentStatusKind::Waiting
    })
    .await;
    assert!(
        !h.store
            .task(task.expect("task").id)
            .unwrap()
            .unwrap()
            .status
            .is_terminal()
    );
    assert_eq!(h.prompts.lock().unwrap().len(), 1);
    assert_eq!(count(h.store.as_ref(), agent.id, "task.completed"), 0);
    h.runtime.shutdown().await;
}

/// A native turn that ends in prose without `complete_task` is reminded once,
/// and only its next prose-only end completes the task, marked implicit.
#[tokio::test]
async fn a_native_prose_end_is_nudged_once_then_completes_implicitly() {
    for provider in ["claude-code", "codex"] {
        let h = harness(Reply::OneTurn).await;
        let (agent, task) = h
            .runtime
            .create_agent(
                CreateAgentSpec {
                    role: "assistant".into(),
                    model: Some(ModelRef::new(provider, "default")),
                    objective: Some("Finish the task".into()),
                    start: true,
                    config: Some(AgentConfig {
                        long_lived: false,
                        approval: ApprovalPolicy::none(),
                        max_turns: Some(2),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Actor::user(),
            )
            .expect("create");
        let completed = wait_for(h.store.as_ref(), agent.id, |a| {
            a.status.kind() == AgentStatusKind::Completed
        })
        .await;
        assert_eq!(completed.stats.turns, 2, "{provider}");
        let prompts = h.prompts.lock().unwrap().clone();
        assert_eq!(prompts.len(), 2, "{provider}: {prompts:?}");
        assert!(
            !prompts[0].contains("you have not completed it"),
            "{provider}"
        );
        assert_eq!(
            prompts[1].matches("you have not completed it").count(),
            1,
            "{provider}: {}",
            prompts[1]
        );
        assert_eq!(count(h.store.as_ref(), agent.id, "task.completed"), 1);
        let task = h.store.task(task.expect("task").id).unwrap().unwrap();
        let result = task.result().expect("completed");
        assert!(result.ended_without_completion, "{provider}");
        assert_eq!(result.summary, "done");
        h.runtime.shutdown().await;
    }
}

#[tokio::test]
async fn native_completion_preserves_a_prose_answer_on_the_last_allowed_turn() {
    let h = harness(Reply::OneTurn).await;
    let (agent, task) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                objective: Some("Finish the task".into()),
                start: true,
                config: Some(AgentConfig {
                    approval: ApprovalPolicy::none(),
                    max_turns: Some(1),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("create");
    let done = wait_for(h.store.as_ref(), agent.id, |a| a.status.is_terminal()).await;
    assert_eq!(
        done.status,
        AgentStatus::Completed {
            summary: Some("done".into())
        }
    );
    assert_eq!(done.stats.turns, 1);
    let old = task.expect("task").id;
    let result = h.store.task(old).unwrap().unwrap();
    let result = result.result().expect("completed");
    assert!(result.ended_without_completion);
    assert_eq!(result.summary, "done");
    assert!(h.store.inbox(agent.id, 0).unwrap().is_empty());
    let refused = h.runtime.wake_agent(agent.id, Actor::user()).unwrap_err();
    assert!(refused.to_string().contains("turn limit"));
    h.runtime
        .update_agent(
            agent.id,
            aether_runtime::AgentUpdate {
                max_turns: Some(2),
                ..Default::default()
            },
            Actor::user(),
        )
        .unwrap();
    let revived = h.runtime.wake_agent(agent.id, Actor::user()).unwrap();
    assert_eq!(revived.generation, 1);
    // An explicit wake reopens a completed agent on a new task.
    let follow_up = revived.current_task.expect("a new task");
    assert_ne!(follow_up, old);
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn a_woken_native_worker_uses_the_same_session_as_its_completion_reminder() {
    let mut first = vec![EngineEvent::Session {
        id: "original-session".into(),
        model: None,
        tools: vec![],
    }];
    first.extend(answered("Still working."));
    let engine = QueuedEngine::new(vec![
        first,
        answered("Stopped early."),
        answered("I can continue from here."),
        answered("Continued and stopped."),
    ]);
    let h = harness_with_engine(engine.clone(), Arc::default(), Arc::default()).await;
    let (id, task) = engine_worker(&h, "Finish the task");
    let done = wait_for(h.store.as_ref(), id, |a| a.status.is_terminal()).await;
    assert_eq!(done.status.kind(), AgentStatusKind::Completed);
    assert_eq!(done.engine_session.as_deref(), Some("original-session"));
    assert_eq!(
        *engine.sessions.lock().unwrap(),
        [None, Some("original-session".into())],
    );
    let original = h.store.task(task).unwrap().unwrap();
    assert!(
        original
            .result()
            .expect("completed")
            .ended_without_completion
    );
    let woken = h.runtime.wake_agent(id, Actor::user()).expect("wake");
    assert_eq!(woken.id, id);
    assert_eq!(woken.generation, 1);
    assert_eq!(woken.engine_session.as_deref(), Some("original-session"));
    // The wake opens a new task, which is nudged once like the first.
    let follow_up = woken.current_task.expect("a new task");
    assert_ne!(follow_up, task);
    wait_for(h.store.as_ref(), id, |a| {
        a.stats.turns == 4 && a.status.kind() == AgentStatusKind::Completed
    })
    .await;
    let reopened = h.store.task(follow_up).unwrap().unwrap();
    assert_eq!(
        reopened.result().expect("completed").summary,
        "Continued and stopped."
    );
    assert_eq!(
        *engine.sessions.lock().unwrap(),
        [
            None,
            Some("original-session".into()),
            Some("original-session".into()),
            Some("original-session".into())
        ],
    );
    assert_eq!(h.store.task(task).unwrap().unwrap(), original);
    h.runtime.shutdown().await;
}
