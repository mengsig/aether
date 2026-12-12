//! Opt-in switches for the parity bench (`evals/release_bench.py`): each
//! changes one part of a native CLI turn. Unset, nothing changes.

use aether_engine::EngineTurn;

use crate::{Result, RuntimeError};

/// Comma-separated names from [`Ablation::NAMES`], read from the daemon's environment.
const ENV: &str = "AETHER_PARITY_ABLATE";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ablation {
    /// No appended system prompt (`--append-system-prompt`, `developerInstructions`).
    system_prompt: bool,
    /// Omit informational runtime status on the synthesized task turn.
    envelope: bool,
    /// No Aether MCP server, so no Aether tools.
    mcp: bool,
    /// The engine's own auto-compaction threshold instead of Aether's.
    compaction: bool,
}

/// Adapter switches. `native_tools` is accepted for existing bench arms and keeps the deny list.
const ENGINE_SWITCHES: [&str; 6] = [
    "approval",
    "native_tools",
    "settings",
    "engine_env",
    "vendor_prompt",
    "bash_only",
];

impl Ablation {
    const NAMES: [&'static str; 4] = ["system_prompt", "envelope", "mcp", "compaction"];

    pub(crate) fn from_env() -> Result<Self> {
        match std::env::var(ENV) {
            Ok(value) => Self::parse(&value),
            Err(std::env::VarError::NotPresent) => Ok(Self::default()),
            Err(std::env::VarError::NotUnicode(_)) => {
                Err(RuntimeError::Invalid(format!("{ENV} must be valid UTF-8")))
            }
        }
    }

    fn parse(value: &str) -> Result<Self> {
        let mut ablation = Self::default();
        let names = value
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty());
        for name in names {
            if !Self::NAMES.contains(&name) && !ENGINE_SWITCHES.contains(&name) {
                return Err(RuntimeError::Invalid(format!(
                    "{ENV}: unknown switch {name:?}, expected one of {:?} or {ENGINE_SWITCHES:?}",
                    Self::NAMES
                )));
            }
            ablation.system_prompt |= name == "system_prompt";
            ablation.envelope |= name == "envelope";
            ablation.mcp |= name == "mcp";
            ablation.compaction |= name == "compaction";
        }
        Ok(ablation)
    }

    pub(super) fn keeps_runtime_status(&self, synthesized_task_message: bool) -> bool {
        !(self.envelope && synthesized_task_message)
    }

    pub(super) fn keeps_mcp(&self, network_access: bool, bypass_permissions: bool) -> bool {
        !self.mcp || !network_access || !bypass_permissions
    }

    pub(super) fn apply(&self, turn: &mut EngineTurn) {
        if self.system_prompt {
            turn.system_prompt.clear();
        }
        if self.compaction {
            turn.auto_compact_tokens = None;
        }
        debug_assert!(!self.system_prompt || turn.system_prompt.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::{Ablation, RuntimeError};

    #[test]
    fn parses_every_switch_and_nothing_by_default() {
        assert_eq!(Ablation::parse("").unwrap(), Ablation::default());
        assert_eq!(
            Ablation::parse("approval,native_tools,settings,engine_env,vendor_prompt,bash_only")
                .unwrap(),
            Ablation::default()
        );
        let all = Ablation::parse("system_prompt, envelope,mcp,compaction,approval").unwrap();
        assert!(all.system_prompt && all.envelope && all.compaction);
        assert!(Ablation::default().keeps_mcp(true, true));
        assert!(!all.keeps_mcp(true, true));
        assert!(all.keeps_mcp(false, true));
        assert!(all.keeps_mcp(true, false));
        assert!(all.keeps_runtime_status(false));
    }

    #[test]
    fn refuses_an_unknown_switch() {
        let error = Ablation::parse("mcp,system-prompt").unwrap_err();
        assert!(matches!(&error, RuntimeError::Invalid(_)));
        let message = error.to_string();
        assert!(message.contains("AETHER_PARITY_ABLATE: unknown switch \"system-prompt\""));
        assert!(message.contains("\"system_prompt\""));
    }
}
