import io
import json
import os
import sqlite3
import sys
import tempfile
import time
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

from evals.terminal_bench import inside
from evals.terminal_bench.archon_files import WorkspaceConflict
from evals.terminal_bench.secrets import OAuth

TOKEN = "sk-ant-oat01-SYNTHETIC1234567890000000"
PROMPT = b"  Fix this thing.\n\n"


class InsideTest(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.bin = root / "bin"
        self.bin.mkdir()
        self.logs = root / "logs"
        self.instruction = root / "task.md"
        self.instruction.write_bytes(PROMPT)
        self.workspace = root / "workspace"
        self.workspace.mkdir()
        previous = Path.cwd()
        os.chdir(self.workspace)
        self.addCleanup(os.chdir, previous)
        self.enterContext(patch.object(inside, "BIN", self.bin))
        self.enterContext(patch.object(inside, "LOG_DIR", self.logs))

    def launcher(self, arm="native", token=TOKEN, timeout="3"):
        out = io.StringIO()
        with redirect_stdout(out):
            inside.main(
                [
                    arm,
                    str(self.instruction),
                    str(time.monotonic() + float(timeout)),
                    inside.HAIKU.model,
                ],
                io.BytesIO((token + "\n").encode()),
            )
        self.assertEqual(len(out.getvalue().splitlines()), 1)
        self.assertNotIn(TOKEN, out.getvalue())
        return json.loads(out.getvalue())

    def fake(self, name, script):
        path = self.bin / name
        path.write_text(f"#!{sys.executable}\n{script}", encoding="utf-8")
        path.chmod(0o700)

    def trial(self):
        self.logs.mkdir()
        state = self.workspace.parent / "state"
        state.mkdir()
        env = inside.child_environment(state, os.environ)
        return inside.Trial(
            self.workspace,
            self.instruction,
            time.monotonic() + 3,
            state,
            self.logs,
            env,
            OAuth(TOKEN, (TOKEN,)),
        )

    def test_native_gets_exact_prompt_isolated_env_and_reports_usage(self):
        self.fake(
            "claude",
            f"""
import json, os, sys
from pathlib import Path
secret = os.environ["CLAUDE_CODE_OAUTH_TOKEN"]
assert secret.startswith("sk-ant-oat01-") and secret not in " ".join(sys.argv)
assert sys.stdin.buffer.read() == {PROMPT!r} and Path.cwd() == Path({str(self.workspace)!r})
assert os.environ["IS_SANDBOX"] == "1" and os.environ["AETHER_ENGINE_SCOPE"] == "0"
assert Path(os.environ["HOME"]).parent == Path(os.environ["XDG_RUNTIME_DIR"]).parent
assert os.environ["PATH"].split(":")[1] == "/image-tools"
assert not set(os.environ) & {{"ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL", "AETHER_SOCKET", "ARCHON_SOCKET"}}
assert sys.argv[sys.argv.index("--model") + 1] == "claude-haiku-5-5"
assert sys.argv[sys.argv.index("--effort") + 1] == "low"
print(secret, file=sys.stderr)
sessions = Path(os.environ["HOME"]) / ".claude" / "projects"
sessions.mkdir(parents=True)
event = {{"type": "assistant", "message": {{"id": "message", "usage": {{
    "input_tokens": 1, "output_tokens": 2, "cache_read_input_tokens": 3
}}, "content": [{{"type": "tool_use", "id": "call"}}]}}}}
(sessions / "trial.jsonl").write_text(json.dumps(event) + "\\n")
print(json.dumps({{"type": "result", "subtype": "success", "result": secret, "total_cost_usd": 0.15,
                   "usage": {{"input_tokens": 1}},
                   "modelUsage": {{"claude-haiku-5-5": {{"inputTokens": 1, "outputTokens": 2, "cacheReadInputTokens": 3}}}}}}))
""",
        )
        with patch.dict(
            os.environ,
            PATH="/image-tools:/usr/bin:/bin",
            HOME="/fake-host-home",
            ANTHROPIC_API_KEY="synthetic",
            ANTHROPIC_BASE_URL="https://example.invalid",
            AETHER_SOCKET="/fake-aether.sock",
            ARCHON_SOCKET="/fake-archon.sock",
            CLAUDE_CODE_OAUTH_TOKEN="synthetic_inherited_token",
        ):
            self.assertEqual(
                self.launcher(),
                {
                    "model": inside.HAIKU.model,
                    "timed_out": False,
                    "tokens": 6,
                    "token_breakdown": {
                        "input": 1,
                        "cache_read": 3,
                        "cache_write": 0,
                        "output": 2,
                    },
                    "model_turns": 1,
                    "tool_calls": 1,
                    "cost": 0.15,
                    "error_class": None,
                    "detail": None,
                },
            )
        self.assertEqual(
            {path.name for path in self.logs.iterdir()}, {"trajectory.jsonl", "cli.log"}
        )
        for path in self.logs.iterdir():
            text = path.read_text()
            self.assertNotIn(TOKEN, text)
            self.assertIn("[redacted]", text)

    def test_mixed_native_model_usage_invalidates_treatment(self):
        models = {
            inside.HAIKU.model: {"inputTokens": 1},
            "claude-sonnet-5-5": {"outputTokens": 1},
        }
        with self.assertRaisesRegex(inside.TrialError, "outside the pilot treatment"):
            inside.claude_breakdown({"modelUsage": models}, inside.HAIKU, [])

    def test_bad_token_and_timeout_return_classified_results(self):
        result = self.launcher(token="sk-ant-api03-not-an-oauth-token")
        self.assertEqual(result["error_class"], "infra")
        self.assertFalse(self.logs.exists())
        self.assertEqual(self.launcher(timeout="nan")["error_class"], "harness")

    def test_native_timeout_kills_the_process_group(self):
        self.fake(
            "claude",
            """
import json, os, time
from pathlib import Path
Path("pid").write_text(str(os.getpid()))
print(json.dumps({"type": "assistant", "message": {
    "id": "partial", "model": "claude-haiku-5-5", "usage": {"input_tokens": 4, "output_tokens": 0}
}}), flush=True)
time.sleep(30)
""",
        )
        result = self.launcher(timeout="0.5")
        self.assertEqual(result["error_class"], "agent")
        self.assertEqual(result["detail"], "Claude timed out")
        self.assertEqual(result["tokens"], 4)
        self.assertTrue(result["timed_out"])
        with self.assertRaises(ProcessLookupError):
            os.kill(int((self.workspace / "pid").read_text()), 0)

    def test_native_provider_error_is_infra(self):
        self.fake(
            "claude",
            """
import json, sys
print(json.dumps({"type": "result", "subtype": "success", "is_error": True,
                  "result": "API Error: 429 rate_limit_error"}))
sys.exit(1)
""",
        )
        self.assertEqual(self.launcher()["error_class"], "infra")

    def test_private_aether_daemon_gets_token_but_control_cli_does_not(self):
        self.fake(
            "aether",
            """
import json, os, socket, sys
from pathlib import Path
address = os.environ["AETHER_SOCKET"]
if sys.argv[1] == "daemon":
    assert os.environ["CLAUDE_CODE_OAUTH_TOKEN"].startswith("sk-ant-oat01-")
    with socket.socket(socket.AF_UNIX) as server:
        server.bind(address)
        server.listen()
        while True:
            with server.accept()[0] as peer:
                if peer.recv(10) == b"stop":
                    Path("stopped").touch()
                    break
    Path(address).unlink()
else:
    assert "CLAUDE_CODE_OAUTH_TOKEN" not in os.environ
    if sys.argv[1] == "stop":
        with socket.socket(socket.AF_UNIX) as client:
            client.connect(address)
            client.sendall(b"stop")
    else:
        sys.exit(2)
""",
        )
        with patch.object(inside, "run_single_agent") as run:
            self.assertIsNone(self.launcher("aether")["error_class"])
        trial, address = run.call_args.args
        self.assertEqual(trial.instruction.read_bytes(), PROMPT)
        self.assertEqual(address, Path(trial.env["AETHER_SOCKET"]))
        self.assertTrue(inside.single_agent_config()["leaf"])
        self.assertEqual(inside.single_agent_config()["effort"], "low")
        self.assertTrue((self.workspace / "stopped").exists())

    def test_store_exports_events_and_counts_latest_agent_totals(self):
        trial = self.trial()
        database = trial.state / "aether.db"
        with sqlite3.connect(database) as db:
            db.execute(
                "CREATE TABLE events(seq INTEGER PRIMARY KEY, agent_id TEXT, type TEXT, body TEXT)"
            )
            db.execute("CREATE TABLE agents(created_at TEXT, body TEXT)")
            for agent_id, role in (("root", "assistant"), ("child", "reviewer")):
                db.execute(
                    "INSERT INTO agents VALUES (?, ?)",
                    (
                        role,
                        json.dumps(
                            {
                                "id": agent_id,
                                "role": role,
                                "model": {
                                    "provider": "claude-code",
                                    "model": inside.HAIKU.model,
                                },
                                "config": {"effort": inside.EFFORT},
                            }
                        ),
                    ),
                )
            totals = [
                ("root", {"input_tokens": 2, "output_tokens": 1}),
                (
                    "child",
                    {"input_tokens": 7, "output_tokens": 1, "estimated_cost_usd": 0.25},
                ),
                (
                    "root",
                    {
                        "input_tokens": 10,
                        "output_tokens": 1,
                        "cache_read_tokens": 3,
                        "cache_write_tokens": 5,
                        "cost_usd": 0.5,
                    },
                ),
            ]
            for agent, total in totals:
                event = {"kind": {"total": total}, "secret": TOKEN}
                db.execute(
                    "INSERT INTO events(agent_id, type, body) VALUES (?, ?, ?)",
                    (agent, "agent.usage_updated", json.dumps(event)),
                )
        inside.store_usage(trial, database)
        result = inside.outcome(trial)
        self.assertEqual((result["tokens"], result["cost"]), (27, 0.75))
        self.assertEqual(
            result["token_breakdown"],
            {"input": 17, "output": 2, "cache_read": 3, "cache_write": 5},
        )
        trajectory = (self.logs / "trajectory.jsonl").read_text()
        self.assertEqual(len(trajectory.splitlines()), 3)
        self.assertNotIn(TOKEN, trajectory)

    def archon_branch(self, conflicting):
        trial = self.trial()
        shared = self.workspace / "shared"
        shared.write_text("baseline\n")
        branch = inside.prepare_repo(trial)
        baseline = inside.git(trial, "rev-parse", "HEAD").stdout.strip()
        worktree = trial.state / "worktree"
        inside.git(trial, "worktree", "add", "-b", "archon/run", str(worktree))
        name = "shared" if conflicting else "stage"
        (worktree / name).write_text("from stage\n")
        inside.git(trial, "-C", str(worktree), "add", name)
        inside.git(trial, "-C", str(worktree), "commit", "-m", "Stage edit")
        shared.write_text("absolute path edit\n")
        return trial, branch, baseline, shared

    def test_archon_grades_run_ref_with_absolute_path_edits(self):
        trial, branch, baseline, shared = self.archon_branch(conflicting=False)
        inside.materialize_run(trial, {"runs": [{"branch": "archon/run"}]}, baseline)
        self.assertEqual(shared.read_text(), "absolute path edit\n")
        self.assertEqual((self.workspace / "stage").read_text(), "from stage\n")
        self.assertEqual(
            inside.git(trial, "branch", "--show-current").stdout.strip(), branch
        )

    def test_archon_preserves_original_on_merge_conflict(self):
        trial, _, baseline, shared = self.archon_branch(conflicting=True)
        with self.assertRaises(inside.TrialError) as caught:
            inside.materialize_run(
                trial, {"runs": [{"branch": "archon/run"}]}, baseline
            )
        self.assertEqual(caught.exception.category, "harness")
        self.assertIn(inside.APPLY_BACK, str(caught.exception))
        self.assertEqual(shared.read_text(), "absolute path edit\n")
        self.assertFalse(inside.dirty_repo(trial))

    def test_archon_fast_forward_failure_is_a_harness_error(self):
        trial = self.trial()
        # Git names the file in its error, which must not read as a provider outage.
        name = "authentication failed"
        (self.workspace / ".gitignore").write_text(f"{name}\n")
        inside.prepare_repo(trial)
        baseline = inside.git(trial, "rev-parse", "HEAD").stdout.strip()
        worktree = trial.state / "worktree"
        inside.git(trial, "worktree", "add", "-b", "archon/run", str(worktree))
        (worktree / name).write_text("run\n")
        inside.git(trial, "-C", str(worktree), "add", "-f", name)
        inside.git(trial, "-C", str(worktree), "commit", "-m", "Force add")
        ref = inside.git(trial, "rev-parse", "archon/run").stdout.strip()
        (self.workspace / name).write_text("absolute\n")
        with self.assertRaises(inside.TrialError) as caught:
            inside.apply_run(trial, ref, baseline)
        self.assertEqual(caught.exception.category, "harness")
        self.assertTrue(str(caught.exception).startswith(inside.APPLY_BACK))
        self.assertEqual((self.workspace / name).read_text(), "absolute\n")

    def test_archon_file_conflict_is_a_harness_error(self):
        trial, _, baseline, _ = self.archon_branch(conflicting=False)

        class Files:
            def apply(self, branch, apply_commits):
                raise WorkspaceConflict(f"conflict on {branch}")

        with self.assertRaises(inside.TrialError) as caught:
            inside.materialize_run(
                trial, {"runs": [{"branch": "archon/run"}]}, baseline, Files()
            )
        self.assertEqual(caught.exception.category, "harness")
        self.assertEqual(
            str(caught.exception), f"{inside.APPLY_BACK}: conflict on archon/run"
        )

    def test_programming_error_escapes_without_json_result(self):
        def unexpected(_trial):
            raise AssertionError("unexpected")

        with (
            patch.dict(inside.ARMS, native=unexpected),
            self.assertRaisesRegex(AssertionError, "unexpected"),
        ):
            self.launcher()


if __name__ == "__main__":
    unittest.main()
