//! A sandboxed turn may commit: its workspace's Git directories are writable roots.

use std::path::{Path, PathBuf};

use super::super::grant_git_dirs;
use super::*;

fn git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?}");
}

/// A checkout `main` with one commit and its linked worktree `linked`.
fn repositories() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().expect("tempdir");
    let main = root.path().join("main");
    std::fs::create_dir(&main).expect("main");
    git(&main, &["init", "-q"]);
    git(&main, &["commit", "-q", "--allow-empty", "-m", "base"]);
    let linked = root.path().join("linked");
    git(
        &main,
        &["worktree", "add", "-q", linked.to_str().expect("utf-8")],
    );
    (root, main, linked)
}

/// The writable roots `turn/start` gives a `network_access` turn in `cwd`.
async fn writable_roots(cwd: &Path, network_access: bool, bypass: bool) -> Value {
    let mut t = turn(None, bypass);
    t.cwd = cwd.to_path_buf();
    t.network_access = network_access;
    grant_git_dirs(&mut t).await;
    turn_params(&t, "th", false)["sandboxPolicy"]["writableRoots"].clone()
}

fn canonical(path: PathBuf) -> String {
    let path = std::fs::canonicalize(path).expect("canonical");
    path.to_str().expect("utf-8").to_owned()
}

#[tokio::test]
async fn a_sandboxed_turn_in_a_linked_worktree_may_write_both_git_directories() {
    let (_root, main, linked) = repositories();
    let common = canonical(main.join(".git"));
    let own = canonical(main.join(".git/worktrees/linked"));

    for (network, bypass) in [(false, false), (false, true), (true, false)] {
        assert_eq!(
            writable_roots(&linked, network, bypass).await,
            json!(["/shared", own, common]),
            "network {network}, bypass {bypass}"
        );
    }
}

#[tokio::test]
async fn a_sandboxed_turn_in_a_plain_checkout_names_its_git_directory() {
    let (_root, main, _linked) = repositories();
    assert_eq!(
        writable_roots(&main, false, false).await,
        json!(["/shared", canonical(main.join(".git"))]),
        "inside the workspace, yet named: Codex keeps `.git` read-only otherwise"
    );
}

#[tokio::test]
async fn only_a_sandboxed_turn_in_a_repository_gets_git_directories() {
    let outside = tempfile::tempdir().expect("tempdir");
    assert_eq!(
        writable_roots(outside.path(), false, false).await,
        json!(["/shared"]),
        "no repository, nothing to grant"
    );

    let (_root, _main, linked) = repositories();
    let mut full_access = turn(None, true);
    full_access.cwd = linked.clone();
    grant_git_dirs(&mut full_access).await;
    assert_eq!(full_access.extra_dirs, [PathBuf::from("/shared")]);

    let mut summary = turn(None, false);
    summary.cwd = linked;
    summary.summary_only = true;
    grant_git_dirs(&mut summary).await;
    assert_eq!(summary.extra_dirs, [PathBuf::from("/shared")]);
}

/// A `codex app-server` stand-in that saves the `turn/start` request beside
/// itself, as `turn.json`, and completes the turn.
fn capturing_app_server() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = r#"#!/bin/sh
read -r init
echo '{"jsonrpc":"2.0","id":1,"result":{}}'
read -r start
echo '{"jsonrpc":"2.0","id":2,"result":{"thread":{"id":"t1"},"model":"m"}}'
read -r turn
printf '%s\n' "$turn" > "$(dirname "$0")/turn.json"
echo '{"jsonrpc":"2.0","id":3,"result":{"turn":{"id":"u1"}}}'
echo '{"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"u1","status":"completed","items":[]}}}'
"#;
    crate::test_script::write(&dir.path().join("codex"), script);
    dir
}

#[tokio::test]
async fn a_launched_sandboxed_turn_sends_its_git_directories_as_writable_roots() {
    let (_root, main, linked) = repositories();
    let server = capturing_app_server();
    let engine = CodexAppEngine::new(server.path().join("codex").to_string_lossy(), "test");
    let mut t = turn(None, false);
    t.cwd = linked;
    t.mcp = None;
    let mut run = engine
        .run(t, CancellationToken::new())
        .await
        .expect("spawns");
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while run.events.recv().await.is_some() {}
    })
    .await
    .expect("the fake app server ends the turn");

    let sent = std::fs::read_to_string(server.path().join("turn.json")).expect("turn/start");
    let request: Value = serde_json::from_str(&sent).expect("JSON-RPC line");
    assert_eq!(request["method"], "turn/start");
    let common = canonical(main.join(".git"));
    let own = canonical(main.join(".git/worktrees/linked"));
    // Linux launches drop the fixture's `/shared`, which does not exist.
    let shared = (!cfg!(target_os = "linux")).then_some("/shared");
    let expected: Vec<&str> = shared.into_iter().chain([own.as_str(), &common]).collect();
    assert_eq!(
        request["params"]["sandboxPolicy"]["writableRoots"],
        json!(expected)
    );
}

/// `codex sandbox`'s output for a commit in `cwd` with only `roots` writable beside it.
fn commit_in_codex_sandbox(cwd: &Path, roots: &[PathBuf]) -> std::process::Output {
    let mut filesystem = String::from(r#""/"="read",":workspace_roots"="write""#);
    for root in roots {
        filesystem.push_str(&format!(",{}=\"write\"", json!(root)));
    }
    std::process::Command::new("codex")
        .args(["sandbox", "-P", "probe", "-c"])
        .arg(format!("permissions.probe.filesystem={{{filesystem}}}"))
        .args(["--", "sh", "-c"])
        .arg("echo change >> file && git add file && git -c user.name=t -c user.email=t@example.com commit -q -m change")
        .current_dir(cwd)
        .output()
        .expect("run codex sandbox")
}

/// `cargo test -p aether-engine --lib codex_app::tests::git_dirs -- --ignored`
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "needs codex >= 0.174 on PATH"]
async fn codex_sandbox_commits_only_with_the_granted_git_directories() {
    let (_root, main, linked) = repositories();
    for cwd in [&linked, &main] {
        let denied = commit_in_codex_sandbox(cwd, &[]);
        let stderr = String::from_utf8_lossy(&denied.stderr);
        assert!(
            !denied.status.success() && stderr.contains("index.lock': Read-only file system"),
            "{cwd:?} ungranted: {denied:?}"
        );
        let roots = crate::git_dir::commit_dirs(cwd).await;
        assert!(!roots.is_empty());
        let granted = commit_in_codex_sandbox(cwd, &roots);
        assert!(granted.status.success(), "{cwd:?} granted: {granted:?}");
    }
}
