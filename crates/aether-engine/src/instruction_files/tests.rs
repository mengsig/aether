use std::fs;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::{ClaudeCodeEngine, CodexAppEngine, CodexEngine, Engine};

const PROBE_DIR: &str = "AETHER_INSTRUCTION_FILES_TEST_DIR";
const ORIGINAL: &str = "Original user turn.";
const CLAUDE_REPOSITORY: &str = "Claude repository mentions @sample.txt";
const PROBE_SCRIPT: &str = r#"#!/bin/sh
set -eu
case "$1" in
  exec)
    printf '%s\n' "$@" > exec.args
    cat > exec.input
    ;;
  app-server)
    printf '%s\n' "$@" > app.args
    IFS= read -r initialize
    printf '%s\n' '{"id":1,"result":{}}'
    IFS= read -r thread
    printf '%s\n' "$thread" > app.thread
    printf '%s\n' '{"id":2,"result":{"thread":{"id":"example-thread"}}}'
    IFS= read -r turn
    printf '%s\n' "$turn" > app.input
    ;;
  *)
    printf '%s\n' "$@" > claude.args
    IFS= read -r turn
    printf '%s\n' "$turn" > claude.input
    ;;
esac
"#;

#[derive(Debug, PartialEq, Eq)]
struct Launch {
    args: String,
    input: String,
}

#[tokio::test]
async fn native_launches_load_instruction_files_only_in_no_prompt_mode() {
    if let Some(root) = std::env::var_os(PROBE_DIR) {
        launch_adapters(Path::new(&root)).await;
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    setup_launch_probe(root);
    let baseline = capture(root, false, false).await;
    let empty = capture(root, true, true).await;
    for launch in &empty {
        assert_eq!(launch.input, ORIGINAL);
        assert!(!launch.args.contains("instructions ("));
    }

    write_instruction_fixtures(root);
    assert_eq!(capture(root, false, true).await, baseline);
    let defaults = capture(root, true, false).await;
    let overrides = capture(root, true, true).await;
    for (launches, user_claude, user_codex) in [
        (defaults, "default Claude home", "default Codex home"),
        (overrides, "override Claude home", "override Codex home"),
    ] {
        assert_claude_launch(&launches[0], user_claude);
        for launch in &launches[1..] {
            assert_codex_launch(launch, user_codex);
        }
    }
}

fn setup_launch_probe(root: &Path) {
    assert!(root.is_absolute());
    for dir in [
        "repo/.claude",
        "home/.claude",
        "home/.codex",
        "repo/claude-profile",
        "repo/codex-profile",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    crate::test_script::write(&root.join("capture"), PROBE_SCRIPT);
    assert!(root.join("capture").is_file());
}

fn write_instruction_fixtures(root: &Path) {
    for (path, text) in [
        ("home/.claude/CLAUDE.md", "default Claude home"),
        ("home/.codex/AGENTS.md", "default Codex home"),
        ("repo/claude-profile/CLAUDE.md", "override Claude home"),
        ("repo/codex-profile/AGENTS.md", "override Codex home"),
        ("repo/CLAUDE.md", CLAUDE_REPOSITORY),
        ("repo/.claude/CLAUDE.md", "Claude hidden directory"),
        ("repo/.claude/local-content.md", "Claude local"),
        ("repo/AGENTS.md", "Codex repository"),
    ] {
        let content = format!(
            "{text}\n{}énever injected",
            "x".repeat(MAX_FILE_BYTES - text.len() - 2)
        );
        assert_eq!(content.as_bytes()[MAX_FILE_BYTES - 1], 0xc3);
        assert_eq!(content.as_bytes()[MAX_FILE_BYTES], 0xa9);
        fs::write(root.join(path), content).unwrap();
    }
    std::os::unix::fs::symlink(
        ".claude/local-content.md",
        root.join("repo/CLAUDE.local.md"),
    )
    .unwrap();
}

async fn capture(root: &Path, vendor_prompt: bool, use_override: bool) -> [Launch; 3] {
    let repo = root.join("repo");
    for file in [
        "claude.args",
        "claude.input",
        "exec.args",
        "exec.input",
        "app.args",
        "app.thread",
        "app.input",
    ] {
        match fs::remove_file(repo.join(file)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => panic!("cannot clear capture {file}: {error}"),
        }
    }
    let mut probe = Command::new(std::env::current_exe().unwrap());
    probe
        .args([
            "--exact",
            "instruction_files::tests::native_launches_load_instruction_files_only_in_no_prompt_mode",
        ])
        .env(PROBE_DIR, root)
        .env("HOME", root.join("home"))
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .env_remove("AETHER_PARITY_ABLATE")
        .kill_on_drop(true);
    if vendor_prompt {
        probe.env("AETHER_PARITY_ABLATE", "vendor_prompt");
    }
    if use_override {
        probe.env("CLAUDE_CONFIG_DIR", "claude-profile");
        probe.env("CODEX_HOME", "codex-profile");
    }
    let output = tokio::time::timeout(Duration::from_secs(10), probe.output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    ["claude", "exec", "app"].map(|engine| read_launch(&repo, engine))
}

fn read_launch(repo: &Path, engine: &str) -> Launch {
    let mut args = fs::read_to_string(repo.join(format!("{engine}.args"))).unwrap();
    let input = fs::read_to_string(repo.join(format!("{engine}.input"))).unwrap();
    let input = match engine {
        "claude" => {
            let message: Value = serde_json::from_str(&input).unwrap();
            assert_eq!(message["message"]["role"], "user");
            let content = message["message"]["content"].as_array().unwrap();
            assert!((1..=2).contains(&content.len()));
            assert_eq!(content[0]["text"], ORIGINAL);
            let mut text = ORIGINAL.to_owned();
            if let Some(document) = content.get(1) {
                assert_eq!(document["type"], "document");
                assert_eq!(document["source"]["type"], "text");
                assert_eq!(document["source"]["media_type"], "text/plain");
                text.push_str(document["source"]["data"].as_str().unwrap());
            }
            text
        }
        "app" => {
            let params: Value = serde_json::from_str(&input).unwrap();
            assert_eq!(params["method"], "turn/start");
            args.push_str(&fs::read_to_string(repo.join("app.thread")).unwrap());
            params["params"]["input"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        }
        _ => input,
    };
    Launch { args, input }
}

fn assert_claude_launch(launch: &Launch, user: &str) {
    assert!(launch.args.contains("--system-prompt\ncontract\n"));
    assert_instructions(
        &launch.input,
        &[
            ("User", "CLAUDE.md", user),
            ("Repository", "CLAUDE.md", CLAUDE_REPOSITORY),
            ("Repository", ".claude/CLAUDE.md", "Claude hidden directory"),
            ("Repository", "CLAUDE.local.md", "Claude local"),
        ],
    );
}

fn assert_codex_launch(launch: &Launch, user: &str) {
    assert!(launch.args.contains("project_doc_max_bytes=0"));
    assert_instructions(
        &launch.input,
        &[
            ("User", "AGENTS.md", user),
            ("Repository", "AGENTS.md", "Codex repository"),
        ],
    );
}

fn assert_instructions(input: &str, files: &[(&str, &str, &str)]) {
    assert!(input.starts_with(ORIGINAL));
    assert_eq!(input.matches(TRUNCATED).count(), files.len());
    assert!(!input.contains("énever injected"));
    let expected = files
        .iter()
        .fold(ORIGINAL.to_owned(), |mut text, (kind, file, marker)| {
            let fill = "x".repeat(MAX_FILE_BYTES - marker.len() - 2);
            text.push_str(&format!(
                "\n\n## {kind} instructions ({file})\n\n{marker}\n{fill}\n\n{TRUNCATED}"
            ));
            text
        });
    assert_eq!(input, expected);
}

async fn launch_adapters(root: &Path) {
    let program = root.join("capture");
    let program = program.to_str().unwrap();
    let engines: [&dyn Engine; 3] = [
        &ClaudeCodeEngine::new(program, "2.1.345"),
        &CodexEngine::new(program, "0.177.3"),
        &CodexAppEngine::new(program, "0.177.3"),
    ];
    for engine in engines {
        let cancel = CancellationToken::new();
        let mut run = engine
            .run(probe_turn(root.join("repo")), cancel.clone())
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(3), async {
            while run.events.recv().await.is_some() {}
        })
        .await;
        cancel.cancel();
        assert!(result.is_ok(), "capture timed out for {}", engine.adapter());
    }
}

fn probe_turn(cwd: PathBuf) -> EngineTurn {
    EngineTurn {
        prompt: ORIGINAL.into(),
        images: Vec::new(),
        system_prompt: "contract".into(),
        session: None,
        session_usage: Default::default(),
        session_model_usage: None,
        new_session_id: "11111111-2222-4333-8444-555555555555".into(),
        session_recorder: None,
        model: None,
        effort: None,
        cwd,
        extra_dirs: Vec::new(),
        summary_only: false,
        compact_session: false,
        auto_compact_tokens: None,
        lean_host_context: false,
        network_access: true,
        bypass_permissions: true,
        hidden_env: Vec::new(),
        tool_hidden_env: Vec::new(),
        temp_dir: None,
        build_env: Vec::new(),
        mcp: None,
        redactor: Default::default(),
    }
}

#[tokio::test]
async fn existing_nonregular_files_fail_before_a_model_request() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let path = cwd.join("AGENTS.md");
    nix::unistd::mkfifo(&path, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    let peer = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(&path)
        .unwrap();
    let turn = probe_turn(cwd);
    let environment = [("CODEX_HOME".into(), dir.path().join("profile"))];
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        read(&turn, Profile::Codex, &environment),
    )
    .await;
    drop(peer);
    let error = result.expect("reading a FIFO must not block").unwrap_err();
    assert!(error.proves_no_submission());
    assert!(
        matches!(error, EngineError::Instructions { path: failed_path, source }
        if failed_path == path && source.to_string().contains("not a regular file"))
    );
}

#[tokio::test]
async fn repository_instruction_links_cannot_read_outside_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside.md");
    fs::write(&outside, "outside workspace").unwrap();
    let cwd = dir.path().canonicalize().unwrap().join("repo");
    fs::create_dir(&cwd).unwrap();
    let path = cwd.join("AGENTS.md");
    std::os::unix::fs::symlink(&outside, &path).unwrap();

    let turn = probe_turn(cwd);
    let environment = [("CODEX_HOME".into(), dir.path().join("profile"))];
    let error = read(&turn, Profile::Codex, &environment).await.unwrap_err();
    assert!(error.proves_no_submission());
    assert!(
        matches!(error, EngineError::Instructions { path: failed_path, source }
        if failed_path == path && source.kind() == io::ErrorKind::PermissionDenied)
    );
}
