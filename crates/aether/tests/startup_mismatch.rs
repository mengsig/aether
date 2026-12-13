//! Real CLI entry points against an isolated peer that is deliberately
//! incompatible, or that answers `aether stop` the way a sick daemon would.
#![allow(clippy::expect_used)]

use std::path::PathBuf;
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

struct Fixture {
    child: Child,
    socket: PathBuf,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new(mode: &str) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("skew-")
            .tempdir()
            .expect("fixture dir");
        let socket = dir.path().join("s");
        let child = Command::new(std::env::current_exe().expect("test executable"))
            .args(["--ignored", "--exact", "fixture_peer", "--nocapture"])
            .env("AETHER_SKEW_FIXTURE_SOCKET", &socket)
            .env("AETHER_SKEW_FIXTURE_MODE", mode)
            .spawn()
            .expect("fixture process");
        let mut fixture = Self {
            child,
            socket,
            _dir: dir,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fixture.socket.exists() {
            assert!(
                fixture.child.try_wait().expect("fixture status").is_none(),
                "fixture exited before binding"
            );
            assert!(Instant::now() < deadline, "fixture failed to bind");
            std::thread::sleep(Duration::from_millis(10));
        }
        fixture
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_aether"))
            .arg("--socket")
            .arg(&self.socket)
            .args(args)
            .env("AETHER_CONFIG_DIR", self._dir.path().join("config"))
            .env("AETHER_DATA_DIR", self._dir.path().join("data"))
            .output()
            .expect("CLI output")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.child.try_wait().expect("fixture status").is_none() {
            self.child.kill().expect("kill owned fixture only");
        }
        self.child.wait().expect("reap fixture");
    }
}

#[test]
fn stale_daemon_is_diagnosed_without_starting_or_removing_it() {
    let mut fixture = Fixture::new("refuse");
    for args in [&["status"][..], &[][..]] {
        let output = fixture.cli(args);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{output:?}");
        assert!(error.contains("from another build"), "{error}");
        assert!(
            error.contains(&format!(
                "aether --socket '{}' stop",
                fixture.socket.display()
            )),
            "{error}"
        );
        assert!(error.contains("fixture speaks protocol 1"), "{error}");
        assert!(fixture.child.try_wait().unwrap().is_none());
        assert!(fixture.socket.exists());
    }
    let output = fixture.cli(&["doctor", "--json"]);
    let report = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(report.contains("refused this build"), "{report}");
    assert!(!report.contains("nothing answers"), "{report}");
}

#[cfg(target_os = "linux")]
#[test]
fn stop_uses_the_refusing_socket_peer_not_a_stale_pid_file() {
    let mut fixture = Fixture::new("refuse");
    std::fs::write(
        fixture.socket.with_extension("pid"),
        std::process::id().to_string(),
    )
    .unwrap();
    let output = fixture.cli(&["stop"]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        fixture.child.wait().unwrap().success(),
        "SIGTERM handler exited cleanly"
    );
    assert!(
        !fixture.socket.exists(),
        "fixture cleaned up its own socket"
    );
}

/// One limit covers the whole stop: whichever step stalls, it exits 124
/// within `--timeout`, says what was done, and never kills the peer.
#[test]
fn a_stall_at_any_step_of_a_stop_times_out_within_its_limit() {
    const UNASKED: &str = "before a stop was requested; no signal sent";
    // (step, fixture mode, what the report says)
    const STEPS: [(&str, &str, &[&str]); 5] = [
        ("handshake", "silent", &[UNASKED]),
        ("confirmation", "stall-confirm", &[UNASKED]),
        ("request", "stall", &["did not answer the stop within 1s"]),
        ("wait", "linger", &["had not exited after 1s"]),
        (
            "signal",
            "ignore-term",
            &["SIGTERM was sent", "fixture speaks protocol 1"],
        ),
    ];
    assert_connect_stall_times_out(&[UNASKED]);
    for (step, mode, says) in STEPS {
        // Only Linux can pin the refusing daemon well enough to signal it.
        if mode == "ignore-term" && !cfg!(target_os = "linux") {
            continue;
        }
        let mut fixture = Fixture::new(mode);
        let start = Instant::now();
        let output = fixture.cli(&["stop", "--timeout", "1"]);
        assert_timed_out(step, &output, start.elapsed(), 1, says);
        assert!(
            fixture.child.try_wait().unwrap().is_none(),
            "{step}: never killed"
        );
        assert!(fixture.socket.exists(), "{step}: never unlinked");
    }
}

/// A stop that does not wait still has a limit to be accepted in: 10s.
#[test]
fn a_stop_that_does_not_wait_times_out_if_never_accepted() {
    let mut fixture = Fixture::new("stall");
    let start = Instant::now();
    let output = fixture.cli(&["stop", "--timeout", "0"]);
    let says = ["did not answer the stop within 10s"];
    assert_timed_out("zero limit", &output, start.elapsed(), 10, &says);
    assert!(fixture.child.try_wait().unwrap().is_none(), "never killed");
}

fn assert_timed_out(step: &str, output: &Output, took: Duration, limit: u64, says: &[&str]) {
    assert_eq!(output.status.code(), Some(124), "{step}: {output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    for phrase in says {
        assert!(error.contains(phrase), "{step}: {error}");
    }
    let limit = Duration::from_secs(limit);
    assert!(
        took >= limit && took < limit + Duration::from_secs(3),
        "{step}: bounded by --timeout: {took:?}"
    );
}

/// A Unix connect cannot stall, so this one is an SSH that never connects,
/// under a limit past SSH's own 15s. The stop must not leave it running.
fn assert_connect_stall_times_out(says: &[&str]) {
    let dir = tempfile::tempdir().expect("fixture dir");
    let fake = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/stalled_ssh");
    std::os::unix::fs::symlink(fake, dir.path().join("ssh")).expect("fake SSH on PATH");
    std::fs::write(
        dir.path().join("remotes.toml"),
        "[remotes.box]\nssh = \"me@box\"\nexecutable = \"/bin/false\"\nsocket = \"/nowhere\"\n",
    )
    .expect("profile");
    let path = std::env::var("PATH").expect("PATH");
    let start = Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_aether"))
        .args(["--remote", "box", "stop", "--timeout", "17"])
        .env("AETHER_CONFIG_DIR", dir.path())
        .env("AETHER_DATA_DIR", dir.path().join("data"))
        .env("PATH", format!("{}:{path}", dir.path().display()))
        .output()
        .expect("CLI output");
    assert_timed_out("connect", &output, start.elapsed(), 17, says);
    let written = std::fs::read_to_string(dir.path().join("ssh.pid")).expect("SSH ran");
    let pid = written.trim().parse::<i32>().expect("SSH pid");
    // Only Linux's `/proc` tells a killed, unreaped SSH from a live one.
    #[cfg(target_os = "linux")]
    wait_until_gone(pid);
    assert!(pid > 1, "a real process: {pid}");
}

/// Wait for a process the CLI killed to exit, reaped or still a zombie.
#[cfg(target_os = "linux")]
#[allow(clippy::panic)]
fn wait_until_gone(pid: i32) {
    assert!(pid > 1, "a real process: {pid}");
    // ENOENT below proves a death only if procfs itself is readable.
    std::fs::read_to_string("/proc/self/stat").expect("procfs must be readable to check SSH");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) if stat.contains(") Z ") => return,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) if error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) => {
                return;
            }
            Err(error) => panic!("reading the state of SSH {pid}: {error}"),
        }
        assert!(Instant::now() < deadline, "SSH {pid} was left running");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn invalid_reply_never_signals_the_peer() {
    let mut fixture = Fixture::new("invalid");
    let output = fixture.cli(&["stop"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(fixture.child.try_wait().unwrap().is_none());
    assert!(fixture.socket.exists());
}

/// A daemon that recorded a stop that left processes behind exited, but
/// the stop failed: exit 1, naming what was left.
#[test]
fn a_daemon_that_stopped_unclean_fails_the_stop() {
    let mut fixture = Fixture::new("unclean");
    let output = fixture.cli(&["stop", "--json"]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(error.contains("its stop was not clean"), "{error}");
    assert!(error.contains("fixture left a process"), "{error}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON report");
    assert_eq!(report["outcome"], "infrastructure_error", "{report}");
    let pid = fixture.child.id();
    assert!(
        fixture.child.wait().unwrap().success(),
        "the fixture exited"
    );
    let record = aether_daemon::stop_record::read(&fixture.socket, pid).expect("readable");
    assert!(
        record.is_some_and(|record| !record.clean),
        "kept for another stop waiting on the same daemon"
    );
}

/// A daemon that promised a stop record and exited without one stopped
/// unclean, as a crashed or killed one does.
#[test]
fn a_daemon_that_exits_without_its_stop_record_fails_the_stop() {
    let mut fixture = Fixture::new("norecord");
    let output = fixture.cli(&["stop"]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        error.contains("without recording how its stop went"),
        "{error}"
    );
    assert!(
        fixture.child.wait().unwrap().success(),
        "the fixture exited"
    );
}

/// A zero limit signals a refusing daemon and returns without waiting.
#[cfg(target_os = "linux")]
#[test]
fn a_zero_limit_signals_a_refusing_daemon_and_returns() {
    let mut fixture = Fixture::new("refuse");
    let output = fixture.cli(&["stop", "--timeout", "0"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("sent SIGTERM"),
        "{output:?}"
    );
    assert!(
        fixture.child.wait().unwrap().success(),
        "SIGTERM handler exited cleanly"
    );
}

/// The stop waits for the process that accepted it, so a replacement that
/// takes the socket lock as it exits does not hold the stop up.
#[cfg(target_os = "linux")]
#[test]
fn a_replacement_that_takes_the_lock_does_not_hold_up_the_stop() {
    let mut fixture = Fixture::new("replaced");
    let start = Instant::now();
    let output = fixture.cli(&["stop", "--timeout", "5", "--json"]);
    let took = start.elapsed();
    let holder = holder_pid(&fixture);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON report");
    // The holder is this test's own grandchild, stopped by the pid it wrote.
    let killed = rustix::process::kill_process(
        rustix::process::Pid::from_raw(holder).expect("positive pid"),
        rustix::process::Signal::KILL,
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(report["stopped"], true, "{report}");
    assert!(
        took < Duration::from_secs(4),
        "not the whole limit: {took:?}"
    );
    assert!(
        killed.is_ok(),
        "the replacement still held the lock: {killed:?}"
    );
    assert!(
        fixture.child.wait().unwrap().success(),
        "the fixture exited"
    );
}

fn holder_pid(fixture: &Fixture) -> i32 {
    let path = fixture.socket.with_extension("holder");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let written = std::fs::read_to_string(&path).ok();
        if let Some(pid) = written.and_then(|text| text.trim().parse::<i32>().ok()) {
            assert!(pid > 1, "a real holder pid: {pid}");
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "the replacement never took the lock"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[tokio::test]
#[ignore = "subprocess fixture, launched only by the tests above"]
async fn fixture_lock_holder() {
    let socket =
        PathBuf::from(std::env::var_os("AETHER_SKEW_FIXTURE_SOCKET").expect("fixture socket"));
    let deadline = Instant::now() + Duration::from_secs(5);
    let lock = loop {
        if let Some(lock) = try_socket_lock(&socket) {
            break lock;
        }
        assert!(
            Instant::now() < deadline,
            "the fixture never released the lock"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    };
    std::fs::write(
        socket.with_extension("holder"),
        std::process::id().to_string(),
    )
    .expect("record the holder pid");
    tokio::time::sleep(Duration::from_secs(10)).await;
    drop(lock);
}

/// The lock a daemon holds beside its socket while it runs.
#[allow(clippy::panic)]
fn try_socket_lock(socket: &std::path::Path) -> Option<std::fs::File> {
    let mut path = socket.as_os_str().to_owned();
    path.push(".lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(PathBuf::from(path))
        .expect("open the socket lock");
    match file.try_lock() {
        Ok(()) => Some(file),
        Err(std::fs::TryLockError::WouldBlock) => None,
        Err(std::fs::TryLockError::Error(error)) => panic!("locking: {error}"),
    }
}

fn welcome() -> aether_protocol::Welcome {
    aether_protocol::Welcome {
        protocol_version: aether_protocol::PROTOCOL_VERSION,
        daemon_version: "fixture".into(),
        instance_id: "fixture".into(),
        schema_version: 1,
        pid: std::process::id(),
        features: vec![aether_protocol::features::STOP_RECORD.into()],
        daemon_protocol_version: None,
        min_protocol_version: None,
        idle_timeout_secs: None,
        device: None,
        submission_horizon: None,
        managed_by: None,
    }
}

/// Welcome the client, then answer its stop as `mode` says.
#[allow(clippy::panic)]
async fn serve_welcoming(stream: tokio::net::UnixStream, socket: PathBuf, mode: String) {
    use aether_protocol::{Command as Rpc, Reply, ServerFrame};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let frame: aether_protocol::ClientFrame =
            serde_json::from_str(&line).expect("a client frame");
        let is_shutdown = matches!(frame.command, Rpc::Shutdown);
        let result = match &frame.command {
            Rpc::Hello(_) => Ok(Reply::Welcome(welcome())),
            Rpc::Shutdown if mode == "stall" => std::future::pending().await,
            Rpc::Shutdown => Ok(Reply::Ok),
            other => panic!("the fixture was asked {other:?}"),
        };
        if is_shutdown && mode == "unclean" {
            let record = serde_json::json!({"pid": std::process::id(), "clean": false, "problems": ["fixture left a process"]});
            std::fs::write(
                aether_daemon::stop_record::path_for(&socket, std::process::id()),
                record.to_string(),
            )
            .expect("write the stop record");
        }
        if is_shutdown && mode == "replaced" {
            let record =
                serde_json::json!({"pid": std::process::id(), "clean": true, "problems": []});
            std::fs::write(
                aether_daemon::stop_record::path_for(&socket, std::process::id()),
                record.to_string(),
            )
            .expect("write the stop record");
            // The holder outlives this fixture by design; the test kills it by pid.
            #[allow(clippy::zombie_processes)]
            let _holder = Command::new(std::env::current_exe().expect("test executable"))
                .args(["--ignored", "--exact", "fixture_lock_holder", "--nocapture"])
                .env("AETHER_SKEW_FIXTURE_SOCKET", &socket)
                .spawn()
                .expect("replacement process");
        }
        let reply = ServerFrame::Reply {
            id: frame.id,
            result,
        };
        let encoded = format!("{}\n", serde_json::to_string(&reply).expect("encode"));
        write.write_all(encoded.as_bytes()).await.expect("reply");
        if is_shutdown && mode != "linger" {
            write.flush().await.expect("flush");
            tokio::time::sleep(Duration::from_millis(200)).await;
            std::process::exit(0);
        }
    }
}

/// A served window this build cannot speak, so the CLI asks only once.
fn refusal_of(mode: &str) -> &'static str {
    if mode == "stall-confirm" {
        "fixture speaks protocol 1; this daemon speaks 999 to 999"
    } else {
        "fixture speaks protocol 1"
    }
}

#[tokio::test]
#[ignore = "subprocess fixture, launched only by the tests above"]
async fn fixture_peer() {
    use aether_protocol::{ErrorCode, ErrorReply, ServerFrame};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let socket = std::env::var_os("AETHER_SKEW_FIXTURE_SOCKET").expect("fixture socket");
    let mode = std::env::var("AETHER_SKEW_FIXTURE_MODE").expect("fixture mode");
    let mut term =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
    let welcoming = ["stall", "linger", "unclean", "replaced", "norecord"].contains(&mode.as_str());
    let mut confirming = false;
    let _lock = (welcoming && mode != "stall")
        .then(|| try_socket_lock(socket.as_ref()).expect("the fixture takes the lock"));
    let listener = tokio::net::UnixListener::bind(&socket).expect("bind fixture");
    loop {
        tokio::select! {
            _ = term.recv() => {
                if mode != "ignore-term" {
                    std::fs::remove_file(&socket).expect("fixture removes its own socket");
                    return;
                }
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted.expect("accept");
                let mode = mode.clone();
                if welcoming {
                    tokio::spawn(serve_welcoming(stream, PathBuf::from(&socket), mode));
                    continue;
                }
                // The first connection is the CLI's own; the next confirms its refusal.
                let silent = mode == "silent" || (mode == "stall-confirm" && confirming);
                confirming = true;
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    let line = lines.next_line().await.unwrap().expect("hello");
                    let frame: aether_protocol::ClientFrame = serde_json::from_str(&line).unwrap();
                    if silent {
                        std::future::pending::<()>().await;
                    }
                    let reply = if mode == "invalid" {
                        "invalid JSON\n".to_owned()
                    } else {
                        let reply = ServerFrame::Reply { id: frame.id, result: Err(ErrorReply::new(
                            ErrorCode::Incompatible, refusal_of(&mode),
                        )) };
                        format!("{}\n", serde_json::to_string(&reply).unwrap())
                    };
                    write.write_all(reply.as_bytes()).await.expect("reply");
                });
            }
        }
    }
}
