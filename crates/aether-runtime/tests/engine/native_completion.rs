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
        assert!(result.implicit, "{provider}");
        assert_eq!(result.summary, "done");
        h.runtime.shutdown().await;
    }
}
