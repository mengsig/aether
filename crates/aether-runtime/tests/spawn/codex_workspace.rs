use super::*;
use aether_engine::CodexAppEngine;
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

async fn coordinator_with_codex(program: &str) -> (Harness, BridgeCredentials) {
    let codex: Arc<dyn Engine> = Arc::new(CodexAppEngine::new(program, "0.161.0"));
    let mut h = harness_with_engines(
        None,
        2,
        "",
        None,
        HashMap::from([(EngineKind::CODEX, codex)]),
    )
    .await;
    let (parent, _) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "coordinator".into(),
                objective: Some("delegate a read-only review".into()),
                approval: Some(ApprovalPolicy::default()),
                start: true,
                ..Default::default()
            },
            Actor::user(),
        )
        .unwrap();
    let bridge = tokio::time::timeout(Duration::from_secs(5), h.ready.recv())
        .await
        .expect("coordinator started in time")
        .unwrap();
    assert_eq!(parent.id, bridge.agent);
    assert_eq!(parent.config.approval, ApprovalPolicy::default());
    (h, bridge)
}

async fn delegate_reviewer(
    h: &Harness,
    bridge: &BridgeCredentials,
    workspace: &Path,
    allowed_path: &Path,
) -> (String, bool) {
    tokio::time::timeout(
        Duration::from_secs(5),
        h.runtime.engine_tool(
            bridge.agent,
            &bridge.token,
            "delegate".into(),
            json!({
                "model": "codex/gpt-6-luna",
                "effort": "low",
                "role": "reviewer",
                "objective": "Read the Git log and diff without editing anything",
                "workspace_root": workspace,
                "allowed_paths": [allowed_path],
                "wait": false,
            }),
        ),
    )
    .await
    .expect("delegation answered in time")
    .expect("delegation reply")
}

#[tokio::test]
async fn codex_rejects_invalid_scope_before_creating_a_child() {
    let (h, bridge) = coordinator_with_codex("/bin/false").await;
    let root = h.runtime.config().workspace_root.as_deref().unwrap();
    let file = root.join("review.txt");
    std::fs::write(&file, "review").unwrap();
    let socket = root.join("review.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let missing = root.join("missing-review");

    for (cwd, allowed, invalid, reason) in [
        (file.as_path(), &file, &file, "expected a directory"),
        (root, &socket, &socket, "expected a file or directory"),
        (
            missing.as_path(),
            &file,
            &missing,
            "No such file or directory",
        ),
    ] {
        let (reply, is_error) = delegate_reviewer(&h, &bridge, cwd, allowed).await;
        assert!(is_error, "{reply}");
        assert!(reply.contains(invalid.to_str().unwrap()), "{reply}");
        assert!(reply.contains(reason), "{reply}");
        assert!(children_of(h.store.as_ref(), bridge.agent).is_empty());
    }
    h.runtime.shutdown().await;
}

#[tokio::test]
#[ignore = "needs a local Codex app-server, bubblewrap and Python 3; makes no model requests"]
async fn a_file_scoped_codex_reviewer_reads_a_linked_worktree_diff() {
    let fixture = tempfile::tempdir().unwrap();
    let shim = fixture.path().join("codex-shell-probe");
    std::fs::write(&shim, include_str!("codex_shell_probe.py")).unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (h, bridge) = coordinator_with_codex(shim.to_str().unwrap()).await;
    let root = h.runtime.config().workspace_root.as_deref().unwrap();
    workspace_integration::init_repo(root);
    workspace_integration::git(root, &["worktree", "add", "-q", "--detach", "review"]);
    let worktree = root.join("review");
    assert!(worktree.join(".git").is_file());
    let allowed = worktree.join("tracked.txt");
    std::fs::write(&allowed, "reviewed change\n").unwrap();

    let (reply, is_error) = delegate_reviewer(&h, &bridge, &worktree, &allowed).await;
    assert!(!is_error, "{reply}");
    let children = children_of(h.store.as_ref(), bridge.agent);
    let [child] = children.as_slice() else {
        panic!("expected one reviewer, got {children:?}");
    };
    let scope = h.store.agent(*child).unwrap().unwrap().scope;
    assert_eq!(scope.workspace_root.as_ref(), Some(&worktree));
    assert_eq!(scope.allowed_paths, [allowed]);
    let status = wait_until(h.store.as_ref(), *child, |status| status.is_terminal()).await;

    let report = std::fs::read(fixture.path().join("shell-result.json")).expect("shell ran");
    let report: Value = serde_json::from_slice(&report).unwrap();
    assert_eq!(report["exitCode"], 0, "{report}");
    let stdout = report["stdout"].as_str().unwrap();
    assert!(
        stdout.starts_with("base\n") && stdout.contains("+reviewed change"),
        "{report}"
    );
    assert_eq!(status.kind(), AgentStatusKind::Completed, "{status:?}");
    println!("{stdout}");
    h.runtime.shutdown().await;
}
