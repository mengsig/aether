//! `aether stop`: ask the daemon to stop, then wait, within one limit for
//! the whole stop, for the very process that accepted to exit.

use super::super::{Client, ClientError, Path, PathBuf, acted, connect, sane};
use crate::daemon_stop::{Exit, Peer};
use anyhow::Context as _;
use std::time::Duration;
use tokio::time::Instant;

/// Exit status of a stop the daemon accepted but did not finish within its
/// limit, distinct from 1 for a stop that failed.
const STOP_TIMED_OUT_EXIT: i32 = 124;
/// How often a stop checks whether the daemon has released its lock.
const STOP_POLL: Duration = Duration::from_millis(50);
/// The longest a handshake may take, whatever the limit of the stop.
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(5);

/// The one limit of a stop, counted from its start: the handshake, the
/// request and the wait for the exit all come out of it.
pub(crate) struct StopBudget {
    started: Instant,
    limit: Duration,
}

impl StopBudget {
    pub(crate) fn start(limit: Duration) -> Self {
        assert!(
            limit <= Duration::from_secs(3600),
            "--timeout is bounded, so the deadline cannot overflow"
        );
        Self {
            started: Instant::now(),
            limit,
        }
    }

    /// A zero limit returns once the daemon accepted, without waiting.
    fn waits(&self) -> bool {
        !self.limit.is_zero()
    }

    fn deadline(&self) -> Instant {
        self.started + self.limit
    }

    fn remaining(&self) -> Duration {
        self.limit.saturating_sub(self.started.elapsed())
    }

    /// `step`, cut to what the limit leaves when the stop waits.
    fn cap(&self, step: Duration) -> Duration {
        if self.waits() {
            step.min(self.remaining())
        } else {
            step
        }
    }

    fn waited_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

/// The daemon a stop waits for: the pid it gave, pinned while it ran.
struct Stopping {
    pid: Option<u32>,
    exit: Option<Exit>,
    /// It promised a stop record, so a missing one means an unclean stop.
    records: bool,
}

impl Stopping {
    /// A daemon known only by its lock.
    fn unknown() -> Self {
        Self {
            pid: None,
            exit: None,
            records: false,
        }
    }

    fn answered(welcome: &aether_protocol::Welcome) -> Self {
        let records = welcome
            .features
            .iter()
            .any(|feature| feature == aether_protocol::features::STOP_RECORD);
        Self::pin(welcome.pid, records)
    }

    /// A daemon that no longer answers, known by the pid file it wrote.
    /// A pid that is gone names an earlier daemon, not the lock's holder.
    fn from_pid_file(socket: &Path) -> Self {
        let path = aether_protocol::paths::pid_path_for(socket);
        let written = std::fs::read_to_string(path).ok();
        let Some(pid) = written.and_then(|text| text.trim().parse::<u32>().ok()) else {
            return Self::unknown();
        };
        let stopping = Self::pin(pid, false);
        if stopping.exit.is_none() {
            return Self::unknown();
        }
        stopping
    }

    fn pin(pid: u32, records: bool) -> Self {
        // A stub daemon in this very process must not be waited on.
        if pid == std::process::id() {
            return Self::unknown();
        }
        let exit = match Exit::pin(pid) {
            Ok(exit) => exit,
            Err(error) => {
                eprintln!(
                    "warning: watching aetherd (pid {pid}) through its lock alone: {error:#}"
                );
                None
            }
        };
        Self {
            pid: Some(pid),
            exit,
            records,
        }
    }
}

/// Ask a compatible daemon to stop and wait up to `limit` for it to exit;
/// only a confirmed refusal allows a safe signal.
pub async fn stop(socket: PathBuf, json: bool, limit: Duration) -> anyhow::Result<i32> {
    let budget = StopBudget::start(limit);
    let Ok(connected) = tokio::time::timeout(budget.cap(HANDSHAKE_LIMIT), connect(&socket)).await
    else {
        return handshake_timed_out(json, &budget);
    };
    match connected {
        Ok(client) => ask_to_stop(&socket, json, &budget, client).await,
        Err(refused) if is_version_skew(&refused) => {
            let refusal = format!("{refused:#}");
            stop_unaskable_daemon(&socket, json, &budget, &refusal)
                .await
                .with_context(|| {
                    format!("could not stop the daemon that refused this build: {refusal}")
                })
        }
        Err(e) if is_connection_failure(&e) => stop_unreachable(&socket, json, &budget, e).await,
        Err(e) => Err(e),
    }
}

/// A handshake that ran out the stop's limit timed out (124); one that ran
/// out only its own limit, within a longer stop, failed.
fn handshake_timed_out(json: bool, budget: &StopBudget) -> anyhow::Result<i32> {
    let line = "timed out stopping the daemon during its handshake; no stop was requested and no signal sent";
    anyhow::ensure!(budget.waits() && budget.remaining().is_zero(), "{line}");
    let value = serde_json::json!({"stopping": false, "confirmed": false, "stopped": false});
    report_timed_out(json, line, value, budget)
}

/// Send the stop and wait for the daemon that answered it to exit. The
/// request comes out of the limit too: a daemon that never answers it
/// times out like one that never exits.
async fn ask_to_stop(
    socket: &Path,
    json: bool,
    budget: &StopBudget,
    client: Client,
) -> anyhow::Result<i32> {
    let stopping = client
        .welcome()
        .map_or_else(Stopping::unknown, Stopping::answered);
    let asked = if budget.waits() {
        tokio::time::timeout(budget.remaining(), client.shutdown()).await
    } else {
        Ok(client.shutdown().await)
    };
    drop(client);
    let already = match asked {
        Err(_elapsed) => {
            let line = format!(
                "aetherd did not answer the stop within {}s; it may still be stopping (check with `aether status`)",
                budget.limit.as_secs_f64()
            );
            let value = serde_json::json!({"stopping": true, "confirmed": false, "stopped": false});
            return report_timed_out(json, &line, value, budget);
        }
        Ok(Ok(())) => false,
        Ok(Err(error)) if error.is_connection_failure() && daemon_is_alive(socket)? => true,
        Ok(Err(error)) => return Err(error.into()),
    };
    await_exit(socket, json, budget, &stopping, already).await
}

/// A daemon that cannot be reached is either already stopping or not running.
async fn stop_unreachable(
    socket: &Path,
    json: bool,
    budget: &StopBudget,
    error: anyhow::Error,
) -> anyhow::Result<i32> {
    if daemon_is_alive(socket)? {
        let stopping = Stopping::from_pid_file(socket);
        return await_exit(socket, json, budget, &stopping, true).await;
    }
    let absent = matches!(
        error.downcast_ref::<ClientError>(),
        Some(ClientError::Io(io)) if matches!(
            io.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
        )
    );
    if !absent {
        return Err(error);
    }
    acted(
        json,
        "aetherd not running",
        serde_json::json!({"stopping": false, "running": false}),
    )?;
    Ok(0)
}

/// Report a stop the daemon accepted once it has exited, or once the limit
/// passed; a zero limit reports the acceptance alone, without waiting.
async fn await_exit(
    socket: &Path,
    json: bool,
    budget: &StopBudget,
    stopping: &Stopping,
    already: bool,
) -> anyhow::Result<i32> {
    let mut value = serde_json::json!({"stopping": true});
    if already {
        value["already"] = serde_json::json!(true);
    }
    if !budget.waits() {
        let line = if already {
            "aetherd already stopping"
        } else {
            "aetherd stopping"
        };
        acted(json, line, value)?;
        return Ok(0);
    }
    let exited = exited_in_time(socket, budget, stopping.exit.as_ref()).await?;
    value["stopped"] = serde_json::json!(exited);
    if !exited {
        let line = format!(
            "aetherd accepted the stop but had not exited after {}s; it ends its agents' processes before it exits (check with `aether status`)",
            budget.limit.as_secs_f64()
        );
        return report_timed_out(json, &line, value, budget);
    }
    value["clean"] = serde_json::json!(stop_was_clean(socket, stopping)?);
    value["waited_ms"] = serde_json::json!(budget.waited_ms());
    acted(json, "aetherd stopped", value)?;
    Ok(0)
}

/// Whether the daemon exited before the deadline: the pinned process ended,
/// or its lock, which it holds until its shutdown has finished, came free.
/// A replacement that takes the lock does not hold up the stop.
async fn exited_in_time(
    socket: &Path,
    budget: &StopBudget,
    exit: Option<&Exit>,
) -> anyhow::Result<bool> {
    assert!(budget.waits(), "a zero limit does not wait");
    let deadline = budget.deadline();
    loop {
        if !daemon_is_alive(socket)? {
            return Ok(true);
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(false);
        }
        let pause = tokio::time::sleep(STOP_POLL.min(deadline - now));
        let Some(exit) = exit else {
            pause.await;
            continue;
        };
        tokio::select! {
            gone = exit.exited() => {
                gone?;
                return Ok(true);
            }
            () = pause => {}
        }
    }
}

/// Whether the daemon recorded a clean stop: `None` when it is not known,
/// an error when it recorded something left over, or promised a record and
/// left none, as a daemon that crashed or was killed does.
fn stop_was_clean(socket: &Path, stopping: &Stopping) -> anyhow::Result<Option<bool>> {
    let Some(pid) = stopping.pid else {
        return Ok(None);
    };
    let record = aether_daemon::stop_record::read(socket, pid)
        .context("aetherd exited, but how it stopped cannot be read")?;
    let Some(record) = record else {
        anyhow::ensure!(
            !stopping.records,
            "aetherd (pid {pid}) exited without recording how its stop went; it may have crashed or been killed: run `aether doctor`"
        );
        return Ok(None);
    };
    // Kept, not removed: another stop waiting on this daemon reads it too.
    anyhow::ensure!(
        record.clean == record.problems.is_empty(),
        "the stop record of aetherd (pid {pid}) contradicts itself"
    );
    anyhow::ensure!(
        record.clean,
        "aetherd (pid {pid}) exited, but its stop was not clean: {}; run `aether doctor`",
        record.problems.join("; ")
    );
    Ok(Some(true))
}

/// Report a stop that ran past its limit on stderr, or as JSON on stdout.
fn report_timed_out(
    json: bool,
    line: &str,
    mut value: serde_json::Value,
    budget: &StopBudget,
) -> anyhow::Result<i32> {
    assert!(value.is_object(), "a stop reports a JSON object");
    value["timed_out"] = serde_json::json!(true);
    value["waited_ms"] = serde_json::json!(budget.waited_ms());
    if json {
        acted(json, line, value)?;
    } else {
        eprintln!("{}", sane(line));
    }
    Ok(STOP_TIMED_OUT_EXIT)
}

/// A daemon that stopped listening but still holds its lock is on its way
/// out, most likely asked to stop by another caller.
fn daemon_is_alive(socket: &Path) -> anyhow::Result<bool> {
    aether_daemon::socket_lock_is_held(socket)
        .with_context(|| format!("checking whether a daemon still holds {}", socket.display()))
}

fn is_connection_failure(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ClientError>()
        .is_some_and(ClientError::is_connection_failure)
}

/// Stop the daemon at `endpoint`. A remote one is asked only: its lock is
/// not visible from here, so `limit` applies to a local daemon alone.
pub async fn stop_endpoint(
    endpoint: aether_client::Endpoint,
    json: bool,
    limit: Duration,
) -> anyhow::Result<i32> {
    if let Some(path) = endpoint.local_path() {
        return stop(path.to_path_buf(), json, limit).await;
    }
    connect(&endpoint).await?.shutdown().await?;
    acted(
        json,
        "remote daemon stopping",
        serde_json::json!({"stopping": true}),
    )?;
    Ok(0)
}

/// True when the daemon answered and refused this build's protocol. `connect`
/// adds context, so the client's own error is found through the chain.
pub(crate) fn is_version_skew(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ClientError>(),
        Some(ClientError::Incompatible(_))
    )
}

/// Pin the peer before confirming its refusal on that same connection.
/// A replacement that accepts our handshake is asked to stop, never signalled.
pub(crate) async fn stop_unaskable_daemon(
    socket: &Path,
    json: bool,
    budget: &StopBudget,
    refusal: &str,
) -> anyhow::Result<i32> {
    let (peer, opened) =
        tokio::time::timeout(budget.cap(HANDSHAKE_LIMIT), identify_and_open(socket))
            .await
            .context("timed out confirming the refusing daemon; no signal sent")??;
    match opened {
        Err(ClientError::Incompatible(_)) => {
            let peer = peer.context(
                "cannot safely signal this daemon; use its original binary with the same --socket to stop it, or stop its service/foreground terminal",
            )?;
            terminate_refusing(peer, json, budget, refusal).await
        }
        Ok(client) => ask_to_stop(socket, json, budget, client).await,
        Err(e) => Err(anyhow::Error::new(e).context(format!(
            "the daemon on {} was neither asked nor signalled",
            socket.display()
        ))),
    }
}

/// Connect, pin whoever holds the socket, then greet it on that connection.
async fn identify_and_open(
    socket: &Path,
) -> anyhow::Result<(anyhow::Result<Peer>, Result<Client, ClientError>)> {
    let stream = tokio::net::UnixStream::connect(socket)
        .await
        .with_context(|| format!("connecting to {} to identify its daemon", socket.display()))?;
    let peer = Peer::identify(&stream);
    let opened = Client::open(aether_client::Transport::Unix(stream)).await;
    Ok((peer, opened))
}

/// SIGTERM a daemon that refused this build and wait, within the limit,
/// for it to exit; a zero limit signals only. It is never killed and its
/// socket never removed.
async fn terminate_refusing(
    peer: Peer,
    json: bool,
    budget: &StopBudget,
    refusal: &str,
) -> anyhow::Result<i32> {
    let pid = peer.pid();
    if !budget.waits() {
        peer.terminate(Duration::ZERO).await?;
        acted(
            json,
            &format!("aetherd (pid {pid}) sent SIGTERM; it speaks another protocol version"),
            serde_json::json!({"stopping": true, "pid": pid, "signalled": "SIGTERM"}),
        )?;
        return Ok(0);
    }
    let patience = budget.remaining();
    anyhow::ensure!(
        !patience.is_zero(),
        "the limit passed while confirming the refusal of aetherd (pid {pid}); no signal sent"
    );
    if peer.terminate(patience).await? {
        acted(
            json,
            &format!(
                "aetherd (pid {pid}) stopped after SIGTERM; it speaks another protocol version"
            ),
            serde_json::json!({"stopped": true, "pid": pid, "signalled": "SIGTERM"}),
        )?;
        return Ok(0);
    }
    let line = format!(
        "aetherd (pid {pid}) refused this build ({refusal}); SIGTERM was sent but it had not exited after {}s; no forced kill or socket removal attempted",
        budget.limit.as_secs_f64()
    );
    let value =
        serde_json::json!({"stopping": true, "stopped": false, "pid": pid, "signalled": "SIGTERM"});
    report_timed_out(json, &line, value, budget)
}
