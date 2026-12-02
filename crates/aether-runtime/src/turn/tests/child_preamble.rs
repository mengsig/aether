use super::delegation_policy::{delegate, lead_harness_with, run};
use super::*;
use aether_core::agent::{AgentConfig, MAX_CHILD_PREAMBLE_BYTES};
use aether_core::model::Effort;

const PREAMBLE: &str = "Original request: make the build green.";

/// A delegation from the harness agent with its own `instructions`.
fn delegate_with(instructions: Option<&str>) -> HarnessAction {
    let mut action = delegate("worker", "anthropic/claude-sonnet-5-5", Effort::Low, None);
    let HarnessAction::Delegate {
        instructions: slot,
        leaf,
        ..
    } = &mut action
    else {
        unreachable!("delegate builds a Delegate action");
    };
    *slot = instructions.map(str::to_owned);
    *leaf = false;
    action
}

/// The one child `parent` has.
fn only_child(h: &ComposeHarness, parent: AgentId) -> Agent {
    let mut children = h
        .runtime
        .store
        .agents(&aether_store::AgentFilter {
            parent: Some(parent),
            ..Default::default()
        })
        .expect("children");
    assert_eq!(children.len(), 1, "one delegation made one child");
    children.pop().expect("one child")
}

fn with_preamble(preamble: &str) -> AgentConfig {
    AgentConfig {
        child_preamble: Some(preamble.into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_child_gets_the_preamble_before_its_own_instructions() {
    let (mut h, _dir) = lead_harness_with(with_preamble(PREAMBLE)).await;
    let outcome = run(&mut h, delegate_with(Some("Fix the lint."))).await;
    assert!(!outcome.is_error, "{}", outcome.content);
    let child = only_child(&h, h.ctx.agent.id);
    let instructions = child.config.instructions.as_deref().expect("instructions");
    let preamble_at = instructions.find(PREAMBLE).expect("the preamble is there");
    let own_at = instructions
        .find("Fix the lint.")
        .expect("its own are there");
    assert!(preamble_at < own_at, "{instructions}");
    assert!(
        instructions.contains("--- End of preamble ---"),
        "the preamble is delimited: {instructions}"
    );
    assert_eq!(child.config.child_preamble.as_deref(), Some(PREAMBLE));
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn a_grandchild_inherits_the_preamble() {
    let (mut h, _dir) = lead_harness_with(with_preamble(PREAMBLE)).await;
    let outcome = run(&mut h, delegate_with(None)).await;
    assert!(!outcome.is_error, "{}", outcome.content);
    let child = only_child(&h, h.ctx.agent.id);
    let request = crate::delegation_admission::ChildRequest {
        role: "worker".into(),
        name: None,
        objective: "a part of the part".into(),
        instructions: Some("Check one file.".into()),
        model: ModelRef::new("anthropic", "claude-sonnet-5-5"),
        fallbacks: Vec::new(),
        effort: Effort::Low,
        scope: None,
        leaf: true,
        host_context: None,
        reason: crate::delegation_admission::ChildReason::Omitted,
    };
    let mut spec = crate::delegation_admission::child_spec(&child, request);
    spec.start = false;
    let (grandchild, _) = h
        .runtime
        .create_agent(spec, Actor::user())
        .expect("create grandchild");
    let instructions = grandchild.config.instructions.as_deref().expect("set");
    assert_eq!(
        instructions.matches(PREAMBLE).count(),
        1,
        "the preamble once, not the child's copy too: {instructions}"
    );
    assert!(instructions.ends_with("Check one file."), "{instructions}");
    h.runtime.shutdown().await;
}

/// A host creating a child under the lead, with an explicit config.
fn host_child(h: &ComposeHarness, preamble: Option<&str>) -> Agent {
    let (child, _) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "stage".into(),
                parent: Some(h.ctx.agent.id),
                model: Some(ModelRef::new("anthropic", "claude-sonnet-5-5")),
                config: Some(AgentConfig {
                    effort: Some(Effort::Low),
                    child_preamble: preamble.map(str::to_owned),
                    ..Default::default()
                }),
                start: false,
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("host creates a child");
    assert_eq!(child.parent, Some(h.ctx.agent.id));
    child
}

#[tokio::test]
async fn a_host_created_child_inherits_the_preamble_unless_it_sets_its_own() {
    let (mut h, _dir) = lead_harness_with(with_preamble(PREAMBLE)).await;
    let inheriting = host_child(&h, None);
    assert_eq!(inheriting.config.child_preamble.as_deref(), Some(PREAMBLE));
    let own = host_child(&h, Some("Own context."));
    assert_eq!(own.config.child_preamble.as_deref(), Some("Own context."));
    h.ctx.agent = own.clone();
    let outcome = run(&mut h, delegate_with(Some("Fix the lint."))).await;
    assert!(!outcome.is_error, "{}", outcome.content);
    let grandchild = only_child(&h, own.id);
    let instructions = grandchild.config.instructions.as_deref().expect("set");
    assert!(instructions.contains("Own context."), "{instructions}");
    assert!(!instructions.contains(PREAMBLE), "{instructions}");
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn without_a_preamble_the_instructions_are_unchanged() {
    let (mut h, _dir) = lead_harness_with(AgentConfig::default()).await;
    let outcome = run(&mut h, delegate_with(Some("Fix the lint."))).await;
    assert!(!outcome.is_error, "{}", outcome.content);
    let child = only_child(&h, h.ctx.agent.id);
    assert_eq!(child.config.instructions.as_deref(), Some("Fix the lint."));
    assert_eq!(child.config.child_preamble, None);
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn an_oversize_or_blank_preamble_is_refused() {
    let (h, _dir) = lead_harness_with(AgentConfig::default()).await;
    let oversize = "x".repeat(MAX_CHILD_PREAMBLE_BYTES + 1);
    for (preamble, expected) in [
        (oversize.as_str(), "at most"),
        ("  \n", "child_preamble is empty"),
    ] {
        let refused = h.runtime.create_agent(
            CreateAgentSpec {
                role: "lead".into(),
                objective: Some("lead".into()),
                model: Some(ModelRef::new("anthropic", "claude-sonnet-5-5")),
                config: Some(with_preamble(preamble)),
                start: false,
                ..Default::default()
            },
            Actor::user(),
        );
        let error = refused.expect_err("refused").to_string();
        assert!(error.contains(expected), "{error}");
    }
    let at_bound = with_preamble(&"x".repeat(MAX_CHILD_PREAMBLE_BYTES));
    assert!(at_bound.validate_child_preamble().is_ok());
    h.runtime.shutdown().await;
}
