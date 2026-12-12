//! Issue #565: the app-server holds its thread's writer lock until it exits,
//! so a turn is reported over only once its server is gone.

use std::path::Path;
use std::time::{Duration, Instant};

use super::*;

/// A `codex app-server` stand-in that records its pid, runs one turn and then
/// lingers: ignoring SIGTERM after a completed turn, and after a failed one -
/// its output closed, as a crashing server's is - obeying it.
fn lingering_app_server(dir: &Path, complete: bool) {
    let (trap, end) = if complete {
        (
            "trap '' TERM",
            r#"echo '{"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"u1","status":"completed","items":[]}}}'"#,
        )
    } else {
        ("trap 'exit 0' TERM", "exec >&- 2>&-")
    };
    let script = format!(
        r#"#!/bin/sh
echo $$ > "$(dirname "$0")/pid"
{trap}
read -r init
echo '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
read -r start
echo '{{"jsonrpc":"2.0","id":2,"result":{{"thread":{{"id":"t1"}},"model":"m"}}}}'
read -r turn
echo '{{"jsonrpc":"2.0","id":3,"result":{{"turn":{{"id":"u1"}}}}}}'
{end}
while :; do sleep 0.1; done
"#
    );
    crate::test_script::write(&dir.join("codex"), &script);
}

/// Run one turn on the stand-in in `dir`; the outcome, and whether its
/// server was still alive when the outcome arrived.
async fn run_turn(dir: &Path) -> (EngineOutcome, bool, Duration) {
    let engine = CodexAppEngine::new(dir.join("codex").to_string_lossy(), "test");
    let mut t = turn(None, false);
    t.cwd = dir.to_path_buf();
    t.extra_dirs.clear();
    t.mcp = None;
    let mut run = engine
        .run(t, CancellationToken::new())
        .await
        .expect("spawns");
    let started = Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match run.events.recv().await {
                Some(EngineEvent::Done(outcome)) => break outcome,
                Some(_) => {}
                None => panic!("the driver ended without an outcome"),
            }
        }
    })
    .await
    .expect("the stand-in ends the turn");
    let elapsed = started.elapsed();
    let pid: i32 = std::fs::read_to_string(dir.join("pid"))
        .expect("the stand-in recorded its pid")
        .trim()
        .parse()
        .expect("a pid");
    assert!(pid > 1, "not a server pid: {pid}");
    let alive = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok();
    (outcome, alive, elapsed)
}

#[tokio::test]
async fn a_completed_turn_ends_only_once_its_server_is_gone() {
    let dir = tempfile::tempdir().expect("tempdir");
    lingering_app_server(dir.path(), true);
    let (outcome, alive, elapsed) = run_turn(dir.path()).await;
    assert!(!outcome.is_error, "{outcome:?}");
    assert!(
        !alive,
        "the next turn's thread/resume would meet its writer lock"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "a completed turn's server is killed, not waited on: {elapsed:?}"
    );
}

#[tokio::test]
async fn a_failed_turn_lets_its_server_exit_before_reporting() {
    let dir = tempfile::tempdir().expect("tempdir");
    lingering_app_server(dir.path(), false);
    let (outcome, alive, _) = run_turn(dir.path()).await;
    assert!(outcome.is_error, "{outcome:?}");
    assert!(
        !alive,
        "the next turn's thread/resume would meet its writer lock"
    );
}
