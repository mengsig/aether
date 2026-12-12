//! `aether stop` right after a one-shot run: it waits for the daemon to exit,
//! within its limit, and a stop past the limit has an exit code of its own.
#![cfg(target_os = "linux")]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Longest any one CLI call may take before the test kills it and fails.
const CALL_LIMIT: Duration = Duration::from_secs(60);
/// What "well under" `aether stop`'s default ten seconds means here.
const QUICK_STOP: Duration = Duration::from_secs(6);
/// The objective that makes the mock model leave a hung process behind.
const HANG: &str = "leave a hung server";

/// An OpenAI-compatible model that answers every turn with text, except
/// that an objective naming [`HANG`] first runs `hang_command` through bash.
struct MockModel {
    url: String,
}

impl MockModel {
    fn start(hang_command: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let command = hang_command.clone();
                std::thread::spawn(move || answer(stream, &command));
            }
        });
        Self { url }
    }
}

fn answer(stream: TcpStream, hang_command: &str) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    reader.read_line(&mut request_line).unwrap();
    let mut length = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        if header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let mut stream = stream;
    if request_line.starts_with("GET") {
        let models = r#"{"object":"list","data":[{"id":"mock-1","object":"model"}]}"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{models}",
            models.len()
        );
        let _ = stream.write_all(reply.as_bytes());
        return;
    }
    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let _ = stream.write_all(completion(&request, hang_command).as_bytes());
}

/// One streamed chat completion: the bash call for a fresh [`HANG`] turn,
/// otherwise a short text answer.
fn completion(request: &serde_json::Value, hang_command: &str) -> String {
    let messages = request["messages"].as_array().cloned().unwrap_or_default();
    let ran_a_tool = messages.iter().any(|m| m["role"] == "tool");
    let asked_to_hang = messages.iter().any(|m| m.to_string().contains(HANG));
    let chunk = |delta: serde_json::Value, finish: Option<&str>| {
        let chunk = serde_json::json!({
            "id": "chatcmpl-stop", "object": "chat.completion.chunk", "created": 0,
            "model": "mock-1",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12},
        });
        format!("data: {chunk}\n\n")
    };
    let mut events = chunk(
        serde_json::json!({"role": "assistant", "content": ""}),
        None,
    );
    if asked_to_hang && !ran_a_tool {
        let arguments = serde_json::json!({ "command": hang_command }).to_string();
        let call = serde_json::json!({"tool_calls": [{"index": 0, "id": "call_hang", "type": "function",
            "function": {"name": "bash", "arguments": arguments}}]});
        events += &chunk(call, None);
        events += &chunk(serde_json::json!({}), Some("tool_calls"));
    } else {
        events += &chunk(serde_json::json!({"content": "Done."}), None);
        events += &chunk(serde_json::json!({}), Some("stop"));
    }
    events += "data: [DONE]\n\n";
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{events}"
    )
}

/// A private home: config, data, socket and workspace under one directory.
struct Home {
    dir: tempfile::TempDir,
    daemon: Option<Child>,
}

impl Home {
    fn new(model: &MockModel) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(dir.path().join("workspace")).unwrap();
        std::fs::write(
            config.join("providers.toml"),
            format!(
                "[providers.mock]\nname = \"Mock\"\nprotocol = \"openai-chat-completions\"\nbase_url = \"{}\"\n\
                 [providers.mock.auth]\nnone = true\n[[providers.mock.models]]\nid = \"mock-1\"\nname = \"Mock\"\n\
                 [providers.mock.models.capabilities]\ncontext_window = 32768\nmax_output_tokens = 4096\ntools = true\n",
                model.url
            ),
        )
        .unwrap();
        std::fs::write(
            config.join("config.toml"),
            "[model]\ndefault = \"mock/mock-1\"\n",
        )
        .unwrap();
        Self { dir, daemon: None }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn workspace(&self) -> PathBuf {
        self.root().join("workspace")
    }

    fn command(&self, args: &[&str]) -> Command {
        let root = self.root();
        let mut command = Command::new(env!("CARGO_BIN_EXE_aether"));
        command
            .args(args)
            .current_dir(self.workspace())
            .stdin(Stdio::null())
            .env("HOME", root)
            .env("PATH", "/usr/bin:/bin")
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("AETHER_CONFIG_DIR", root.join("config"))
            .env("AETHER_DATA_DIR", root.join("data"))
            .env("AETHER_SOCKET", root.join("daemon.sock"))
            .env("AETHER_ENGINE_SCOPE", "0")
            .env_remove("AETHER_REMOTE")
            .env_remove("AETHER_TCP_ADDR")
            .env_remove("AETHER_ENGINE_AGENT");
        command
    }

    /// Run one CLI call to its end, killing it past `limit`.
    fn call(&self, args: &[&str], limit: Duration) -> Output {
        let child = self
            .command(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        finish_within(child, limit)
            .unwrap_or_else(|| panic!("`aether {}` ran past {limit:?}", args.join(" ")))
    }

    fn start_daemon(&mut self) {
        let workspace = self.workspace();
        let workspace = workspace.to_str().unwrap();
        let child = self
            .command(&["daemon", "--foreground", "--workspace", workspace])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.daemon = Some(child);
        let deadline = Instant::now() + CALL_LIMIT;
        while !self
            .call(&["status", "--json"], CALL_LIMIT)
            .status
            .success()
        {
            assert!(Instant::now() < deadline, "the daemon never answered");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A one-shot run of `objective`, which must finish.
    fn run(&self, objective: &str) -> serde_json::Value {
        let workspace = self.workspace();
        let args = [
            "run",
            "--yes",
            "--json",
            "--workspace",
            workspace.to_str().unwrap(),
            objective,
        ];
        let output = self.call(&args, CALL_LIMIT);
        assert!(output.status.success(), "{}", describe(&output));
        let report = json_report(&output);
        assert_eq!(report["outcome"], "completed", "{report}");
        report
    }

    fn store_path(&self) -> PathBuf {
        self.root()
            .join("data")
            .join(aether_protocol::paths::STORE_FILE_NAME)
    }

    fn assert_result_persisted(&self, report: &serde_json::Value) {
        let observer = rusqlite::Connection::open_with_flags(
            self.store_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let task_id = report["task"].as_str().unwrap();
        let body: String = observer
            .query_row("SELECT body FROM tasks WHERE id = ?1", [task_id], |row| {
                row.get(0)
            })
            .unwrap();
        let task: aether_core::task::Task = serde_json::from_str(&body).unwrap();
        assert_eq!(task.id.to_string(), task_id);
        assert_eq!(
            task.result()
                .expect("the finished result is readable")
                .summary,
            "Done."
        );
    }

    /// `aether stop` with `extra` arguments, and how long it took.
    fn stop(&self, extra: &[&str]) -> (Output, Duration) {
        let mut args = vec!["stop", "--json"];
        args.extend_from_slice(extra);
        let started = Instant::now();
        let output = self.call(&args, QUICK_STOP + Duration::from_secs(6));
        (output, started.elapsed())
    }

    /// Wait for the foreground daemon to exit, which a finished stop means.
    fn daemon_exits_within(&mut self, limit: Duration) -> bool {
        let child = self.daemon.take().expect("a daemon was started");
        finish_within(child, limit).is_some_and(|output| output.status.success())
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Wait for `child` until `limit`, then kill it; `None` when it had to be.
fn finish_within(mut child: Child, limit: Duration) -> Option<Output> {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn describe(output: &Output) -> String {
    format!(
        "exit {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn json_report(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{}", describe(output)))
}

fn process_alive(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| !stat.contains(") Z "))
}

/// A detached process that ignores SIGTERM and records its pid in `marker`.
fn hang_command(marker: &Path) -> String {
    let marker = marker.to_str().unwrap();
    format!(
        "setsid -f sh -c 'trap \"\" TERM; echo $$ > {marker}.tmp && mv {marker}.tmp {marker}; exec sleep 300' </dev/null >/dev/null 2>&1; \
         while [ ! -s {marker} ]; do sleep 0.05; done"
    )
}

#[test]
fn a_stop_right_after_a_run_waits_for_the_daemon_to_exit_quickly() {
    let model = MockModel::start(String::new());
    let mut home = Home::new(&model);
    home.start_daemon();
    home.run("say hello");

    let (output, took) = home.stop(&[]);

    assert!(output.status.success(), "{}", describe(&output));
    let report = json_report(&output);
    assert_eq!(report["stopped"], true, "{report}");
    assert_eq!(report["outcome"], "stopped", "{report}");
    assert!(took < QUICK_STOP, "the stop took {took:?}: {report}");
    assert!(
        home.daemon_exits_within(Duration::from_secs(2)),
        "the daemon still ran after `aether stop` reported it stopped"
    );
    let again = home.call(&["stop", "--json"], CALL_LIMIT);
    assert_eq!(
        json_report(&again)["running"],
        false,
        "{}",
        describe(&again)
    );
}

#[test]
fn a_hung_process_left_by_a_run_is_killed_after_the_grace() {
    let marker_dir = tempfile::tempdir().unwrap();
    let marker = marker_dir.path().join("hung.pid");
    let model = MockModel::start(hang_command(&marker));
    let mut home = Home::new(&model);
    home.start_daemon();
    home.run(HANG);
    let pid: i32 = std::fs::read_to_string(&marker)
        .expect("the run started the hung process")
        .trim()
        .parse()
        .unwrap();
    assert!(process_alive(pid), "the hung process outlives the run");

    let (output, took) = home.stop(&[]);

    assert!(output.status.success(), "{}", describe(&output));
    assert_eq!(json_report(&output)["stopped"], true);
    assert!(took < QUICK_STOP, "the stop took {took:?}");
    assert!(!process_alive(pid), "the stop left the hung process {pid}");
    assert!(home.daemon_exits_within(Duration::from_secs(2)));
}

#[test]
fn a_stop_past_its_limit_exits_124_and_the_daemon_still_cleans_up() {
    let marker_dir = tempfile::tempdir().unwrap();
    let marker = marker_dir.path().join("hung.pid");
    let model = MockModel::start(hang_command(&marker));
    let mut home = Home::new(&model);
    home.start_daemon();
    let completed = home.run(HANG);
    let pid: i32 = std::fs::read_to_string(&marker)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    assert!(
        process_alive(pid),
        "the shell job outlives the completed run"
    );

    let (output, took) = home.stop(&["--timeout", "1"]);

    assert!(
        home.daemon_exits_within(QUICK_STOP),
        "the daemon finished its stop on its own"
    );
    assert!(
        !process_alive(pid),
        "no orphan: the hung process {pid} died"
    );
    assert!(took < QUICK_STOP, "the stop took {took:?}");
    assert_eq!(output.status.code(), Some(124), "{}", describe(&output));
    let report = json_report(&output);
    assert_eq!(report["outcome"], "timed_out", "{report}");
    assert_eq!(report["timed_out"], true, "{report}");
    assert_eq!(report["stopped"], false, "{report}");
    home.assert_result_persisted(&completed);
}

#[test]
fn a_slow_final_checkpoint_reports_deferral_and_preserves_the_result() {
    let model = MockModel::start(String::new());
    let mut home = Home::new(&model);
    home.start_daemon();
    let reader = rusqlite::Connection::open(home.store_path()).unwrap();
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM events;")
        .unwrap();
    let completed = home.run("say hello");

    let (output, took) = home.stop(&["--timeout", "5"]);

    assert!(took < QUICK_STOP, "the stop took {took:?}");
    assert!(output.status.success(), "{}", describe(&output));
    let report = json_report(&output);
    assert_eq!(report["outcome"], "checkpoint_deferred", "{report}");
    assert_eq!(report["stopped"], true, "{report}");
    assert_eq!(report["clean"], true, "{report}");
    assert!(home.daemon_exits_within(Duration::from_secs(2)));
    home.assert_result_persisted(&completed);
    reader.execute_batch("ROLLBACK").unwrap();
}
