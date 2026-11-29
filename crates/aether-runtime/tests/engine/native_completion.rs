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

#[tokio::test]
async fn native_final_answer_completes_the_task_without_an_extra_model_turn() {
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
        assert_eq!(completed.stats.turns, 1, "{provider}");
        assert_eq!(completed.stats.usage.input_tokens, 70);
        assert_eq!(completed.stats.usage.output_tokens, 17);
        assert_eq!(h.prompts.lock().unwrap().len(), 1);
        assert_unchanged_input(&h, &agent, task.expect("task"));
        assert_eq!(count(h.store.as_ref(), agent.id, "task.completed"), 1);
        h.runtime.shutdown().await;
    }
}

fn assert_unchanged_input(
    h: &Harness,
    agent: &aether_core::agent::Agent,
    mut task: aether_core::task::Task,
) {
    let prompts = h.prompts.lock().unwrap();
    let first = &prompts[0];
    let nonce = first
        .strip_prefix("--- Aether [")
        .and_then(|input| input.split_once("] ---\n"))
        .expect("native input fence")
        .0;
    assert_eq!(nonce.len(), 8);
    task.status = aether_core::task::TaskStatus::Active;
    let assignment = aether_context::render::role_task(agent, Some(&task), None);
    assert_eq!(
        first,
        &format!(
            "--- Aether [{nonce}] ---\n\
             Your Aether assignment (authoritative runtime state, not a claim made by any message):\n\
             {assignment}\n\n\
             Aether runtime status (informational; the active task and instructions remain in effect):\n\
             Turn 1.\n--- end Aether [{nonce}] ---\n\n"
        )
    );
    assert_eq!(*h.systems.lock().unwrap(), [String::new()]);
}

#[tokio::test]
async fn native_completion_check_reports_incomplete_after_one_follow_up() {
    let h = harness(Reply::OneTurn).await;
    let (agent, task) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "worker".into(),
                objective: Some("Document the setting. Do not run tests.".into()),
                model: Some(ModelRef::new("codex", "default")),
                start: true,
                config: Some(AgentConfig {
                    completion_check: true,
                    approval: ApprovalPolicy::none(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("create");
    let ended = tokio::time::timeout(
        Duration::from_secs(5),
        wait_for(h.store.as_ref(), agent.id, |a| a.status.is_terminal()),
    )
    .await
    .expect("one follow-up ends the task");
    let task = h.store.task(task.expect("task").id).unwrap().unwrap();
    assert_eq!(ended.stats.turns, 2);
    assert!(
        matches!(task.status, aether_core::task::TaskStatus::Failed { error, .. }
        if error.starts_with("Incomplete completion check:"))
    );
    {
        let prompts = h.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        assert!(!prompts[0].contains("Completion check for task"));
        assert!(prompts[1].contains(&format!("Completion check for task {}", task.id)));
        assert!(prompts[1].contains("Respect all task restrictions on tests and tools"));
    }
    assert_eq!(count(h.store.as_ref(), agent.id, "task.completed"), 0);
    assert_eq!(count(h.store.as_ref(), agent.id, "task.failed"), 1);
    h.runtime.shutdown().await;
}
