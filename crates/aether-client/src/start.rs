//! Starting the daemon from a client, and seeing why it did not start.
//!
//! A daemon started here is detached: its own process group, no terminal, no
//! inherited stdio. It is not watched through a pipe, because the client is
//! short-lived and the daemon is not - a pipe would break under a daemon that
//! outlives its client, and only a reader that outlived it could catch a late
//! failure. Nor does the client keep the daemon's stderr on a file: that file
//! would be the daemon's stderr for its whole life, inherited by every tool
//! child it spawns, and would grow without bound.
//!
//! The daemon reports progress and errors in the startup log beside the socket.
//! The launcher watches both the log and its child's exit status.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Duration;

use crate::start_log::{
    FreshLog, LogSnapshot, StartupProgress, errors_for, parse_fresh, pid_alive, read_fresh_text,
};
use crate::{Client, ClientError, Result};

/// How long a client waits for a daemon that has reported no progress.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a client keeps waiting after the last fresh progress record.
const PROGRESS_IDLE: Duration = Duration::from_secs(15);

/// Exit status when another daemon holds the store or socket lock.
pub const DAEMON_LOCK_BUSY_EXIT: u8 = 75;

/// How much of a startup log this client will read to quote it.
const STARTUP_LOG_TAIL: u64 = 8 * 1024;

/// Connect to the daemon, starting it if needed. Silent while it starts.
pub async fn ensure_daemon(socket: impl AsRef<Path>, daemon_command: Command) -> Result<Client> {
    ensure_daemon_with_progress(socket, daemon_command, |_| {}).await
}

/// Connect to the daemon, starting it if needed.
///
/// `daemon_command` is spawned at most once, when no daemon answers; it must
/// run the daemon in the foreground, since this call is what detaches it. The
/// socket file is left alone: a failed connect does not prove its daemon
/// dead, and a starting daemon clears it only when nothing answers there.
///
/// A successful exit or lock contention can mean another daemon is coming
/// up. Other child failures are reported as soon as they are observed.
/// `on_progress` is called when a starting daemon reports a new step.
pub async fn ensure_daemon_with_progress(
    socket: impl AsRef<Path>,
    daemon_command: Command,
    on_progress: impl FnMut(&StartupProgress),
) -> Result<Client> {
    let socket = socket.as_ref();
    match Client::connect(socket).await {
        Ok(client) => return Ok(client),
        Err(e) if e.is_connection_failure() => {}
        Err(e) => return Err(e),
    }
    let starting = StartingDaemon::spawn(daemon_command, socket)?;
    watch_startup_with_progress(starting, socket, on_progress).await
}

/// Wait for `starting` to either answer on `socket` or prove it never will.
/// Shared by `ensure_daemon` and `aether daemon`'s manual, detached start, so
/// both report a dead child the same way.
pub async fn watch_startup(starting: StartingDaemon, socket: &Path) -> Result<Client> {
    watch_startup_with_progress(starting, socket, |_| {}).await
}

/// [`watch_startup`], calling `on_progress` for each new step reported.
///
/// The wait is [`START_TIMEOUT`], pushed back by [`PROGRESS_IDLE`] each time a
/// live daemon writes a fresh record, so a long migration is not mistaken for
/// a hang while a silent one still times out.
pub async fn watch_startup_with_progress(
    starting: StartingDaemon,
    socket: &Path,
    on_progress: impl FnMut(&StartupProgress),
) -> Result<Client> {
    let timing = WaitTiming {
        initial: START_TIMEOUT,
        idle: PROGRESS_IDLE,
    };
    watch_startup_timed(starting, socket, timing, on_progress).await
}

#[derive(Clone, Copy)]
struct WaitTiming {
    initial: Duration,
    idle: Duration,
}

/// What a watch has seen of the daemon's progress so far.
struct ProgressWatch<F> {
    on_progress: F,
    last: Option<StartupProgress>,
}

impl<F: FnMut(&StartupProgress)> ProgressWatch<F> {
    fn report(&mut self, progress: StartupProgress) {
        if !self
            .last
            .as_ref()
            .is_some_and(|last| last.same_step(&progress))
        {
            (self.on_progress)(&progress);
        }
        self.last = Some(progress);
    }

    /// Report `progress` if it is a new step. Returns whether it shows a
    /// daemon that is alive now: recent, and its process still exists.
    fn observe(&mut self, progress: StartupProgress, idle: Duration) -> bool {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let recent = progress.timestamp_ms.abs_diff(now_ms) <= idle.as_millis() as u64;
        if !recent || self.last.as_ref() == Some(&progress) || !pid_alive(progress.pid) {
            return false;
        }
        self.report(progress);
        true
    }
}

async fn watch_startup_timed(
    mut starting: StartingDaemon,
    socket: &Path,
    timing: WaitTiming,
    on_progress: impl FnMut(&StartupProgress),
) -> Result<Client> {
    let mut watch = ProgressWatch {
        on_progress,
        last: None,
    };
    let result = wait_for_socket(&mut starting, socket, timing, &mut watch).await;
    starting.detach();
    result
}

async fn wait_for_socket(
    starting: &mut StartingDaemon,
    socket: &Path,
    timing: WaitTiming,
    watch: &mut ProgressWatch<impl FnMut(&StartupProgress)>,
) -> Result<Client> {
    debug_assert!(!socket.as_os_str().is_empty());
    debug_assert!(!timing.initial.is_zero() && !timing.idle.is_zero());
    let began = tokio::time::Instant::now();
    let mut deadline = began + timing.initial;
    let mut delay = Duration::from_millis(100);
    let mut poll_at = (began + delay).min(deadline);
    let connection = Client::connect(socket);
    tokio::pin!(connection);
    loop {
        // A pending handshake must not hide a child exit.
        if let Ok(result) = tokio::time::timeout_at(poll_at, connection.as_mut()).await {
            match result {
                Ok(client) => {
                    report_listening(starting, &client, watch);
                    return Ok(client);
                }
                Err(e) if e.is_connection_failure() => connection.set(Client::connect(socket)),
                Err(e) => return Err(e),
            }
        }
        // A successful connection takes precedence over the child exit status.
        let exited = starting.exited()?;
        if exited.is_some_and(|status| {
            !status.success() && status.code() != Some(i32::from(DAEMON_LOCK_BUSY_EXIT))
        }) {
            return Err(starting.never_answered(socket, exited, watch.last.as_ref()));
        }
        let mut fresh = starting.progress_log();
        if let Some(progress) = fresh.latest_progress.take()
            && watch.observe(progress, timing.idle)
        {
            deadline = deadline.max(tokio::time::Instant::now() + timing.idle);
        }
        if let Some(other) = watch.last.as_ref().filter(|p| p.pid != starting.child.id())
            && exited.is_some()
            && let Some(error) = fresh.competing_failure(other.pid)
        {
            return Err(error);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(starting.never_answered(socket, exited, watch.last.as_ref()));
        }
        tokio::time::sleep_until(poll_at.min(deadline)).await;
        delay = (delay * 2).min(Duration::from_secs(1));
        poll_at = (tokio::time::Instant::now() + delay).min(deadline);
    }
}

fn report_listening(
    starting: &StartingDaemon,
    client: &Client,
    watch: &mut ProgressWatch<impl FnMut(&StartupProgress)>,
) {
    if let Some(progress) = starting.progress_log().latest_progress
        && progress.phase == "listening"
        && client
            .welcome()
            .is_some_and(|welcome| welcome.pid == progress.pid)
    {
        watch.report(progress);
    }
}

/// A daemon process started by this client, watched while it comes up.
#[derive(Debug)]
pub struct StartingDaemon {
    child: Child,
    startup_log: PathBuf,
    before: LogSnapshot,
}

impl StartingDaemon {
    /// Spawn `command` detached, and note what the startup log beside
    /// `socket` holds so that only later writes are read as this start's. The
    /// log is shared with other starts and is never removed or truncated here.
    pub fn spawn(mut command: Command, socket: &Path) -> std::io::Result<Self> {
        if socket.as_os_str().is_empty() {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "the daemon socket path is empty",
            ));
        }
        let startup_log = aether_protocol::paths::startup_log_path_for(socket);
        let before = match LogSnapshot::capture(&startup_log) {
            Ok(before) => before,
            Err(error) => {
                tracing::warn!(path = %startup_log.display(), %error, "cannot read the previous daemon startup log");
                LogSnapshot::default()
            }
        };
        aether_spawn::detach_session(&mut command);
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self {
            child,
            startup_log,
            before,
        })
    }

    /// Where this daemon leaves the error that stopped it.
    pub fn startup_log(&self) -> &Path {
        &self.startup_log
    }

    /// Let the daemon go. It outlives this client on purpose, so something
    /// must still reap it: a client that runs for hours - the TUI - would
    /// otherwise hold a zombie from the moment its daemon exits.
    pub fn detach(mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        let mut child = self.child;
        let pid = child.id();
        let reaping = std::thread::Builder::new().spawn(move || {
            // There is nothing to report a late exit to: this client already
            // has its answer, and the daemon was never its to supervise.
            let _ = child.wait();
        });
        if let Err(e) = reaping {
            // The daemon itself is unaffected, and the client has its answer;
            // all this costs is one zombie once that daemon exits.
            tracing::warn!(pid, error = %e, "cannot start a thread to reap the daemon");
        }
    }

    /// The daemon's exit status once it has stopped, `None` while it runs.
    fn exited(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// What was written to the log since this start began. A log that cannot
    /// be read is reported, not taken for an empty one.
    fn fresh_log(&self) -> std::io::Result<FreshLog> {
        let text = read_fresh_text(&self.startup_log, &self.before, STARTUP_LOG_TAIL)?;
        Ok(parse_fresh(&text))
    }

    /// The newest progress record of this start, from this daemon or another
    /// that took over. An unreadable log only means no progress is known.
    fn progress_log(&self) -> FreshLog {
        match self.fresh_log() {
            Ok(fresh) => fresh,
            Err(e) => {
                tracing::debug!(path = %self.startup_log.display(), error = %e, "cannot read daemon startup progress");
                FreshLog::default()
            }
        }
    }

    /// Why nothing answered on `socket` within the wait: what the daemon this
    /// client started did, in its own words wherever it left any.
    fn never_answered(
        &self,
        socket: &Path,
        exited: Option<ExitStatus>,
        progress: Option<&StartupProgress>,
    ) -> ClientError {
        let Some(status) = exited else {
            let reached = progress.map_or(String::new(), |p| format!(" (last step: {})", p.phase));
            return ClientError::Io(std::io::Error::new(
                ErrorKind::TimedOut,
                format!(
                    "the daemon did not answer on {}{reached}; it is still running, and \
                     anything it wrote while starting is in {}",
                    socket.display(),
                    self.startup_log.display()
                ),
            ));
        };
        ClientError::DaemonStartup(format!(
            "aetherd exited ({status}) before it listened: {}",
            self.startup_output()
        ))
    }

    /// What the daemon wrote while starting, short enough for one error
    /// message. A log that cannot be read says so rather than reading empty.
    fn startup_output(&self) -> String {
        let nothing = || format!("it wrote nothing to {}", self.startup_log.display());
        match self.fresh_log() {
            Ok(fresh) => {
                let text = tail(&errors_for(&fresh.errors, self.child.id()));
                if text.is_empty() { nothing() } else { text }
            }
            Err(e) => format!(
                "its startup log {} could not be read: {e}",
                self.startup_log.display()
            ),
        }
    }
}

/// The end of a startup log: the error a daemon dies with is its last lines,
/// and a panic backtrace before it must not become the whole message.
fn tail(output: &str) -> String {
    const LINES: usize = 10;
    const MAX_BYTES: usize = 2000;

    let kept: Vec<&str> = output
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect();
    let text = kept[kept.len().saturating_sub(LINES)..].join("\n");
    if text.len() <= MAX_BYTES {
        return text;
    }
    let cut = (text.len() - MAX_BYTES..text.len())
        .find(|i| text.is_char_boundary(*i))
        .unwrap_or(text.len());
    format!("…{}", &text[cut..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_text(path: &Path, limit: u64) -> std::io::Result<String> {
        read_fresh_text(path, &LogSnapshot::default(), limit)
    }

    fn timing(initial: Duration) -> WaitTiming {
        WaitTiming {
            initial,
            idle: Duration::from_millis(600),
        }
    }

    #[tokio::test]
    async fn a_failed_child_returns_before_the_startup_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("absent.sock");
        let mut command = Command::new("sh");
        command.args(["-c", "exit 3"]);
        let starting = StartingDaemon::spawn(command, &socket).unwrap();
        std::fs::write(starting.startup_log(), "bad configuration").unwrap();
        let began = std::time::Instant::now();
        let error = tokio::time::timeout(Duration::from_secs(2), watch_startup(starting, &socket))
            .await
            .expect("the child died before the socket opened")
            .unwrap_err();
        assert!(began.elapsed() < Duration::from_secs(2));
        assert!(matches!(error, ClientError::DaemonStartup(_)));
        let message = error.to_string();
        assert!(message.contains("exit status: 3"), "{message}");
        assert!(
            message.contains("before it listened: bad configuration"),
            "{message}"
        );
        assert!(!message.contains("10s"), "{message}");
    }

    #[tokio::test]
    async fn successful_and_lock_busy_children_keep_waiting_for_another_daemon() {
        for status in [0, i32::from(DAEMON_LOCK_BUSY_EXIT)] {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("absent.sock");
            let mut command = Command::new("sh");
            command.args(["-c", &format!("exit {status}")]);
            let starting = StartingDaemon::spawn(command, &socket).unwrap();
            let timeout = Duration::from_millis(400);
            let began = std::time::Instant::now();
            let error = tokio::time::timeout(
                Duration::from_secs(2),
                watch_startup_timed(starting, &socket, timing(timeout), |_| {}),
            )
            .await
            .expect("watch deadline")
            .unwrap_err();
            assert!(began.elapsed() >= timeout, "status {status} returned early");
            assert!(matches!(error, ClientError::DaemonStartup(_)), "{error}");
            assert!(
                error
                    .to_string()
                    .contains(&format!("exit status: {status}"))
            );
        }
    }

    fn record(pid: u32, timestamp_ms: i64, phase: &str, done: u64) -> String {
        format!(
            "AETHER_STARTUP_V1 {{\"timestamp_ms\":{timestamp_ms},\"pid\":{pid},\"phase\":\"{phase}\",\"done\":{done},\"total\":100}}\n"
        )
    }

    fn now_ms() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    fn append(path: &Path, text: &str) {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }

    /// Writes one record per 100ms for `count` records, as a live daemon would.
    fn heartbeats(log: PathBuf, pid: u32, count: u64) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            for done in 0..count {
                append(&log, &record(pid, now_ms(), "migrating", done));
                std::thread::sleep(Duration::from_millis(100));
            }
        })
    }

    fn sleeping_child(socket: &Path) -> StartingDaemon {
        let mut command = Command::new("sh");
        command.args(["-c", "exec sleep 3"]);
        StartingDaemon::spawn(command, socket).unwrap()
    }

    async fn silent_wait(starting: StartingDaemon, socket: &Path) -> (ClientError, Duration) {
        let began = std::time::Instant::now();
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            watch_startup_timed(starting, socket, timing(Duration::from_millis(300)), |_| {}),
        )
        .await
        .expect("silent watch deadline")
        .unwrap_err();
        (error, began.elapsed())
    }

    #[tokio::test]
    async fn fresh_progress_from_a_live_daemon_extends_the_wait() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("absent.sock");
        let starting = sleeping_child(&socket);
        let pid = starting.child.id();
        append(
            starting.startup_log(),
            &record(pid, now_ms(), "migrating", 0),
        );
        let writer = heartbeats(starting.startup_log().to_owned(), pid, 10);
        let mut seen = Vec::new();
        let began = std::time::Instant::now();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            watch_startup_timed(starting, &socket, timing(Duration::from_millis(300)), |p| {
                seen.push((p.phase.clone(), p.done, p.total))
            }),
        )
        .await
        .expect("wait ends after the last heartbeat")
        .unwrap_err();
        writer.join().unwrap();

        assert!(
            began.elapsed() >= Duration::from_millis(1400),
            "{:?}",
            began.elapsed()
        );
        assert!(began.elapsed() < Duration::from_secs(5));
        assert!(
            error.to_string().contains("last step: migrating"),
            "{error}"
        );
        assert_eq!(
            seen.first(),
            Some(&("migrating".to_owned(), Some(0), Some(100)))
        );
        assert!(seen.len() >= 3, "expected intermediate steps: {seen:?}");
        assert_eq!(seen.last().and_then(|step| step.1), Some(9));
        assert!(seen.windows(2).all(|steps| steps[0].1 < steps[1].1));
    }

    #[tokio::test]
    async fn a_launcher_follows_a_competing_daemon_and_reports_its_failure() {
        for writes_error in [true, false] {
            check_competing_failure(writes_error).await;
        }
    }

    async fn check_competing_failure(writes_error: bool) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("absent.sock");
        let mut command = Command::new("sh");
        command.args(["-c", &format!("exit {DAEMON_LOCK_BUSY_EXIT}")]);
        let starting = StartingDaemon::spawn(command, &socket).unwrap();
        let log = starting.startup_log().to_owned();
        let mut winner = tokio::process::Command::new("sleep")
            .arg("5")
            .kill_on_drop(true)
            .spawn()
            .expect("competing daemon");
        let pid = winner.id().expect("winner pid");
        append(&log, &record(pid, now_ms(), "migrating", 0));

        let (seen, observed) = tokio::sync::oneshot::channel();
        let mut seen = Some(seen);
        let wait = watch_startup_timed(
            starting,
            &socket,
            timing(Duration::from_millis(200)),
            |progress| {
                assert_eq!(progress.pid, pid);
                assert_eq!(progress.phase, "migrating");
                seen.take()
                    .expect("one observed step")
                    .send(())
                    .expect("observer");
            },
        );
        let stop_winner = async {
            observed.await.expect("observe the winner's progress");
            tokio::time::sleep(Duration::from_millis(400)).await;
            if writes_error {
                append(
                    &log,
                    &format!(
                        "AETHER_STARTUP_ERROR_V1 {{\"pid\":{pid},\"error\":\"winner failed\"}}\n"
                    ),
                );
            }
            winner.kill().await.expect("reap the winner");
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(wait, stop_winner)
        })
        .await
        .expect("the losing launcher sees the winner stop");
        let error = result.unwrap_err();
        let reason = if writes_error {
            "winner failed"
        } else {
            "the process exited"
        };
        assert!(matches!(error, ClientError::DaemonStartup(_)), "{error}");
        assert!(
            error
                .to_string()
                .contains(&format!("PID {pid}) stopped before it listened: {reason}")),
            "{error}"
        );
    }

    #[tokio::test]
    async fn stale_or_dead_progress_does_not_extend_the_wait() {
        let mut dead = Command::new("true").spawn().unwrap();
        dead.wait().unwrap();
        let cases = [
            ("an old timestamp", std::process::id(), 1),
            ("a dead pid", dead.id(), now_ms()),
        ];
        for (name, pid, timestamp) in cases {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("absent.sock");
            let starting = sleeping_child(&socket);
            append(
                starting.startup_log(),
                &record(pid, timestamp, "migrating", 1),
            );
            let (error, elapsed) = silent_wait(starting, &socket).await;
            assert!(elapsed < Duration::from_millis(900), "{name}: {elapsed:?}");
            assert!(matches!(error, ClientError::Io(_)), "{name}: {error}");
        }
    }

    #[tokio::test]
    async fn progress_left_by_an_earlier_start_is_not_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("absent.sock");
        let log = aether_protocol::paths::startup_log_path_for(&socket);
        append(&log, &record(std::process::id(), now_ms(), "migrating", 1));
        let starting = sleeping_child(&socket);
        let (_, elapsed) = silent_wait(starting, &socket).await;
        assert!(elapsed < Duration::from_millis(900), "{elapsed:?}");
        assert!(log.exists(), "a spawner never removes the shared log");
    }

    #[tokio::test]
    async fn a_child_that_fails_fast_reports_its_text_despite_progress() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("absent.sock");
        let log = aether_protocol::paths::startup_log_path_for(&socket);
        let script = format!(
            "printf 'AETHER_STARTUP_V1 {{\"timestamp_ms\":%s000,\"pid\":%s,\"phase\":\"opening_store\",\"done\":null,\"total\":null}}\n' \"$(date +%s)\" $$ >> {log}; \
             printf 'AETHER_STARTUP_ERROR_V1 {{\"pid\":%s,\"error\":\"store is corrupt\"}}\n' $$ >> {log}; exit 3",
            log = log.display()
        );
        let mut command = Command::new("sh");
        command.args(["-c", &script]);
        let starting = StartingDaemon::spawn(command, &socket).unwrap();
        let began = std::time::Instant::now();
        let error = tokio::time::timeout(Duration::from_secs(2), watch_startup(starting, &socket))
            .await
            .expect("the child died before the socket opened")
            .unwrap_err();
        assert!(began.elapsed() < Duration::from_secs(2));
        let message = error.to_string();
        assert!(
            message.contains("before it listened: store is corrupt"),
            "{message}"
        );
        assert!(!message.contains("AETHER_STARTUP"), "{message}");
    }

    #[test]
    fn errors_of_other_daemons_are_not_quoted_for_this_one() {
        let text = "AETHER_STARTUP_ERROR_V1 {\"pid\":7,\"error\":\"mine\"}\n\
                    AETHER_STARTUP_ERROR_V1 {\"pid\":8,\"error\":\"theirs\"}\n";
        let fresh = parse_fresh(text);
        assert_eq!(errors_for(&fresh.errors, 7), "mine");
        assert_eq!(errors_for(&fresh.errors, 9), "");
        assert!(fresh.latest_progress.is_none());
    }

    #[test]
    fn each_heartbeat_extends_the_deadline_once() {
        let mut seen = Vec::new();
        let mut watch = ProgressWatch {
            on_progress: |progress: &StartupProgress| seen.push(progress.phase.clone()),
            last: None,
        };
        let idle = Duration::from_secs(15);
        let mut progress = StartupProgress {
            timestamp_ms: now_ms(),
            pid: std::process::id(),
            phase: "opening_store".into(),
            done: None,
            total: None,
        };
        assert!(watch.observe(progress.clone(), idle));
        assert!(!watch.observe(progress.clone(), idle));
        progress.timestamp_ms += 1;
        assert!(watch.observe(progress, idle));
        assert_eq!(
            seen,
            ["opening_store"],
            "only phase changes reach the caller"
        );
    }

    #[test]
    fn a_snapshot_separates_appended_text_from_a_rewritten_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("aetherd.startup.log");
        std::fs::write(&log, "old line\n").unwrap();
        let before = LogSnapshot::capture(&log).unwrap();

        append(&log, "new line\n");
        assert_eq!(read_fresh_text(&log, &before, 4096).unwrap(), "new line\n");

        std::fs::write(&log, "rewritten after truncation\n").unwrap();
        assert_eq!(
            read_fresh_text(&log, &before, 4096).unwrap(),
            "rewritten after truncation\n"
        );
        assert_eq!(
            read_fresh_text(&dir.path().join("none"), &before, 4096).unwrap(),
            ""
        );
    }

    #[test]
    fn a_tail_keeps_the_last_lines_and_drops_the_blank_ones() {
        let log = "first\n\nsecond\n";
        assert_eq!(tail(log), "first\nsecond");
        assert_eq!(tail(""), "");

        let many: String = (0..40).map(|i| format!("line {i}\n")).collect();
        let tail = tail(&many);
        assert!(tail.starts_with("line 30\n"), "{tail}");
        assert!(tail.ends_with("line 39"), "{tail}");
    }

    #[test]
    fn a_tail_stays_bounded_on_one_enormous_line() {
        let huge = format!("é{}", "x".repeat(10_000));
        let tail = tail(&huge);
        assert!(tail.len() <= 2004, "{} bytes", tail.len());
        assert!(tail.ends_with("xxx"), "the end is what is kept");
    }

    /// A daemon's stderr can be any size; the client reads a bounded end of
    /// it, and that end is where the error that stopped it is.
    #[test]
    fn only_the_end_of_a_long_startup_log_is_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("aetherd.startup.log");
        let mut text = "chatter\n".repeat(4_000);
        text.push_str("Error: the last word\n");
        assert!(text.len() > STARTUP_LOG_TAIL as usize * 2, "a long log");
        std::fs::write(&log, &text).expect("the log");

        let read = fresh_text(&log, STARTUP_LOG_TAIL).expect("the tail");
        assert!(
            read.len() as u64 <= STARTUP_LOG_TAIL,
            "{} bytes",
            read.len()
        );
        assert!(tail(&read).ends_with("Error: the last word"), "{read}");
        assert_eq!(
            fresh_text(&log, STARTUP_LOG_TAIL * 1_000).expect("a short log whole"),
            text,
            "a file under the limit is read whole"
        );
    }

    #[test]
    fn startup_diagnostics_reject_links_without_reading_the_target() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().expect("tempdir");
        let target = directory.path().join("private.txt");
        let log = directory.path().join("aetherd.startup.log");
        std::fs::write(&target, "private target bytes").expect("target");

        symlink(&target, &log).expect("symlink");
        assert!(fresh_text(&log, STARTUP_LOG_TAIL).is_err());
        std::fs::remove_file(&log).expect("remove symlink");

        std::fs::hard_link(&target, &log).expect("hard link");
        assert!(fresh_text(&log, STARTUP_LOG_TAIL).is_err());
        assert_eq!(
            std::fs::read_to_string(target).unwrap(),
            "private target bytes"
        );
    }

    #[test]
    fn startup_diagnostics_reject_a_fifo_without_waiting_for_a_writer() {
        let directory = tempfile::tempdir().expect("tempdir");
        let fifo = directory.path().join("aetherd.startup.log");
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
        )
        .expect("FIFO");

        // A subprocess keeps a regression in the synchronous open from hanging the suite.
        let mut fixture = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--ignored",
                "--exact",
                "start::tests::diagnostic_fifo_fixture",
            ])
            .env("AETHER_DIAGNOSTIC_FIFO", &fifo)
            .stdout(Stdio::null())
            .spawn()
            .expect("fixture");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(status) = fixture.try_wait().expect("fixture status") {
                assert!(status.success(), "FIFO rejection fixture failed: {status}");
                return;
            }
            if std::time::Instant::now() >= deadline {
                fixture.kill().expect("stop blocked fixture");
                fixture.wait().expect("reap blocked fixture");
                panic!("startup diagnostic reader blocked on a FIFO");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "subprocess fixture exercised by the FIFO regression"]
    fn diagnostic_fifo_fixture() {
        let fifo = std::env::var_os("AETHER_DIAGNOSTIC_FIFO").expect("FIFO fixture path");
        let error = fresh_text(Path::new(&fifo), STARTUP_LOG_TAIL).expect_err("reject FIFO");
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }
}
