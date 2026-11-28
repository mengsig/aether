"""Release bench evidence bundle: scrubbing, bounds, per-arm capture and the failure details."""
import gzip
import json
import random
import sqlite3
import subprocess
import tempfile
import unittest
import unittest.mock
from contextlib import closing
from pathlib import Path

import release_bench_evidence as ev
from release_bench_grade import grade

HIDDEN = """import unittest
import a


class Checks(unittest.TestCase):
    def test_good(self):
        self.assertEqual(a.x, 1)

    def test_bad(self):
        self.assertEqual(a.x, 2, "x must be two")
"""
GRADE = {"passed": 1, "total": 2, "failed": ["Checks.test_bad"], "passed_names": ["Checks.test_good"],
         "details": {"Checks.test_bad": "AssertionError: 1 != 2 : x must be two"}, "error": None}


def make_workspace(root):
    workspace = Path(root, "ws")
    workspace.mkdir()
    (workspace / "a.py").write_text("x = 1\n")
    for args in (["init", "-q"], ["add", "."], ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]):
        subprocess.run(["git", "-C", str(workspace), *args], check=True, capture_output=True)
    (workspace / "a.py").write_text("x = 3\n")
    (workspace / "new.py").write_text("y = 1\n")
    return workspace


def make_store(data_dir, agents, events):
    Path(data_dir).mkdir(parents=True)
    with closing(sqlite3.connect(Path(data_dir, "aether.db"))) as db:
        db.execute("CREATE TABLE agents (id TEXT, created_at TEXT, body TEXT, run TEXT)")
        db.execute("CREATE TABLE events (seq INTEGER, agent_id TEXT, body TEXT)")
        for index, agent in enumerate(agents):
            db.execute("INSERT INTO agents VALUES (?, ?, ?, 'r')", (agent["id"], f"t{index}", json.dumps(agent)))
        for seq, (agent_id, kind, at) in enumerate(events, 1):
            body = {"seq": seq, "at": at, "agent_id": agent_id, "kind": kind}
            db.execute("INSERT INTO events VALUES (?, ?, ?)", (seq, agent_id, json.dumps(body)))
        db.commit()


def read_gz(path):
    return gzip.decompress(Path(path).read_bytes()).decode().splitlines()


class ScrubTests(unittest.TestCase):
    def test_token_shapes_and_secret_named_values_are_redacted(self):
        secrets = ["sk-ant-oat01-abcdefghijklmnopqrstuvwx", "ghp_abcdefghijklmnopqrstuvwxyz0123",
                   "Bearer abcdefghijklmnop1234", "eyJhbGciOiJIUzI1.eyJzdWIiOiIxMjM0.c2lnbmF0dXJl",
                   "AKIAABCDEFGHIJKLMNOP"]
        text = "\n".join([*secrets, "OPENAI_API_KEY=hunter2hunter2", '{"access_token": "plainvalue123"}',
                           "CLAUDE_CODE_OAUTH_TOKEN=abcdef123456", "export DB_PASSWORD='s3cretpass'"])
        out = ev.scrub(text)
        for leaked in (*secrets[:2], "abcdefghijklmnop1234", "hunter2hunter2", "plainvalue123", "abcdef123456",
                       "s3cretpass", "c2lnbmF0dXJl", "AKIAABCDEFGHIJKLMNOP"):
            self.assertNotIn(leaked, out)
        self.assertIn("OPENAI_API_KEY=" + ev.REDACTED, out)

    def test_ordinary_text_and_code_survive(self):
        text = "def test_keys(self):\n    self.assertEqual(sorted(d), ['a'])  # the token count is 3\n"
        self.assertEqual(ev.scrub(text), text)

    def test_exact_environment_values_are_removed_wherever_they_appear(self):
        known = ev.secret_values({"MY_SECRET": "zzz-not-a-pattern-123", "HOME": "/home/x", "API_KEY": "short"})
        self.assertEqual(known, ["zzz-not-a-pattern-123"])
        self.assertNotIn("zzz-not-a-pattern-123", ev.scrub("saw zzz-not-a-pattern-123 here", known))

    def test_credentials_inside_json_escaped_strings_and_quoted_spaces_are_redacted(self):
        line = json.dumps({"message": 'config: {"access_token": "plainsecret12345"} and password: "two words here"'})
        out = ev.scrub(line)
        self.assertNotIn("plainsecret12345", out)
        self.assertNotIn("two words", out)
        known = ["pa\"ss\\word99"]
        self.assertNotIn("pa\\\"ss", ev.scrub(json.dumps({"m": known[0]}), known))

    def test_values_with_escapes_and_either_quote_are_redacted_whole(self):
        cases = [json.dumps({"password": "abcd\\supersecret"}), json.dumps({"api_key": 'ab"cd-tailsecret'}),
                 json.dumps({"m": json.dumps({"secret": "x'y-tailsecret"})}), "token='it\\'s-tailsecret'"]
        for case in cases:
            with self.subTest(case=case):
                self.assertNotIn("tailsecret", ev.scrub(case))
        self.assertNotIn("supersecret", ev.scrub(cases[0]))
        self.assertEqual(json.loads(ev.scrub(cases[0]))["password"], ev.REDACTED)

    def test_json_lines_are_scrubbed_structurally_with_both_quote_styles_and_nesting(self):
        inner = json.dumps({"password": 'abcd"nestedsecret'})
        lines = [json.dumps({"password": "it's-quotesecret"}), json.dumps({"m": inner}),
                 json.dumps({"m": json.dumps({"m": inner})}), json.dumps({"msg": "api_key: \"sp ace-secret\""}),
                 json.dumps([{"x-auth-token": "headersecret"}]), json.dumps({"m": "pw=ok password='it\"s-two'"})]
        for line in lines:
            out = ev.scrub_line(line)
            json.loads(out)
            for leaked in ("quotesecret", "nestedsecret", "sp ace", "headersecret", "s-two"):
                self.assertNotIn(leaked, out)
        self.assertEqual(json.loads(ev.scrub_line(lines[1]))["m"], json.dumps({"password": ev.REDACTED}))
        self.assertEqual(ev.scrub_line('{"k": "ordinary text"}'), '{"k": "ordinary text"}')

    def test_a_private_key_block_is_removed(self):
        out = ev.scrub("a\n-----BEGIN RSA PRIVATE KEY-----\nMIIabc\n-----END RSA PRIVATE KEY-----\nb")
        self.assertNotIn("MIIabc", out)
        self.assertTrue(out.startswith("a\n") and out.endswith("\nb"))


class BoundTests(unittest.TestCase):
    def test_truncate_marks_what_it_dropped_and_keeps_the_requested_side(self):
        self.assertEqual(ev.truncate("abc", 10), "abc")
        self.assertTrue(ev.truncate("a" * 100 + "END", 10, "tail").endswith("aaaaaaaEND"))
        self.assertIn("90 bytes truncated", ev.truncate("a" * 100, 10))

    def test_gzip_lines_keeps_head_and_tail_within_the_limit(self):
        lines = [json.dumps({"n": index, "pad": f"{index * 7919 % 10007:05d}" * 20}) for index in range(5000)]
        data, dropped = ev.gzip_lines(lines, 20_000)
        self.assertLessEqual(len(data), 20_000)
        shown = gzip.decompress(data).decode().splitlines()
        self.assertEqual(json.loads(shown[0])["n"], 0)
        self.assertEqual(json.loads(shown[-1])["n"], 4999)
        self.assertEqual(json.loads(next(line for line in shown if "dropped_lines" in line))["dropped_lines"], dropped)
        self.assertGreater(dropped, 0)

    def test_an_oversized_line_stays_valid_json(self):
        line = ev.fit_line(json.dumps({"out": "x" * 100_000}))
        self.assertLess(len(line), ev.LINE_BYTES + 200)
        self.assertTrue(json.loads(line)["truncated_line"])


class RobustnessTests(unittest.TestCase):
    def test_two_incompressible_lines_over_a_tiny_share_still_return_within_it(self):
        rng = random.Random(1)
        lines = [json.dumps({"p": rng.randbytes(3500).hex()}) for _ in range(2)]
        data, dropped = ev.gzip_lines(lines, 4096)
        self.assertLessEqual(len(data), 4096)
        self.assertGreaterEqual(dropped, 1)

    def test_an_over_cap_bundle_is_removed_and_raises(self):
        with tempfile.TemporaryDirectory() as root:
            workspace = make_workspace(root)
            trial = Path(root, "trial")
            trial.mkdir()
            huge = {"workflow_error": "".join(chr(33 + (i * 7919) % 90) for i in range(ev.STATUS_STRING_BYTES))}
            with unittest.mock.patch.object(ev, "BUNDLE_CAP_BYTES", 10_000):
                with self.assertRaises(ev.EvidenceError):
                    ev.write_bundle(trial, "native", huge, GRADE, workspace, environ={})
            self.assertFalse((trial / "evidence").exists())

    def test_the_sink_refuses_a_write_that_would_pass_the_cap(self):
        with tempfile.TemporaryDirectory() as root:
            sink = ev._Sink(Path(root), [], 100)
            sink.text("a.txt", "x" * 60)
            with self.assertRaises(ev.EvidenceError):
                sink.text("b.txt", "y" * 60)
            self.assertFalse(Path(root, "b.txt").exists())
            self.assertLessEqual(sum(path.stat().st_size for path in Path(root).iterdir()), 100)


class GradeDetailTests(unittest.TestCase):
    def test_grade_reports_every_check_name_and_the_failure_output(self):
        with tempfile.TemporaryDirectory() as root:
            workspace = Path(root, "ws")
            workspace.mkdir()
            (workspace / "a.py").write_text("x = 1\n")
            result = grade(workspace, HIDDEN, 2, Path(root, "scratch"))
        self.assertEqual(result["passed_names"], ["Checks.test_good"])
        self.assertEqual(result["failed"], ["Checks.test_bad"])
        self.assertIn("x must be two", result["details"]["Checks.test_bad"])
        self.assertLessEqual(len(result["details"]["Checks.test_bad"]), ev.CHECK_OUTPUT_BYTES)


class BundleTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.workspace = make_workspace(self.root)
        self.trial = self.root / "trial"
        self.trial.mkdir()

    def test_native_bundle_has_transcript_checks_diff_and_status_and_no_secrets(self):
        stream = [json.dumps({"type": "system", "env": "ANTHROPIC_API_KEY=sk-ant-api03-abcdefghijklmnopqrstu"}),
                  json.dumps({"type": "result", "result": "I could not fix it"})]
        (self.trial / "native-stdout.jsonl").write_text("\n".join(stream) + "\n")
        (self.trial / "native-stderr.log").write_text("warn\n")
        row = {"workflow_status": "failed", "workflow_error": "E" * 5000, "exit_code": 1}
        size = ev.write_bundle(self.trial, "native", row, GRADE, self.workspace, environ={})
        out = self.trial / "evidence"
        self.assertLessEqual(size, ev.BUNDLE_CAP_BYTES)
        checks = json.loads((out / "checks.json").read_text())
        self.assertEqual(checks["passed_names"], ["Checks.test_good"])
        self.assertIn("x must be two", checks["failed"][0]["output"])
        status = json.loads((out / "status.json").read_text())
        self.assertEqual(status["last_message"], "I could not fix it")
        self.assertEqual(len(status["workflow_error"]), 5000, "the error is kept whole")
        diff = (out / "diff.patch").read_text()
        self.assertIn("+x = 3", diff)
        self.assertIn("new.py", diff)
        transcript = "\n".join(read_gz(out / "transcripts" / "stdout.jsonl.gz"))
        self.assertNotIn("sk-ant-api03", transcript)
        self.assertIn(ev.REDACTED, transcript)

    def test_archon_bundle_has_per_agent_transcripts_stages_and_review_rounds(self):
        data = self.trial / "archon" / "data"
        agents = [{"id": "agt_root", "role": "archon.orchestrator", "model": {"model": "haiku"},
                   "status": {"state": "completed"}},
                  {"id": "agt_stage", "role": "stage", "parent": "agt_root", "model": {"model": "haiku"},
                   "status": {"state": "failed"}}]
        usage = {"type": "agent.usage_updated", "total": {"input_tokens": 5, "output_tokens": 7, "cost_usd": 0.01}}
        message = {"type": "agent.message", "role": "assistant", "content": [{"type": "text", "text": "ESCALATE: no"}]}
        make_store(data / "aether", agents, [("agt_root", usage, "t1"), ("agt_stage", usage, "t2"),
                                             ("agt_stage", message, "t3")])
        with closing(sqlite3.connect(data / "archon.db")) as db:
            db.execute("CREATE TABLE stage_runs (id TEXT, run TEXT, stage_id TEXT, attempt INT, fan_index INT,"
                       " aether_agent TEXT, state TEXT, terminal INT, started_at TEXT, data TEXT)")
            for index, kind in enumerate(("work", "review", "review")):
                body = {"kind": kind, "choice": {"model": "haiku", "effort": "low"}, "verdict": "fail",
                        "findings": [{"id": "f1", "blocking": True}], "finished_at": "t9"}
                db.execute("INSERT INTO stage_runs VALUES (?, 'r', ?, 1, 0, 'agt_stage', 'done', 1, 't', ?)",
                           (f"s{index}", f"{kind}{index}", json.dumps(body)))
            db.commit()
        row = {"workflow_status": "failed", "workflow_error": "item failed", "root_agent_id": None}
        ev.write_bundle(self.trial, "archon-new", row, GRADE, self.workspace, environ={})
        out = self.trial / "evidence"
        self.assertEqual(sorted(path.name for path in (out / "transcripts").iterdir()),
                         ["agt_root.jsonl.gz", "agt_stage.jsonl.gz"])
        archon = json.loads((out / "archon.json").read_text())
        self.assertEqual(archon["review_rounds"], 2)
        self.assertEqual(archon["reviews"][0]["findings"][0]["id"], "f1")
        agents_out = {item["agent"]: item for item in json.loads((out / "agents.json").read_text())}
        self.assertEqual(agents_out["agt_stage"]["usage"]["cost_usd"], 0.01)
        self.assertEqual(agents_out["agt_stage"]["ended_at"], "t3")
        self.assertEqual(json.loads((out / "status.json").read_text())["last_message"], "ESCALATE: no")

    def test_a_huge_transcript_keeps_the_bundle_under_its_cap(self):
        rng = random.Random(0)
        noise = [json.dumps({"n": index, "p": rng.randbytes(300).hex()}) for index in range(12_000)]
        (self.trial / "native-stdout.jsonl").write_text("\n".join(noise) + "\n")
        size = ev.write_bundle(self.trial, "native", {}, GRADE, self.workspace, environ={})
        self.assertLessEqual(size, ev.BUNDLE_CAP_BYTES)
        manifest = json.loads((self.trial / "evidence" / "manifest.json").read_text())
        self.assertGreater(manifest["dropped_lines"]["stdout.jsonl.gz"], 0)

    def test_the_diff_is_truncated(self):
        (self.workspace / "big.txt").write_text("line\n" * 100_000)
        ev.write_bundle(self.trial, "native", {}, GRADE, self.workspace, environ={})
        diff = (self.trial / "evidence" / "diff.patch").read_text()
        self.assertLess(len(diff), ev.DIFF_BYTES + 100)
        self.assertIn("truncated", diff)


class FailureDetailsTests(unittest.TestCase):
    def test_lists_failing_checks_and_last_message_per_failed_trial_only(self):
        with tempfile.TemporaryDirectory() as root:
            bad = Path(root, "bad")
            (bad / "evidence").mkdir(parents=True)
            (bad / "evidence" / "checks.json").write_text(json.dumps(ev.check_records(GRADE)))
            (bad / "evidence" / "status.json").write_text(json.dumps({"last_message": "gave\nup"}))
            base = {"arm": "haiku/new", "task": "t1", "repeat": 0, "checks_passed": 1, "checks_total": 2,
                    "workflow": "completed", "workflow_error": None, "infra_error": None}
            records = [{**base, "passed": False, "trial_dir": str(bad)},
                       {**base, "task": "t2", "passed": True, "trial_dir": str(bad)},
                       {**base, "task": "t3", "passed": False, "infra_error": "outage", "trial_dir": str(bad)}]
            text = ev.failure_details(records)
        self.assertIn("haiku/new · t1 · r0", text)
        self.assertIn("failing: Checks.test_bad", text)
        self.assertIn("Last status message: gave up", text)
        self.assertNotIn("t2", text)
        leaked = ev.failure_details([{**records[0], "workflow_error": "boom OPENAI_API_KEY=hunter2hunter2"}])
        self.assertNotIn("hunter2hunter2", leaked)
        self.assertNotIn("t3", text)


if __name__ == "__main__":
    unittest.main()
