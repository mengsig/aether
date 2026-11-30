#![allow(clippy::expect_used)]

use super::*;

fn strings(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

#[test]
fn a_custom_socket_and_launch_settings_belong_to_the_daemon_process() {
    let root = tempfile::tempdir().expect("working directory");
    let workspace = root.path().join("project");
    std::fs::create_dir(&workspace).expect("workspace");
    let daemon = from_args(
        20,
        &strings(&[
            "aether",
            "daemon",
            "--foreground",
            "--workspace",
            "project",
            "--socket",
            "run with spaces/d.sock",
            "--max-concurrent",
            "2",
            "--allow-remote",
        ]),
        Some(root.path()),
        &strings(&[
            "AETHER_SOCKET=/wrong.sock",
            "AETHER_DATA_DIR=data with spaces",
            "VALUE= a=b ",
        ]),
    )
    .expect("daemon");
    let socket = daemon.socket.expect("socket");
    assert_eq!(socket, root.path().join("run with spaces/d.sock"));
    assert!(daemon.manager.is_none());
    let command = daemon
        .launch
        .expect("relaunch")
        .command(Path::new("/bin/aether"), &socket)
        .expect("launch command");
    assert_eq!(command.get_current_dir(), Some(root.path()));
    assert_eq!(command.get_program(), "/bin/aether");
    assert_eq!(
        command.get_args().collect::<Vec<_>>(),
        [
            "--socket",
            socket.to_str().expect("socket"),
            "daemon",
            "--foreground",
            "--detached",
            "--workspace",
            workspace.to_str().expect("workspace"),
            "--max-concurrent",
            "2",
            "--allow-remote",
        ]
    );
    assert!(
        command
            .get_envs()
            .any(|(key, value)| key == "VALUE" && value == Some(OsStr::new(" a=b ")))
    );
}

#[test]
fn a_legacy_managed_daemon_uses_the_manager_and_socket_from_its_environment() {
    let daemon = from_args(
        21,
        &strings(&["aether", "daemon", "--foreground"]),
        Some(Path::new("/srv/example")),
        &strings(&["AETHER_MANAGED_BY=archon", "AETHER_SOCKET=/run/archon.sock"]),
    )
    .expect("daemon");
    assert_eq!(
        daemon.socket.as_deref(),
        Some(Path::new("/run/archon.sock"))
    );
    assert_eq!(daemon.manager.as_deref(), Some(OsStr::new("archon")));
    assert!(daemon.launch.is_none());
}

#[test]
fn a_daemon_with_an_unreadable_environment_is_left_without_a_relaunch() {
    let daemon = from_args(
        22,
        &strings(&[
            "aether",
            "--socket=/run/daemon.sock",
            "daemon",
            "--foreground",
        ]),
        Some(Path::new("/srv/example")),
        &[],
    )
    .expect("daemon");
    assert_eq!(
        daemon.socket.as_deref(),
        Some(Path::new("/run/daemon.sock"))
    );
    assert!(!daemon.environment_read);
    assert!(daemon.launch.is_none());
}
