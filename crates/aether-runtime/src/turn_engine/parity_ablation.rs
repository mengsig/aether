//! Opt-in switches for the parity bench (`evals/release_bench.py`): each
//! removes one thing Aether adds to a native CLI turn. Unset, nothing changes.

use aether_engine::EngineTurn;

/// Comma-separated names from [`Ablation::NAMES`], read from the daemon's environment.
pub(super) const ENV: &str = "AETHER_PARITY_ABLATE";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Ablation {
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
const ENGINE_SWITCHES: [&str; 4] = ["approval", "native_tools", "settings", "engine_env"];

impl Ablation {
    const NAMES: [&'static str; 4] = ["system_prompt", "envelope", "mcp", "compaction"];

    pub(super) fn from_env() -> Self {
        std::env::var(ENV).map_or_else(|_| Self::default(), |value| Self::parse(&value))
    }

    /// An unknown name fails an assertion: a misspelt switch must not run as the shipped arm.
    fn parse(value: &str) -> Self {
        let mut ablation = Self::default();
        let names = value
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty());
        for name in names {
            assert!(
                Self::NAMES.contains(&name) || ENGINE_SWITCHES.contains(&name),
                "{ENV}: unknown switch {name:?}, expected one of {:?} or {ENGINE_SWITCHES:?}",
                Self::NAMES
            );
            ablation.system_prompt |= name == "system_prompt";
            ablation.envelope |= name == "envelope";
            ablation.mcp |= name == "mcp";
            ablation.compaction |= name == "compaction";
        }
        ablation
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
    use super::Ablation;

    #[test]
    fn parses_every_switch_and_nothing_by_default() {
        assert_eq!(Ablation::parse(""), Ablation::default());
        assert_eq!(
            Ablation::parse("approval,native_tools,settings,engine_env"),
            Ablation::default()
        );
        let all = Ablation::parse("system_prompt, envelope,mcp,compaction,approval");
        assert!(all.system_prompt && all.envelope && all.compaction);
        assert!(Ablation::default().keeps_mcp(true, true));
        assert!(!all.keeps_mcp(true, true));
        assert!(all.keeps_mcp(false, true));
        assert!(all.keeps_mcp(true, false));
        assert!(all.keeps_runtime_status(false));
    }

    #[test]
    #[should_panic(expected = "unknown switch")]
    fn refuses_an_unknown_switch() {
        Ablation::parse("system-prompt");
    }
}
