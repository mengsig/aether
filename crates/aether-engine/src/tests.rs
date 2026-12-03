use super::*;

/// `Max` is a real Codex level on current CLIs (`codex debug
/// models` lists it for most of Aether's catalog) - every level maps.
#[test]
fn codex_effort_arg_maps_every_level() {
    assert_eq!(codex_effort_arg(Effort::Low), "low");
    assert_eq!(codex_effort_arg(Effort::Medium), "medium");
    assert_eq!(codex_effort_arg(Effort::High), "high");
    assert_eq!(codex_effort_arg(Effort::XHigh), "xhigh");
    assert_eq!(codex_effort_arg(Effort::Max), "max");
}

#[test]
fn session_ids_look_like_uuids() {
    let id = new_session_id();
    assert_eq!(id.len(), 36);
    assert_eq!(
        id.split('-').map(str::len).collect::<Vec<_>>(),
        vec![8, 4, 4, 4, 12]
    );
    assert_ne!(id, new_session_id());
}

/// The daemon's secrets and its own socket must not reach an engine
/// child either: the engine drives its own shell. HOME stands in for the
/// credential - the test process has it, a login shell does not put it
/// back, and setting a variable is `unsafe`, which the workspace forbids.
#[tokio::test(flavor = "multi_thread")]
async fn an_engine_child_cannot_read_a_variable_the_daemon_hides() {
    assert!(std::env::var("HOME").is_ok(), "the test needs HOME set");
    let mut run = run_process(
        "bash",
        vec!["-lc".into(), "printenv".into()],
        PathBuf::from("/"),
        &["HOME".to_owned()],
        None,
        &[],
        &aether_core::redact::Redactor::default(),
        String::new(),
        false,
        None,
        CancellationToken::new(),
        |line| vec![EngineEvent::Note(line.to_owned())],
    )
    .await
    .expect("spawn bash");
    let mut printed = Vec::new();
    while let Some(event) = run.events.recv().await {
        if let EngineEvent::Note(line) = event {
            printed.push(line);
        }
    }
    assert!(
        printed.iter().any(|l| l.starts_with("PATH=")),
        "printenv did not run: {printed:?}"
    );
    assert!(
        !printed.iter().any(|l| l.starts_with("HOME=")),
        "the hidden variable reached the engine child: {printed:?}"
    );
}

/// An engine CLI and everything it starts find the agent's own temp dir,
/// even when the daemon hides its own TMPDIR.
#[tokio::test(flavor = "multi_thread")]
async fn an_engine_child_gets_the_agent_temp_dir() {
    let dir = PathBuf::from("/var/agent-temp/0123456789AB");
    let mut run = run_process(
        "bash",
        vec!["-lc".into(), "printenv".into()],
        PathBuf::from("/"),
        &["TMPDIR".to_owned(), "TEMP".to_owned()],
        Some(&dir),
        &[],
        &aether_core::redact::Redactor::default(),
        String::new(),
        false,
        None,
        CancellationToken::new(),
        |line| vec![EngineEvent::Note(line.to_owned())],
    )
    .await
    .expect("spawn bash");
    let mut printed = Vec::new();
    while let Some(event) = run.events.recv().await {
        if let EngineEvent::Note(line) = event {
            printed.push(line);
        }
    }
    for name in aether_core::agent_temp::ENV_VARS {
        let expected = format!("{name}={}", dir.display());
        assert!(
            printed.contains(&expected),
            "{expected} missing: {printed:?}"
        );
    }
}

/// The escalation is the whole point of the ladder: a group member that
/// ignores TERM has to be killed, and the runtime must still be there to
/// do it. `exec` keeps the ignored disposition, so the `sleep` that
/// survives the shell ignores TERM too.
#[tokio::test(flavor = "multi_thread")]
async fn a_group_that_ignores_term_is_killed_after_the_grace() {
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};

    let mut command = tokio::process::Command::new("sh");
    command
        .args(["-c", "trap '' TERM; exec sleep 30"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    command.as_std_mut().process_group(0);
    let mut child = command.spawn().expect("spawn sh");
    let pid = child.id();
    // The disposition is set by the shell; signalling before it runs
    // would test nothing.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let started = std::time::Instant::now();
    kill_group(pid).await;
    let status = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
        .await
        .expect("the ladder left the group running")
        .expect("wait");

    assert_eq!(
        status.signal(),
        Some(nix::sys::signal::Signal::SIGKILL as i32),
        "TERM was honoured after all, or the escalation never ran: {status:?}"
    );
    assert!(
        started.elapsed() >= GROUP_TERM_GRACE,
        "the group was killed without being given the TERM grace"
    );
}

/// A cancel is reported when it is decided, not when the group is finally
/// gone: awaiting the ladder first made every cancel - an operator's
/// included - land a whole `GROUP_TERM_GRACE` late.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_is_reported_before_the_term_ladder_runs() {
    let cancel = CancellationToken::new();
    let mut run = run_process(
        "sh",
        vec!["-c".into(), "exec sleep 30".into()],
        PathBuf::from("/"),
        &[],
        None,
        &[],
        &aether_core::redact::Redactor::default(),
        String::new(),
        false,
        None,
        cancel.clone(),
        |line| vec![EngineEvent::Note(line.to_owned())],
    )
    .await
    .expect("spawn sh");

    let started = std::time::Instant::now();
    cancel.cancel();
    let event = tokio::time::timeout(GROUP_TERM_GRACE, run.events.recv())
        .await
        .expect("the cancel was reported only after the ladder")
        .expect("the run reports its cancel");
    assert!(
        matches!(&event, EngineEvent::Done(o) if !o.closing_accounting && o.error.as_deref() == Some("cancelled")),
        "{event:?}"
    );
    assert!(
        started.elapsed() < GROUP_TERM_GRACE,
        "the report waited on the ladder: {:?}",
        started.elapsed()
    );
}

#[test]
fn side_effect_classes() {
    use aether_core::tool::SideEffectClass::*;
    assert_eq!(side_effect_of("Read"), ReadOnly);
    assert_eq!(side_effect_of("Edit"), IdempotentMutation);
    assert_eq!(side_effect_of("Bash"), Mutation);
    assert_eq!(side_effect_of("mcp__aether__delegate"), ReadOnly);
}

#[tokio::test]
async fn stdout_read_error_preserves_stderr_and_session_loss_for_retry() {
    let dir = tempfile::tempdir().unwrap();
    let mut run = run_process(
        "bash",
        vec![
            "-c".into(),
            "printf 'session not found: old conversation\\n' >&2; printf '\\377\\n'; sleep 60"
                .into(),
        ],
        dir.path().to_path_buf(),
        &[],
        None,
        &[],
        &aether_core::redact::Redactor::default(),
        String::new(),
        false,
        None,
        CancellationToken::new(),
        |_| Vec::new(),
    )
    .await
    .unwrap();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(event) = run.events.recv().await {
            if let EngineEvent::Done(outcome) = event {
                return outcome;
            }
        }
        panic!("missing Done");
    })
    .await
    .unwrap();
    assert!(outcome.is_error);
    assert!(outcome.session_lost);
    let error = outcome.error.unwrap();
    assert!(error.contains("stdout read error"), "{error}");
    assert!(error.contains("old conversation"), "{error}");
}

#[tokio::test]
async fn process_crash_without_a_result_has_no_closing_accounting() {
    let mut run = run_process(
        "sh",
        vec!["-c".into(), "exit 1".into()],
        PathBuf::from("/"),
        &[],
        None,
        &[],
        &aether_core::redact::Redactor::default(),
        String::new(),
        false,
        None,
        CancellationToken::new(),
        |_| Vec::new(),
    )
    .await
    .expect("spawn sh");
    let Some(EngineEvent::Done(outcome)) = run.events.recv().await else {
        panic!("expected crash outcome");
    };
    assert!(outcome.is_error);
    assert!(
        outcome
            .error
            .as_deref()
            .unwrap()
            .contains("without a result")
    );
    assert!(!outcome.closing_accounting);
    assert_eq!(outcome.usage, Usage::default());
}

#[tokio::test]
async fn a_silently_killed_engine_has_no_dangling_separator() {
    let mut run = run_process(
        "sh",
        vec!["-c".into(), "kill -9 $$".into()],
        PathBuf::from("/"),
        &[],
        None,
        &[],
        &aether_core::redact::Redactor::default(),
        String::new(),
        false,
        None,
        CancellationToken::new(),
        |_| Vec::new(),
    )
    .await
    .expect("spawn sh");
    let Some(EngineEvent::Done(outcome)) = run.events.recv().await else {
        panic!("expected crash outcome");
    };
    let error = outcome.error.unwrap();
    assert!(error.contains("signal: 9"), "{error}");
    assert!(error.ends_with("without a result"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_first_write_to_an_engine_that_already_exited_is_reported() {
    let mut run = run_process(
        "sh",
        vec!["-c".into(), "exit 0".into()],
        PathBuf::from("/"),
        &[],
        None,
        &[],
        &aether_core::redact::Redactor::default(),
        "x".repeat(1 << 20),
        false,
        None,
        CancellationToken::new(),
        |_| Vec::new(),
    )
    .await
    .expect("spawn sh");
    let mut error = None;
    while let Some(event) = run.events.recv().await {
        if let EngineEvent::Done(outcome) = event {
            error = outcome.error;
        }
    }
    let error = error.expect("an outcome error");
    assert!(error.contains("stdin write error"), "{error}");
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_engine_is_reaped_by_the_next_start() {
    // Kept: the registry is process-wide, and later engines refuse to start unrecorded.
    let dir = tempfile::tempdir().unwrap().keep();
    std::fs::set_permissions(
        dir.as_path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    orphans::init(dir.as_path(), &Default::default()).unwrap();
    let mut run = run_process(
        "sleep",
        vec!["60".into()],
        PathBuf::from("/"),
        &[],
        None,
        &[],
        &aether_core::redact::Redactor::default(),
        String::new(),
        false,
        None,
        CancellationToken::new(),
        |_| Vec::new(),
    )
    .await
    .expect("spawn sleep");
    assert!(std::fs::read_dir(dir.as_path()).unwrap().count() >= 1);
    let reaped = orphans::reap(dir.as_path(), &Default::default()).unwrap();
    assert_eq!(reaped.len(), 1, "{reaped:?}");
    let done = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(event) = run.events.recv().await {
            if let EngineEvent::Done(outcome) = event {
                return Some(outcome);
            }
        }
        None
    })
    .await
    .expect("the reaped engine ends");
    assert!(done.expect("an outcome").is_error);
}

/// A known value is masked whole in native stderr, before the shape rules
/// could rewrite the key inside it, on a failed run and on a successful one.
#[tokio::test]
async fn stderr_masks_the_known_secret_values_of_the_turn() {
    const TOKEN: &str = "listen-token-shapeless-0123456789";
    const WRAPPED: &str = "pre-sk-ant-api03-NOTAREALKEYbutkeyshaped0123456789.private-suffix";
    let redactor = aether_core::redact::Redactor::with_known_secrets([TOKEN, WRAPPED])
        .expect("known secrets compile");
    let stderr = format!("printf 'auth {TOKEN} {WRAPPED}\\n' >&2");
    for succeed in [false, true] {
        let script = if succeed {
            format!("{stderr}; echo done")
        } else {
            format!("{stderr}; exit 1")
        };
        let mut run = run_process(
            "sh",
            vec!["-c".into(), script],
            PathBuf::from("/"),
            &[],
            None,
            &[],
            &redactor,
            String::new(),
            false,
            None,
            CancellationToken::new(),
            |line| match line {
                "done" => vec![EngineEvent::Done(EngineOutcome::default())],
                _ => Vec::new(),
            },
        )
        .await
        .expect("spawn sh");
        let mut reported = Vec::new();
        while let Some(event) = run.events.recv().await {
            match event {
                EngineEvent::Note(text) => reported.push(text),
                EngineEvent::Done(outcome) => reported.extend(outcome.error),
                _ => {}
            }
        }
        let reported = reported.join("\n");
        assert!(
            reported.contains("auth [REDACTED:known_secret]"),
            "{reported}"
        );
        assert!(
            !reported.contains(TOKEN) && !reported.contains("private-suffix"),
            "succeed={succeed}: {reported}"
        );
    }
}

async fn spawn_in(program: &str, cwd: PathBuf) -> Result<ProcessRun, EngineError> {
    run_process(
        program,
        Vec::new(),
        cwd,
        &[],
        None,
        &[],
        &aether_core::redact::Redactor::default(),
        String::new(),
        false,
        None,
        CancellationToken::new(),
        |_| Vec::new(),
    )
    .await
}

#[tokio::test]
async fn run_process_tells_a_missing_workspace_from_a_missing_program() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("deleted");
    let error = spawn_in("sh", missing.clone()).await.err().unwrap();
    assert!(matches!(&error, EngineError::WorkspaceMissing { path } if path == &missing));
    let error = spawn_in("no-such-engine-binary", dir.path().into())
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, EngineError::NotInstalled { .. }),
        "{error:?}"
    );
    let file = dir.path().join("file");
    std::fs::write(&file, "").unwrap();
    let error = spawn_in("sh", file.clone()).await.err().unwrap();
    assert!(matches!(&error, EngineError::WorkspaceMissing { path } if path == &file));
}

/// A sweep of a stopped turn's or daemon's processes has begun: an engine
/// launched afterwards would escape it, so it never starts.
#[tokio::test(flavor = "multi_thread")]
async fn no_engine_starts_once_its_turn_or_daemon_stopped() {
    for daemon_stopped in [true, false] {
        let launch = EngineLaunchContext {
            run_id: aether_core::id::RunId::new(),
            agent_id: aether_core::id::AgentId::new(),
            generation: 0,
            task_id: None,
            spawns: SpawnGate::default(),
        };
        let cancel = CancellationToken::new();
        if daemon_stopped {
            launch.spawns.close();
        } else {
            cancel.cancel();
        }
        let ran = launch_touch(&launch, cancel).await;
        assert!(
            !ran,
            "an engine started after its stop (daemon: {daemon_stopped})"
        );
    }
}

/// Launch `touch` as an engine and report whether it ran; panics unless a
/// refused launch fails as a spawn error.
async fn launch_touch(launch: &EngineLaunchContext, cancel: CancellationToken) -> bool {
    let dir = tempfile::tempdir().expect("temp dir");
    let marker = dir.path().join("ran");
    let started = run_process_with_env(
        "touch",
        vec![marker.to_string_lossy().into_owned()],
        dir.path().to_path_buf(),
        &[],
        None,
        &[],
        &[],
        Some(launch),
        &aether_core::redact::Redactor::default(),
        String::new(),
        false,
        None,
        cancel,
        |_| Vec::new(),
    )
    .await;
    let Err(EngineError::Spawn { source, .. }) = started else {
        panic!("a refused engine launch did not fail to spawn");
    };
    assert!(source.to_string().contains("has stopped"), "{source}");
    marker.exists()
}
