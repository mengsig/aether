//! `aether stop`: ask the daemon to stop, then wait, within one limit for
//! the whole stop, for the very process that accepted to exit.

use super::super::{Client, ClientError, Path, acted, connect_unbounded, sane};
use crate::daemon_stop::{Exit, Peer};
use anyhow::Context as _;
use std::time::Duration;
use tokio::time::Instant;

/// Exit status of a stop that ran out its limit, at whatever step, distinct
/// from 1 for a stop that failed.
const STOP_TIMED_OUT_EXIT: i32 = 124;
/// How often a stop checks whether the daemon has released its lock.
const STOP_POLL: Duration = Duration::from_millis(50);
/// How long a stop that does not wait (`--timeout 0`) has to be accepted.
const ACCEPT_LIMIT: Duration = Duration::from_secs(10);

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::cli) enum StopOutcome {
    Stopped,
    CheckpointDeferred,
    Accepted,
    NotRunning,
    TimedOut,
    InfrastructureError,
}

#[derive(Debug)]
pub(in crate::cli) struct StopFailed;

impl std::fmt::Display for StopFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("stopping the daemon")
    }
}

/// The one limit of a stop, counted from its start, and how far it got.
pub(crate) struct StopBudget {
    started: Instant,
    limit: Duration,
    reached: Reached,
}

/// What a stop has done so far, which running out of time must report.
enum Reached {
    /// No stop was requested and no signal sent.
    Nothing,
    Requested,
    /// The daemon accepted the stop, or was already stopping.
    Accepted {
        already: bool,
    },
    Signalled {
        pid: i32,
        refusal: String,
    },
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
            reached: Reached::Nothing,
        }
    }

    /// A zero limit returns once the daemon accepted, without waiting.
    fn waits(&self) -> bool {
        !self.limit.is_zero()
    }

    fn allowed(&self) -> Duration {
        if self.waits() {
            self.limit
        } else {
            ACCEPT_LIMIT
        }
    }

    fn deadline(&self) -> Instant {
        self.started + self.allowed()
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
        Self::pin(welcome.pid, records_stop(welcome))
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

fn records_stop(welcome: &aether_protocol::Welcome) -> bool {
    welcome
        .features
        .iter()
        .any(|feature| feature == aether_protocol::features::STOP_RECORD)
}

/// Stop the daemon at `endpoint` and, for a local one, wait for it to exit.
/// One deadline covers every step; running past it is reported here alone.
pub async fn stop_endpoint(
    endpoint: aether_client::Endpoint,
    json: bool,
    limit: Duration,
) -> anyhow::Result<i32> {
    let mut budget = StopBudget::start(limit);
    let deadline = budget.deadline();
    let stop = async {
        match endpoint.local_path().map(Path::to_path_buf) {
            Some(socket) => stop_local(&socket, json, &mut budget).await,
            None => stop_remote(endpoint, json, &mut budget).await,
        }
    };
    let finished = tokio::time::timeout_at(deadline, stop).await;
    match finished {
        Ok(outcome) => outcome.context(StopFailed),
        Err(_elapsed) => report_timed_out(json, &budget),
    }
}

/// A daemon the updater verified as safe to stop; nothing was sent to it yet.
pub(in crate::cli) struct UpdateStop {
    client: aether_client::LocalPeer,
    exit: Exit,
    pid: u32,
    records: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::cli) enum UpdateStopState {
    NotSent,
    Unconfirmed,
    Exited,
}

#[derive(Debug)]
pub(in crate::cli) struct UpdateStopFailure {
    pub state: UpdateStopState,
    pub error: anyhow::Error,
}

/// Check the connection inspected by the updater before stopping through it.
/// There is no signal fallback.
pub(in crate::cli) fn verify_stop_for_update(
    client: aether_client::LocalPeer,
) -> anyhow::Result<UpdateStop> {
    let welcome = client.welcome().context("daemon did not send a welcome")?;
    anyhow::ensure!(
        welcome.managed_by.as_deref().is_none_or(str::is_empty),
        "the daemon is managed; hand it to its manager"
    );
    anyhow::ensure!(
        welcome.pid != std::process::id(),
        "refusing to stop this process"
    );
    let exit = Exit::pin(welcome.pid)
        .context("could not watch the verified daemon process")?
        .context("the verified daemon process already exited")?;
    let pid = welcome.pid;
    let records = records_stop(welcome);
    Ok(UpdateStop {
        client,
        exit,
        pid,
        records,
    })
}

impl UpdateStop {
    /// Ask the daemon to stop and wait for its clean exit, tracking progress
    /// across any disconnect, failed stop record check, or deadline.
    pub(in crate::cli) async fn run(
        self,
        socket: &Path,
        limit: Duration,
    ) -> Result<(), UpdateStopFailure> {
        debug_assert!(socket.is_absolute());
        debug_assert!(!limit.is_zero());
        let Self {
            client,
            exit,
            pid,
            records,
        } = self;
        let mut state = UpdateStopState::NotSent;
        let result = tokio::time::timeout(limit, async {
            client
                .shutdown_with_enqueue_notice(|| state = UpdateStopState::Unconfirmed)
                .await
                .context("requesting a clean shutdown")?;
            drop(client);
            exit.exited().await?;
            state = UpdateStopState::Exited;
            read_clean_stop(socket, Some(pid), records)?;
            Ok::<(), anyhow::Error>(())
        })
        .await
        .context("timed out waiting for the daemon to shut down")
        .and_then(|result| result);
        result.map_err(|error| UpdateStopFailure { error, state })
    }
}

/// A remote daemon is asked only: its lock is not visible from here.
async fn stop_remote(
    endpoint: aether_client::Endpoint,
    json: bool,
    budget: &mut StopBudget,
) -> anyhow::Result<i32> {
    let client = connect_unbounded(endpoint).await?;
    budget.reached = Reached::Requested;
    client.shutdown().await?;
    acted(
        json,
        "remote daemon stopping",
        serde_json::json!({"stopping": true, "outcome": StopOutcome::Accepted}),
    )?;
    Ok(0)
}

/// Ask a compatible daemon to stop; only a confirmed refusal allows a safe
/// signal.
async fn stop_local(socket: &Path, json: bool, budget: &mut StopBudget) -> anyhow::Result<i32> {
    match connect_unbounded(socket).await {
        Ok(client) => ask_to_stop(socket, json, budget, client).await,
        Err(refused) if is_version_skew(&refused) => {
            let refusal = format!("{refused:#}");
            stop_unaskable_daemon(socket, json, budget, &refusal)
                .await
                .with_context(|| {
                    format!("could not stop the daemon that refused this build: {refusal}")
                })
        }
        Err(e) if is_connection_failure(&e) => stop_unreachable(socket, json, budget, e).await,
        Err(e) => Err(e),
    }
}

/// Send the stop and wait for the daemon that answered it to exit.
async fn ask_to_stop(
    socket: &Path,
    json: bool,
    budget: &mut StopBudget,
    client: Client,
) -> anyhow::Result<i32> {
    let stopping = client
        .welcome()
        .map_or_else(Stopping::unknown, Stopping::answered);
    budget.reached = Reached::Requested;
    let asked = client.shutdown().await;
    drop(client);
    let already = match asked {
        Ok(()) => false,
        Err(error) if error.is_connection_failure() && daemon_is_alive(socket)? => true,
        Err(error) => return Err(error.into()),
    };
    await_exit(socket, json, budget, &stopping, already).await
}

/// A daemon that cannot be reached is either already stopping or not running.
async fn stop_unreachable(
    socket: &Path,
    json: bool,
    budget: &mut StopBudget,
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
        serde_json::json!({
            "stopping": false, "running": false, "outcome": StopOutcome::NotRunning
        }),
    )?;
    Ok(0)
}

/// Report a stop the daemon accepted once it has exited; a zero limit
/// reports the acceptance alone, without waiting.
async fn await_exit(
    socket: &Path,
    json: bool,
    budget: &mut StopBudget,
    stopping: &Stopping,
    already: bool,
) -> anyhow::Result<i32> {
    budget.reached = Reached::Accepted { already };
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
        value["outcome"] = serde_json::json!(StopOutcome::Accepted);
        acted(json, line, value)?;
        return Ok(0);
    }
    exited(socket, stopping.exit.as_ref()).await?;
    let record = read_clean_stop(socket, stopping.pid, stopping.records)?;
    let (outcome, line) = if let Some(record) = &record
        && aether_daemon::stop_record::checkpoint_deferred(socket, record.pid)
            .context("aetherd stopped, but its checkpoint status cannot be read")?
    {
        (
            StopOutcome::CheckpointDeferred,
            "aetherd stopped. The final checkpoint was deferred and committed data remains in the WAL.",
        )
    } else {
        (StopOutcome::Stopped, "aetherd stopped")
    };
    value["stopped"] = serde_json::json!(true);
    value["clean"] = serde_json::json!(record.map(|record| record.clean));
    value["outcome"] = serde_json::json!(outcome);
    value["waited_ms"] = serde_json::json!(budget.waited_ms());
    acted(json, line, value)?;
    Ok(0)
}

/// Resolves once the daemon has exited: the pinned process ended, or its
/// lock, which it holds until its shutdown has finished, came free. A
/// replacement that takes the lock does not hold up the stop.
async fn exited(socket: &Path, exit: Option<&Exit>) -> anyhow::Result<()> {
    loop {
        if !daemon_is_alive(socket)? {
            return Ok(());
        }
        let pause = tokio::time::sleep(STOP_POLL);
        let Some(exit) = exit else {
            pause.await;
            continue;
        };
        tokio::select! {
            gone = exit.exited() => return gone,
            () = pause => {}
        }
    }
}

/// A stop record, if known. Fail when required shutdown work was left unfinished
/// or a daemon that promised a record left none.
fn read_clean_stop(
    socket: &Path,
    pid: Option<u32>,
    records: bool,
) -> anyhow::Result<Option<aether_daemon::stop_record::StopRecord>> {
    debug_assert!(!records || pid.is_some());
    debug_assert!(!socket.as_os_str().is_empty());
    let Some(pid) = pid else {
        return Ok(None);
    };
    let record = aether_daemon::stop_record::read(socket, pid)
        .context("aetherd exited, but how it stopped cannot be read")?;
    let Some(record) = record else {
        anyhow::ensure!(
            !records,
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
    Ok(Some(record))
}

/// Report a stop that ran past its limit on stderr, or as JSON on stdout.
fn report_timed_out(json: bool, budget: &StopBudget) -> anyhow::Result<i32> {
    assert!(
        budget.waits() || matches!(budget.reached, Reached::Nothing | Reached::Requested),
        "a stop that does not wait returns as soon as it is accepted"
    );
    let secs = budget.allowed().as_secs_f64();
    let (line, mut value) = match &budget.reached {
        Reached::Nothing => (
            format!(
                "timed out stopping the daemon after {secs}s, before a stop was requested; no signal sent"
            ),
            serde_json::json!({"stopping": false, "confirmed": false}),
        ),
        Reached::Requested => (
            format!(
                "aetherd did not answer the stop within {secs}s; it may still be stopping (check with `aether status`)"
            ),
            serde_json::json!({"stopping": true, "confirmed": false}),
        ),
        Reached::Accepted { already } => {
            let mut value = serde_json::json!({"stopping": true});
            if *already {
                value["already"] = serde_json::json!(true);
            }
            let line = format!(
                "aetherd accepted the stop but had not exited after {secs}s; it ends its agents' processes before it exits (check with `aether status`)"
            );
            (line, value)
        }
        Reached::Signalled { pid, refusal } => (
            format!(
                "aetherd (pid {pid}) refused this build ({refusal}); SIGTERM was sent but it had not exited after {secs}s; no forced kill or socket removal attempted"
            ),
            serde_json::json!({"stopping": true, "pid": pid, "signalled": "SIGTERM"}),
        ),
    };
    value["stopped"] = serde_json::json!(false);
    value["timed_out"] = serde_json::json!(true);
    value["outcome"] = serde_json::json!(StopOutcome::TimedOut);
    value["waited_ms"] = serde_json::json!(budget.waited_ms());
    if json {
        acted(json, &line, value)?;
    } else {
        eprintln!("{}", sane(&line));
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
    budget: &mut StopBudget,
    refusal: &str,
) -> anyhow::Result<i32> {
    let (peer, opened) = identify_and_open(socket).await?;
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
    let opened = Client::open_unbounded(aether_client::Transport::Unix(stream)).await;
    Ok((peer, opened))
}

/// SIGTERM a daemon that refused this build and wait for it to exit; a zero
/// limit signals only. It is never killed and its socket never removed.
async fn terminate_refusing(
    peer: Peer,
    json: bool,
    budget: &mut StopBudget,
    refusal: &str,
) -> anyhow::Result<i32> {
    let pid = peer.pid();
    let exit = peer.terminate()?;
    if !budget.waits() {
        acted(
            json,
            &format!("aetherd (pid {pid}) sent SIGTERM; it speaks another protocol version"),
            serde_json::json!({
                "stopping": true, "pid": pid, "signalled": "SIGTERM",
                "outcome": StopOutcome::Accepted
            }),
        )?;
        return Ok(0);
    }
    budget.reached = Reached::Signalled {
        pid,
        refusal: refusal.to_owned(),
    };
    exit.exited().await?;
    acted(
        json,
        &format!("aetherd (pid {pid}) stopped after SIGTERM; it speaks another protocol version"),
        serde_json::json!({
            "stopped": true, "pid": pid, "signalled": "SIGTERM",
            "outcome": StopOutcome::Stopped
        }),
    )?;
    Ok(0)
}
