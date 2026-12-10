//! Discover daemons on custom sockets from the same user's local process table.
//! A socket peer and its greeting must agree before it can be restarted.

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aether_client::{Client, LocalPeer};
use anyhow::{Context as _, ensure};
use futures::{StreamExt as _, stream};
use tokio::net::UnixStream;

use super::Version;
use super::processes::{self, Process};

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(PartialEq, Eq)]
pub(super) enum Manager {
    Managed(String),
    Unmanaged,
    Unknown,
}

impl Manager {
    fn label(&self) -> &str {
        match self {
            Self::Managed(name) => name,
            Self::Unmanaged => "unmanaged",
            Self::Unknown => "unknown",
        }
    }
}

pub(super) struct Running {
    pub pid: u32,
    pub socket: Option<PathBuf>,
    pub version: Option<String>,
    pub manager: Manager,
    pub issue: Option<String>,
    pub restart: Option<LocalPeer>,
}

impl Running {
    pub fn older_than(&self, release: Version) -> Option<bool> {
        let version = Version::parse(self.version.as_deref()?).ok()?;
        Some(version < release)
    }

    pub fn description(&self) -> String {
        let socket = self.socket.as_deref().map_or_else(
            || "unknown socket".to_owned(),
            |socket| format!("socket {}", socket.display()),
        );
        let version = self.version.as_deref().unwrap_or("unknown");
        format!(
            "aetherd pid {} · {socket} · version {version} · manager {}",
            self.pid,
            self.manager.label()
        )
    }

    pub fn json(&self) -> serde_json::Value {
        let manager = match &self.manager {
            Manager::Managed(name) => Some(name),
            Manager::Unmanaged | Manager::Unknown => None,
        };
        serde_json::json!({
            "pid": self.pid,
            "socket": self.socket.as_ref().map(|path| path.to_string_lossy()),
            "version": self.version,
            "manager": manager,
            "manager_known": self.manager != Manager::Unknown,
            "detail": self.issue,
        })
    }
}

pub(super) struct Inventory {
    pub daemons: Vec<Running>,
    pub selected_pid: Option<u32>,
    pub scan_warning: Option<String>,
}

#[derive(Clone, Copy)]
pub(super) struct Selection<'a> {
    pub socket: &'a Path,
    pub verified_pid: Option<u32>,
}

impl<'a> Selection<'a> {
    pub fn new(socket: &'a Path, client: Option<&Client>) -> Self {
        debug_assert!(!socket.as_os_str().is_empty());
        let verified_pid = client
            .and_then(Client::verified_local_peer)
            .filter(|(_, path)| *path == socket)
            .map(|(pid, _)| pid);
        debug_assert!(verified_pid.is_none_or(|pid| pid > 0));
        Self {
            socket,
            verified_pid,
        }
    }

    pub fn after_preview(self, inventory: &Inventory) -> Self {
        let Some(pid) = inventory.selected_pid else {
            return self;
        };
        if self.verified_pid.is_some() {
            return self;
        }
        let verified = inventory
            .daemons
            .iter()
            .find(|daemon| daemon.pid == pid && daemon.version.is_some());
        let Some(daemon) = verified else {
            return self;
        };
        debug_assert!(pid > 0);
        debug_assert!(
            daemon.socket.is_some(),
            "a verified greeting came over the daemon socket"
        );
        Self {
            verified_pid: Some(pid),
            ..self
        }
    }
}

pub(super) async fn discover(selected: &Path) -> Inventory {
    let processes = tokio::task::spawn_blocking(processes::scan)
        .await
        .context("the process scan task failed")
        .and_then(|result| result);
    let (processes, scan_warning) = match processes {
        Ok(processes) => (processes, None),
        Err(error) => (Vec::new(), Some(format!("{error:#}"))),
    };
    discover_processes(selected, processes, scan_warning).await
}

pub(super) async fn discover_processes(
    selected: &Path,
    mut processes: Vec<Process>,
    mut scan_warning: Option<String>,
) -> Inventory {
    debug_assert!(!selected.as_os_str().is_empty());
    let selected_pid = match tokio::time::timeout(PROBE_TIMEOUT, selected_peer(selected)).await {
        Ok(Ok(pid)) => pid,
        Ok(Err(error)) => {
            scan_warning
                .get_or_insert_with(|| format!("checking {}: {error:#}", selected.display()));
            None
        }
        Err(_) => {
            scan_warning.get_or_insert_with(|| format!("{} did not answer", selected.display()));
            None
        }
    };
    if let Some(pid) = selected_pid {
        debug_assert!(pid > 0);
        let absolute = std::path::absolute(selected);
        match absolute {
            Ok(socket) => include_selected(&mut processes, pid, socket),
            Err(error) => {
                scan_warning
                    .get_or_insert_with(|| format!("resolving {}: {error}", selected.display()));
            }
        }
    }
    let mut daemons: Vec<Running> = stream::iter(processes)
        .map(inspect)
        .buffer_unordered(8)
        .collect()
        .await;
    daemons.sort_by_key(|daemon| daemon.pid);
    debug_assert!(daemons.windows(2).all(|pair| pair[0].pid < pair[1].pid));
    Inventory {
        daemons,
        selected_pid,
        scan_warning,
    }
}

fn include_selected(processes: &mut Vec<Process>, pid: u32, socket: PathBuf) {
    assert!(socket.is_absolute());
    assert!(pid > 0);
    if let Some(process) = processes.iter_mut().find(|process| process.pid == pid) {
        if process
            .socket
            .as_ref()
            .is_some_and(|original| original == &socket || same_socket_node(original, &socket))
        {
            return;
        }
        // The peer answered here, but we could not verify its launch path.
        process.socket = Some(socket);
        process.launch = None;
    } else {
        processes.push(Process {
            pid,
            socket: Some(socket),
            manager: None,
            environment_read: false,
            launch: None,
        });
    }
}

fn same_socket_node(first: &Path, second: &Path) -> bool {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};

    let (Ok(first), Ok(second)) = (std::fs::metadata(first), std::fs::metadata(second)) else {
        return false;
    };
    first.file_type().is_socket()
        && second.file_type().is_socket()
        && first.dev() == second.dev()
        && first.ino() == second.ino()
}

async fn selected_peer(socket: &Path) -> io::Result<Option<u32>> {
    match UnixStream::connect(socket).await {
        Ok(stream) => LocalPeer::same_user_pid(&stream).map(Some),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

pub(super) async fn inspect(process: Process) -> Running {
    let Process {
        pid,
        socket,
        environment_read,
        manager,
        launch,
    } = process;
    let manager = match manager {
        Some(name) => Manager::Managed(name.to_string_lossy().into_owned()),
        None if environment_read => Manager::Unmanaged,
        None => Manager::Unknown,
    };
    let mut found = Running {
        pid,
        socket,
        version: None,
        manager,
        restart: None,
        issue: None,
    };
    let Some(socket) = &found.socket else {
        found.issue = Some("could not locate the daemon socket".into());
        return found;
    };
    match probe(socket, pid).await {
        Ok(client) => {
            let Some(welcome) = client.welcome() else {
                found.issue = Some("daemon did not send a welcome".into());
                return found;
            };
            found.version = Some(welcome.daemon_version.clone());
            if let Some(name) = welcome.managed_by.as_ref().filter(|name| !name.is_empty()) {
                found.manager = Manager::Managed(name.clone());
            }
            if found.manager == Manager::Unmanaged && launch.is_some() {
                found.restart = Some(client);
            }
        }
        Err(error) => found.issue = Some(format!("{error:#}")),
    }
    found
}

async fn probe(socket: &Path, pid: u32) -> anyhow::Result<LocalPeer> {
    let client = tokio::time::timeout(
        PROBE_TIMEOUT,
        LocalPeer::connect(socket, |stream| {
            if LocalPeer::same_user_pid(stream)? != pid {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "socket belongs to another process",
                ));
            }
            Ok(())
        }),
    )
    .await
    .context("daemon greeting timed out")??;
    let welcome = client.welcome().context("daemon did not send a welcome")?;
    ensure!(
        welcome.pid == pid,
        "daemon greeting PID did not match the socket peer"
    );
    ensure!(
        !welcome.daemon_version.is_empty(),
        "daemon greeted without a version"
    );
    Ok(client)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn the_selected_alias_preserves_the_socket_that_keys_the_daemon_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("real.sock");
        let alias = dir.path().join("alias.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
        std::os::unix::fs::symlink(&socket, &alias).expect("alias");
        let mut processes = vec![Process {
            pid: 42,
            socket: Some(socket.clone()),
            manager: None,
            environment_read: true,
            launch: None,
        }];
        assert!(same_socket_node(&socket, &alias));
        include_selected(&mut processes, 42, alias);
        assert_eq!(processes.len(), 1);
        assert_eq!(processes[0].socket.as_deref(), Some(socket.as_path()));
    }
}
