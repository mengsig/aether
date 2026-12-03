#![allow(clippy::expect_used)]

use super::*;

fn observed(version: Option<&str>, manager: Manager) -> Running {
    Running {
        pid: 42,
        socket: Some("/run/example/daemon.sock".into()),
        version: version.map(str::to_owned),
        manager,
        issue: None,
        restart: None,
    }
}

#[test]
fn only_a_verified_older_release_is_stale() {
    let target = Version::parse("1.5.0").expect("target");
    for (version, older) in [
        (Some("1.2.11"), Some(true)),
        (Some("1.5.0"), Some(false)),
        (Some("1.10.0"), Some(false)),
        (Some("custom"), None),
        (None, None),
    ] {
        assert_eq!(
            observed(version, Manager::Unmanaged).older_than(target),
            older
        );
    }
}

#[tokio::test]
async fn a_managed_stale_daemon_gets_the_manager_command_even_with_restart_consent() {
    let target = Version::parse("1.5.0").expect("target");
    let mut daemon = observed(Some("1.2.11"), Manager::Managed("archon".into()));
    let hint = handoff(&daemon, target).expect("manager handoff");
    assert!(hint.contains("`archon daemon restart`"), "{hint}");
    assert!(daemon.description().contains("/run/example/daemon.sock"));
    assert!(authorize(true, 1).expect("--yes"));
    let refusal = tokio::time::timeout(
        Duration::from_secs(1),
        restart_one(
            &mut daemon,
            Path::new("/does-not-exist/aether"),
            target,
            true,
        ),
    )
    .await
    .expect("bounded")
    .expect_err("never restart a managed process");
    assert_eq!(refusal.state, UpdateStopState::NotSent);
    assert!(
        refusal
            .error
            .to_string()
            .contains("ownership was not verified as unmanaged"),
        "{:#}",
        refusal.error
    );
}

#[test]
fn closing_input_or_declining_does_not_approve_restarts() {
    for (reply, yes) in [("", false), ("\n", false), ("n\n", false), ("yes\n", true)] {
        let mut output = Vec::new();
        assert_eq!(
            confirm(2, &mut reply.as_bytes(), &mut output).expect("prompt"),
            yes
        );
        let text = String::from_utf8(output).expect("prompt's UTF-8");
        assert!(text.contains("Restart 2 older unmanaged"));
        assert!(text.contains("[y/N]"));
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod lifecycle {
    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        cwd: std::path::PathBuf,
        socket: std::path::PathBuf,
    }

    impl Fixture {
        async fn compile() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let cwd = dir.path().canonicalize().expect("fixture cwd");
            let old = cwd.join("old-aether");
            let source =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/update_daemon.rs");
            let mut rustc = tokio::process::Command::new(option_env!("RUSTC").unwrap_or("rustc"));
            rustc
                .arg("--edition=2024")
                .arg(&source)
                .arg("-o")
                .arg(&old)
                .kill_on_drop(true);
            let output = tokio::time::timeout(Duration::from_secs(15), rustc.output())
                .await
                .expect("bounded fixture compilation")
                .expect("rustc");
            assert!(
                output.status.success(),
                "{:?}",
                String::from_utf8_lossy(&output.stderr)
            );
            for name in ["new-aether", "broken-aether"] {
                std::fs::hard_link(&old, cwd.join(name)).expect("fixture alias");
            }
            std::fs::create_dir(cwd.join("project")).expect("workspace");
            let socket = cwd.join("test.sock");
            assert!(!socket.exists());
            Self {
                _dir: dir,
                cwd,
                socket,
            }
        }

        async fn start_old(&self) -> tokio::process::Child {
            self.start_old_with("clean").await
        }

        async fn start_old_with(&self, stop_behavior: &str) -> tokio::process::Child {
            let mut command = tokio::process::Command::new(self.cwd.join("old-aether"));
            let mut child = command
                .arg("--socket")
                .arg(&self.socket)
                .args([
                    "daemon",
                    "--foreground",
                    "--workspace",
                    "project",
                    "--max-concurrent",
                    "2",
                    "--yolo",
                    "--allow-remote",
                ])
                .current_dir(&self.cwd)
                .env_remove(processes::MANAGED_BY)
                .env("AETHER_FIXTURE_STOP_BEHAVIOR", stop_behavior)
                .env("AETHER_FIXTURE_CWD", &self.cwd)
                .env("AETHER_FIXTURE_MARKER", "value = preserved ")
                .env("AETHER_DATA_DIR", "original-store")
                .env("AETHER_CONFIG_DIR", "original-config")
                .kill_on_drop(true)
                .spawn()
                .expect("older daemon process");
            tokio::time::timeout(Duration::from_secs(3), async {
                while !self.socket.exists() {
                    assert!(child.try_wait().expect("daemon status").is_none());
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("older daemon bound its socket");
            child
        }

        async fn apply(
            &self,
            old: &tokio::process::Child,
            binary: &str,
            answer: Option<&str>,
        ) -> Value {
            let inventory = self.discover(old, &self.socket).await;
            assert_eq!(inventory.selected_pid, old.id());
            self.reconcile(
                inventory,
                Selection::new(&self.socket, None),
                binary,
                answer,
            )
            .await
        }

        async fn discover(
            &self,
            old: &tokio::process::Child,
            socket: &Path,
        ) -> inventory::Inventory {
            let pid = old.id().expect("daemon still running");
            let process = processes::find(pid).expect("only the fixture process");
            let inventory = tokio::time::timeout(
                Duration::from_secs(3),
                inventory::discover_processes(socket, vec![process], None),
            )
            .await
            .expect("bounded discovery");
            let release = Version::parse("1.5.0").expect("target release");
            assert_eq!(inventory.daemons.len(), 1);
            let daemon = &inventory.daemons[0];
            assert_eq!(daemon.older_than(release), Some(true));
            assert_eq!(daemon.socket.as_deref(), Some(self.socket.as_path()));
            inventory
        }

        async fn reconcile(
            &self,
            inventory: inventory::Inventory,
            selection: Selection<'_>,
            binary: &str,
            answer: Option<&str>,
        ) -> Value {
            let release = Version::parse("1.5.0").expect("target release");
            assert_eq!(inventory.daemons.len(), 1);
            assert!(self.cwd.join(binary).is_file());
            let consent = |count| match answer {
                None => authorize(true, count),
                Some(answer) => confirm(count, &mut answer.as_bytes(), &mut Vec::new()),
            };
            tokio::time::timeout(
                Duration::from_secs(8),
                reconcile_inventory(
                    inventory,
                    selection,
                    &self.cwd.join(binary),
                    release,
                    answer.is_none(),
                    true,
                    consent,
                ),
            )
            .await
            .expect("bounded restart")
        }
    }

    #[tokio::test]
    async fn declining_preserves_the_daemon_and_yes_relaunches_with_its_original_settings() {
        use tokio::io::AsyncReadExt as _;

        let fixture = Fixture::compile().await;
        let mut old = fixture.start_old().await;
        let old_pid = old.id().expect("old PID");
        let mut observer = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::UnixStream::connect(&fixture.socket),
        )
        .await
        .expect("bounded observer connection")
        .expect("observe old daemon");
        let declined = fixture.apply(&old, "new-aether", Some("n\n")).await;
        assert_eq!(declined["daemons"][0]["action"], "declined");
        assert!(!selected_was_restarted(&declined));
        assert_eq!(
            declined["restart"],
            json!(["aether update --version v1.5.0 --yes"])
        );
        let mut byte = [0; 1];
        let read = tokio::time::timeout(Duration::from_secs(3), observer.read(&mut byte))
            .await
            .expect("the idle observer's fixture connection closes")
            .expect("observer EOF");
        assert_eq!(read, 0, "the idle probe never sent a greeting");
        assert!(old.try_wait().expect("status").is_none());

        let result = fixture.apply(&old, "new-aether", None).await;
        assert_eq!(result["daemons"][0]["action"], "restarted", "{result}");
        assert!(selected_was_restarted(&result));
        assert_eq!(result["restart"], json!([]));
        assert_clean_shutdown(&mut old, &fixture).await;

        assert_replacement_running(&fixture.socket, old_pid).await;
    }

    #[tokio::test]
    async fn a_failed_relaunch_is_reported_after_a_clean_shutdown() {
        let fixture = Fixture::compile().await;
        let mut old = fixture.start_old().await;
        let result = fixture.apply(&old, "broken-aether", Some("y\n")).await;
        let daemon = &result["daemons"][0];
        assert_eq!(daemon["action"], "failed", "{result}");
        assert!(
            daemon["hint"]
                .as_str()
                .expect("error")
                .contains("exit status: 42")
        );
        assert!(!fixture.socket.exists());
        assert_clean_shutdown(&mut old, &fixture).await;
        assert_eq!(daemon["stopped"], true, "{result}");
        assert_eq!(daemon["shutdown"], "exited");
        let error = ensure_restart_safe(&result).expect_err("the stopped daemon is gone");
        let message = error.to_string();
        assert!(message.contains("was stopped"), "{message}");
        assert!(message.contains("no replacement was verified"), "{message}");
        assert!(message.contains("exit status: 42"), "{message}");
        assert!(message.contains("original launcher"), "{message}");
        assert!(
            message.contains("working directory, environment, and daemon flags"),
            "{message}"
        );
        assert!(!message.contains("aether --socket"), "{message}");
        assert!(!message.contains("original-store"), "{message}");
    }

    #[tokio::test]
    async fn a_vanished_alias_does_not_hide_the_connected_daemons_failed_restart() {
        let fixture = Fixture::compile().await;
        let mut old = fixture.start_old().await;
        let alias = fixture.cwd.join("alias.sock");
        std::os::unix::fs::symlink(&fixture.socket, &alias).expect("alias");
        let connected = tokio::time::timeout(
            Duration::from_secs(2),
            aether_client::Client::connect(&alias),
        )
        .await
        .expect("bounded UI connection")
        .expect("connect through alias");
        assert_eq!(
            connected.verified_local_peer(),
            Some((old.id().expect("PID"), alias.as_path()))
        );
        std::fs::remove_file(&alias).expect("remove only the alias");
        let inventory = fixture.discover(&old, &alias).await;
        assert_eq!(inventory.selected_pid, None);
        let selection = Selection::new(&alias, Some(&connected));
        assert_eq!(selection.verified_pid, old.id());

        let result = fixture
            .reconcile(inventory, selection, "broken-aether", None)
            .await;
        let message = ensure_restart_safe(&result)
            .expect_err("discard the stale UI client")
            .to_string();
        assert_eq!(result["selected_pid"], old.id().expect("PID"));
        assert_eq!(result["daemons"][0]["shutdown"], "exited");
        assert!(
            message.contains(fixture.socket.to_str().expect("fixture socket")),
            "{message}"
        );
        assert!(message.contains("exit status: 42"), "{message}");
        assert_clean_shutdown(&mut old, &fixture).await;
    }

    #[tokio::test]
    async fn restarting_a_legacy_daemon_requires_reconnect_even_without_a_ui_client() {
        use crate::cli::update::{finish_report, launch::reconnect_after_install};

        let fixture = Fixture::compile().await;
        let mut old = fixture.start_old_with("legacy_protocol").await;
        let old_pid = old.id().expect("old PID");
        let alias = fixture.cwd.join("alias.sock");
        let selection = legacy_preview(&fixture, &old, &alias).await;
        let inventory = fixture.discover(&old, &alias).await;
        assert_eq!(
            inventory.selected_pid, None,
            "post-install probe cannot reach the alias"
        );
        let result = fixture
            .reconcile(inventory, selection, "new-aether", None)
            .await;
        assert_eq!(result["daemons"][0]["action"], "restarted", "{result}");
        let outcome = finish_report(&alias, result, json!({}), false);
        assert_eq!(
            reconnect_after_install(outcome, false).expect("accepted install"),
            Some(true),
            "the installed UI must use connect-only startup"
        );
        assert!(!alias.exists());
        assert_clean_shutdown(&mut old, &fixture).await;
        assert_replacement_running(&fixture.socket, old_pid).await;
    }

    #[tokio::test]
    async fn a_failed_legacy_relaunch_after_preview_is_still_a_selected_failure() {
        use crate::cli::update::{finish_report, launch::reconnect_after_install};

        let fixture = Fixture::compile().await;
        let mut old = fixture.start_old_with("legacy_protocol").await;
        let alias = fixture.cwd.join("alias.sock");
        let selection = legacy_preview(&fixture, &old, &alias).await;
        let inventory = fixture.discover(&old, &alias).await;
        assert_eq!(
            inventory.selected_pid, None,
            "post-install probe cannot reach the alias"
        );
        let result = fixture
            .reconcile(inventory, selection, "broken-aether", None)
            .await;
        assert_eq!(result["daemons"][0]["shutdown"], "exited", "{result}");
        let outcome = finish_report(&alias, result, json!({}), false);
        let failure = reconnect_after_install(outcome, true)
            .expect_err("a selected relaunch failure cannot re-exec");
        assert!(failure.to_string().contains("exit status: 42"), "{failure}");
        assert!(
            failure.to_string().contains("original launcher"),
            "{failure}"
        );
        assert_clean_shutdown(&mut old, &fixture).await;
    }

    async fn legacy_preview<'a>(
        fixture: &Fixture,
        old: &tokio::process::Child,
        alias: &'a Path,
    ) -> Selection<'a> {
        std::os::unix::fs::symlink(&fixture.socket, alias).expect("alias");
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            aether_client::Client::connect(alias),
        )
        .await
        .expect("bounded UI handshake")
        .expect_err("this UI cannot speak the daemon's protocol");
        assert!(
            matches!(error, aether_client::ClientError::Incompatible(_)),
            "{error}"
        );
        let inventory = fixture.discover(old, alias).await;
        assert_eq!(inventory.selected_pid, old.id());
        assert!(
            inventory.daemons[0].restart.is_some(),
            "lifecycle negotiated protocol 13"
        );
        let selection = Selection::new(alias, None).after_preview(&inventory);
        assert_eq!(selection.verified_pid, old.id());
        std::fs::remove_file(alias).expect("alias removed before accepting the install");
        selection
    }

    #[tokio::test]
    async fn a_shutdown_acknowledgement_and_missing_lock_do_not_confirm_exit() {
        let fixture = Fixture::compile().await;
        let mut old = fixture.start_old_with("wait_after_ack").await;
        let mut inventory = fixture.discover(&old, &fixture.socket).await;
        let inspection = inventory.daemons[0]
            .restart
            .take()
            .expect("verified daemon");
        let stop =
            crate::cli::lifecycle::verify_stop_for_update(inspection).expect("pin the daemon");
        let failure = stop
            .run(&fixture.socket, Duration::from_secs(2))
            .await
            .expect_err("a daemon still draining has not exited");
        assert_eq!(failure.state, UpdateStopState::Unconfirmed);
        assert!(
            !fixture.socket.exists(),
            "the socket vanished after Shutdown"
        );
        assert!(
            fixture.socket.with_extension("shutdown").exists(),
            "Shutdown reached the daemon"
        );
        assert!(old.try_wait().expect("status").is_none(), "still draining");
        std::fs::write(fixture.socket.with_extension("finish-stop"), b"").expect("finish stop");
        assert_clean_shutdown(&mut old, &fixture).await;
    }

    #[tokio::test]
    async fn an_inspection_peer_disconnected_before_shutdown_is_reported_as_not_sent() {
        let fixture = Fixture::compile().await;
        let mut old = fixture.start_old_with("disconnect_after_hello").await;
        let inventory = fixture.discover(&old, &fixture.socket).await;
        let inspection = inventory.daemons[0]
            .restart
            .as_ref()
            .expect("verified greeting");
        tokio::time::timeout(Duration::from_secs(2), async {
            while inspection.is_connected() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("client observed the disconnect");
        let selection = Selection::new(&fixture.socket, None);
        let result = fixture
            .reconcile(inventory, selection, "new-aether", None)
            .await;
        let daemon = &result["daemons"][0];
        assert_eq!(daemon["action"], "failed", "{result}");
        assert_eq!(daemon["shutdown"], "not_sent", "{result}");
        assert_eq!(daemon["stopped"], false, "{result}");
        assert!(old.try_wait().expect("status").is_none());
        assert!(!fixture.socket.with_extension("shutdown").exists());
        ensure_restart_safe(&result).expect("shutdown was never queued");
    }

    #[tokio::test]
    async fn a_disconnect_after_receiving_shutdown_leaves_the_exit_unconfirmed() {
        let fixture = Fixture::compile().await;
        let mut old = fixture.start_old_with("disconnect_on_shutdown").await;
        let result = fixture.apply(&old, "new-aether", None).await;
        let daemon = &result["daemons"][0];
        assert_eq!(daemon["action"], "failed", "{result}");
        assert_eq!(daemon["shutdown"], "unconfirmed", "{result}");
        assert!(
            daemon.get("stopped").is_some_and(Value::is_null),
            "{result}"
        );
        assert!(old.try_wait().expect("status").is_none());
        assert_eq!(
            std::fs::read_to_string(fixture.socket.with_extension("shutdown-received"))
                .expect("fixture received Shutdown"),
            "1.2.11"
        );
        let error = ensure_restart_safe(&result).expect_err("shutdown delivery is uncertain");
        assert!(
            error.to_string().contains("exit was not confirmed"),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains("Check whether it is still running"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn an_unclean_stop_after_exit_fails_while_the_daemon_is_unreaped() {
        let fixture = Fixture::compile().await;
        let mut old = fixture.start_old_with("unclean").await;
        let result = fixture.apply(&old, "new-aether", None).await;
        let daemon = &result["daemons"][0];
        assert_eq!(daemon["action"], "failed", "{result}");
        assert_eq!(daemon["stopped"], true, "{result}");
        assert_eq!(daemon["shutdown"], "exited", "{result}");
        let hint = daemon["hint"].as_str().expect("error");
        assert!(hint.contains("fixture agent survived"), "{hint}");
        // `old` has exited but nothing waited on it yet, so it can still be a zombie.
        let error = ensure_restart_safe(&result).expect_err("the daemon exited uncleanly");
        assert!(error.to_string().contains("was stopped"), "{error}");
        assert!(
            error.to_string().contains("fixture agent survived"),
            "{error}"
        );
        let status = tokio::time::timeout(Duration::from_secs(2), old.wait())
            .await
            .expect("bounded exit wait")
            .expect("shutdown status");
        assert!(status.success());
    }

    async fn assert_clean_shutdown(child: &mut tokio::process::Child, fixture: &Fixture) {
        let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .expect("bounded exit wait")
            .expect("shutdown status");
        assert!(status.success());
        assert_eq!(
            std::fs::read_to_string(fixture.socket.with_extension("shutdown"))
                .expect("shutdown record"),
            "1.2.11"
        );
    }

    async fn assert_replacement_running(socket: &Path, old_pid: u32) {
        tokio::time::timeout(Duration::from_secs(2), async {
            let client = aether_client::Client::connect(socket)
                .await
                .expect("relaunch");
            let welcome = client.welcome().expect("new greeting");
            assert_ne!(welcome.pid, old_pid);
            assert_eq!(welcome.daemon_version, "1.5.0");
            client.shutdown().await.expect("stop owned replacement");
        })
        .await
        .expect("relaunch verification is bounded");
    }
}

#[test]
fn a_failed_restart_that_sent_no_stop_keeps_the_client() {
    let failed = |selected, shutdown| {
        json!({
            "selected_pid": selected,
            "daemons": [{"pid": 7, "action": "failed", "hint": "refused", "shutdown": shutdown}],
        })
    };
    ensure_restart_safe(&failed(7, "not_sent")).expect("the daemon was never asked to stop");
    ensure_restart_safe(&failed(7, "exited")).expect_err("the daemon exited");
    let declined = json!({"selected_pid": 7, "daemons": [{"pid": 7, "action": "declined"}]});
    ensure_restart_safe(&declined).expect("a declined restart stopped nothing");
    ensure_restart_safe(&failed(8, "exited")).expect("another daemon's confirmed exit");
    ensure_restart_safe(&failed(8, "unconfirmed")).expect_err("an unconfirmed shutdown is fatal");
}

#[tokio::test]
async fn a_failure_before_any_stop_reports_the_daemon_as_not_stopped() {
    let release = Version::parse("1.5.0").expect("target");
    let daemon = observed(Some("1.2.11"), Manager::Unmanaged);
    let rows = restart_pending(
        vec![daemon],
        Path::new("/does-not-exist/aether"),
        release,
        true,
        |_| panic!("a broken binary is refused before asking"),
    )
    .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["action"], "failed", "{}", rows[0]);
    assert_eq!(rows[0]["stopped"], false, "{}", rows[0]);
    assert_eq!(rows[0]["shutdown"], "not_sent", "{}", rows[0]);
    let declined = report_pending(
        vec![observed(Some("1.2.11"), Manager::Unmanaged)],
        "declined",
        "no",
        true,
    );
    assert!(declined[0].get("stopped").is_none(), "{}", declined[0]);
}
