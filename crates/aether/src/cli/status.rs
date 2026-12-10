use super::units;
use super::{AgentId, ApprovalDefault, PathBuf, connect, health_segments, sane};
use aether_core::time::{Timestamp, now};
use aether_protocol::status_sections;
use anyhow::Context as _;

pub async fn status(
    socket: impl Into<aether_client::Endpoint>,
    explicit_socket: bool,
    json: bool,
) -> anyhow::Result<()> {
    let socket = socket.into();
    let client = connect(&socket).await.map_err(|error| {
        match socket
            .local_path()
            .and_then(|_| aether_core::crash::problem(&aether_protocol::paths::store_path()))
        {
            Some(problem) => error.context(problem),
            None => error,
        }
    })?;
    let s = client.status().await?;
    let installed = env!("CARGO_PKG_VERSION");
    let local = LocalInstall {
        // Only a daemon on this machine runs a build of this installation.
        installed: socket.local_path().map(|_| installed),
        version: version_line(&socket, &s.version, installed, explicit_socket),
    };
    println!("{}", status_text(&s, &local, json, now())?);
    Ok(())
}

/// What this installation adds to a local daemon's status; empty for a
/// remote one, which runs a binary of its own.
#[derive(Default)]
struct LocalInstall<'a> {
    installed: Option<&'a str>,
    version: Option<String>,
}

/// Exact values for `--json`, scaled ones for a person.
fn status_text(
    s: &aether_protocol::DaemonStatus,
    local: &LocalInstall<'_>,
    json: bool,
    at: Timestamp,
) -> anyhow::Result<String> {
    debug_assert_eq!(
        local.installed.is_some(),
        local.version.is_some(),
        "a local daemon has both an installed version and a version line"
    );
    if json {
        let mut value = serde_json::to_value(s)?;
        if let Some(installed) = local.installed {
            value
                .as_object_mut()
                .context("the daemon status is not a JSON object")?
                .insert("installed_version".to_owned(), installed.into());
        }
        return Ok(serde_json::to_string_pretty(&value)?);
    }
    Ok(human_status(s, local.version.as_deref(), at).join("\n"))
}

/// The status a person reads: scaled units and one qualifier per line,
/// where `--json` keeps every exact value.
fn human_status(
    s: &aether_protocol::DaemonStatus,
    version: Option<&str>,
    at: Timestamp,
) -> Vec<String> {
    let mut out: Vec<String> = match s.unavailable(status_sections::PROBLEMS) {
        Some(reason) => vec![format!("problems unavailable: {}", sane(reason))],
        None => s
            .problems
            .iter()
            .map(|problem| format!("Needs attention: {}", sane(problem)))
            .collect(),
    };
    out.push(format!(
        "aetherd {} (pid {}) instance {}",
        sane(&s.version),
        s.pid,
        sane(&s.instance_id)
    ));
    if let Some(versions) = version {
        out.push(format!("version  {}", sane(versions)));
    }
    out.push(format!("started  {}", s.started_at.to_rfc3339()));
    if let Some(bridge) = &s.bridge {
        out.push(format!("bridge   {}", sane(bridge)));
    }
    out.push(format!(
        "model    {}",
        match &s.default_model {
            Some(model) => sane(&model.to_string()),
            None if still_probing(s) => "starting (the daemon is still detecting providers)".into(),
            None => "none configured".into(),
        }
    ));
    out.extend(summary_lines(s));
    out.extend(activity_lines(s, at));
    debug_assert!(out.iter().all(|line| !line.is_empty()));
    out
}

fn section_value(
    s: &aether_protocol::DaemonStatus,
    section: &str,
    available: impl FnOnce() -> String,
) -> String {
    s.unavailable(section)
        .map_or_else(available, |reason| format!("unavailable: {}", sane(reason)))
}

fn summary_lines(s: &aether_protocol::DaemonStatus) -> Vec<String> {
    let mut out = vec![
        format!(
            "agents   {}",
            section_value(s, status_sections::LIVE_AGENTS, || format!(
                "{} live · {} running · {} waiting · {} blocked ({} suspended) · {} paused",
                s.agents_live,
                s.agents_running,
                s.agents_waiting,
                s.agents_blocked,
                s.agents_suspended,
                s.agents_paused
            ))
        ),
        format!(
            "tasks    {} · {}",
            match s.unavailable(status_sections::TASKS_ACTIVE) {
                Some(reason) => format!("active unavailable: {}", sane(reason)),
                None => format!("{} active", s.tasks_active),
            },
            match s.unavailable(status_sections::PENDING_APPROVALS) {
                Some(reason) => format!("approvals pending unavailable: {}", sane(reason)),
                None => format!("{} approvals pending", s.pending_approvals),
            }
        ),
    ];
    if let Some(reason) = s.unavailable(status_sections::LOW_DISK) {
        out.push(format!("disk     unavailable: {}", sane(reason)));
    } else if let Some(low) = &s.low_disk {
        out.push(disk_line(low, s.stale.as_ref()));
    }
    if let Some(writes) = &s.writes {
        out.push(writes_line(writes));
    }
    out.push(limits_line(s));
    if let Some(slice) = &s.agent_slice {
        out.push(format!("slice    {}", sane(slice)));
    }
    out.push(approval_line(s));
    out
}

/// The disk hold. A stale status carries the reading of an earlier read,
/// so the line says when it held instead of presenting it as current.
fn disk_line(
    low: &aether_core::disk::LowDisk,
    stale: Option<&aether_protocol::StatusStale>,
) -> String {
    let gib = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
    let freshness = match stale {
        None => String::new(),
        Some(stale) => match stale.read_at {
            Some(read_at) => format!(" (as of {}, status stale)", read_at.to_rfc3339()),
            None => " (status stale)".to_owned(),
        },
    };
    format!(
        "disk     LOW{freshness} · {:.1} GiB free on the filesystem of {}, floor {:.1} GiB, since {} · new turns wait",
        gib(low.available_bytes),
        sane(&low.path),
        gib(low.floor_bytes),
        low.since.to_rfc3339()
    )
}

/// What the store wrote since the daemon started, and the three kinds of
/// record that wrote most of it: the first place to look when the disk is busy.
/// The daemon has started but not yet found its engines and default model.
fn still_probing(s: &aether_protocol::DaemonStatus) -> bool {
    s.engines == [aether_protocol::ENGINES_STARTING]
}

fn writes_line(writes: &aether_core::write_stats::WriteStats) -> String {
    let mib = |bytes: u64| bytes as f64 / (1u64 << 20) as f64;
    let mut line = format!(
        "writes   {:.1} MiB in {} rows",
        mib(writes.total_bytes),
        writes.total_rows
    );
    if let Some(db) = writes.db_bytes {
        line.push_str(&format!(" · db {:.1} MiB", mib(db)));
    }
    if let Some(wal) = writes.wal_bytes {
        line.push_str(&format!(" · wal {:.1} MiB", mib(wal)));
    }
    let heaviest: Vec<String> = writes
        .kinds
        .iter()
        .filter(|kind| kind.bytes > 0)
        .take(3)
        .map(|kind| {
            let share = kind.bytes as f64 * 100.0 / writes.total_bytes.max(1) as f64;
            format!("{} {share:.0}%", sane(&kind.kind))
        })
        .collect();
    if !heaviest.is_empty() {
        line.push_str(&format!(" · {}", heaviest.join(", ")));
    }
    line
}

fn limits_line(s: &aether_protocol::DaemonStatus) -> String {
    // The engine cap and the run budget bound burn rate directly, so say
    // where the daemon stands against both. Their own line: the `engines`
    // line below lists what is installed, which is a different question.
    format!(
        "limits   {} turns global · engines {} · run budget {} · hard stop {}",
        s.max_concurrent_turns
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".into()),
        match s.max_concurrent_engine_turns {
            Some(cap) => format!("{}/{cap}", s.engine_turns_running),
            None => format!("{} running · uncapped", s.engine_turns_running),
        },
        run_budget_text(s),
        hard_stop_text(s)
    )
}

fn run_budget_text(s: &aether_protocol::DaemonStatus) -> String {
    let Some(budget) = s.run_budget_usd else {
        return "none".to_owned();
    };
    section_value(s, status_sections::RUNS, || {
        match s
            .runs
            .iter()
            .max_by(|a, b| a.usage.cost_usd.total_cmp(&b.usage.cost_usd))
        {
            Some(worst) => format!("{} of ${budget}, highest live run", worst.usage.cost_line()),
            None => format!("${budget}, no live run"),
        }
    })
}

fn hard_stop_text(s: &aether_protocol::DaemonStatus) -> String {
    let mut limits = Vec::new();
    if let Some(usd) = s.run_hard_stop_usd {
        limits.push(format!("${usd}"));
    }
    if let Some(tokens) = s.run_hard_stop_tokens {
        limits.push(format!("{tokens} tokens"));
    }
    if limits.is_empty() {
        return "none".to_owned();
    }
    limits.join(" or ")
}

fn approval_line(s: &aether_protocol::DaemonStatus) -> String {
    format!(
        "approval {}",
        if s.yolo {
            "yolo daemon-wide · approvals off for every agent, no per-agent override".to_owned()
        } else {
            format!(
                "new agents: {}{}",
                s.approval_default,
                if s.approval_default == ApprovalDefault::Yolo {
                    " (auto-approve; scope and backend are the boundary)"
                } else {
                    " (external side effects are gated)"
                }
            )
        }
    )
}

/// What the daemon has spent and is running: usage, engines, runs, holdings.
fn activity_lines(s: &aether_protocol::DaemonStatus, at: Timestamp) -> Vec<String> {
    let mut out = Vec::new();
    out.push(format!(
        "usage    {}",
        section_value(s, status_sections::USAGE_TOTAL, || format!(
            "{} · {}",
            s.usage_total.tokens_line(units::tokens),
            s.usage_total.cost_and_estimate_line()
        ))
    ));
    out.push(format!(
        "engines  {}",
        if s.engines.is_empty() {
            "none (install claude or codex for subscription access)".to_owned()
        } else if still_probing(s) {
            "starting (the daemon is still detecting engines)".to_owned()
        } else {
            sane(&s.engines.join(" · "))
        }
    ));
    out.push(format!("mcp      {}", render_mcp_summary(&s.mcp)));
    if let Some(line) = providers_line(s) {
        out.push(line);
    }
    if let Some(reason) = s.unavailable(status_sections::RUNS) {
        out.push(format!("runs     unavailable: {}", sane(reason)));
    } else {
        out.extend(run_lines(&s.runs, at));
    }
    for holding in &s.resource_leases {
        out.push(format!(
            "holding  {} · {}{}",
            holding.agent,
            sane(
                &holding
                    .keys
                    .iter()
                    .map(|k| k.0.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            if holding.quarantined {
                " · quarantined, awaiting inspection"
            } else {
                ""
            }
        ));
    }
    out.push(format!("events   {}", s.last_seq));
    out
}

fn providers_line(s: &aether_protocol::DaemonStatus) -> Option<String> {
    if let Some(reason) = s.unavailable(status_sections::PROVIDERS) {
        return Some(format!("providers unavailable: {}", sane(reason)));
    }
    if s.providers.is_empty() {
        return None;
    }
    let rows: Vec<String> = s
        .providers
        .iter()
        .map(|p| format!("{} {}", sane(&p.provider), health_segments(p).join(" · ")))
        .collect();
    Some(format!("providers {}", rows.join("\n          ")))
}

/// Runs `aether status` lists one per line; the rest are summed up in one.
const RUN_LINES: usize = 10;

/// The runs spending now first, then the dearest so far, at most
/// [`RUN_LINES`] of them; `--json` keeps every run.
fn run_lines(runs: &[aether_core::budget::RunSummary], at: Timestamp) -> Vec<String> {
    let mut ranked: Vec<_> = runs.iter().collect();
    ranked.sort_by(|a, b| {
        b.rate_usd_per_hour
            .total_cmp(&a.rate_usd_per_hour)
            .then(b.usage.cost_usd.total_cmp(&a.usage.cost_usd))
    });
    let shown = ranked.len().min(RUN_LINES);
    let mut out: Vec<String> = ranked[..shown].iter().map(|r| run_line(r, at)).collect();
    let rest = &ranked[shown..];
    if !rest.is_empty() {
        let idle = rest.iter().filter(|r| r.rate_usd_per_hour <= 0.0).count();
        out.push(format!(
            "runs     +{} more, {idle} of them idle · `aether status --json` lists every run",
            rest.len()
        ));
    }
    debug_assert!(out.len() <= RUN_LINES + 1);
    debug_assert_eq!(out.len(), runs.len().min(RUN_LINES + 1));
    out
}

/// One run's spend, then its recent rate and where that leads within the
/// hour. An idle run forecasts nothing, and the cost qualifier is said once.
fn run_line(r: &aether_core::budget::RunSummary, at: Timestamp) -> String {
    debug_assert!(r.agents_live <= r.agents, "live agents are among the run's");
    debug_assert!(
        r.rate_usd_per_hour >= 0.0,
        "a rate of spend is never negative"
    );
    let mut line = format!(
        "run      {} · {} live of {} agents · {} spent",
        r.run,
        r.agents_live,
        r.agents,
        r.usage.cost_and_estimate_line()
    );
    if r.rate_usd_per_hour > 0.0 {
        let by = (at + chrono::Duration::hours(1)).with_timezone(&chrono::Local);
        // Past the receipt walk's cap the rate is read from the newest receipts alone: a floor.
        let approx = if r.rate_approximate {
            "at least"
        } else {
            aether_core::model::Usage::APPROX
        };
        line.push_str(&format!(
            " · {approx} ${:.2}/h now · {approx} ${:.2} total by {}",
            r.rate_usd_per_hour,
            r.forecast_usd_next_hour,
            by.format("%H:%M"),
        ));
    }
    line
}

/// The daemon's version beside this binary's, and what restarts it when they
/// differ. `None` for a remote daemon, which runs a binary of its own.
fn version_line(
    endpoint: &aether_client::Endpoint,
    running: &str,
    installed: &str,
    explicit_socket: bool,
) -> Option<String> {
    endpoint.local_path()?;
    let versions = crate::doctor::running_versus_installed(running, installed);
    if running == installed {
        return Some(versions);
    }
    let aether = endpoint.command_hint(explicit_socket);
    Some(format!(
        "{versions} · the daemon keeps its build until `{aether} stop`; `{aether}` then starts \
         {installed}"
    ))
}

/// One line for the status header: how many servers are usable, and what is
/// wrong with the rest.
fn render_mcp_summary(servers: &[aether_core::mcp::McpServerHealth]) -> String {
    use aether_core::mcp::McpServerState;
    if servers.is_empty() {
        return "none configured".to_owned();
    }
    let ready = servers
        .iter()
        .filter(|s| s.state == McpServerState::Ready)
        .count();
    let tools: usize = servers.iter().map(|s| s.tools.len()).sum();
    let mut line = format!("{ready}/{} ready · {tools} tools", servers.len());
    for failed in servers.iter().filter(|s| s.state != McpServerState::Ready) {
        line.push_str(&format!(
            " · {} {}",
            sane(&failed.name),
            sane(failed.error.as_deref().unwrap_or("not contacted"))
        ));
    }
    line
}

/// How a server authenticates, naming the token variable and never a value.
fn render_mcp_auth(auth: &aether_core::mcp::McpAuth) -> String {
    use aether_core::mcp::McpAuthState;
    let variable = &auth.token_env;
    match auth.state {
        McpAuthState::Token => format!("token from {variable}"),
        McpAuthState::AuthFailed => format!("auth_failed: {variable} is unset; not connected"),
        McpAuthState::Anonymous => {
            format!("no token: {variable} is unset and auth is optional")
        }
    }
}

/// Configured MCP servers, optionally reconnecting first.
pub async fn mcp_list(
    socket: impl Into<aether_client::Endpoint>,
    refresh: bool,
    server: Option<String>,
    json: bool,
) -> anyhow::Result<()> {
    let socket = socket.into();
    use aether_core::mcp::McpServerState;
    let client = connect(&socket).await?;
    let servers = client.mcp_servers(refresh, server).await?;
    if json {
        println!("{}", serde_json::to_string(&servers)?);
        return Ok(());
    }
    if servers.is_empty() {
        println!("no MCP servers configured ([[mcp.servers]] in config.toml)");
        return Ok(());
    }
    for s in &servers {
        let state = match s.state {
            _ if s.auth_failed() => "auth_failed",
            McpServerState::Ready => "ready",
            McpServerState::Failed => "failed",
            McpServerState::Unknown => "not contacted",
        };
        println!("{}  {}  {}", sane(&s.name), state, sane(&s.transport));
        if let Some(auth) = &s.auth {
            println!("  auth: {}", sane(&render_mcp_auth(auth)));
        }
        if let Some(error) = &s.error {
            println!("  error: {}", sane(error));
        }
        for tool in &s.tools {
            let declared = if tool.declared { "" } else { " (inferred)" };
            println!(
                "  {}  {:?}{declared}",
                sane(&tool.qualified_name),
                tool.side_effect
            );
        }
    }
    Ok(())
}

/// Serve Aether's own surface over MCP. Stdio is the default; HTTP needs a
/// token, taken from the environment so it never lands in a config file.
pub async fn mcp_serve(
    socket: impl Into<aether_client::Endpoint>,
    http: Option<std::net::SocketAddr>,
    token_env: String,
    allow_remote: bool,
) -> anyhow::Result<()> {
    let socket = socket.into();
    let sink = aether_client::mcp::DaemonSink(connect(&socket).await?);
    let Some(addr) = http else {
        // stdout is the protocol channel: the log must go to a file.
        let _guard = crate::logging::init("aether-mcp.log", false)?;
        return aether_client::mcp::stdio::serve(
            &sink,
            tokio::io::BufReader::new(tokio::io::stdin()),
            tokio::io::stdout(),
        )
        .await;
    };
    // Over HTTP stdout is not the protocol channel, so the warnings this path
    // emits - a non-loopback bind, a refused connection - can be seen.
    let _guard = crate::logging::init("aether-mcp.log", true)?;
    let token = std::env::var(&token_env)
        .ok()
        .filter(|t| !t.trim().is_empty())
        .with_context(|| format!("{token_env} is unset; the MCP HTTP endpoint requires a token"))?;
    let shutdown = tokio_util::sync::CancellationToken::new();
    let stopping = shutdown.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            stopping.cancel();
        }
    });
    let config = aether_client::mcp::http::HttpConfig {
        addr,
        token,
        allow_remote,
    };
    aether_client::mcp::http::serve(std::sync::Arc::new(sink), config, shutdown, |bound| {
        println!("aether mcp serve listening on http://{bound}");
    })
    .await
}

pub async fn mcp_bridge(socket: PathBuf, agent: String, token: String) -> anyhow::Result<()> {
    let _guard = crate::logging::init("aether-bridge.log", false)?;
    let id: AgentId = agent.parse().context("invalid agent id")?;
    aether_engine::bridge::run(socket, id, token).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use aether_core::id::RunId;
    use serde_json::json;

    /// A daemon that cached 5.98B tokens and runs two runs: one billing
    /// $12/h now with part of its cost unknown, one idle since long ago.
    fn fixture(at: Timestamp) -> aether_protocol::DaemonStatus {
        let usage = |cost: f64, complete: bool| {
            json!({
                "input_tokens": 1_234_567, "output_tokens": 89_012,
                "cache_read_tokens": 5_981_893_206_u64, "cache_write_tokens": 0,
                "cost_usd": cost, "cost_complete": complete,
                "cost_gap": if complete { None } else { Some("interrupted") },
            })
        };
        serde_json::from_value(json!({
            "instance_id": "i", "version": "1", "pid": 7, "started_at": at,
            "last_seq": 42, "agents_live": 2, "agents_running": 1,
            "agents_waiting": 1, "agents_blocked": 0, "tasks_active": 1,
            "pending_approvals": 0, "usage_total": usage(855.18, false),
            "runs": [
                {"run": RunId::new(), "agents": 3, "agents_live": 1,
                 "usage": usage(843.18, false), "started_at": at,
                 "rate_usd_per_hour": 12.0, "forecast_usd_next_hour": 855.18},
                {"run": RunId::new(), "agents": 1, "agents_live": 1,
                 "usage": usage(12.0, true), "started_at": at,
                 "rate_usd_per_hour": 0.0, "forecast_usd_next_hour": 12.0},
            ],
        }))
        .expect("the fixture is a valid status")
    }

    #[test]
    fn unavailable_sections_replace_figures_but_keep_fresh_sections() {
        let at = aether_core::time::now();
        let mut status = fixture(at);
        status.run_budget_usd = Some(1000.0);
        status.problems = vec!["old failure".into()];
        for section in [
            status_sections::LIVE_AGENTS,
            status_sections::USAGE_TOTAL,
            status_sections::RUNS,
            status_sections::TASKS_ACTIVE,
            status_sections::PENDING_APPROVALS,
            status_sections::LOW_DISK,
            status_sections::PROVIDERS,
            status_sections::PROBLEMS,
        ] {
            status
                .unavailable
                .push(aether_protocol::UnavailableSection {
                    section: section.into(),
                    reason: status_sections::TIMED_OUT.into(),
                });
        }
        let text = status_text(&status, &LocalInstall::default(), false, at).expect("renders");
        for line in [
            "agents   unavailable: timed out",
            "usage    unavailable: timed out",
            "runs     unavailable: timed out",
            "disk     unavailable: timed out",
            "providers unavailable: timed out",
            "problems unavailable: timed out",
            "tasks    active unavailable: timed out · approvals pending unavailable: timed out",
        ] {
            assert!(text.contains(line), "{text}");
        }
        assert!(!text.contains('$') && !text.contains("run      "), "{text}");
        assert!(!text.contains("old failure"), "{text}");
        assert!(
            text.contains("events   42") && text.contains("aetherd 1 (pid 7)"),
            "{text}"
        );
        status
            .unavailable
            .retain(|entry| entry.section != status_sections::TASKS_ACTIVE);
        status.unavailable[0].reason = "store busy".into();
        status.runs.clear();
        let text = status_text(&status, &LocalInstall::default(), false, at).expect("renders");
        assert!(
            text.contains("tasks    1 active · approvals pending unavailable: timed out"),
            "{text}"
        );
        assert!(text.contains("agents   unavailable: store busy"), "{text}");
        assert!(!text.contains("no live run"), "{text}");
    }

    #[test]
    fn shows_the_agents_slice_when_the_daemon_reports_one() {
        let at = aether_core::time::now();
        let mut status = fixture(at);
        let text = status_text(&status, &LocalInstall::default(), false, at).expect("renders");
        assert!(!text.contains("slice    "), "{text}");
        status.agent_slice = Some(
            "aether-agents.slice CPUWeight=20 IOWeight=20 MemoryHigh=8G; \
             MemoryHigh throttling (memory.events high increased by 15 to 11982200)"
                .into(),
        );
        let text = status_text(&status, &LocalInstall::default(), false, at).expect("renders");
        assert!(
            text.contains(
                "\nslice    aether-agents.slice CPUWeight=20 IOWeight=20 MemoryHigh=8G; \
                 MemoryHigh throttling (memory.events high increased by 15 to 11982200)\n"
            ),
            "{text}"
        );
        let json = status_text(&status, &LocalInstall::default(), true, at).expect("renders");
        let value: serde_json::Value = serde_json::from_str(&json).expect("JSON");
        assert_eq!(value["agent_slice"], json!(status.agent_slice));
    }

    #[test]
    fn json_keeps_unavailable_sections_and_reasons() {
        let at = aether_core::time::now();
        let mut status = fixture(at);
        status
            .unavailable
            .push(aether_protocol::UnavailableSection {
                section: status_sections::USAGE_TOTAL.into(),
                reason: status_sections::TIMED_OUT.into(),
            });
        let text = status_text(&status, &LocalInstall::default(), true, at).expect("renders");
        let value: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(
            value["unavailable"],
            json!([{"section": "usage_total", "reason": "timed out"}])
        );
        assert_eq!(value, serde_json::to_value(status).expect("serializes"));
    }

    #[test]
    fn status_usage_places_cache_writes_between_input_and_cached_tokens() {
        let at = aether_core::time::now();
        let mut status = fixture(at);
        status.usage_total.cache_write_tokens = 42;
        let lines = activity_lines(&status, at);
        assert!(
            lines[0]
                .starts_with("usage    1.23M in · 42 cache-write · 5.98B cached · 89.0k out · ")
        );
        assert!(!lines[0].contains("5981893206"));
    }

    #[test]
    fn a_person_reads_scaled_tokens_and_one_qualifier_per_run() {
        let at = aether_core::time::now();
        let text = status_text(&fixture(at), &LocalInstall::default(), false, at).expect("renders");
        assert!(
            text.contains("usage    1.23M in · 0 cache-write · 5.98B cached · 89.0k out"),
            "{text}"
        );
        assert!(!text.contains("5981893206"), "{text}");
        let runs: Vec<&str> = text.lines().filter(|l| l.starts_with("run ")).collect();
        assert_eq!(runs.len(), 2, "{text}");
        let by = (at + chrono::Duration::hours(1)).with_timezone(&chrono::Local);
        assert!(
            runs[0].ends_with(&format!(
                "≥ $843.1800 (interrupted run, cost unknown) spent · ≈ $12.00/h now · ≈ $855.18 total by {}",
                by.format("%H:%M")
            )),
            "{}",
            runs[0]
        );
        assert_eq!(runs[0].matches("cost unknown").count(), 1, "{}", runs[0]);
        assert!(
            runs[1].ends_with("$12.0000 spent"),
            "an idle run forecasts nothing: {}",
            runs[1]
        );
    }

    #[test]
    fn fifty_runs_print_the_busiest_and_sum_up_the_rest() {
        let at = aether_core::time::now();
        let mut status = fixture(at);
        let (busy, idle) = (status.runs[0].clone(), status.runs[1].clone());
        status.runs = std::iter::repeat_n(idle, 49).collect();
        status.runs.insert(30, busy);
        let text = status_text(&status, &LocalInstall::default(), false, at).expect("renders");
        let runs: Vec<&str> = text.lines().filter(|l| l.starts_with("run")).collect();
        assert_eq!(runs.len(), RUN_LINES + 1, "{text}");
        assert!(
            runs[0].contains("$12.00/h now"),
            "the spending run leads: {text}"
        );
        assert_eq!(
            runs[RUN_LINES],
            "runs     +40 more, 40 of them idle · `aether status --json` lists every run"
        );
        let json = status_text(&status, &LocalInstall::default(), true, at).expect("renders");
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(value["runs"].as_array().map(Vec::len), Some(50));
    }

    #[test]
    fn a_daemon_still_probing_reads_as_starting_not_as_missing() {
        let at = aether_core::time::now();
        let mut status = fixture(at);
        status.engines = vec![aether_protocol::ENGINES_STARTING.to_owned()];
        let text = status_text(&status, &LocalInstall::default(), false, at).expect("renders");
        assert!(text.contains("engines  starting"), "{text}");
        assert!(text.contains("model    starting"), "{text}");
        assert!(!text.contains("model    none"), "{text}");
        status.engines.clear();
        let text = status_text(&status, &LocalInstall::default(), false, at).expect("renders");
        assert!(text.contains("engines  none"), "{text}");
        assert!(text.contains("model    none configured"), "{text}");
    }

    #[test]
    fn a_stale_status_dates_its_disk_hold_and_a_fresh_one_does_not() {
        let at = aether_core::time::now();
        let read_at = at - chrono::Duration::seconds(90);
        let mut status = fixture(at);
        status.low_disk = Some(aether_core::disk::LowDisk {
            path: "/data".into(),
            available_bytes: 1 << 30,
            floor_bytes: 2 << 30,
            since: read_at,
        });
        let disk_of = |status: &aether_protocol::DaemonStatus| {
            let lines = human_status(status, None, at);
            lines
                .into_iter()
                .find(|l| l.starts_with("disk "))
                .expect("a disk line")
        };
        let tail = format!(
            "1.0 GiB free on the filesystem of /data, floor 2.0 GiB, since {} · new turns wait",
            read_at.to_rfc3339()
        );
        assert_eq!(disk_of(&status), format!("disk     LOW · {tail}"));

        status.stale = Some(aether_protocol::StatusStale {
            read_at: Some(read_at),
            waited_ms: 5_000,
        });
        assert_eq!(
            disk_of(&status),
            format!(
                "disk     LOW (as of {}, status stale) · {tail}",
                read_at.to_rfc3339()
            )
        );

        status.stale = Some(aether_protocol::StatusStale {
            read_at: None,
            waited_ms: 5_000,
        });
        assert_eq!(
            disk_of(&status),
            format!("disk     LOW (status stale) · {tail}")
        );
    }

    #[test]
    fn json_keeps_every_exact_value() {
        let at = aether_core::time::now();
        let status = fixture(at);
        let text = status_text(&status, &LocalInstall::default(), true, at).expect("renders");
        let value: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(value, serde_json::to_value(&status).expect("serializes"));
        assert_eq!(value["usage_total"]["cache_read_tokens"], 5_981_893_206_u64);
        assert_eq!(value["usage_total"]["input_tokens"], 1_234_567);
        assert_eq!(value["runs"][0]["rate_usd_per_hour"], 12.0);
        assert_eq!(value["runs"][0]["forecast_usd_next_hour"], 855.18);
        assert_eq!(value["runs"][1]["rate_usd_per_hour"], 0.0);
    }

    #[test]
    fn a_local_daemon_names_the_installed_version_in_both_forms() {
        let at = aether_core::time::now();
        let status = fixture(at);
        let local = LocalInstall {
            installed: Some("2"),
            version: Some("running 1 · installed 2".to_owned()),
        };
        let text = status_text(&status, &local, false, at).expect("renders");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[1], "version  running 1 · installed 2", "{text}");
        let json = status_text(&status, &local, true, at).expect("renders");
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(value["installed_version"], "2");
        assert_eq!(value["version"], "1");
    }

    #[test]
    fn writes_name_the_heaviest_kinds_and_the_file_sizes() {
        let at = aether_core::time::now();
        let mut status = fixture(at);
        let kind = |name: &str, rows: u64, bytes: u64| aether_core::write_stats::KindWrites {
            kind: name.into(),
            rows,
            bytes,
        };
        status.writes = Some(aether_core::write_stats::WriteStats {
            since: Some(at),
            total_rows: 30,
            total_bytes: 4 << 20,
            kinds: vec![
                kind("table:agents", 10, 3 << 20),
                kind("agent.usage_updated", 10, 1 << 20),
                kind("tool.started", 10, 0),
            ],
            db_bytes: Some(64 << 20),
            wal_bytes: Some(1 << 20),
        });
        let text = status_text(&status, &LocalInstall::default(), false, at).expect("renders");
        let line = text
            .lines()
            .find(|line| line.starts_with("writes "))
            .unwrap_or_else(|| panic!("a writes line: {text}"));
        assert_eq!(
            line,
            "writes   4.0 MiB in 30 rows · db 64.0 MiB · wal 1.0 MiB · table:agents 75%, agent.usage_updated 25%"
        );
        let json = status_text(&status, &LocalInstall::default(), true, at).expect("renders");
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(value["writes"]["total_bytes"], 4 << 20);
        assert_eq!(value["writes"]["kinds"][1]["kind"], "agent.usage_updated");
    }
}
