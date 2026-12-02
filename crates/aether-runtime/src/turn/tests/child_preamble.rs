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

/// The assignment block `agent`'s prompt opens with, as its turns render it.
fn rendered(h: &ComposeHarness, agent: &Agent) -> String {
    let stored = h
        .runtime
        .store
        .agent(agent.id)
        .expect("read")
        .expect("stored");
    let parent = stored
        .parent
        .map(|p| h.runtime.store.agent(p).expect("read").expect("parent"));
    let task = stored
        .current_task
        .map(|t| h.runtime.store.task(t).expect("read").expect("task"));
    aether_context::render::role_task(&stored, task.as_ref(), parent.as_ref())
}

/// What `delegate` asks for: a leaf worker with `instructions`.
fn child_request(instructions: &str) -> crate::delegation_admission::ChildRequest {
    crate::delegation_admission::ChildRequest {
        role: "worker".into(),
        name: None,
        objective: "a part of the part".into(),
        instructions: Some(instructions.into()),
        model: ModelRef::new("anthropic", "claude-sonnet-5-5"),
        fallbacks: Vec::new(),
        effort: Effort::Low,
        scope: None,
        leaf: true,
        host_context: None,
        reason: crate::delegation_admission::ChildReason::Omitted,
    }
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
    assert_eq!(child.config.instructions.as_deref(), Some("Fix the lint."));
    assert_eq!(child.config.inherited_preamble.as_deref(), Some(PREAMBLE));
    assert_eq!(child.config.child_preamble.as_deref(), Some(PREAMBLE));
    let prompt = rendered(&h, &child);
    let preamble_at = prompt.find(PREAMBLE).expect("the preamble is there");
    let own_at = prompt.find("Fix the lint.").expect("its own are there");
    assert!(preamble_at < own_at, "{prompt}");
    assert!(
        prompt.contains("--- End of preamble ---"),
        "the preamble is delimited: {prompt}"
    );
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn a_grandchild_inherits_the_preamble() {
    let (mut h, _dir) = lead_harness_with(with_preamble(PREAMBLE)).await;
    let outcome = run(&mut h, delegate_with(None)).await;
    assert!(!outcome.is_error, "{}", outcome.content);
    let child = only_child(&h, h.ctx.agent.id);
    let mut spec =
        crate::delegation_admission::child_spec(&child, child_request("Check one file."));
    spec.start = false;
    let (grandchild, _) = h
        .runtime
        .create_agent(spec, Actor::user())
        .expect("create grandchild");
    assert_eq!(
        grandchild.config.instructions.as_deref(),
        Some("Check one file.")
    );
    let prompt = rendered(&h, &grandchild);
    assert_eq!(
        prompt.matches(PREAMBLE).count(),
        1,
        "the preamble once, not the child's copy too: {prompt}"
    );
    assert!(prompt.contains("Check one file."), "{prompt}");
    h.runtime.shutdown().await;
}

/// A child delegated but not yet dispatched has its instructions replaced:
/// its first prompt still opens with the preamble, then the new instructions.
#[tokio::test]
async fn updating_a_queued_childs_instructions_keeps_its_preamble() {
    let (h, _dir) = lead_harness_with(with_preamble(PREAMBLE)).await;
    let mut spec =
        crate::delegation_admission::child_spec(&h.ctx.agent, child_request("Old plan."));
    spec.start = false;
    let (queued, _) = h
        .runtime
        .create_agent(spec, Actor::user())
        .expect("create child");
    assert_eq!(
        queued.status.kind(),
        AgentStatusKind::Created,
        "never dispatched"
    );
    let update = crate::AgentUpdate {
        instructions: Some("New plan.".into()),
        ..Default::default()
    };
    let updated = h
        .runtime
        .update_agent(queued.id, update, Actor::user())
        .expect("update instructions");
    assert_eq!(updated.config.instructions.as_deref(), Some("New plan."));
    assert_eq!(updated.config.inherited_preamble.as_deref(), Some(PREAMBLE));
    let prompt = rendered(&h, &queued);
    let preamble_at = prompt
        .find(PREAMBLE)
        .unwrap_or_else(|| panic!("the preamble survives the update: {prompt}"));
    let own_at = prompt
        .find("New plan.")
        .expect("the new instructions are there");
    assert!(preamble_at < own_at, "{prompt}");
    assert!(!prompt.contains("Old plan."), "{prompt}");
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
    let prompt = rendered(&h, &grandchild);
    assert!(prompt.contains("Own context."), "{prompt}");
    assert!(!prompt.contains(PREAMBLE), "{prompt}");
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
    assert_eq!(child.config.inherited_preamble, None);
    let prompt = rendered(&h, &child);
    assert!(
        prompt.contains("(not the operator):\nFix the lint.\n"),
        "{prompt}"
    );
    assert!(!prompt.contains("--- End of preamble ---"), "{prompt}");
    h.runtime.shutdown().await;
}

/// A lead created by a client with `config`.
fn create_lead(h: &ComposeHarness, config: AgentConfig) -> crate::Result<Agent> {
    let created = h.runtime.create_agent(
        CreateAgentSpec {
            role: "lead".into(),
            objective: Some("lead".into()),
            model: Some(ModelRef::new("anthropic", "claude-sonnet-5-5")),
            config: Some(config),
            start: false,
            ..Default::default()
        },
        Actor::user(),
    );
    created.map(|(agent, _)| agent)
}

#[tokio::test]
async fn an_oversize_or_blank_preamble_is_refused() {
    let (h, _dir) = lead_harness_with(AgentConfig::default()).await;
    let oversize = "x".repeat(MAX_CHILD_PREAMBLE_BYTES + 1);
    for (preamble, expected) in [(oversize.as_str(), "at most"), ("  \n", "is empty")] {
        let child_side = with_preamble(preamble);
        let inherited_side = AgentConfig {
            inherited_preamble: Some(preamble.into()),
            ..Default::default()
        };
        for (field, config) in [
            ("child_preamble", child_side),
            ("inherited_preamble", inherited_side),
        ] {
            let error = create_lead(&h, config).expect_err("refused").to_string();
            assert!(error.contains(expected), "{error}");
            assert!(error.contains(field), "{error}");
        }
    }
    h.runtime.shutdown().await;
}

/// A preamble of exactly the bound is accepted at create_agent and reaches
/// the delegated child's prompt whole.
#[tokio::test]
async fn a_preamble_at_the_bound_reaches_the_child_whole() {
    let at_bound = format!("{}!", "x".repeat(MAX_CHILD_PREAMBLE_BYTES - 1));
    assert_eq!(at_bound.len(), MAX_CHILD_PREAMBLE_BYTES);
    let (mut h, _dir) = lead_harness_with(with_preamble(&at_bound)).await;
    assert_eq!(
        h.ctx.agent.config.child_preamble.as_deref(),
        Some(at_bound.as_str())
    );
    let outcome = run(&mut h, delegate_with(Some("Fix the lint."))).await;
    assert!(!outcome.is_error, "{}", outcome.content);
    let child = only_child(&h, h.ctx.agent.id);
    let prompt = rendered(&h, &child);
    assert_eq!(prompt.matches(at_bound.as_str()).count(), 1);
    assert!(
        prompt.contains(&format!(
            "{at_bound}\n--- End of preamble ---\n\nFix the lint."
        )),
        "the whole preamble, then the instructions"
    );
    h.runtime.shutdown().await;
}
