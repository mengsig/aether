use super::{run_isolated, stderr, stdout};
use std::time::{Duration, Instant};

#[test]
fn display_flags_are_only_shown_for_the_tui() {
    let root = tempfile::tempdir().unwrap();
    for (args, visible) in [
        (vec!["--help"], true),
        (vec!["tui", "--help"], true),
        (vec!["run", "--help"], false),
        (vec!["schedule", "create", "--help"], false),
        (vec!["memory", "--help"], false),
        (vec!["memory", "list", "--help"], false),
        (vec!["daemon", "--help"], false),
    ] {
        let output = run_isolated(root.path(), &args);
        assert!(output.status.success(), "{}", stderr(&output));
        let help = stdout(&output);
        for flag in [
            "--theme",
            "--plain",
            "--ascii",
            "--reduced-motion",
            "--view-mode",
        ] {
            assert_eq!(help.contains(flag), visible, "{args:?}: {help}");
        }
    }
}

#[test]
fn daemon_actions_explain_the_commands_without_starting_anything() {
    let root = tempfile::tempdir().unwrap();
    for action in ["start", "stop", "restart", "status"] {
        let output = run_isolated(root.path(), &["daemon", action]);
        assert_eq!(output.status.code(), Some(2));
        let message = stderr(&output);
        assert!(
            message.contains(&format!("`aether daemon {action}` is not a command")),
            "{message}"
        );
        for hint in ["background", "--foreground", "aether stop", "aether status"] {
            assert!(message.contains(hint), "{message}");
        }
        assert!(!root.path().join("a.sock").exists());
        assert!(!root.path().join("data").exists());
    }
}

#[test]
fn stopping_an_absent_daemon_is_idempotent_in_text_and_json() {
    let root = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        let output = run_isolated(root.path(), &["stop"]);
        assert!(output.status.success(), "{}", stderr(&output));
        assert_eq!(stdout(&output).trim(), "aetherd not running");
    }
    let output = run_isolated(root.path(), &["stop", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        value,
        serde_json::json!({"stopping": false, "running": false, "outcome": "not_running"})
    );
    let socket = root.path().join("a.sock");
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let stale = run_isolated(root.path(), &["stop"]);
    assert!(stale.status.success(), "{}", stderr(&stale));
    assert_eq!(stdout(&stale).trim(), "aetherd not running");
    assert!(socket.exists());
}

#[test]
fn login_lists_providers_and_cli_handoffs_require_a_terminal() {
    let root = tempfile::tempdir().unwrap();
    let output = run_isolated(root.path(), &["login"]);
    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(
        message.contains("name a provider: aether login <provider>; providers:"),
        "{message}"
    );
    for provider in ["openai", "claude-code", "codex"] {
        assert!(message.contains(provider), "{message}");
    }
    for provider in ["claude-code", "codex"] {
        let began = Instant::now();
        let output = run_isolated(root.path(), &["login", provider]);
        assert!(began.elapsed() < Duration::from_secs(5));
        assert!(!output.status.success());
        let message = stderr(&output);
        assert!(
            message.contains("hands off to")
                && message.contains("needs a terminal; run it in a terminal"),
            "{message}"
        );
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.contains(&0x1b));
    }
}

#[tokio::test]
async fn malformed_config_fails_auto_start_before_creating_the_store() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("config")).unwrap();
    std::fs::write(
        root.path().join("config/config.toml"),
        "bad_startup_key = true\n",
    )
    .unwrap();
    let socket = root.path().join("a.sock");
    let startup_log = aether_protocol::paths::startup_log_path_for(&socket);
    let mut command =
        tokio::process::Command::from(super::isolated_command(root.path(), &["models"]));
    command.kill_on_drop(true);
    let child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let began = Instant::now();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match std::fs::read_to_string(&startup_log) {
                Ok(log) if log.contains("AETHER_STARTUP_ERROR_V1 ") => break,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("reading startup log: {error}"),
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("daemon did not report its startup failure");
    let failure_seen = Instant::now();
    let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .expect("launcher did not report the daemon failure promptly")
        .unwrap();
    eprintln!(
        "startup={:?} report={:?}",
        failure_seen.duration_since(began),
        failure_seen.elapsed()
    );
    assert!(!output.status.success());
    let log = std::fs::read_to_string(startup_log).unwrap();
    assert!(log.contains("AETHER_STARTUP_V1 ") && log.contains("\"phase\":\"config\""));
    assert!(log.contains("AETHER_STARTUP_ERROR_V1 ") && log.contains("bad_startup_key"));
    let message = stderr(&output);
    assert!(message.contains("bad_startup_key"), "{message}");
    assert!(message.contains("before it listened"), "{message}");
    assert!(!root.path().join("data/aether.db").exists());
    assert!(!root.path().join("data/aether.db-wal").exists());
    assert!(!root.path().join("data/migration-backups").exists());
}

#[test]
fn new_help_names_only_the_defaults_it_can_override() {
    let root = tempfile::tempdir().unwrap();
    let output = run_isolated(root.path(), &["new", "--help"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let help = stdout(&output)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        help.contains("taskless agent eligible to own a task"),
        "{help}"
    );
    assert!(
        help.contains("default workspace and approval policy"),
        "{help}"
    );
    assert!(
        help.contains("default model unless --model names one"),
        "{help}"
    );
    assert!(help.contains("Starts the daemon if needed"), "{help}");
}

#[test]
fn a_held_socket_lock_preserves_stop_behavior_and_has_a_distinct_start_exit() {
    use std::os::unix::fs::OpenOptionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.path().join("a.sock.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let stopped = run_isolated(root.path(), &["stop", "--timeout", "0"]);
    assert!(stopped.status.success(), "{}", stderr(&stopped));
    assert_eq!(stdout(&stopped).trim(), "aetherd already stopping");
    // Waiting on a lock that is never released is a stop past its limit.
    let waited = run_isolated(root.path(), &["stop", "--timeout", "1", "--json"]);
    assert_eq!(waited.status.code(), Some(124), "{}", stderr(&waited));
    let report: serde_json::Value = serde_json::from_slice(&waited.stdout).unwrap();
    assert_eq!(report["already"], true, "{report}");
    assert_eq!(report["timed_out"], true, "{report}");
    let started = run_isolated(root.path(), &["daemon", "--foreground"]);
    assert_eq!(
        started.status.code(),
        Some(i32::from(aether_client::DAEMON_LOCK_BUSY_EXIT)),
        "{}",
        stderr(&started)
    );
    assert!(stderr(&started).contains("another aether daemon"));
    assert!(!root.path().join("a.sock").exists());
}
