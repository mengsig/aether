import json
import subprocess

import pytest

from . import archon_files, deadline_recovery, inside
from .treatment import ASTRA, OPUS


def set_state(root, monkeypatch, arm):
    workspace = root / "workspace"
    workspace.mkdir()
    state = root / "tb-state"
    state.mkdir()
    logs = root / "logs"
    logs.mkdir()
    monkeypatch.chdir(workspace)
    monkeypatch.setattr(inside, "STATE_DIR", root)
    monkeypatch.setattr(inside, "LOG_DIR", logs)
    inside.control_dir().mkdir()
    inside.write_control(
        inside.control_dir() / "active.json",
        {
            "workspace": str(workspace),
            "state": str(state),
            "arm": arm,
            "model": inside.HAIKU.model,
        },
    )
    return workspace, state, logs


def test_deadline_accepts_native_receipt_of_the_trial_treatment(tmp_path, monkeypatch):
    workspace, state, logs = set_state(tmp_path, monkeypatch, "native")
    inside.child_environment(state, {})
    inside.write_control(
        inside.control_dir() / "active.json",
        {
            "workspace": str(workspace),
            "state": str(state),
            "arm": "native",
            "model": OPUS.model,
        },
    )
    usage = {
        OPUS.model: {
            "inputTokens": 10,
            "outputTokens": 5,
            "cacheReadInputTokens": 30,
            "cacheCreationInputTokens": 2,
        }
    }
    (logs / "trajectory.jsonl").write_text(
        json.dumps({"type": "result", "modelUsage": usage}) + "\n"
    )
    result = deadline_recovery.recover("native", OPUS)
    assert result["tokens"] == 47
    assert result["token_breakdown"] == {
        "input": 10,
        "output": 5,
        "cache_read": 30,
        "cache_write": 2,
    }


def test_deadline_recovers_codex_usage_without_a_completed_turn(tmp_path, monkeypatch):
    workspace, state, _ = set_state(tmp_path, monkeypatch, "native")
    home = tmp_path / "tb-codex-fixture"
    sessions = home / "sessions"
    sessions.mkdir(parents=True)
    monkeypatch.setattr(inside, "CODEX_STATE_DIR", tmp_path)
    monkeypatch.setattr(inside, "read_trial_auth", lambda *_: None)
    inside.write_control(
        inside.control_dir() / "active.json",
        {
            "workspace": str(workspace),
            "state": str(state),
            "arm": "native",
            "model": ASTRA.model,
            "codex_home": str(home),
        },
    )
    usage = {"input_tokens": 10, "cached_input_tokens": 7, "output_tokens": 2}
    events = [
        {
            "type": "event_msg",
            "payload": {"type": "token_count", "info": {"total_token_usage": usage}},
        },
        {
            "type": "response_item",
            "payload": {"type": "function_call", "call_id": "one"},
        },
    ]
    (sessions / "rollout-fixture.jsonl").write_text(
        "".join(json.dumps(event) + "\n" for event in events)
    )
    result = deadline_recovery.recover("native", ASTRA)
    assert (
        result["timed_out"],
        result["tokens"],
        result["model_turns"],
        result["tool_calls"],
    ) == (True, 12, 1, 1)
    assert result["token_breakdown"] == {
        "input": 3,
        "output": 2,
        "cache_read": 7,
        "cache_write": 0,
    }


def fixture_git(cwd, *args, env=None):
    return subprocess.run(
        ["git", *args],
        cwd=cwd,
        env=env,
        capture_output=True,
        check=True,
        text=True,
        timeout=5,
    ).stdout.strip()


def test_deadline_transfers_pre_deadline_archon_files(tmp_path, monkeypatch):
    workspace, state, _ = set_state(tmp_path, monkeypatch, "archon")
    env = inside.child_environment(state, {})
    fixture_git(workspace, "init", "-b", "base", env=env)
    fixture_git(workspace, "config", "user.email", "fixture@example.invalid", env=env)
    fixture_git(workspace, "config", "user.name", "Fixture", env=env)
    (workspace / ".gitignore").write_text("ignored-*.txt\n")
    (workspace / "ignored-input.txt").write_text("initial data")
    fixture_git(workspace, "add", ".gitignore", env=env)
    fixture_git(workspace, "commit", "-m", "fixture baseline", env=env)
    run = state / "archon-data" / "worktrees" / "task" / "first"
    with archon_files.workspace_files(workspace, state, env) as files:
        inside.write_control(state / "archon-workspace.json", files.checkpoint())
        fixture_git(
            workspace, "worktree", "add", "-b", "archon/first", str(run), env=env
        )
        assert (run / "ignored-input.txt").read_text() == "initial data"
        (run / "ignored-output.txt").write_text("relative edit before deadline")
        (workspace / "absolute.txt").write_text("absolute edit before deadline")
    assert not (workspace / "ignored-output.txt").exists()
    assert deadline_recovery.recover("archon")["error_class"] == "agent"
    assert (
        workspace / "ignored-output.txt"
    ).read_text() == "relative edit before deadline"
    assert (workspace / "absolute.txt").read_text() == "absolute edit before deadline"


def test_deadline_rejects_interrupted_archon_copy(tmp_path, monkeypatch):
    _, state, _ = set_state(tmp_path, monkeypatch, "archon")
    inside.child_environment(state, {})
    (state / "archon-workspace.json").write_text("{}")
    (state / "copying-archon-workspace").touch()
    with pytest.raises(
        inside.TrialError, match="interrupted Archon workspace transfer"
    ):
        deadline_recovery.recover("archon")


def test_deadline_checks_partial_native_model_evidence(tmp_path, monkeypatch):
    _, state, logs = set_state(tmp_path, monkeypatch, "native")
    inside.child_environment(state, {})
    trajectory = logs / "trajectory.jsonl"
    trajectory.write_text(
        json.dumps(
            {
                "type": "system",
                "subtype": "init",
                "model": inside.HAIKU.model,
            }
        )
        + "\n"
        + json.dumps({"type": "assistant", "message": {"model": "out-of-treatment"}})
        + "\n"
    )
    with pytest.raises(inside.TreatmentMismatch):
        deadline_recovery.recover("native")


def test_deadline_checks_partial_aether_model_evidence(tmp_path, monkeypatch):
    import sqlite3

    _, state, _ = set_state(tmp_path, monkeypatch, "aether")
    inside.child_environment(state, {})
    data = state / "aether-data"
    data.mkdir()
    with sqlite3.connect(data / "aether.db") as db:
        db.execute("CREATE TABLE agents(created_at TEXT, body TEXT)")
        db.execute(
            "INSERT INTO agents VALUES (?, ?)",
            (
                "now",
                json.dumps(
                    {
                        "id": "agent",
                        "role": "assistant",
                        "model": inside.HAIKU.model_ref(),
                        "config": {"effort": "low"},
                    }
                ),
            ),
        )
        db.execute(
            "CREATE TABLE events(seq INTEGER PRIMARY KEY, agent_id TEXT, type TEXT, body TEXT)"
        )
        db.execute(
            "INSERT INTO events VALUES (1, ?, ?, ?)",
            (
                "agent",
                "custom",
                json.dumps(
                    {
                        "kind": {
                            "name": "engine.session",
                            "payload": {"model": "wrong-model"},
                        }
                    }
                ),
            ),
        )
    with pytest.raises(inside.TreatmentMismatch, match="resolved a model outside"):
        deadline_recovery.recover("aether")
