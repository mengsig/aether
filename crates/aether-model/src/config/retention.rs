use std::num::NonZeroU16;

use serde::{Deserialize, Serialize};

/// Completed-run history only; live and externally referenced state is protected.
/// The retention executor must recheck eligibility in its write transaction.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionSection {
    pub completed_run_days: NonZeroU16,
    /// Days a finished agent can be woken or reopened in its own session.
    /// Its run's history is kept this much longer, so a cold start past the
    /// window still has it; 0 always resumes cold.
    pub resume_window_days: u16,
}

impl Default for RetentionSection {
    fn default() -> Self {
        Self {
            completed_run_days: const { NonZeroU16::new(7).unwrap() },
            resume_window_days: 30,
        }
    }
}

impl RetentionSection {
    /// Days finished-run history is kept: `configured` (0 keeps it forever)
    /// past the resume window, so a wake past the window rebuilds from it.
    pub fn history_days(&self, configured: u16) -> u16 {
        if configured == 0 {
            return 0;
        }
        configured.saturating_add(self.resume_window_days)
    }

    /// Days an engine session is kept: `configured` (0 never deletes), never
    /// less than the resume window, inside which a wake resumes it.
    pub fn session_days(&self, configured: u16) -> u16 {
        if configured == 0 {
            return 0;
        }
        configured.max(self.resume_window_days)
    }
}

#[cfg(test)]
mod tests {
    use crate::config::AetherConfig;

    #[test]
    fn history_retention_defaults_to_seven_days() {
        let config: AetherConfig = toml::from_str("").unwrap();
        assert_eq!(config.retention.completed_run_days.get(), 7);
    }

    #[test]
    fn history_retention_accepts_ten_days() {
        let config: AetherConfig = toml::from_str("[retention]\ncompleted_run_days = 10").unwrap();
        assert_eq!(config.retention.completed_run_days.get(), 10);
    }

    #[test]
    fn generated_template_documents_a_working_retention_override() {
        let template = super::super::CONFIG_TEMPLATE;
        let defaults: AetherConfig = toml::from_str(template).unwrap();
        assert_eq!(defaults.retention.completed_run_days.get(), 7);
        assert!(template.contains("# [retention]"));
        assert!(template.contains("# completed_run_days = 7"));
        let configured = template
            .replace("# [retention]", "[retention]")
            .replace("# completed_run_days = 7", "completed_run_days = 10");
        let config: AetherConfig = toml::from_str(&configured).unwrap();
        assert_eq!(config.retention.completed_run_days.get(), 10);
    }

    #[test]
    fn the_resume_window_defaults_to_thirty_days_and_lengthens_history() {
        let config: AetherConfig = toml::from_str("").unwrap();
        assert_eq!(config.retention.resume_window_days, 30);
        assert_eq!(config.retention.history_days(7), 37);
        assert_eq!(config.retention.history_days(u16::MAX), u16::MAX);
        assert_eq!(config.retention.history_days(0), 0, "0 still keeps forever");
        assert_eq!(config.retention.session_days(14), 30);
        assert_eq!(config.retention.session_days(45), 45);
        assert_eq!(config.retention.session_days(0), 0, "0 never deletes");
        let config: AetherConfig = toml::from_str("[retention]\nresume_window_days = 0").unwrap();
        assert_eq!(config.retention.history_days(7), 7);
        assert_eq!(config.retention.session_days(14), 14);
        assert!(toml::from_str::<AetherConfig>("[retention]\nresume_window_days = -1").is_err());
    }

    #[test]
    fn invalid_retention_is_not_silently_coerced() {
        for value in ["0", "-1", "1.5", "65536", "\"7\""] {
            assert!(
                toml::from_str::<AetherConfig>(&format!(
                    "[retention]\ncompleted_run_days = {value}"
                ))
                .is_err(),
                "{value}"
            );
        }
        assert!(toml::from_str::<AetherConfig>("[retention]\ncompleted_runs_days = 10").is_err());
    }
}
