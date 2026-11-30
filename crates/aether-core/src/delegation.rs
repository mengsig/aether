//! Which children a task's agent may delegate to: model tiers and the
//! delegation policy a task can carry.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::model::{Effort, ModelRef};

/// A capability band within one provider, weakest first. The vocabulary is
/// shared with Archon's catalog tiers: keep the names stable. `strongest` is
/// the legacy name of `strong` and is still accepted when reading.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum ModelTier {
    Fast,
    Balanced,
    #[serde(alias = "strongest")]
    Strong,
    Frontier,
}

impl ModelTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Balanced => "balanced",
            Self::Strong => "strong",
            Self::Frontier => "frontier",
        }
    }
}

impl fmt::Display for ModelTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Longest `reason` a delegation may record.
pub const MAX_DELEGATION_REASON_BYTES: usize = 2048;

/// Most worker entries one policy may list.
pub const MAX_POLICY_WORKERS: usize = 32;

/// One allowed kind of child: an exact model or a whole tier, optionally
/// capped in effort. Exactly one of `model` and `tier` is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerChoice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<ModelTier>,
    /// Highest effort for a child on this entry; absent means `max_effort`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
}

/// The children a task's agent may create. Every field is optional; an empty
/// policy bounds nothing beyond the rules for a task without one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DelegationPolicy {
    /// Allowed workers. Empty permits any model, subject to `default_tier`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workers: Vec<WorkerChoice>,
    /// Suggested worker tier. With no `workers`, this sets the tier ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tier: Option<ModelTier>,
    /// Highest effort for any child the policy bounds (exempt roles are not).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_effort: Option<Effort>,
    /// Most direct children unfinished at once, exempt ones not counted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel: Option<u32>,
    /// Child roles exempt from worker model, effort, and parallel limits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exempt_roles: Vec<String>,
    /// Allowed models for exempt roles. An empty list permits any model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exempt_models: Vec<ModelRef>,
    /// Every child model must have a known vendor different from its parent's.
    /// This also applies to roles exempt from the worker limits.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_independent_vendor: bool,
}

/// A child as delegation sees it: its model, that model's tier when ranked,
/// and its effort.
#[derive(Debug, Clone, Copy)]
pub struct Candidate<'a> {
    pub role: &'a str,
    pub model: &'a ModelRef,
    pub tier: Option<ModelTier>,
    pub effort: Effort,
}

impl WorkerChoice {
    fn matches_model(&self, child: &Candidate<'_>) -> bool {
        match (&self.model, self.tier) {
            (Some(model), _) => model == child.model,
            (None, Some(tier)) => child.tier == Some(tier),
            (None, None) => false,
        }
    }
}

impl fmt::Display for WorkerChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.model, self.tier) {
            (Some(model), _) => write!(f, "{model}")?,
            (None, Some(tier)) => write!(f, "any {tier}-tier model")?,
            (None, None) => f.write_str("(invalid entry)")?,
        }
        if let Some(effort) = self.effort {
            write!(f, " at effort {effort} or lower")?;
        }
        Ok(())
    }
}

impl DelegationPolicy {
    /// Boundary validation for a policy a client sent.
    pub fn validate(&self) -> Result<(), String> {
        if self.workers.len() > MAX_POLICY_WORKERS {
            return Err(format!(
                "delegation policy lists {} workers; at most {MAX_POLICY_WORKERS}",
                self.workers.len()
            ));
        }
        for (index, worker) in self.workers.iter().enumerate() {
            if worker.model.is_some() == worker.tier.is_some() {
                return Err(format!(
                    "delegation policy workers[{index}] must name exactly one of `model` and `tier`"
                ));
            }
            if let Some(model) = &worker.model {
                check_model_ref(model, &format!("workers[{index}].model"))?;
            }
        }
        for (index, model) in self.exempt_models.iter().enumerate() {
            check_model_ref(model, &format!("exempt_models[{index}]"))?;
        }
        if self.exempt_roles.iter().any(|role| role.trim().is_empty()) {
            return Err("delegation policy exempt_roles has an empty role".into());
        }
        if self.max_parallel == Some(0) {
            return Err("delegation policy max_parallel must be at least 1".into());
        }
        Ok(())
    }

    /// Check model, tier, effort and slots. Admission checks vendor identity
    /// against the daemon's model registry.
    pub fn admits(&self, child: &Candidate<'_>, unfinished: usize) -> Result<(), String> {
        debug_assert!(self.validate().is_ok(), "a stored policy was validated");
        if self.exempts(child.role) {
            if self.exempt_models.is_empty() || self.exempt_models.contains(child.model) {
                return Ok(());
            }
            return Err(self.refusal(child, "the model for your role is outside"));
        }
        if let Some(refusal) = self
            .max_parallel
            .and_then(|limit| self.parallel_refusal(limit, unfinished))
        {
            return Err(refusal);
        }
        if let Some(max) = self.max_effort
            && child.effort > max
        {
            return Err(self.refusal(child, &format!("effort {} is above", child.effort)));
        }
        if self.workers.is_empty() {
            return self.admits_by_tier(child);
        }
        let matching: Vec<&WorkerChoice> = self
            .workers
            .iter()
            .filter(|worker| worker.matches_model(child))
            .collect();
        if matching.is_empty() {
            return Err(self.refusal(child, "the model is outside"));
        }
        let effort_fits = matching
            .iter()
            .any(|worker| worker.effort.is_none_or(|max| child.effort <= max));
        if !effort_fits {
            return Err(self.refusal(child, &format!("effort {} is above", child.effort)));
        }
        Ok(())
    }

    fn admits_by_tier(&self, child: &Candidate<'_>) -> Result<(), String> {
        debug_assert!(self.workers.is_empty());
        let Some(ceiling) = self.default_tier else {
            return Ok(());
        };
        match child.tier {
            Some(tier) if tier <= ceiling => Ok(()),
            Some(tier) => Err(self.refusal(child, &format!("tier {tier} is above"))),
            None => Err(self.refusal(child, "an unranked model is outside")),
        }
    }

    /// The refusal when `unfinished` bounded children already fill `limit`.
    pub fn parallel_refusal(&self, limit: u32, unfinished: usize) -> Option<String> {
        debug_assert_eq!(self.max_parallel, Some(limit), "the policy's own limit");
        (unfinished >= limit as usize).then(|| {
            format!(
                "your delegation policy allows at most {limit} unfinished children at once and {unfinished} are; wait for one to finish"
            )
        })
    }

    /// Whether children with `role` are outside what the policy bounds.
    pub fn exempts(&self, role: &str) -> bool {
        self.exempt_roles.iter().any(|exempt| exempt == role)
    }

    /// Whether the policy names `model` outright, for this child's role:
    /// an explicit choice that needs no `reason`.
    pub fn names_model(&self, role: &str, model: &ModelRef) -> bool {
        if self.exempts(role) {
            return self.exempt_models.contains(model);
        }
        self.workers
            .iter()
            .any(|worker| worker.model.as_ref() == Some(model))
    }

    fn refusal(&self, child: &Candidate<'_>, what: &str) -> String {
        assert!(!what.is_empty(), "a refusal says what failed");
        format!(
            "delegation refused: {} at effort {}: {what} your delegation policy. Allowed: {}",
            child.model,
            child.effort,
            self.describe()
        )
    }

    /// One line naming every allowed choice, for refusals and prompts.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.workers.is_empty() {
            match self.default_tier {
                Some(tier) => parts.push(format!("any model at tier {tier} or below")),
                None => parts.push("any model".to_owned()),
            }
        } else {
            let workers: Vec<String> = self.workers.iter().map(ToString::to_string).collect();
            parts.push(format!("workers {}", workers.join("; ")));
        }
        if let Some(tier) = self.default_tier {
            parts.push(format!("default tier {tier}"));
        }
        if let Some(effort) = self.max_effort {
            parts.push(format!("max effort {effort}"));
        }
        if let Some(limit) = self.max_parallel {
            parts.push(format!("at most {limit} unfinished at once"));
        }
        if !self.exempt_roles.is_empty() {
            parts.push(self.describe_exemptions());
        }
        if self.require_independent_vendor {
            parts.push("every child model must be from a different vendor than yours".into());
        }
        debug_assert!(!parts.is_empty());
        parts.join(", ")
    }

    fn describe_exemptions(&self) -> String {
        debug_assert!(!self.exempt_roles.is_empty());
        let roles = self.exempt_roles.join(", ");
        if self.exempt_models.is_empty() {
            return format!("roles {roles} exempt from worker limits, with any model");
        }
        let models: Vec<String> = self.exempt_models.iter().map(ToString::to_string).collect();
        format!(
            "roles {roles} exempt from worker limits, with models limited to {}",
            models.join(", ")
        )
    }
}

fn check_model_ref(model: &ModelRef, field: &str) -> Result<(), String> {
    if model.provider.trim().is_empty() || model.model.trim().is_empty() {
        return Err(format!(
            "delegation policy {field} needs a provider and a model"
        ));
    }
    Ok(())
}

/// A child on its parent's own frontier-tier model must say why: the lead's
/// model is a deliberate choice for a worker, never the default.
pub fn needs_reason(child: &Candidate<'_>, parent_model: &ModelRef) -> bool {
    child.model == parent_model && child.tier == Some(ModelTier::Frontier)
}

/// Trim and bound a caller's `reason`; an empty one counts as none.
pub fn normalize_reason(reason: Option<&str>) -> Result<Option<String>, String> {
    let Some(reason) = reason.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    if reason.len() > MAX_DELEGATION_REASON_BYTES {
        return Err(format!(
            "reason is {} bytes; at most {MAX_DELEGATION_REASON_BYTES}",
            reason.len()
        ));
    }
    Ok(Some(reason.to_owned()))
}

#[cfg(test)]
mod tests;
