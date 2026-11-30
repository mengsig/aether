//! Offer a clean restart for each old daemon after installing the release.

use std::io::BufRead;
use std::path::Path;
use std::time::Duration;

use aether_client::StartingDaemon;
use anyhow::{Context as _, ensure};
use serde_json::{Value, json};

use super::super::{lifecycle, sane};
use super::Version;
use super::inventory::{self, Manager, Running};
use super::processes;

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

pub(super) async fn preview(socket: &Path, release: Version) {
    let inventory = inventory::discover(socket).await;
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
}

pub(super) async fn reconcile(
    socket: &Path,
    binary: &Path,
    release: Version,
    yes: bool,
    json: bool,
) -> Value {
    let inventory = inventory::discover(socket).await;
    reconcile_inventory(inventory, binary, release, yes, json, |count| {
        authorize(yes, count)
    })
    .await
}

async fn reconcile_inventory(
    inventory: inventory::Inventory,
    binary: &Path,
    release: Version,
    yes: bool,
    json: bool,
    confirm: impl FnOnce(usize) -> anyhow::Result<bool>,
) -> Value {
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
    let restart = selected_restart(&daemons, inventory.selected_pid, release);
    json!({
        "daemon_running": inventory.selected_pid.is_some(),
        "restart": restart,
        "daemons": daemons,
        "discovery_warning": inventory.scan_warning,
    })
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
            Err(error) => {
                let hint = format!("{error:#}");
                if !json {
                    eprintln!(
                        "Could not restart {}: {}",
                        sane(&daemon.description()),
                        sane(&hint)
                    );
                }
                let mut row = entry(&daemon, "failed", Some(hint));
                row["stopped"] = json!(error.downcast_ref::<StoppedBeforeRelaunch>().is_some());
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
        .map(|daemon| entry(daemon, action, Some(hint.to_owned())))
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

async fn restart_one(
    daemon: &mut Running,
    binary: &Path,
    release: Version,
    json: bool,
) -> anyhow::Result<()> {
    ensure!(
        daemon.manager == Manager::Unmanaged,
        "daemon ownership was not verified as unmanaged"
    );
    ensure!(
        daemon.older_than(release) == Some(true),
        "daemon version was not verified as older"
    );
    let socket = daemon.socket.as_deref().context("missing socket")?;
    let client = daemon
        .restart
        .take()
        .context("missing verified daemon connection")?;
    let command = verified_launch(daemon.pid, binary, socket).await?;
    if !json {
        eprintln!(
            "Restarting aetherd on {}…",
            sane(&socket.display().to_string())
        );
    }
    lifecycle::stop_verified_for_update(socket, client, STOP_LIMIT).await?;
    relaunch(command, socket, release, json)
        .await
        .map_err(|error| error.context(StoppedBeforeRelaunch))
}

/// Marks a restart failure that came after the old daemon was already stopped.
#[derive(Debug)]
struct StoppedBeforeRelaunch;

impl std::fmt::Display for StoppedBeforeRelaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the old daemon was stopped but the new one did not start")
    }
}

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
    let launch = process
        .launch
        .context("could not recover the daemon launch settings")?;
    launch.command(binary, socket)
}

#[cfg(test)]
#[path = "restart_tests.rs"]
mod tests;
