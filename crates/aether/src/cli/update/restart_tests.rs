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
    assert!(
        refusal
            .to_string()
            .contains("ownership was not verified as unmanaged"),
        "{refusal:#}"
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
