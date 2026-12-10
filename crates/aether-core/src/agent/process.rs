//! Which run of an agent a process belongs to. An agent woken after it
//! completed is a new run: what the completed run left running went to an
//! ancestor, or was stopped, and is never the new run's.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::id::AgentId;

/// Environment variable naming the agent a process runs for: set on every
/// engine and host shell command, and inherited by what they start.
pub const PROCESS_AGENT_ENV: &str = "AETHER_ENGINE_AGENT";

/// Environment variable naming the run of that agent, set beside
/// [`PROCESS_AGENT_ENV`] from the first wake after a completion on. A process
/// without it belongs to the agent's first run.
pub const PROCESS_GENERATION_ENV: &str = "AETHER_ENGINE_GENERATION";

/// Environment entry that keeps a process past its owner's end: set to `1`, no
/// agent-end, job-end or daemon-stop sweep signals the process or what inherits it.
pub const PROCESS_KEEP_ENV: &str = "AETHER_KEEP_PROCESS";

/// One run of an agent, as the owner of the processes it starts.
/// `generation` counts the completions the agent was woken past.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProcessOwner {
    pub agent: AgentId,
    pub generation: u32,
}

impl ProcessOwner {
    pub fn new(agent: AgentId, generation: u32) -> Self {
        Self { agent, generation }
    }

    /// The agent's first run, which is also every run of an agent never woken
    /// after completing.
    pub fn first(agent: AgentId) -> Self {
        Self::new(agent, 0)
    }

    /// The value of [`PROCESS_GENERATION_ENV`] for this run. `None` for the
    /// first run: its processes carry the agent's tag alone, and the variable
    /// must be removed so an inherited one does not name another run.
    pub fn generation_value(&self) -> Option<String> {
        (self.generation > 0).then(|| self.generation.to_string())
    }

    /// The run a process with this NUL-separated environment belongs to.
    /// `None` when it names no agent, or a generation that cannot be read:
    /// such a process is not proven to be any run's.
    pub fn from_environ(environ: &[u8]) -> Option<Self> {
        let value = |name: &str| {
            environ.split(|byte| *byte == 0).find_map(|entry| {
                entry
                    .strip_prefix(name.as_bytes())?
                    .strip_prefix(b"=".as_slice())
            })
        };
        let agent = std::str::from_utf8(value(PROCESS_AGENT_ENV)?)
            .ok()?
            .parse()
            .ok()?;
        let generation = match value(PROCESS_GENERATION_ENV) {
            Some(raw) => std::str::from_utf8(raw).ok()?.parse().ok()?,
            None => 0,
        };
        Some(Self { agent, generation })
    }
}

/// `agent` for the first run and `agent/generation` after it.
impl fmt::Display for ProcessOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.generation == 0 {
            return write!(f, "{}", self.agent);
        }
        write!(f, "{}/{}", self.agent, self.generation)
    }
}

/// Why text does not name a run of an agent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("`{0}` does not name a run of an agent")]
pub struct ProcessOwnerParseError(String);

impl FromStr for ProcessOwner {
    type Err = ProcessOwnerParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = || ProcessOwnerParseError(text.to_owned());
        let (agent, generation) = match text.split_once('/') {
            Some((agent, generation)) => (agent, generation.parse().map_err(|_| invalid())?),
            None => (text, 0),
        };
        // `agent/0` is not what `Display` writes: one run has one name.
        if generation == 0 && text.contains('/') {
            return Err(invalid());
        }
        let agent = agent.parse().map_err(|_| invalid())?;
        Ok(Self { agent, generation })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environ(entries: &[String]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for entry in entries {
            bytes.extend_from_slice(entry.as_bytes());
            bytes.push(0);
        }
        bytes
    }

    #[test]
    fn an_environment_names_the_run_it_was_started_for() {
        let agent = AgentId::new();
        let tag = format!("{PROCESS_AGENT_ENV}={agent}");
        assert_eq!(
            ProcessOwner::from_environ(&environ(&["PATH=/bin".into(), tag.clone()])),
            Some(ProcessOwner::first(agent))
        );
        let third = environ(&[tag.clone(), format!("{PROCESS_GENERATION_ENV}=2")]);
        assert_eq!(
            ProcessOwner::from_environ(&third),
            Some(ProcessOwner::new(agent, 2))
        );
        assert_eq!(ProcessOwner::from_environ(&environ(&[])), None);
        // A generation alone, or one that is no number, proves no owner.
        let orphan = environ(&[format!("{PROCESS_GENERATION_ENV}=2")]);
        assert_eq!(ProcessOwner::from_environ(&orphan), None);
        let garbled = environ(&[tag, format!("{PROCESS_GENERATION_ENV}=two")]);
        assert_eq!(ProcessOwner::from_environ(&garbled), None);
    }

    #[test]
    fn a_longer_variable_name_is_not_the_tag() {
        let agent = AgentId::new();
        let lookalike = environ(&[format!("{PROCESS_AGENT_ENV}_OLD={agent}")]);
        assert_eq!(ProcessOwner::from_environ(&lookalike), None);
    }

    #[test]
    fn a_run_reads_back_from_its_name() {
        let agent = AgentId::new();
        for owner in [ProcessOwner::first(agent), ProcessOwner::new(agent, 7)] {
            assert_eq!(owner.to_string().parse(), Ok(owner));
        }
        assert_eq!(ProcessOwner::first(agent).generation_value(), None);
        assert_eq!(
            ProcessOwner::new(agent, 7).generation_value().as_deref(),
            Some("7")
        );
        for invalid in [format!("{agent}/0"), format!("{agent}/x"), "nobody".into()] {
            assert!(invalid.parse::<ProcessOwner>().is_err(), "{invalid}");
        }
    }
}
