use super::table::{Glyphs, cell, number};
use super::{AgentQuery, ArchiveTarget, acted, connect, sane};
use anyhow::bail;
use std::path::PathBuf;

pub async fn new_agent(
    socket: impl Into<aether_client::Endpoint>,
    name: Option<String>,
    model: Option<String>,
    json: bool,
) -> anyhow::Result<()> {
    let socket = socket.into();
    let chain = model
        .map(|model| super::ModelChain::parse(&model).ok_or_else(super::model_format_error))
        .transpose()?;
    let client = super::connect_or_start(&socket).await?;
    if let Some(name) = &name {
        refuse_live_name(&client, name).await?;
    }
    let agent = client
        .create_agent(super::CreateAgent {
            role: aether_core::agent::Role::ASSISTANT.into(),
            name,
            model: chain.as_ref().map(|c| c.primary.clone()),
            fallbacks: chain.map(|c| c.fallbacks).unwrap_or_default(),
            ..Default::default()
        })
        .await?;
    super::acted(
        json,
        &format!(
            "created taskless agent {}; use `aether task --owner {} OBJECTIVE`",
            agent.id, agent.id
        ),
        serde_json::to_value(&agent)?,
    )
}

/// A name resolves only while unique among live agents, so a second live
/// agent with it (the daemon trims names before storing) would make every later reference ambiguous.
async fn refuse_live_name(client: &aether_client::Client, name: &str) -> anyhow::Result<()> {
    let live = client
        .list_agents(AgentQuery {
            live_only: true,
            ..Default::default()
        })
        .await?;
    let Some(taken) = live.iter().find(|agent| agent.name == name.trim()) else {
        return Ok(());
    };
    debug_assert!(taken.is_live());
    Err(anyhow::Error::new(super::UsageError(format!(
        "a live agent is already named `{name}` ({}); choose another name",
        taken.id
    ))))
}

pub async fn agents(
    socket: impl Into<aether_client::Endpoint>,
    all: bool,
    json: bool,
    ascii: bool,
) -> anyhow::Result<()> {
    let socket = socket.into();
    let client = connect(&socket).await?;
    let rows = client
        .list_agents(AgentQuery {
            live_only: !all,
            // Cleared work is finished work, so only `--all` can reach it.
            include_archived: all,
            ..Default::default()
        })
        .await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    // An engine waits on approval mid-turn, so its status alone says running.
    let asking: std::collections::HashSet<_> = client
        .list_approvals()
        .await?
        .into_iter()
        .map(|approval| approval.agent_id)
        .collect();
    // The scheduler starts no turn while the disk is below its floor, so a
    // ready agent is waiting on that, not about to run.
    let status = client.status().await?;
    let disk_low = fresh_disk_low(&status);
    if let Some(note) = disk_status_note(&status) {
        eprintln!("{note}");
    }
    // Cache reads are their own column: folded into `in` they let a
    // cache-dominated total read as fresh input nobody had paid full price for.
    let glyphs = Glyphs::new(super::display_ascii(ascii)?);
    let head = |text: &str, width, right| cell(text, width, glyphs, right);
    println!(
        "{} {} {} {} {} {} {} task",
        head("id", 32, false),
        head("name", 14, false),
        head("status", 28, false),
        head("model", 28, false),
        head("in", 8, true),
        head("cached", 8, true),
        head("out", 8, true),
    );
    for a in rows {
        let holds = Holds {
            paused: a.paused,
            asking: asking.contains(&a.id),
            disk_low,
        };
        println!("{}", agent_row(&a, holds, glyphs));
    }
    Ok(())
}

/// Only a fresh, available disk reading can mark turns as held.
fn fresh_disk_low(status: &aether_protocol::DaemonStatus) -> bool {
    status.stale.is_none()
        && status
            .unavailable(aether_protocol::status_sections::LOW_DISK)
            .is_none()
        && status.low_disk.is_some()
}

/// Explain why the table cannot say whether turns wait on the disk.
fn disk_status_note(status: &aether_protocol::DaemonStatus) -> Option<String> {
    if let Some(reason) = status.unavailable(aether_protocol::status_sections::LOW_DISK) {
        return Some(format!(
            "note: disk unavailable: {}; whether new turns wait on the disk is not shown",
            super::sane(reason)
        ));
    }
    let stale = status.stale.as_ref()?;
    let figures = match stale.read_at {
        Some(at) => format!("figures from {} UTC", at.format("%H:%M:%S")),
        None => "figures not read yet".into(),
    };
    Some(format!(
        "note: the daemon's status is stale ({figures}); whether new turns wait on the disk is not shown"
    ))
}

fn agent_row(a: &aether_core::agent::Agent, holds: Holds, glyphs: Glyphs) -> String {
    let head = |text: &str, width, right| cell(text, width, glyphs, right);
    format!(
        "{} {} {} {} {} {} {} {}",
        head(&a.id.to_string(), 32, false),
        head(&a.name, 14, false),
        head(&agent_status_label(&a.status, holds, glyphs), 28, false),
        head(&a.chain().to_string(), 28, false),
        number(a.stats.usage.input_tokens, 8),
        number(a.stats.usage.cache_read_tokens, 8),
        number(a.stats.usage.output_tokens, 8),
        a.current_task.map(|t| t.to_string()).unwrap_or_default()
    )
}

/// What holds an agent back beyond its own status.
#[derive(Clone, Copy, Default)]
struct Holds {
    paused: bool,
    /// One of its approvals is pending.
    asking: bool,
    /// The daemon starts no turn until the disk has room again.
    disk_low: bool,
}

/// A pause is orthogonal to the status: a paused agent mid-turn is still
/// running, and saying only "paused" would be a lie.
fn agent_status_label(
    status: &aether_core::agent::AgentStatus,
    holds: Holds,
    glyphs: Glyphs,
) -> String {
    use aether_core::agent::{AgentStatus, BlockReason, WaitCondition};
    let on_approval = matches!(
        status,
        AgentStatus::Waiting {
            condition: WaitCondition::Approval { .. }
        }
    );
    let kind = if (holds.asking || on_approval) && !status.is_terminal() {
        "waiting: approval".to_owned()
    } else if holds.disk_low && matches!(status, AgentStatus::Ready) {
        "waiting: disk low".to_owned()
    } else if matches!(
        status,
        AgentStatus::Blocked {
            reason: BlockReason::Exhausted { .. }
        }
    ) {
        format!("{} {} exhausted", status.kind(), glyphs.separator())
    } else {
        status.kind().to_string()
    };
    debug_assert!(!kind.is_empty());
    if holds.paused {
        format!("{kind} {} paused", glyphs.separator())
    } else {
        kind
    }
}

/// Clear finished work out of the live view, or bring it back. The mark is
/// durable; nothing leaves the store, reports or replay.
pub async fn archive(
    socket: impl Into<aether_client::Endpoint>,
    target: Option<super::TargetRef>,
    all_finished: bool,
    undo: bool,
    json: bool,
) -> anyhow::Result<()> {
    let socket = socket.into();
    match (&target, all_finished) {
        (Some(_), true) => bail!("name an agent or a run, or --all-finished, not both"),
        (None, false) => bail!("usage: aether archive <agent|run> | --all-finished"),
        _ => {}
    }
    let client = connect(&socket).await?;
    let target = match target {
        Some(target) => target.resolve(&client, &socket).await?,
        None => ArchiveTarget::AllFinished,
    };
    let moved = client.archive(target, !undo).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&moved)?);
        return Ok(());
    }
    let verb = if undo { "restored" } else { "cleared" };
    println!("{verb} {} agent(s)", moved.len());
    for a in &moved {
        println!("  {} {}", a.id, sane(&a.name));
    }
    Ok(())
}

pub async fn send(
    socket: impl Into<aether_client::Endpoint>,
    agent: super::AgentRef,
    text: Vec<String>,
    images: Vec<PathBuf>,
    subtree: bool,
    json: bool,
) -> anyhow::Result<()> {
    let socket = socket.into();
    let text = super::text_from_process_stdin(text, images.is_empty())?;
    if text.trim().is_empty() && images.is_empty() {
        bail!("nothing to send: give the text as an argument, or pipe it in or use `-` for stdin");
    }
    super::input::check_text_fits("message", &text)?;
    if let Some(warning) = super::input::large_message_warning(&text) {
        eprintln!("{warning}");
    }
    // Read before connecting: a bad file is refused without a daemon.
    let attachments = images
        .iter()
        .map(|path| aether_client::images::read_image_file(path))
        .collect::<Result<Vec<_>, _>>()?;
    let client = connect(&socket).await?;
    let id = agent.resolve(&client, &socket).await?;
    if !subtree {
        let message = client
            .send_message_with_images(id, text, attachments)
            .await?;
        return acted(
            json,
            &format!("sent {message}"),
            serde_json::json!({"message": message, "to": id}),
        );
    }
    let deliveries = client
        .send_message_subtree_with_images(id, text, attachments)
        .await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&deliveries)?);
        return Ok(());
    }
    for d in &deliveries {
        println!("sent {} to {}", d.message, d.agent);
    }
    Ok(())
}

pub async fn cancel(
    socket: impl Into<aether_client::Endpoint>,
    agent: super::AgentRef,
    json: bool,
) -> anyhow::Result<()> {
    let socket = socket.into();
    let client = connect(&socket).await?;
    let id = agent.resolve(&client, &socket).await?;
    client
        .cancel(id, Some("cancelled from the command line".into()))
        .await?;
    acted(
        json,
        &format!(
            "cancellation requested for {id} and its live descendants (the daemon does not return the affected IDs)"
        ),
        serde_json::json!({"agent": id, "cancelled": true, "subtree": true}),
    )
}

pub async fn interrupt(
    socket: impl Into<aether_client::Endpoint>,
    agent: super::AgentRef,
    json: bool,
) -> anyhow::Result<()> {
    let socket = socket.into();
    let client = connect(&socket).await?;
    let id = agent.resolve(&client, &socket).await?;
    let was_running = client.interrupt(id).await?;
    let line = if was_running {
        format!("interrupted {id}; it waits for the next message")
    } else {
        format!("{id} has no turn running")
    };
    acted(
        json,
        &line,
        serde_json::json!({"agent": id, "was_running": was_running}),
    )
}

pub async fn trigger(
    socket: impl Into<aether_client::Endpoint>,
    agent: super::AgentRef,
    source: String,
    payload: String,
    json: bool,
) -> anyhow::Result<()> {
    let socket = socket.into();
    super::input::validate_trigger_source(&source)?;
    let payload = super::input::parse_trigger_payload(&payload)?;
    let client = connect(&socket).await?;
    let id = agent.resolve(&client, &socket).await?;
    client.trigger(id, source.clone(), payload).await?;
    acted(
        json,
        &format!("delivered trigger from {source} to {id}"),
        serde_json::json!({"agent": id, "source": source, "delivered": true}),
    )
}

/// Recreate a failed or cancelled agent from its last checkpoint.
pub async fn restart(
    socket: impl Into<aether_client::Endpoint>,
    agent: super::AgentRef,
    json: bool,
) -> anyhow::Result<()> {
    let socket = socket.into();
    let client = connect(&socket).await?;
    let id = agent.resolve(&client, &socket).await?;
    let fresh = client.restart(id).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&fresh)?);
        return Ok(());
    }
    println!("{} restarted as {} ({})", id, fresh.id, sane(&fresh.name));
    Ok(())
}

/// Wake a failed or completed agent in place, keeping its history and context.
pub async fn wake(
    socket: impl Into<aether_client::Endpoint>,
    agent: super::AgentRef,
    message: Option<String>,
    json: bool,
) -> anyhow::Result<()> {
    let socket = socket.into();
    let client = connect(&socket).await?;
    let id = agent.resolve(&client, &socket).await?;
    let woken = client.wake_with(id, message).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&woken)?);
        return Ok(());
    }
    let task = woken
        .current_task
        .map_or_else(String::new, |task| format!(" on task {task}"));
    println!(
        "{} ({}) woken{task}: now {}",
        woken.id,
        sane(&woken.name),
        woken.status.kind()
    );
    if let Some(via) = woken.paused_via {
        println!(
            "held by the subtree pause rooted at {via}: `aether resume {via} --subtree` lifts it, \
             or `aether resume {}` this agent alone",
            woken.id
        );
    }
    Ok(())
}

/// Pause an agent, or its whole live subtree (§3.1). Prints what it moved
/// and, for anything mid-turn, that the turn finishes first.
pub async fn pause(
    socket: impl Into<aether_client::Endpoint>,
    agent: super::AgentRef,
    subtree: bool,
    json: bool,
) -> anyhow::Result<()> {
    let socket = socket.into();
    let client = connect(&socket).await?;
    let id = agent.resolve(&client, &socket).await?;
    let (agents, mid_turn) = client.pause(id, subtree).await?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "paused": agents,
                "mid_turn": mid_turn,
            }))?
        );
        return Ok(());
    }
    if agents.is_empty() {
        // The pause is old news; the turn it caught is not.
        if mid_turn.is_empty() {
            println!("already paused");
        } else {
            println!("already paused · {} still finishing a turn", mid_turn.len());
        }
        return Ok(());
    }
    for a in &agents {
        let effect = if mid_turn.contains(&a.id) {
            "after the turn it is running"
        } else {
            "no turns until resumed"
        };
        println!("paused {} ({}) · {effect}", a.id, sane(&a.name));
    }
    Ok(())
}

/// Lift a pause, or clear a wait or an inspection the operator owns (§3.1).
pub async fn resume(
    socket: impl Into<aether_client::Endpoint>,
    agent: super::AgentRef,
    subtree: bool,
    json: bool,
) -> anyhow::Result<()> {
    let socket = socket.into();
    let client = connect(&socket).await?;
    let id = agent.resolve(&client, &socket).await?;
    let agents = client.resume(id, subtree).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&agents)?);
        return Ok(());
    }
    if agents.is_empty() {
        println!("nothing to resume");
    } else {
        for a in &agents {
            println!("resumed {} ({}) · {}", a.id, sane(&a.name), a.status.kind());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Glyphs, Holds, agent_status_label, disk_status_note, fresh_disk_low};
    use aether_core::agent::AgentStatus;

    fn status(stale: Option<serde_json::Value>) -> aether_protocol::DaemonStatus {
        status_with_disk(stale, false)
    }

    fn status_with_disk(
        stale: Option<serde_json::Value>,
        low: bool,
    ) -> aether_protocol::DaemonStatus {
        let low_disk = low.then(|| {
            serde_json::json!({
                "path": "/store", "available_bytes": 1u64 << 30,
                "floor_bytes": 5u64 << 30, "since": "2026-11-01T00:00:00Z",
            })
        });
        serde_json::from_value(serde_json::json!({
            "instance_id": "i", "version": "test", "pid": 42, "started_at": "2026-11-01T00:00:00Z",
            "last_seq": 0, "agents_live": 0, "agents_running": 0, "agents_waiting": 0,
            "agents_blocked": 0, "tasks_active": 0, "pending_approvals": 0,
            "usage_total": aether_core::model::Usage::default(), "mcp": [], "providers": [],
            "stale": stale, "low_disk": low_disk,
        }))
        .expect("daemon status")
    }

    #[test]
    fn an_unavailable_disk_read_omits_the_hold_and_explains_why() {
        let mut status = status_with_disk(None, true);
        status
            .unavailable
            .push(aether_protocol::UnavailableSection {
                section: aether_protocol::status_sections::LOW_DISK.into(),
                reason: "store busy".into(),
            });
        assert!(!fresh_disk_low(&status));
        let note = disk_status_note(&status).expect("unavailable note");
        assert!(note.contains("disk unavailable: store busy"), "{note}");
        assert!(note.contains("not shown"), "{note}");
    }

    /// Only a fresh status sets the hold; a stale one, read or not, never does.
    #[test]
    fn only_a_fresh_status_marks_the_disk_low() {
        let read = || {
            Some(serde_json::json!({
                "read_at": "2026-11-01T13:44:05Z", "waited_ms": 3000,
            }))
        };
        let unread = || Some(serde_json::json!({ "waited_ms": 3000 }));
        assert!(fresh_disk_low(&status_with_disk(None, true)));
        assert!(!fresh_disk_low(&status_with_disk(None, false)));
        assert!(!fresh_disk_low(&status_with_disk(read(), true)));
        assert!(!fresh_disk_low(&status_with_disk(unread(), true)));
        assert!(!fresh_disk_low(&status_with_disk(unread(), false)));
    }

    #[test]
    fn a_stale_status_is_named_with_its_read_time_and_a_fresh_one_is_not() {
        assert_eq!(disk_status_note(&status(None)), None);
        let unread = status(Some(serde_json::json!({ "waited_ms": 3000 })));
        let note = disk_status_note(&unread).expect("note");
        assert!(note.contains("figures not read yet"), "{note}");
        let read = status(Some(serde_json::json!({
            "read_at": "2026-11-01T13:44:05Z", "waited_ms": 3000,
        })));
        let note = disk_status_note(&read).expect("note");
        assert!(note.contains("figures from 13:44:05 UTC"), "{note}");
    }

    #[test]
    fn a_ready_agent_on_a_low_disk_says_it_waits_for_the_disk() {
        let glyphs = Glyphs::new(false);
        let low = Holds {
            disk_low: true,
            ..Holds::default()
        };
        assert_eq!(
            agent_status_label(&AgentStatus::Ready, low, glyphs),
            "waiting: disk low"
        );
        assert_eq!(
            agent_status_label(&AgentStatus::Ready, Holds::default(), glyphs),
            "ready"
        );
        let running = agent_status_label(&AgentStatus::Running, low, glyphs);
        assert_eq!(running, "running", "a turn already started keeps running");
        let paused = Holds {
            paused: true,
            ..low
        };
        assert_eq!(
            agent_status_label(&AgentStatus::Ready, paused, glyphs),
            "waiting: disk low · paused"
        );
    }
}
