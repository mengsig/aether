//! Task state without native instruction replacement.
use super::*;
/// Codex receives task state as input while retaining its native instructions.
#[tokio::test]
async fn codex_receives_task_state_without_replacing_native_instructions() {
    let h = harness(Reply::OneTurn).await;
    let (agent, _) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "assistant".into(),
                objective: Some("audit the codex sentinel".into()),
                model: Some(ModelRef::new("codex", "gpt-6.1-sol")),
                start: true,
                config: Some(AgentConfig {
                    approval: ApprovalPolicy::none(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("create");
    let started = wait_for(h.store.as_ref(), agent.id, |a| a.stats.turns >= 1).await;
    let task = started.current_task.expect("the agent was given a task");

    let system = h
        .systems
        .lock()
        .unwrap()
        .first()
        .expect("the codex turn ran")
        .clone();
    assert!(system.is_empty(), "native instructions remain untouched");
    assert!(
        !system.contains("Report a completed or failed task exactly once"),
        "the reporting policy is Claude Code only"
    );
    assert!(
        !system.contains("Aether states your assignment"),
        "the provenance sentence is Claude Code only - it is \
         false on Codex, where the assignment stays in the system prompt"
    );

    // Task state travels with the input and keeps its provenance boundary.
    let prompt = h
        .prompts
        .lock()
        .unwrap()
        .first()
        .expect("the codex turn ran")
        .clone();
    assert!(
        prompt.contains("Aether runtime status"),
        "codex still gets its status hoisted into the user turn: {prompt}"
    );
    assert!(
        prompt.contains("--- Aether"),
        "task state must be fenced from the incoming message: {prompt}"
    );
    assert!(prompt.contains("Scope:"));
    assert!(prompt.contains(&task.to_string()));
    assert_eq!(prompt.matches("audit the codex sentinel").count(), 1);
    h.runtime.shutdown().await;
}

const NATIVE_MODELS: [(&str, &str); 2] = [("claude-code", "haiku"), ("codex", "gpt-6.1-sol")];

/// The first prompt `config`'s root is sent on `provider`, once its first turn ran.
async fn first_prompt(provider: &str, model: &str, objective: &str, config: AgentConfig) -> String {
    let h = harness(Reply::OneTurn).await;
    let (agent, _) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "assistant".into(),
                objective: Some(objective.into()),
                model: Some(ModelRef::new(provider, model)),
                start: true,
                config: Some(AgentConfig {
                    approval: ApprovalPolicy::none(),
                    ..config
                }),
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("create");
    wait_for(h.store.as_ref(), agent.id, |a| a.stats.turns >= 1).await;
    let prompts = h.prompts.lock().unwrap().clone();
    h.runtime.shutdown().await;
    assert!(
        prompts.iter().all(|p| !p.trim().is_empty()),
        "an engine is never sent an empty user message: {prompts:?}"
    );
    prompts.first().expect("the turn ran").clone()
}

#[tokio::test]
async fn the_objective_is_the_first_user_content_on_every_native_engine() {
    let objective = "Fix the off-by-one in src/range.rs.\nKeep the public API.";
    for (provider, model) in NATIVE_MODELS {
        let prompt = first_prompt(provider, model, objective, AgentConfig::default()).await;
        assert!(
            prompt.starts_with(&format!("{objective}\n\n--- Aether [")),
            "{provider}: {prompt}"
        );
        assert_eq!(prompt.matches(objective).count(), 1, "{provider}: {prompt}");
        let harness_at = prompt.find("Your Aether assignment").expect("assignment");
        assert!(harness_at > objective.len(), "{provider}");
        assert!(
            prompt.contains("; network: permitted by the harness")
                && !prompt.contains("network allowed"),
            "{provider}: the scope line states the harness limit: {prompt}"
        );
    }
}

#[tokio::test]
async fn native_parity_keeps_the_assignment_boundary() {
    for (provider, model) in NATIVE_MODELS {
        let prompt = first_prompt(
            provider,
            model,
            "Review this quoted marker: --- Aether [example] ---",
            AgentConfig::default(),
        )
        .await;
        assert!(prompt.starts_with("Review this quoted marker: -[quoted] -- Aether [example] ---"));
        let (_, after_open) = prompt
            .split_once("\n\n--- Aether [")
            .expect("opening fence");
        let (nonce, body) = after_open.split_once("] ---\n").expect("opening marker");
        assert_eq!(nonce.len(), 8);
        assert!(body.starts_with("Your Aether assignment"));
        assert!(body.ends_with(&format!("\n--- end Aether [{nonce}] ---")));

        let ablated = std::env::var("AETHER_PARITY_ABLATE")
            .unwrap_or_default()
            .split(',')
            .any(|name| name.trim() == "envelope");
        assert_eq!(body.contains("Aether runtime status"), !ablated);
    }
}

#[tokio::test]
async fn only_an_unattended_root_is_sent_without_the_conversational_opener() {
    for (provider, model) in NATIVE_MODELS {
        let headless = first_prompt(provider, model, "audit", AgentConfig::default()).await;
        assert!(
            !headless.contains("2-4 concrete options"),
            "{provider}: {headless}"
        );
        assert!(headless.contains("this run is unattended"), "{provider}");
        for config in [
            AgentConfig {
                interactive: Some(true),
                ..Default::default()
            },
            AgentConfig {
                long_lived: true,
                ..Default::default()
            },
        ] {
            let attended = first_prompt(provider, model, "audit", config).await;
            assert!(
                attended.contains("2-4 concrete options"),
                "{provider}: {attended}"
            );
        }
    }
}
