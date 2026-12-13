use super::{
    CancellationToken, Client, DaemonConfig, Path, PathBuf, StartingDaemon, connect, daemon_command,
};
use anyhow::Context as _;

mod stop;
pub use stop::stop_endpoint;
#[cfg(test)]
pub(super) use stop::{StopBudget, is_version_skew, stop_unaskable_daemon};
pub(super) use stop::{StopFailed, StopOutcome};
pub(super) use stop::{UpdateStop, UpdateStopState, verify_stop_for_update};

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests;

/// Run `[serve]`: webhooks in, event subscriptions out, until interrupted.
pub async fn serve(socket: PathBuf, allow_remote: bool) -> anyhow::Result<()> {
    let config = load_serve_config(allow_remote)?;
    let _log = crate::logging::init("serve.log", true)?;
    let client = connect(&socket).await?;
    // Live from here on: an event that predates this process was the previous
    // one's to deliver, and replaying the log would post it all again.
    let events = if config.subscriptions.is_empty() {
        None
    } else {
        Some(client.subscribe(None, Default::default(), false).await?)
    };
    let reconnect_to = socket.clone();
    let sink = std::sync::Arc::new(aether_client::ReconnectingSink::new(
        client.clone(),
        move || {
            let socket = reconnect_to.clone();
            async move { connect(&socket).await }
        },
    ));
    let shutdown = tokio_util::sync::CancellationToken::new();
    let stopping = shutdown.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            stopping.cancel();
        }
    });
    let stream = serve_events(client, events);
    aether_client::serve::run(sink, config, stream, shutdown, |bound| match bound {
        Some(address) => println!("aether serve listening on http://{address}"),
        None => println!("aether serve: posting events, no inbound listener configured"),
    })
    .await
}

fn load_serve_config(allow_remote: bool) -> anyhow::Result<aether_client::serve::ServeConfig> {
    let models = aether_model::Models::load(None)?;
    let section = models.config().serve.clone();
    let address = section
        .address()
        .map_err(|reason| anyhow::anyhow!(reason))?;
    let mut webhooks = Vec::new();
    for hook in &section.webhooks {
        webhooks.push(aether_client::serve::Webhook {
            path: hook.path.clone(),
            agent: hook.agent.clone(),
            source: hook.source.clone(),
            secret: webhook_secret(&hook.secret_env, &hook.path)?,
        });
    }
    let mut subscriptions = Vec::new();
    for out in &section.subscriptions {
        // `ServeSection::address` already refused a subscription without one.
        let name = out.secret_env.as_deref().unwrap_or_default();
        subscriptions.push(aether_client::serve::Subscription {
            url: out.url.clone(),
            events: out.events.clone(),
            secret: secret_from(name, &out.url)?,
            max_attempts: out.max_attempts,
            dead_letter: out.dead_letter.clone(),
        });
    }
    Ok(aether_client::serve::ServeConfig {
        address,
        allow_remote: allow_remote || section.allow_remote,
        replay_path: aether_protocol::paths::data_dir().join("webhook-replay.db"),
        webhooks,
        subscriptions,
    })
}

fn serve_events(
    client: Client,
    events: Option<aether_client::Subscription>,
) -> impl futures::Stream<Item = aether_core::event::Event> + Send {
    let last = events.as_ref().map_or(0, |events| events.last_seq());
    futures::stream::unfold(
        (client, events, last),
        |(client, events, mut last)| async move {
            let mut events = events?;
            loop {
                match events.next().await? {
                    aether_client::SubscriptionFrame::Event(event) => {
                        last = event.seq;
                        return Some((*event, (client, Some(events), last)));
                    }
                    aether_client::SubscriptionFrame::Delta { .. } => continue,
                    aether_client::SubscriptionFrame::Lagged { capacity } => {
                        tracing::warn!(
                            capacity,
                            last,
                            "webhook event subscription overflowed; replaying undelivered events"
                        );
                        events = match client
                            .subscribe(Some(last), Default::default(), false)
                            .await
                        {
                            Ok(events) => events,
                            Err(error) => {
                                tracing::error!(%error, "cannot resume webhook event delivery");
                                return None;
                            }
                        };
                    }
                }
            }
        },
    )
}

fn webhook_secret(variable: &str, route: &str) -> anyhow::Result<String> {
    let secret = secret_from(variable, route)?;
    validate_webhook_secret(&secret, variable, route)?;
    Ok(secret)
}

fn validate_webhook_secret(secret: &str, variable: &str, route: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        secret.len() >= aether_client::serve::signature::MIN_SECRET_BYTES,
        "{variable} for webhook route {route} must contain at least 32 bytes; set {variable} to a strong random secret before running aether serve"
    );
    Ok(())
}

/// A secret from the environment. Aether stores none, so an unset variable is
/// a refusal to start rather than an unsigned door.
fn secret_from(variable: &str, what: &str) -> anyhow::Result<String> {
    std::env::var(variable)
        .ok()
        .map(|secret| secret.trim().to_owned())
        .filter(|secret| !secret.is_empty())
        .with_context(|| format!("{variable} is unset; {what} is signed with it"))
}

pub async fn daemon(
    socket: PathBuf,
    foreground: bool,
    detached: bool,
    workspace: Option<PathBuf>,
    max_concurrent: Option<usize>,
    yolo: bool,
    allow_remote: bool,
) -> anyhow::Result<()> {
    if !foreground || (detached && needs_detached_child()?) {
        anyhow::ensure!(
            max_concurrent != Some(0),
            "--max-concurrent must be positive"
        );
        // Resolved here, against the directory the person ran this in, so a
        // bad path fails now and the detached child gets an absolute one.
        let workspace = workspace.as_deref().map(resolve_workspace).transpose()?;
        let command = daemon_command(
            &socket,
            workspace.as_deref(),
            yolo,
            max_concurrent,
            allow_remote,
        )?;
        let starting = StartingDaemon::spawn(command, &socket)?;
        // Watched the same way auto-start watches its own child: a detached
        // daemon that dies before it listens must not be reported as started.
        aether_client::watch_startup_with_progress(starting, &socket, show_startup_progress)
            .await?;
        println!("aetherd started (socket {})", socket.display());
        return Ok(());
    }
    foreground_daemon(
        socket,
        detached,
        workspace,
        max_concurrent,
        yolo,
        allow_remote,
    )
    .await
}

pub(super) fn show_startup_progress(progress: &aether_client::StartupProgress) {
    let phase = progress.phase.as_str();
    let (done, total) = (progress.done, progress.total);
    let message = match (phase, done, total) {
        ("migrating", Some(from), Some(to)) => format!("migrating schema {from} → {to}"),
        ("compressing" | "verifying", Some(done), Some(total)) => {
            format!(
                "{phase} backup {}/{}",
                super::units::bytes(done),
                super::units::bytes(total)
            )
        }
        ("preflight", _, _) => "checking startup prerequisites".into(),
        ("config", _, _) => "loading configuration".into(),
        ("opening_store", _, _) => "opening store".into(),
        ("backing_up", _, _) => "backing up store".into(),
        ("recovering", _, _) => "recovering previous work".into(),
        ("containers", _, _) => "checking containers".into(),
        ("runtime", _, _) => "starting runtime".into(),
        ("binding", _, _) => "binding listeners".into(),
        _ => phase.replace('_', " "),
    };
    eprintln!("aetherd: {message}");
}

/// A group leader cannot setsid; a session leader may still own a PTY.
fn needs_detached_child() -> anyhow::Result<bool> {
    let pid = nix::unistd::getpid();
    if nix::unistd::getpgrp() != pid {
        return Ok(false);
    }
    if nix::unistd::getsid(None)? != pid {
        return Ok(true);
    }
    match std::fs::File::open("/dev/tty") {
        Ok(_) => Ok(true),
        Err(error) if error.raw_os_error() == Some(nix::libc::ENXIO) => Ok(false),
        Err(error) => Err(error).context("check detached daemon's controlling terminal"),
    }
}

async fn foreground_daemon(
    socket: PathBuf,
    detached: bool,
    workspace: Option<PathBuf>,
    max_concurrent: Option<usize>,
    yolo: bool,
    allow_remote: bool,
) -> anyhow::Result<()> {
    if detached && nix::unistd::getsid(None)? != nix::unistd::getpid() {
        nix::unistd::setsid().context("detach daemon from the controlling terminal")?;
    }
    let store = aether_protocol::paths::store_path();
    crate::crash::install_hook(store.clone());
    // Keep logging alive until both persistent and startup evidence is written.
    let _log = match crate::logging::init("aetherd.log", !detached) {
        Ok(log) => log,
        Err(error) => return finish_daemon(&socket, &store, detached, Err(error)),
    };
    let result = run_daemon(
        socket.clone(),
        detached,
        workspace,
        max_concurrent,
        yolo,
        allow_remote,
    )
    .await;
    finish_daemon(&socket, &store, detached, result)
}

fn finish_daemon(
    socket: &Path,
    store: &Path,
    detached: bool,
    result: anyhow::Result<()>,
) -> anyhow::Result<()> {
    let result = crate::crash::record_result(store, result).map_err(|error| {
        if error.is::<aether_daemon::LockBusy>() {
            return error.context(
                "Daemon start refused; run `aether status` to inspect the running daemon",
            );
        }
        error.context("Daemon stopped; run `aether doctor` and `aether diagnose`")
    });
    report_startup_result(socket, detached, &result);
    result
}

/// A detached daemon has no terminal and its stderr is /dev/null, so its
/// startup log is the only account of a failure the client that started it
/// can read. A foreground one already said it where its caller can see.
pub(super) fn report_startup_result(socket: &Path, detached: bool, result: &anyhow::Result<()>) {
    if detached && let Err(e) = result {
        record_startup_failure(socket, e);
    }
}

/// Leave `error` where the client that started this daemon looks for it.
///
pub(super) fn record_startup_failure(socket: &Path, error: &anyhow::Error) {
    let path = aether_protocol::paths::startup_log_path_for(socket);
    let written = aether_daemon::append_startup_failure(socket, error);
    if let Err(e) = written {
        // `error` is still returned to the caller; losing this file costs the
        // client only the words, and it reports the exit status regardless.
        tracing::error!(path = %path.display(), error = %e, "cannot record the startup failure");
    }
}

/// Become the daemon. The caller decides what to do with a failure here; a
/// detached daemon has nowhere to print one. Logging is already up.
async fn run_daemon(
    socket: PathBuf,
    detached: bool,
    workspace: Option<PathBuf>,
    max_concurrent: Option<usize>,
    yolo: bool,
    allow_remote: bool,
) -> anyhow::Result<()> {
    let mut config = DaemonConfig::from_paths();
    config.socket = socket;
    config.max_concurrent_turns = max_concurrent;
    config.yolo = yolo;
    config.allow_remote = allow_remote;
    if let Some(ws) = workspace {
        config.workspace_root = Some(resolve_workspace(&ws)?);
    }
    let shutdown = CancellationToken::new();
    let signal_token = shutdown.clone();
    tokio::spawn(async move {
        let mut term =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending::<()>().await } } => {}
        }
        signal_token.cancel();
    });
    if !detached {
        eprintln!(
            "aetherd running in the foreground; logs also go to {}",
            crate::logging::log_path_hint("aetherd.log")
        );
    }
    aether_daemon::run(config, shutdown).await
}

/// `--workspace` as the daemon uses it: an existing directory, made absolute
/// against the current directory.
pub(super) fn resolve_workspace(path: &Path) -> anyhow::Result<PathBuf> {
    let resolved =
        std::fs::canonicalize(path).with_context(|| format!("workspace {}", path.display()))?;
    anyhow::ensure!(
        resolved.is_dir(),
        "workspace {} is not a directory",
        path.display()
    );
    Ok(resolved)
}
