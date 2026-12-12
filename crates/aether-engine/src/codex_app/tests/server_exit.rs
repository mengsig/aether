//! Issue #565: the app-server holds its thread's writer lock until it exits,
//! so a turn is reported over only once its server is gone - including a
//! native server the npm launcher runs as its child.

use std::path::Path;
use std::time::{Duration, Instant};

use super::*;

/// How the stand-in ends its one turn.
#[derive(Clone, Copy)]
enum Ending {
    /// `turn/completed`, then it lingers ignoring SIGTERM.
    Completed,
    /// Its output closes, as a crashing server's does, and it lingers until SIGTERM.
    Failed,
    /// Stdout closes while the server keeps stderr and the writer lock open.
    StdoutClosed,
}

/// A `codex app-server` stand-in, `server`, that takes the thread's writer
/// lock (an flock on `lock`, as Codex does), records its pid and runs one turn.
fn native_server(dir: &Path, ending: Ending) {
    let (trap, end) = match ending {
        Ending::Completed => (
            "trap '' TERM",
            r#"echo '{"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"u1","status":"completed","items":[]}}}'"#,
        ),
        Ending::Failed => ("trap 'exit 0' TERM", "exec >&- 2>&-"),
        Ending::StdoutClosed => (
            "trap 'exit 0' TERM",
            "echo 'server kept stderr open' >&2\nexec >&-",
        ),
    };
    let script = format!(
        r#"#!/bin/sh
here="$(dirname "$0")"
exec 9>"$here/lock"
flock 9
echo $$ > "$here/pid"
{trap}
read -r init
echo '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
read -r start
echo '{{"jsonrpc":"2.0","id":2,"result":{{"thread":{{"id":"t1"}},"model":"m"}}}}'
read -r turn
echo '{{"jsonrpc":"2.0","id":3,"result":{{"turn":{{"id":"u1"}}}}}}'
echo '{{"jsonrpc":"2.0","method":"item/completed","params":{{"item":{{"type":"agentMessage","id":"reply","text":"original reply"}}}}}}'
{end}
while [ -d "$here" ]; do sleep 0.1; done
"#
    );
    crate::test_script::write(&dir.join("server"), &script);
}

/// The `codex` Aether launches: the server itself, or a launcher that runs it
/// as a child and waits, as the npm `codex` launcher does.
fn codex(dir: &Path, ending: Ending, launched: bool) {
    native_server(dir, ending);
    let script = match launched {
        false => "#!/bin/sh\nexec \"$(dirname \"$0\")/server\"\n",
        true => "#!/bin/sh\n\"$(dirname \"$0\")/server\" <&0 &\nwait\n",
    };
    crate::test_script::write(&dir.join("codex"), script);
}

/// What one turn on the stand-in in `dir` reported, and the state of its
/// server and writer lock at the moment the outcome arrived.
struct Ended {
    outcome: EngineOutcome,
    server_alive: bool,
    lock_free: bool,
    elapsed: Duration,
}

async fn run_turn(dir: &Path) -> Ended {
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
    let outcome = tokio::time::timeout(crate::codex_app::REAP_GRACE, async {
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
    let lock = std::fs::File::open(dir.join("lock")).expect("the server made its lock");
    let lock_free = lock.try_lock().is_ok();
    let pid: i32 = std::fs::read_to_string(dir.join("pid"))
        .expect("the server recorded its pid")
        .trim()
        .parse()
        .expect("a pid");
    assert!(pid > 1, "not a server pid: {pid}");
    // An exited server may linger as a zombie of whoever adopted it.
    let server_alive = std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        !stat
            .rsplit(')')
            .next()
            .is_some_and(|f| f.trim_start().starts_with('Z'))
    });
    Ended {
        outcome,
        server_alive,
        lock_free,
        elapsed,
    }
}

async fn assert_turn_ends_with_server_gone(ending: Ending, launched: bool) -> Ended {
    let dir = tempfile::tempdir().expect("tempdir");
    codex(dir.path(), ending, launched);
    let ended = run_turn(dir.path()).await;
    assert!(
        ended.lock_free,
        "the next turn's thread/resume would meet the writer lock"
    );
    assert!(!ended.server_alive, "the server outlived its turn");
    ended
}

#[tokio::test]
async fn a_completed_turn_ends_only_once_its_server_is_gone() {
    let ended = assert_turn_ends_with_server_gone(Ending::Completed, false).await;
    assert!(!ended.outcome.is_error, "{:?}", ended.outcome);
    assert!(
        ended.elapsed < Duration::from_secs(2),
        "a completed turn's server is killed, not waited on: {:?}",
        ended.elapsed
    );
}

#[tokio::test]
async fn a_launched_server_is_gone_too_when_its_turn_completes() {
    let ended = assert_turn_ends_with_server_gone(Ending::Completed, true).await;
    assert!(!ended.outcome.is_error, "{:?}", ended.outcome);
    assert!(
        ended.elapsed < Duration::from_secs(2),
        "{:?}",
        ended.elapsed
    );
}

#[tokio::test]
async fn a_failed_turn_lets_its_server_exit_before_reporting() {
    let ended = assert_turn_ends_with_server_gone(Ending::Failed, false).await;
    assert!(ended.outcome.is_error, "{:?}", ended.outcome);
}

#[tokio::test]
async fn stdout_eof_reaps_the_server_even_while_stderr_stays_open() {
    let ended = assert_turn_ends_with_server_gone(Ending::StdoutClosed, false).await;
    assert!(ended.outcome.is_error);
    assert!(!ended.outcome.teardown_unconfirmed);
    assert_eq!(ended.outcome.text.as_deref(), Some("original reply"));
    let error = ended.outcome.error.as_deref().expect("server exit error");
    assert!(error.starts_with("codex app-server exited: "), "{error}");
    assert!(error.contains("server kept stderr open"), "{error}");
}

#[tokio::test]
async fn cancellation_releases_the_writer_lock_during_a_blocked_prompt_write() {
    let dir = tempfile::tempdir().expect("tempdir");
    let executable = dir.path().join("codex");
    crate::test_script::write(
        &executable,
        r#"#!/bin/sh
here="$(dirname "$0")"
exec 9>"$here/lock"
flock 9
read -r init
echo '{"jsonrpc":"2.0","id":1,"result":{}}'
read -r start
echo '{"jsonrpc":"2.0","id":2,"result":{"thread":{"id":"t1"}}}'
dd bs=1 count=1 of="$here/input-started" status=none
while [ -d "$here" ]; do sleep 0.05; done
"#,
    );
    let engine = CodexAppEngine::new(executable.to_string_lossy(), "test");
    let mut t = turn(None, false);
    t.cwd = dir.path().to_path_buf();
    t.extra_dirs.clear();
    t.mcp = None;
    t.prompt = "replay ".repeat(80_000);
    let cancel = CancellationToken::new();
    let mut run = engine.run(t, cancel.clone()).await.expect("spawns");
    tokio::time::timeout(Duration::from_secs(3), async {
        while !std::fs::metadata(dir.path().join("input-started")).is_ok_and(|m| m.len() == 1) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the server read the first byte of turn/start");
    let lock = std::fs::File::open(dir.path().join("lock")).unwrap();
    assert!(lock.try_lock().is_err(), "the writer is still active");
    cancel.cancel();
    let receipt = tokio::time::timeout(crate::codex_app::REAP_GRACE, async {
        while let Some(event) = run.events.recv().await {
            if let EngineEvent::Done(outcome) = event {
                return outcome;
            }
        }
        panic!("the adapter closed without a receipt");
    })
    .await
    .expect("cancelling a pipe write must reach teardown inside the runtime reap budget");
    assert!(receipt.is_error && receipt.forced);
    assert!(
        !receipt.prompt_not_submitted,
        "a partial write is ambiguous"
    );
    assert!(!receipt.teardown_unconfirmed);
    lock.try_lock()
        .expect("Done must release the active writer");
}

#[tokio::test]
async fn indeterminate_group_exit_preserves_one_flagged_done_inside_the_reap_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    codex(dir.path(), Ending::Completed, false);
    let mut engine = CodexAppEngine::new(dir.path().join("codex").to_string_lossy(), "test");
    // Reading a file as a directory fails even for a privileged test runner.
    engine.group_proc_root = Some(Path::new("/dev/null"));
    let mut t = turn(None, false);
    t.cwd = dir.path().to_path_buf();
    t.extra_dirs.clear();
    t.mcp = None;
    let mut run = engine
        .run(t, CancellationToken::new())
        .await
        .expect("spawns");
    let receipts = tokio::time::timeout(crate::codex_app::REAP_GRACE, async {
        let mut receipts = Vec::new();
        while let Some(event) = run.events.recv().await {
            if let EngineEvent::Done(outcome) = event {
                receipts.push(outcome);
            }
        }
        receipts
    })
    .await
    .expect("the adapter closes inside the runtime reap budget");

    let [receipt] = receipts.as_slice() else {
        panic!("expected exactly one Done, got {receipts:?}");
    };
    assert!(receipt.teardown_unconfirmed);
    assert!(!receipt.is_error);
    assert!(receipt.closing_accounting);
    assert_eq!(receipt.session.as_deref(), Some("t1"));
    assert_eq!(receipt.stop_reason.as_deref(), Some("completed"));
    assert_eq!(receipt.text.as_deref(), Some("original reply"));
}
