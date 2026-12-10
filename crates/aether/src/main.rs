//! `aether`: one binary for the daemon, the TUI and the CLI.
//!
//! `aether` with no arguments starts the daemon if needed and attaches the
//! TUI. Everything else is a subcommand of the same executable.

mod cli;
mod crash;
mod daemon_stop;
mod doctor;
mod logging;

use std::path::PathBuf;

use anyhow::Context as _;
use clap::FromArgMatches;

mod args;
use args::*;

/// Answer one approval with optional remembering, or a scoped pending batch.
async fn approve_with(
    socket: aether_client::Endpoint,
    approval: Option<cli::ApprovalRef>,
    approve: bool,
    args: RememberArgs,
) -> anyhow::Result<()> {
    let scope = cli::RuleScopeArgs::from(args.scope);
    let scoped = scope.given()?;
    if args.all_pending {
        anyhow::ensure!(
            scoped,
            "--all-pending requires --agent, --subtree, or --run"
        );
        return cli::answer_pending(socket, scope, approve, args.yes, args.json).await;
    }
    let approval = approval.context("provide an approval ID or --all-pending")?;
    if !args.remember && (args.tool_wide || scoped) {
        anyhow::bail!("--tool-wide and the scope flags only mean something with --remember");
    }
    cli::approve(
        socket,
        approval,
        approve,
        args.remember,
        scope,
        args.tool_wide,
        args.json,
    )
    .await
}

/// The `--yolo` / `--no-yolo` pair as one answer. Neither leaves the choice
/// to the saved preference and the daemon's configured default.
fn yolo_flag(yolo: bool, no_yolo: bool) -> Option<bool> {
    match (yolo, no_yolo) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    }
}

/// A `--flag` / `--no-flag` pair as a choice, or none when neither was typed.
fn flag_pair(on: bool, off: bool) -> Option<bool> {
    match (on, off) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    }
}

/// `--mouse` / `--no-mouse` as a choice, or none when neither was typed.
fn mouse_flag(mouse: bool, no_mouse: bool) -> Option<bool> {
    match (mouse, no_mouse) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    }
}

/// Exit status of a process killed by SIGPIPE, the convention for a closed pipe.
const BROKEN_PIPE_EXIT: i32 = 141;

/// `println!` panics when stdout is a closed pipe (`aether models | head -1`).
/// Exit quietly there like other Unix tools; every other panic reports as usual.
fn install_broken_pipe_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        if message.starts_with("failed printing to std") && message.contains("Broken pipe") {
            std::process::exit(BROKEN_PIPE_EXIT);
        }
        default_hook(info);
    }));
}

fn main() -> std::process::ExitCode {
    install_broken_pipe_hook();
    let matches = args::command().get_matches();
    let mut command_matches = &matches;
    let mut json = false;
    loop {
        json |= command_matches
            .try_get_one::<bool>("json")
            .ok()
            .flatten()
            .copied()
            .unwrap_or(false);
        let Some((_, subcommand)) = command_matches.subcommand() else {
            break;
        };
        command_matches = subcommand;
    }
    let mut args = Args::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    let json = json && !matches!(args.command, Some(Cmd::Bridge { .. }));
    if let Some(Cmd::Daemon {
        action: Some(action),
        ..
    }) = &args.command
    {
        eprintln!(
            "`aether daemon {action}` is not a command: `aether daemon` starts the daemon in the background (`--foreground` keeps it attached), `aether stop` stops it and `aether status` shows it."
        );
        return std::process::ExitCode::from(2);
    }
    if let Err(error) = cli::remote::check_selectors(&matches) {
        eprintln!("Error: {error}");
        return std::process::ExitCode::from(2);
    }
    if matches.value_source("socket") == Some(clap::parser::ValueSource::CommandLine)
        && matches.value_source("remote") != Some(clap::parser::ValueSource::CommandLine)
    {
        args.remote = None;
    }
    let socket = args
        .socket
        .clone()
        .unwrap_or_else(aether_protocol::paths::socket_path);
    match execute(args, socket.clone()) {
        Ok(code) => u8::try_from(code).map_or(std::process::ExitCode::FAILURE, Into::into),
        Err(error) => report_command_failure(&error, &socket, json),
    }
}

fn report_command_failure(
    error: &anyhow::Error,
    socket: &std::path::Path,
    json: bool,
) -> std::process::ExitCode {
    if json {
        use std::io::Write;
        if let Err(write_error) = writeln!(
            std::io::stdout().lock(),
            "{}",
            cli::error_json(error, socket)
        ) && write_error.kind() != std::io::ErrorKind::BrokenPipe
        {
            eprintln!("writing JSON error: {write_error}");
        }
    }
    // The JSON object already says it; a network failure is not repeated on stderr.
    if !(json && cli::is_network_error(error)) {
        eprintln!("Error: {}", cli::error_message(error));
    }
    let backtrace = error.backtrace();
    if backtrace.status() == std::backtrace::BacktraceStatus::Captured {
        eprintln!("\nStack backtrace:\n{backtrace}");
    }
    if error
        .chain()
        .any(|cause| cause.is::<aether_daemon::LockBusy>())
    {
        std::process::ExitCode::from(aether_client::DAEMON_LOCK_BUSY_EXIT)
    } else {
        std::process::ExitCode::FAILURE
    }
}

fn execute(args: Args, socket: PathBuf) -> anyhow::Result<i32> {
    let explicit_socket = args.socket.is_some();
    if args.remote.is_some() && !args.local {
        check_remote_command(args.command.as_ref())?;
    }
    if let Some(Cmd::Bridge { stdio }) = args.command.as_ref() {
        let stdio = *stdio;
        return run_with_runtime(
            async move { cli::bridge::bridge(socket, stdio).await.map(|()| 0) },
        );
    }
    let profiles_only = matches!(
        args.command.as_ref(),
        Some(Cmd::Remote {
            command: RemoteCmd::Add { .. } | RemoteCmd::List { .. } | RemoteCmd::Remove { .. }
        })
    );
    let endpoint = if profiles_only {
        aether_client::Endpoint::Socket(socket.clone())
    } else {
        cli::remote::endpoint(socket.clone(), args.remote.as_deref(), args.local)?
    };
    let theme = args.theme.clone();
    let reduced_motion = args.reduced_motion;
    let plain = args.plain;
    let ascii = args.ascii;
    let cancellable = endpoint.is_remote()
        || matches!(
            args.command,
            Some(Cmd::Remote {
                command: RemoteCmd::Add { .. }
            })
        );
    run_with_runtime(remote_action(cancellable, async move {
        let result = match args.command.unwrap_or(Cmd::Tui {
            agent: None,
            no_mouse: false,
            mouse: false,
            yolo: false,
            no_yolo: false,
            host_commands: None,
        }) {
            Cmd::Tui {
                agent,
                no_mouse,
                mouse,
                yolo,
                no_yolo,
                host_commands,
            } => {
                cli::tui(
                    endpoint,
                    explicit_socket,
                    agent,
                    mouse_flag(mouse, no_mouse),
                    yolo_flag(yolo, no_yolo),
                    cli::TuiDisplayOptions {
                        view_mode: args.view_mode.clone(),
                        theme,
                        reduced_motion,
                        plain,
                        ascii,
                        host_commands,
                    },
                )
                .await
            }
            Cmd::Daemon {
                action: _,
                foreground,
                detached,
                workspace,
                max_concurrent,
                yolo,
                allow_remote,
            } => {
                cli::daemon(
                    socket,
                    foreground,
                    detached,
                    workspace,
                    max_concurrent,
                    yolo,
                    allow_remote,
                )
                .await
            }
            Cmd::Serve { allow_remote } => cli::serve(socket, allow_remote).await,
            Cmd::Schema => cli::schema(),
            Cmd::Version { json } => cli::version(json),
            Cmd::Storage { command, json } => {
                if let Some(StorageCmd::Backup {
                    output,
                    json: backup_json,
                }) = command
                {
                    return cli::storage_backup(output, json || backup_json).map(|()| 0);
                }
                if let Some(StorageCmd::BuildCache {
                    prune,
                    json: cache_json,
                }) = command
                {
                    return cli::storage_build_cache(endpoint, prune, json || cache_json)
                        .await
                        .map(|()| 0);
                }
                let (gc, dry_run, prune_build_output, json) = match command {
                    Some(StorageCmd::Gc {
                        dry_run,
                        prune_build_output,
                        json: gc_json,
                    }) => (true, dry_run, prune_build_output, json || gc_json),
                    Some(StorageCmd::Backup { .. } | StorageCmd::BuildCache { .. }) => {
                        unreachable!("handled above")
                    }
                    None => (false, true, false, json),
                };
                cli::storage(endpoint, gc, dry_run, prune_build_output, json).await
            }
            Cmd::Workspace { command } => match command {
                WorkspaceCmd::Diff { agent, patch, json } => {
                    cli::workspace_diff(endpoint, agent, patch, json).await
                }
                WorkspaceCmd::Integrate { agent, json } => {
                    return cli::workspace_integrate(endpoint, agent, json).await;
                }
                WorkspaceCmd::Discard { agent, force, json } => {
                    cli::workspace_discard(endpoint, agent, force, json).await
                }
            },
            Cmd::Retention { command } => match command {
                RetentionCmd::Preview { json } => cli::retention_preview(endpoint, json).await,
            },
            Cmd::Outbox { command } => settle_outbox(endpoint, command).await,
            Cmd::Status { json } => cli::status(endpoint, explicit_socket, json).await,
            Cmd::Archive {
                target,
                all_finished,
                undo,
                json,
            } => cli::archive(endpoint, target, all_finished, undo, json).await,
            Cmd::Stop { json, timeout } => {
                let limit = std::time::Duration::from_secs(timeout);
                return cli::stop_endpoint(endpoint, json, limit).await;
            }
            Cmd::Run {
                workspace,
                objective,
                file,
                model,
                role,
                effort,
                token_budget,
                cost_budget,
                max_turns,
                yes,
                yolo,
                no_yolo,
                backend,
                network,
                repository_root,
                json,
            } => {
                let objective = match file {
                    Some(path) => cli::text_from_file(&path)?,
                    None => cli::text_from_process_stdin(objective, true)?,
                };
                cli::check_text_fits("objective", &objective)?;
                return cli::run(
                    endpoint,
                    explicit_socket,
                    cli::RunOptions {
                        workspace,
                        objective,
                        model,
                        role,
                        effort,
                        token_budget,
                        cost_budget,
                        max_turns,
                        yes,
                        yolo: yolo_flag(yolo, no_yolo),
                        backend,
                        network,
                        repository_root,
                        json,
                    },
                )
                .await;
            }
            Cmd::Login {
                provider,
                api_key,
                method,
            } => cli::login(provider, api_key, method).await,
            Cmd::Logout { provider, json } => cli::logout(provider, json).await,
            Cmd::Auth { json } => cli::auth(endpoint, json).await,
            Cmd::Diagnose {
                out,
                run,
                last,
                json,
            } => cli::diagnose(socket, explicit_socket, out, run, last as usize, json).await,
            Cmd::Doctor { json } => {
                // The report is the answer, so a bad check is an exit code,
                // never an error a caller has to parse out of stderr.
                let code = cli::doctor(socket, explicit_socket, json).await?;
                return Ok(code);
            }
            Cmd::Update {
                check,
                version,
                json,
                yes,
            } => {
                // `--check` answers with its exit code, as `doctor` does.
                let options = cli::UpdateOptions {
                    check,
                    version,
                    json,
                    yes,
                };
                return cli::update(socket, explicit_socket, options).await;
            }
            Cmd::Daemons { json } => cli::list_daemons(&socket, json).await,
            Cmd::Models { json, retired } => cli::models(endpoint, json, retired).await,
            Cmd::Providers { json } => cli::providers(endpoint, json).await,
            Cmd::Runs { command } => match command {
                RunsCmd::List { limit, json } => cli::runs_list(endpoint, limit, json).await,
                RunsCmd::Report { run, json, md, out } => {
                    cli::run_report(endpoint, cli::ReportOptions { run, json, md, out }).await
                }
                RunsCmd::Export { run, out, json } => cli::run_export(socket, run, out, json).await,
                RunsCmd::Import { file, json } => cli::run_import(socket, file, json).await,
            },
            Cmd::Agents { all, json } => cli::agents(endpoint, all, json, ascii).await,
            Cmd::New { name, model, json } => cli::new_agent(endpoint, name, model, json).await,
            Cmd::Tasks { json } => cli::tasks(endpoint, json).await,
            Cmd::Task {
                objective,
                owner,
                depends_on,
                json,
            } => cli::task_create(endpoint, objective.join(" "), owner, depends_on, json).await,
            Cmd::Replay { agent, json } => cli::replay(endpoint, agent, json).await,
            Cmd::Events(args) => return cli::events(endpoint, args).await,
            Cmd::Send {
                agent,
                text,
                images,
                subtree,
                json,
            } => cli::send(endpoint, agent, text, images, subtree, json).await,
            Cmd::Approvals { scope, json } => {
                cli::pending_approvals(endpoint, cli::RuleScopeArgs::from(scope), json).await
            }
            Cmd::Approve { approval, remember } => {
                approve_with(endpoint, approval, true, remember).await
            }
            Cmd::Deny { approval, remember } => {
                approve_with(endpoint, approval, false, remember).await
            }
            Cmd::Artifacts { command } => match command {
                ArtifactsCmd::List {
                    agent,
                    task,
                    with_bytes,
                    limit,
                    json,
                } => cli::artifacts_list(endpoint, agent, task, with_bytes, limit, json).await,
                ArtifactsCmd::Show {
                    id,
                    max_bytes,
                    json,
                } => cli::artifact_show(endpoint, id, max_bytes, json).await,
            },
            Cmd::Notify { command } => match command {
                NotifyCmd::List { all, json } => cli::notify_list(endpoint, all, json).await,
                NotifyCmd::Resolve { id, all, json } => {
                    cli::notify_resolve(endpoint, id, all, json).await
                }
            },
            Cmd::Mcp { command } => match command {
                McpCmd::List { json } => cli::mcp_list(endpoint, false, None, json).await,
                McpCmd::Refresh { server, json } => {
                    cli::mcp_list(endpoint, true, server, json).await
                }
                McpCmd::Serve {
                    stdio: _,
                    http,
                    token_env,
                    allow_remote,
                } => cli::mcp_serve(endpoint, http, token_env, allow_remote).await,
            },
            Cmd::Voice { command } => match command {
                VoiceCmd::Status { json } => cli::voice::status(socket, json).await,
                VoiceCmd::Reply { json } => cli::voice::reply(socket, json).await,
                VoiceCmd::Cancel { json } => cli::voice::cancel(socket, json).await,
            },
            Cmd::Rules { command } => match command {
                RulesCmd::List { all, json } => cli::rules_list(endpoint, all, json).await,
                RulesCmd::Allow {
                    matcher,
                    scope,
                    note,
                    json,
                } => {
                    cli::rules_add(
                        endpoint,
                        true,
                        matcher.tool,
                        matcher.argument,
                        matcher.resource,
                        scope.into(),
                        note,
                        json,
                    )
                    .await
                }
                RulesCmd::Deny {
                    matcher,
                    scope,
                    note,
                    json,
                } => {
                    cli::rules_add(
                        endpoint,
                        false,
                        matcher.tool,
                        matcher.argument,
                        matcher.resource,
                        scope.into(),
                        note,
                        json,
                    )
                    .await
                }
                RulesCmd::Revoke { id, reason, json } => {
                    cli::rules_revoke(endpoint, id, reason, json).await
                }
            },
            Cmd::Cancel { agent, json } => cli::cancel(endpoint, agent, json).await,
            Cmd::Interrupt { agent, json } => cli::interrupt(endpoint, agent, json).await,
            Cmd::Schedule { command } => cli::schedules::run(endpoint, command).await,
            Cmd::GithubWatcher { command } => cli::github_watcher::run(endpoint, command).await,
            Cmd::Trigger {
                agent,
                source,
                payload,
                json,
            } => cli::trigger(endpoint, agent, source, payload, json).await,
            Cmd::Restart { agent, json } => cli::restart(endpoint, agent, json).await,
            Cmd::Wake {
                agent,
                message,
                json,
            } => cli::wake(endpoint, agent, message, json).await,
            Cmd::Pause {
                agent,
                subtree,
                json,
            } => cli::pause(endpoint, agent, subtree, json).await,
            Cmd::Resume {
                agent,
                subtree,
                json,
            } => cli::resume(endpoint, agent, subtree, json).await,
            Cmd::Set { agent, knobs, json } => cli::set(endpoint, agent, knobs, json).await,
            Cmd::Compact {
                agent,
                json,
                no_wait,
            } => return cli::compact(endpoint, agent, json, no_wait).await,
            Cmd::Memory { command } => match command {
                MemoryCmd::Feedback { command } => cli::memory_feedback(endpoint, command).await,
                MemoryCmd::V2(command) => cli::memory_v2(endpoint, command).await,
                MemoryCmd::Add { memory, json } => cli::memory_add(endpoint, memory, json).await,
                MemoryCmd::Accept { id, reason, json } => {
                    cli::memory_accept(endpoint, id, reason, json).await
                }
                MemoryCmd::Reject { id, reason, json } => {
                    cli::memory_reject(endpoint, id, reason, json).await
                }
                MemoryCmd::List {
                    scope,
                    text,
                    tag,
                    recorded_by,
                    all,
                    proposed,
                    limit,
                    json,
                } => {
                    let filter = cli::MemoryFilter {
                        scope,
                        text,
                        tag,
                        recorded_by,
                        all,
                        proposed,
                        limit,
                    };
                    cli::memory_list(endpoint, filter, json).await
                }
                MemoryCmd::Show { id, json } => cli::memory_show(endpoint, id, json).await,
                MemoryCmd::Forget { id, reason, json } => {
                    cli::memory_forget(endpoint, id, reason, json).await
                }
                MemoryCmd::Restore { id, json } => cli::memory_restore(endpoint, id, json).await,
                MemoryCmd::Pin { id, unpin, json } => {
                    cli::memory_pin(endpoint, id, unpin, json).await
                }
                MemoryCmd::Sync { root, json } => cli::memory_sync(endpoint, root, json).await,
                MemoryCmd::Alias {
                    alias,
                    root,
                    repository,
                    dry_run,
                    json,
                } => {
                    let target = cli::AliasTarget { root, repository };
                    cli::memory_alias(endpoint, alias, target, dry_run, json).await
                }
                MemoryCmd::Aliases { json } => cli::memory_aliases(endpoint, json).await,
                MemoryCmd::Context {
                    task,
                    invocation,
                    json,
                } => cli::memory_context(endpoint, task, invocation, json).await,
            },
            Cmd::Remote { command } => cli::remote::run(socket, command).await,
            Cmd::Bridge { stdio } => cli::bridge::bridge(socket, stdio).await,
            Cmd::McpBridge { agent, token } => cli::mcp_bridge(socket, agent, token).await,
        };
        result.map(|()| 0)
    }))
}

async fn remote_action(
    cancellable: bool,
    action: impl std::future::Future<Output = anyhow::Result<i32>>,
) -> anyhow::Result<i32> {
    if !cancellable {
        return action.await;
    }
    tokio::select! {
        result = action => result,
        signal = tokio::signal::ctrl_c() => {
            signal.context("waiting for remote command cancellation")?;
            anyhow::bail!("remote command interrupted; delivery unconfirmed for pending actions; check host state before retrying")
        }
    }
}

async fn settle_outbox(
    endpoint: aether_client::Endpoint,
    command: Option<OutboxCmd>,
) -> anyhow::Result<()> {
    use aether_client::Settlement;
    let (key, choice, json) = match command.unwrap_or(OutboxCmd::List { json: false }) {
        OutboxCmd::List { json } => return cli::outbox_list(endpoint, json).await,
        OutboxCmd::Delivered { key, json } => (key, Settlement::MarkDelivered, json),
        OutboxCmd::Resend { key, json } => (key, Settlement::SendAgain, json),
        OutboxCmd::Discard { key, json } => (key, Settlement::Discard, json),
    };
    cli::outbox_settle(endpoint, &key, choice, json).await
}

fn check_remote_command(command: Option<&Cmd>) -> anyhow::Result<()> {
    let feature = match command {
        Some(Cmd::Daemon { .. }) => Some("daemon"),
        Some(Cmd::Daemons { .. }) => Some("daemons"),
        Some(Cmd::Serve { .. }) => Some("serve"),
        Some(Cmd::Login { .. }) => Some("provider login"),
        Some(Cmd::Logout { .. }) => Some("provider logout"),
        Some(Cmd::Diagnose { .. } | Cmd::Doctor { .. }) => Some("local diagnostics"),
        Some(Cmd::Update { .. }) => Some("update"),
        Some(Cmd::Bridge { .. } | Cmd::McpBridge { .. }) => Some("bridge"),
        Some(Cmd::Voice { .. }) => Some("voice"),
        Some(Cmd::Runs {
            command: RunsCmd::Export { .. } | RunsCmd::Import { .. },
        }) => Some("export/import of local paths"),
        Some(Cmd::Remote { command })
            if !matches!(
                command,
                RemoteCmd::Add { .. } | RemoteCmd::List { .. } | RemoteCmd::Remove { .. }
            ) =>
        {
            Some("remote administration")
        }
        _ => None,
    };
    if let Some(feature) = feature {
        anyhow::bail!("{feature} is local-only; run `aether --local` on the host to use it");
    }
    Ok(())
}

fn run_with_runtime(
    future: impl std::future::Future<Output = anyhow::Result<i32>>,
) -> anyhow::Result<i32> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("tokio runtime")?;
    let result = runtime.block_on(future);
    // Orderly daemon shutdown and store cleanup finish before bounding leftover blocking work.
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    result
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod main_tests;
