//! Offer a clean restart for each old daemon after installing the release.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aether_client::StartingDaemon;
use anyhow::{Context as _, ensure};
use serde_json::{Value, json};

use super::super::{lifecycle, sane};
use super::Version;
use super::inventory::{self, Manager, Running, Selection};
use super::processes;
use lifecycle::UpdateStopState;

const STOP_LIMIT: Duration = Duration::from_secs(60);
const DAEMON_HELP_LIMIT: Duration = Duration::from_secs(5);

pub(crate) async fn list(socket: &Path, json: bool) -> anyhow::Result<()> {
    let inventory = inventory::discover(socket).await;
    if json {
        let daemons: Vec<_> = inventory.daemons.iter().map(Running::json).collect();
        let report = json!({"daemons": daemons, "discovery_warning": inventory.scan_warning});
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    report_warning(inventory.scan_warning.as_deref());
    if inventory.daemons.is_empty() && inventory.scan_warning.is_none() {
        println!("No local aetherd processes found.");
    }
    for daemon in inventory.daemons {
        println!("{}", sane(&daemon.description()));
        if let Some(detail) = daemon.issue {
            println!("  {}", sane(&detail));
        }
    }
    Ok(())
}

pub(super) async fn preview(selection: Selection<'_>, release: Version) -> Selection<'_> {
    let inventory = inventory::discover(selection.socket).await;
    let selection = selection.after_preview(&inventory);
    report_warning(inventory.scan_warning.as_deref());
    for daemon in inventory.daemons {
        if daemon.older_than(release) != Some(false) {
            eprintln!("{}", sane(&daemon.description()));
            if let Some(hint) = handoff(&daemon, release) {
                if let Manager::Managed(_) = daemon.manager {
                    eprintln!(
                        "  {} after installing Aether {release}.",
                        sane(hint.trim_end_matches('.'))
                    );
                } else {
                    eprintln!("  {}", sane(&hint));
                }
            }
        }
    }
    selection
}

pub(super) async fn reconcile(
    selection: Selection<'_>,
    binary: &Path,
    release: Version,
    yes: bool,
    json: bool,
) -> Value {
    let inventory = inventory::discover(selection.socket).await;
    reconcile_inventory(inventory, selection, binary, release, yes, json, |count| {
        authorize(yes, count)
    })
    .await
}

async fn reconcile_inventory(
    inventory: inventory::Inventory,
    selection: Selection<'_>,
    binary: &Path,
    release: Version,
    yes: bool,
    json: bool,
    confirm: impl FnOnce(usize) -> anyhow::Result<bool>,
) -> Value {
    debug_assert!(!selection.socket.as_os_str().is_empty());
    let selected_pid = selection.verified_pid.or(inventory.selected_pid);
    debug_assert!(selected_pid.is_none_or(|pid| pid > 0));
    if !json {
        report_warning(inventory.scan_warning.as_deref());
    }
    let mut pending = Vec::new();
    let mut daemons = Vec::new();
    for daemon in inventory.daemons {
        let older = daemon.older_than(release);
        if older == Some(false) {
            continue;
        }
        if !json || (!yes && older == Some(true) && daemon.restart.is_some()) {
            eprintln!("{}", sane(&daemon.description()));
        }
        if let Some(hint) = handoff(&daemon, release) {
            if !json {
                eprintln!("  {}", sane(&hint));
            }
            daemons.push(entry(&daemon, "manual", Some(hint)));
        } else {
            debug_assert_eq!(older, Some(true));
            debug_assert!(daemon.restart.is_some());
            pending.push(daemon);
        }
    }
    if !pending.is_empty() {
        daemons.extend(restart_pending(pending, binary, release, json, confirm).await);
    }
    let restart = selected_restart(&daemons, selected_pid, release);
    json!({
        "daemon_running": selected_pid.is_some(),
        "selected_pid": selected_pid,
        "restart": restart,
        "daemons": daemons,
        "discovery_warning": inventory.scan_warning,
    })
}

/// A failed restart may have invalidated the selected connection or left a shutdown in flight.
#[derive(Debug)]
pub(super) struct DaemonNotRelaunched(String);

impl std::fmt::Display for DaemonNotRelaunched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DaemonNotRelaunched {}

pub(super) fn ensure_restart_safe(report: &Value) -> Result<(), DaemonNotRelaunched> {
    let selected = report["selected_pid"].as_u64();
    let Some(daemons) = report["daemons"].as_array() else {
        return Err(DaemonNotRelaunched(
            "daemon restart report is missing its results".into(),
        ));
    };
    for daemon in daemons.iter().filter(|row| row["action"] == "failed") {
        debug_assert!(daemon["pid"].as_u64().is_some());
        let selected_exited =
            selected.is_some_and(|pid| daemon["pid"] == pid) && daemon["shutdown"] == "exited";
        if selected_exited || daemon["shutdown"] == "unconfirmed" {
            let hint = daemon["hint"].as_str().unwrap_or("no reason was reported");
            return Err(DaemonNotRelaunched(sane(hint)));
        }
    }
    Ok(())
}

pub(super) fn selected_was_restarted(report: &Value) -> bool {
    let Some(pid) = report["selected_pid"].as_u64() else {
        return false;
    };
    let daemons = report["daemons"].as_array();
    debug_assert!(daemons.is_some(), "a reconcile report lists its daemons");
    debug_assert!(pid > 0);
    daemons
        .into_iter()
        .flatten()
        .any(|daemon| daemon["pid"] == pid && daemon["action"] == "restarted")
}

fn selected_restart(daemons: &[Value], pid: Option<u32>, release: Version) -> Vec<String> {
    let Some(selected) = pid.and_then(|pid| daemons.iter().find(|daemon| daemon["pid"] == pid))
    else {
        return Vec::new();
    };
    if selected["manager"] == "archon" {
        return vec!["archon daemon restart".into()];
    }
    if selected["action"] == "declined" {
        return vec![format!("aether update --version {} --yes", release.tag())];
    }
    Vec::new()
}

fn report_warning(warning: Option<&str>) {
    if let Some(warning) = warning {
        eprintln!("Daemon discovery incomplete: {}", sane(warning));
    }
}

fn handoff(daemon: &Running, release: Version) -> Option<String> {
    if let Manager::Managed(manager) = &daemon.manager {
        return Some(aether_client::manager_restart_hint(manager));
    }
    if daemon.older_than(release).is_none() {
        let reason = daemon
            .issue
            .as_deref()
            .unwrap_or("unrecognized release version");
        return Some(format!(
            "Could not check this daemon's version ({reason}). Check the process on the host."
        ));
    }
    if daemon.restart.is_none() {
        return Some(
            "Could not verify how this daemon was started. Restart it through its launcher.".into(),
        );
    }
    None
}

async fn restart_pending(
    daemons: Vec<Running>,
    binary: &Path,
    release: Version,
    json: bool,
    confirm: impl FnOnce(usize) -> anyhow::Result<bool>,
) -> Vec<Value> {
    debug_assert!(!daemons.is_empty());
    debug_assert!(
        daemons
            .iter()
            .all(|daemon| daemon.manager == Manager::Unmanaged)
    );
    if let Err(error) = check_daemon_command(binary).await {
        return report_pending(daemons, "failed", &format!("{error:#}"), json);
    }
    match confirm(daemons.len()) {
        Ok(false) => {
            let hint = format!(
                "Run `aether update --version {} --yes` to restart the older daemons.",
                release.tag()
            );
            return report_pending(daemons, "declined", &hint, json);
        }
        Err(error) => return report_pending(daemons, "failed", &format!("{error:#}"), json),
        Ok(true) => {}
    }
    let mut results = Vec::with_capacity(daemons.len());
    for mut daemon in daemons {
        match restart_one(&mut daemon, binary, release, json).await {
            Ok(()) => results.push(entry(&daemon, "restarted", None)),
            Err(failure) => {
                let row = failed_entry(&daemon, failure.state, format!("{:#}", failure.error));
                if !json {
                    eprintln!(
                        "Could not restart {}: {}",
                        sane(&daemon.description()),
                        sane(row["hint"].as_str().unwrap_or("no reason was reported"))
                    );
                }
                results.push(row);
            }
        }
    }
    results
}

fn authorize(yes: bool, count: usize) -> anyhow::Result<bool> {
    if yes {
        return Ok(true);
    }
    confirm(
        count,
        &mut std::io::stdin().lock(),
        &mut std::io::stderr().lock(),
    )
}

fn confirm(
    count: usize,
    input: &mut impl BufRead,
    output: &mut impl std::io::Write,
) -> anyhow::Result<bool> {
    assert!(count > 0);
    write!(
        output,
        "Restart {count} older unmanaged aetherd process(es) in the background? [y/N] "
    )?;
    output.flush()?;
    let mut line = String::new();
    let bytes = input
        .read_line(&mut line)
        .context("could not read restart confirmation")?;
    debug_assert_eq!(bytes, line.len());
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn entry(daemon: &Running, action: &str, hint: Option<String>) -> Value {
    let mut row = daemon.json();
    row["action"] = json!(action);
    row["hint"] = json!(hint);
    row
}

fn report_pending(daemons: Vec<Running>, action: &str, hint: &str, json: bool) -> Vec<Value> {
    if !json {
        eprintln!("{}", sane(hint));
    }
    daemons
        .iter()
        .map(|daemon| {
            if action == "failed" {
                failed_entry(daemon, UpdateStopState::NotSent, hint.to_owned())
            } else {
                entry(daemon, action, Some(hint.to_owned()))
            }
        })
        .collect()
}

async fn check_daemon_command(binary: &Path) -> anyhow::Result<()> {
    let mut command = tokio::process::Command::new(binary);
    command
        .args(["daemon", "--help"])
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null());
    let output = tokio::time::timeout(DAEMON_HELP_LIMIT, command.output())
        .await
        .context("checking the installed daemon command timed out")?
        .context("could not run the installed daemon command")?;
    ensure!(
        output.status.success(),
        "the installed binary refused its daemon command"
    );
    ensure!(
        String::from_utf8_lossy(&output.stdout).contains("--foreground"),
        "the installed binary cannot launch a daemon"
    );
    Ok(())
}

/// A failed restart and the furthest verified step of its shutdown.
#[derive(Debug)]
struct RestartFailure {
    error: anyhow::Error,
    state: UpdateStopState,
}

fn failed_entry(daemon: &Running, state: UpdateStopState, reason: String) -> Value {
    debug_assert!(daemon.pid > 0);
    debug_assert!(!reason.is_empty());
    let (shutdown, stopped, hint) = match state {
        UpdateStopState::NotSent => ("not_sent", Some(false), reason),
        state @ (UpdateStopState::Unconfirmed | UpdateStopState::Exited) => {
            let socket = daemon.socket.as_deref();
            debug_assert!(socket.is_some_and(Path::is_absolute));
            let socket =
                socket.map_or_else(|| "unknown socket".into(), |p| p.display().to_string());
            if state == UpdateStopState::Exited {
                (
                    "exited",
                    Some(true),
                    format!(
                        "the older daemon on {socket} was stopped for the update, but no replacement was verified: {reason}. \
                     After resolving the error, restart it through its original launcher with the original working directory, environment, and daemon flags."
                    ),
                )
            } else {
                (
                    "unconfirmed",
                    None,
                    format!(
                        "shutdown may have reached the older daemon on {socket}, but its exit was not confirmed: {reason}. \
                     Check whether it is still running. Use its original launcher and launch settings if it needs to be started again."
                    ),
                )
            }
        }
    };
    let mut row = entry(daemon, "failed", Some(hint));
    row["shutdown"] = json!(shutdown);
    row["stopped"] = json!(stopped);
    row
}

async fn restart_one(
    daemon: &mut Running,
    binary: &Path,
    release: Version,
    json: bool,
) -> Result<(), RestartFailure> {
    let (socket, command, stop) =
        prepare_restart(daemon, binary, release)
            .await
            .map_err(|error| RestartFailure {
                error,
                state: UpdateStopState::NotSent,
            })?;
    if !json {
        eprintln!(
            "Restarting aetherd on {}…",
            sane(&socket.display().to_string())
        );
    }
    stop.run(&socket, STOP_LIMIT)
        .await
        .map_err(|failure| RestartFailure {
            error: failure.error,
            state: failure.state,
        })?;
    relaunch(command, &socket, release, json)
        .await
        .map_err(|error| RestartFailure {
            error,
            state: UpdateStopState::Exited,
        })
}

/// Verify everything a restart needs while the daemon still runs untouched.
async fn prepare_restart(
    daemon: &mut Running,
    binary: &Path,
    release: Version,
) -> anyhow::Result<(PathBuf, std::process::Command, lifecycle::UpdateStop)> {
    ensure!(
        daemon.manager == Manager::Unmanaged,
        "daemon ownership was not verified as unmanaged"
    );
    ensure!(
        daemon.older_than(release) == Some(true),
        "daemon version was not verified as older"
    );
    let socket = daemon.socket.clone().context("missing socket")?;
    let client = daemon
        .restart
        .take()
        .context("missing verified daemon connection")?;
    let command = verified_launch(daemon.pid, binary, &socket).await?;
    let stop = lifecycle::verify_stop_for_update(client)?;
    Ok((socket, command, stop))
}

/// Start the installed release on the stopped daemon's socket.
async fn relaunch(
    command: std::process::Command,
    socket: &Path,
    release: Version,
    json: bool,
) -> anyhow::Result<()> {
    let startup = StartingDaemon::spawn(command, socket).context("starting the new daemon")?;
    let new = aether_client::watch_startup_with_progress(startup, socket, |progress| {
        if !json {
            lifecycle::show_startup_progress(progress);
        }
    })
    .await
    .context("waiting for the new daemon")?;
    let version = new
        .welcome()
        .context("the new daemon did not send a welcome")?;
    ensure!(
        Version::parse(&version.daemon_version)? == release,
        "the daemon that took the socket reported version {}, expected {release}",
        version.daemon_version
    );
    if !json {
        eprintln!(
            "Restarted aetherd on {} at {release}.",
            sane(&socket.display().to_string())
        );
    }
    Ok(())
}

async fn verified_launch(
    pid: u32,
    binary: &Path,
    socket: &Path,
) -> anyhow::Result<std::process::Command> {
    let process = tokio::task::spawn_blocking(move || processes::find(pid))
        .await
        .context("rechecking daemon ownership")?
        .context("the daemon process could no longer be identified")?;
    if let Some(manager) = &process.manager {
        anyhow::bail!(
            "{}",
            aether_client::manager_restart_hint(&manager.to_string_lossy())
        );
    }
    ensure!(
        process.pid == pid && process.environment_read,
        "could not verify daemon ownership"
    );
    ensure!(
        process.socket.as_deref() == Some(socket),
        "the verified daemon launch socket changed"
    );
    let launch = process
        .launch
        .context("could not recover the daemon launch settings")?;
    launch.command(binary, socket)
}

#[cfg(test)]
#[path = "restart_tests.rs"]
mod tests;
