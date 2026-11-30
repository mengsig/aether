//! What a client tells the person when the daemon it reached is supervised by
//! a launcher: the restart that launcher owns, never a bare `aether stop`.

use std::path::Path;

use crate::{Client, ClientError, Result};

const MARK: &str = "This daemon is managed by `";

/// A launcher name that is safe to echo into a command line.
pub(crate) fn is_plain(manager: &str) -> bool {
    !manager.is_empty()
        && manager.len() <= 32
        && manager
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// How to restart a daemon its launcher `manager` (`Welcome.managed_by`)
/// supervises. Only `archon` has a known restart command; any other or
/// malformed name gets guidance that names no command to run.
pub fn manager_restart_hint(manager: &str) -> String {
    if manager == "archon" {
        return "run `archon daemon restart`".into();
    }
    if is_plain(manager) {
        return format!("restart it through `{manager}`, which manages it");
    }
    "restart it through the launcher that manages it".into()
}

/// The sentence appended to a mismatch message for a managed daemon.
pub(crate) fn managed_sentence(manager: &str) -> String {
    if !is_plain(manager) {
        return "Restart it through the launcher that manages it".into();
    }
    format!("{MARK}{manager}`: {}", manager_restart_hint(manager))
}

/// Name the socket a refused connection was made to.
pub(crate) fn name_socket<T>(path: &Path, result: Result<T>) -> Result<T> {
    match result {
        Err(ClientError::Incompatible(why)) => Err(ClientError::Incompatible(format!(
            "the daemon on {} refused this client: {why}",
            path.display()
        ))),
        other => other,
    }
}

impl ClientError {
    /// The launcher a mismatch message named, if the daemon disclosed one.
    pub fn managed_by(&self) -> Option<&str> {
        let ClientError::Incompatible(why) = self else {
            return None;
        };
        let (_, rest) = why.rsplit_once(MARK)?;
        let (name, advice) = rest.split_once("`: ")?;
        (is_plain(name) && advice == manager_restart_hint(name)).then_some(name)
    }
}

impl Client {
    pub(crate) fn with_socket(mut self, path: &Path) -> Self {
        self.socket = Some(path.to_path_buf());
        self
    }

    /// The daemon's place and what to do about a mismatch with it. A daemon
    /// that disclosed no launcher gets a stop scoped to its own socket only.
    pub(crate) fn mismatch_advice(&self) -> (String, String) {
        let place = match &self.socket {
            Some(path) => format!("the daemon on {}", path.display()),
            None => "the daemon".into(),
        };
        let manager = self.welcome.as_ref().and_then(|w| w.managed_by.as_deref());
        let advice = match (manager, &self.socket) {
            (Some(manager), _) => managed_sentence(manager),
            (None, Some(path)) => format!(
                "If a launcher manages it, restart it there; otherwise run `{} stop`, then \
                 start it again",
                aether_protocol::command_hint::command_hint(path, true)
            ),
            (None, None) => "Restart it through whatever launched it".into(),
        };
        (place, advice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archon_gets_its_exact_restart_and_others_get_no_command() {
        assert_eq!(
            manager_restart_hint("archon"),
            "run `archon daemon restart`"
        );
        assert!(!manager_restart_hint("systemd").contains("aether stop"));
        assert_eq!(
            manager_restart_hint("bad name`; rm"),
            "restart it through the launcher that manages it"
        );
    }

    #[test]
    fn a_mismatch_message_round_trips_only_a_plain_manager() {
        let named = ClientError::Incompatible(managed_sentence("archon"));
        assert_eq!(named.managed_by(), Some("archon"));
        let hostile = ClientError::Incompatible(managed_sentence("a`b"));
        assert_eq!(hostile.managed_by(), None);
        let name = managed_sentence("unknown");
        assert_eq!(
            ClientError::Incompatible(name).managed_by(),
            Some("unknown")
        );
        let socket_refusal = format!("/tmp/{}: protocol refused", managed_sentence("archon"));
        assert_eq!(ClientError::Incompatible(socket_refusal).managed_by(), None);
        assert_eq!(ClientError::Disconnected.managed_by(), None);
    }
}
