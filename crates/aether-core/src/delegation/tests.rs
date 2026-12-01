use super::*;

fn model(text: &str) -> ModelRef {
    ModelRef::parse(text).expect("provider/model")
}

fn candidate(model: &ModelRef, tier: Option<ModelTier>, effort: Effort) -> Candidate<'_> {
    Candidate {
        role: "worker",
        model,
        tier,
        effort,
    }
}

fn adaptive() -> DelegationPolicy {
    DelegationPolicy {
        workers: vec![
            WorkerChoice {
                model: None,
                tier: Some(ModelTier::Balanced),
                effort: Some(Effort::Medium),
            },
            WorkerChoice {
                model: Some(model("codex/gpt-6.1-terra")),
                tier: None,
                effort: Some(Effort::High),
            },
        ],
        default_tier: Some(ModelTier::Balanced),
        max_effort: Some(Effort::High),
        max_parallel: Some(2),
        exempt_roles: Vec::new(),
        exempt_models: Vec::new(),
        require_independent_vendor: false,
    }
}

#[test]
fn a_listed_tier_or_model_within_its_effort_is_admitted() {
    let policy = adaptive();
    let sonnet = model("claude-code/sonnet");
    let terra = model("codex/gpt-6.1-terra");
    let balanced = candidate(&sonnet, Some(ModelTier::Balanced), Effort::Medium);
    assert_eq!(policy.admits(&balanced, 0), Ok(()));
    let named = candidate(&terra, Some(ModelTier::Strong), Effort::High);
    assert_eq!(policy.admits(&named, 1), Ok(()));
}

#[test]
fn a_child_outside_the_policy_is_refused_with_the_allowed_choices() {
    let policy = adaptive();
    let fable = model("claude-code/claude-fable-5-2");
    let clone = candidate(&fable, Some(ModelTier::Frontier), Effort::Medium);
    let err = policy.admits(&clone, 0).unwrap_err();
    assert!(err.contains("model is outside"), "{err}");
    assert!(
        err.contains("any balanced-tier model at effort medium or lower"),
        "{err}"
    );
    assert!(
        err.contains("codex/gpt-6.1-terra at effort high or lower"),
        "{err}"
    );
    let sonnet = model("claude-code/sonnet");
    let too_hard = candidate(&sonnet, Some(ModelTier::Balanced), Effort::High);
    let err = policy.admits(&too_hard, 0).unwrap_err();
    assert!(err.contains("effort high is above"), "{err}");
    let above_max = candidate(&sonnet, Some(ModelTier::Balanced), Effort::Max);
    assert!(policy.admits(&above_max, 0).is_err());
}

#[test]
fn max_parallel_counts_unfinished_children() {
    let policy = adaptive();
    let sonnet = model("claude-code/sonnet");
    let child = candidate(&sonnet, Some(ModelTier::Balanced), Effort::Low);
    let err = policy.admits(&child, 2).unwrap_err();
    assert!(err.contains("at most 2 unfinished"), "{err}");
    assert_eq!(policy.admits(&child, 1), Ok(()));
}

#[test]
fn an_empty_worker_list_enforces_an_explicit_default_tier() {
    let sonnet = model("claude-code/sonnet");
    let opus = model("claude-code/opus");
    let tiered = DelegationPolicy {
        default_tier: Some(ModelTier::Balanced),
        ..DelegationPolicy::default()
    };
    let strong = candidate(&opus, Some(ModelTier::Strong), Effort::Low);
    assert!(tiered.admits(&strong, 0).is_err());
    let unranked = candidate(&opus, None, Effort::Low);
    assert!(tiered.admits(&unranked, 0).is_err());
    let balanced = candidate(&sonnet, Some(ModelTier::Balanced), Effort::Low);
    assert_eq!(tiered.admits(&balanced, 0), Ok(()));
}

#[test]
fn a_policy_without_a_tier_ceiling_still_bounds_effort() {
    let policy = DelegationPolicy {
        max_effort: Some(Effort::Medium),
        ..DelegationPolicy::default()
    };
    let opus = model("claude-code/opus");
    for tier in [Some(ModelTier::Strong), Some(ModelTier::Frontier), None] {
        let child = candidate(&opus, tier, Effort::Medium);
        assert_eq!(policy.admits(&child, 0), Ok(()));
    }
    let expensive = candidate(&opus, Some(ModelTier::Frontier), Effort::High);
    let err = policy.admits(&expensive, 0).unwrap_err();
    assert!(err.contains("effort high is above"), "{err}");
    assert_eq!(policy.describe(), "any model, max effort medium");
}

#[test]
fn only_the_parents_own_frontier_model_needs_a_reason() {
    let fable = model("claude-code/claude-fable-5-2");
    let opus = model("claude-code/opus");
    assert!(needs_reason(
        &candidate(&fable, Some(ModelTier::Frontier), Effort::Low),
        &fable
    ));
    assert!(!needs_reason(
        &candidate(&opus, Some(ModelTier::Frontier), Effort::Low),
        &fable
    ));
    assert!(!needs_reason(
        &candidate(&fable, Some(ModelTier::Strong), Effort::Low),
        &fable
    ));
    assert_eq!(normalize_reason(Some("  ")), Ok(None));
    assert_eq!(normalize_reason(Some(" why ")), Ok(Some("why".into())));
    let long = "x".repeat(MAX_DELEGATION_REASON_BYTES + 1);
    assert!(normalize_reason(Some(&long)).is_err());
}

#[test]
fn validation_rejects_ambiguous_entries_and_a_zero_limit() {
    let both = DelegationPolicy {
        workers: vec![WorkerChoice {
            model: Some(model("a/b")),
            tier: Some(ModelTier::Fast),
            effort: None,
        }],
        ..DelegationPolicy::default()
    };
    assert!(both.validate().unwrap_err().contains("exactly one"));
    let zero = DelegationPolicy {
        max_parallel: Some(0),
        ..DelegationPolicy::default()
    };
    assert!(zero.validate().is_err());
    assert_eq!(adaptive().validate(), Ok(()));
}

#[test]
fn the_wire_shape_round_trips_and_refuses_unknown_fields() {
    let wire = serde_json::json!({
        "workers": [
            {"tier": "balanced", "effort": "medium"},
            {"model": {"provider": "codex", "model": "gpt-6.1-terra"}, "effort": "high"}
        ],
        "default_tier": "balanced",
        "max_effort": "high",
        "max_parallel": 2
    });
    let policy: DelegationPolicy = serde_json::from_value(wire.clone()).expect("decode");
    assert_eq!(policy, adaptive());
    assert_eq!(serde_json::to_value(&policy).expect("encode"), wire);
    let unknown = serde_json::json!({"workers": [], "max_children": 3});
    assert!(serde_json::from_value::<DelegationPolicy>(unknown).is_err());
}

#[test]
fn an_exempt_role_uses_its_own_model_list() {
    let mut policy = adaptive();
    policy.exempt_roles = vec!["reviewer".into()];
    policy.exempt_models = vec![model("codex/gpt-6.2-astra")];
    let sonnet = model("claude-code/sonnet");
    let mut reviewer = candidate(&sonnet, Some(ModelTier::Balanced), Effort::XHigh);
    reviewer.role = "reviewer";
    let err = policy.admits(&reviewer, 0).unwrap_err();
    assert!(err.contains("the model for your role is outside"), "{err}");
    let astra = model("codex/gpt-6.2-astra");
    let mut planned = candidate(&astra, Some(ModelTier::Frontier), Effort::XHigh);
    planned.role = "reviewer";
    assert_eq!(policy.admits(&planned, 0), Ok(()));
    assert!(policy.names_model("reviewer", &astra));
    assert!(!policy.names_model("worker", &astra));
    let worker = candidate(&astra, Some(ModelTier::Frontier), Effort::Low);
    assert!(policy.admits(&worker, 0).is_err());
}

#[test]
fn archons_wire_shape_with_exemptions_decodes() {
    let wire = serde_json::json!({
        "workers": [{"tier": "balanced", "effort": "medium"}],
        "default_tier": "balanced",
        "max_effort": "x_high",
        "max_parallel": 2,
        "exempt_roles": ["reviewer"],
        "exempt_models": [{"provider": "codex", "model": "gpt-6.1-terra"}]
    });
    let policy: DelegationPolicy = serde_json::from_value(wire.clone()).expect("decode");
    assert_eq!(policy.max_effort, Some(Effort::XHigh));
    assert!(policy.exempts("reviewer"));
    assert_eq!(policy.validate(), Ok(()));
    assert_eq!(serde_json::to_value(&policy).expect("encode"), wire);
}

#[test]
fn an_exempt_model_must_be_well_formed() {
    let mut policy = adaptive();
    policy.exempt_roles = vec!["reviewer".into()];
    policy.exempt_models = vec![ModelRef::new("codex", " ")];
    let err = policy.validate().unwrap_err();
    assert!(err.contains("exempt_models[0]"), "{err}");
    policy.exempt_models = vec![ModelRef::new("", "gpt-6.1-terra")];
    assert!(policy.validate().is_err());
}

#[test]
fn the_description_names_exempt_roles_and_their_allowed_models() {
    let mut policy = adaptive();
    policy.exempt_roles = vec!["reviewer".into()];
    let plain = policy.describe();
    assert!(
        plain.contains("roles reviewer exempt from worker limits, with any model"),
        "{plain}"
    );
    policy.exempt_models = vec![model("codex/gpt-6.2-astra")];
    let named = policy.describe();
    assert!(
        named.contains("with models limited to codex/gpt-6.2-astra"),
        "{named}"
    );
    let sonnet = model("claude-code/sonnet");
    let refused = policy
        .admits(&candidate(&sonnet, Some(ModelTier::Fast), Effort::Low), 2)
        .unwrap_err();
    assert!(refused.contains("at most 2 unfinished"), "{refused}");
    let outside = model("claude-code/opus");
    let refused = policy
        .admits(
            &candidate(&outside, Some(ModelTier::Strong), Effort::Low),
            0,
        )
        .unwrap_err();
    assert!(
        refused.contains("with models limited to codex/gpt-6.2-astra"),
        "{refused}"
    );
}

#[test]
fn an_exempt_role_with_no_model_list_ignores_worker_limits() {
    let mut policy = adaptive();
    policy.exempt_roles = vec!["reviewer".into()];
    let opus = model("claude-code/opus");
    let mut reviewer = candidate(&opus, Some(ModelTier::Frontier), Effort::Max);
    reviewer.role = "reviewer";
    assert_eq!(policy.admits(&reviewer, 9), Ok(()));
    let worker = Candidate {
        role: "worker",
        ..reviewer
    };
    assert!(policy.admits(&worker, 0).is_err());
}
