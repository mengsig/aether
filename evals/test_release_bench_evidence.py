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
import release_bench_trial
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


SECRET = 'pa"ss\\word-9f2c'
NUMERIC = "8675309112"


class RedactTests(unittest.TestCase):
    def test_only_credential_named_variables_of_eight_or_more_characters_are_known(self):
        environ = {"OPENAI_API_KEY": "sk-abcdefgh", "CLAUDE_CODE_OAUTH_TOKEN": "tok-12345678", "GH_TOKEN": "short",
                   "HOME": "/home/someone", "AUTHOR": "Jane Austen Writer", "KEYBOARD": "portable keyboard",
                   "DB_PASSWORD": NUMERIC}
        self.assertEqual(sorted(ev.secret_values(environ)), sorted(["sk-abcdefgh", "tok-12345678", NUMERIC]))

    def test_a_known_value_is_redacted_raw_and_json_escaped(self):
        known = [SECRET]
        raw = f"echo {SECRET} done"
        self.assertEqual(ev.redact(raw, known), f"echo {ev.REDACTED} done")
        escaped = json.dumps({"m": f"saw {SECRET}"})
        self.assertNotIn(json.dumps(SECRET)[1:-1], ev.redact(escaped, known))
        nested = json.dumps({"m": json.dumps({"p": SECRET})})
        self.assertNotIn("word-9f2c", ev.redact_line(nested, known))

    def test_a_numeric_looking_value_is_redacted_and_the_line_stays_json(self):
        line = json.dumps({"pin": int(NUMERIC), "text": f"code {NUMERIC}"})
        out = ev.redact_line(line, [NUMERIC])
        self.assertNotIn(NUMERIC, out)
        self.assertEqual(json.loads(out), {"pin": ev.REDACTED, "text": f"code {ev.REDACTED}"})

    def test_non_ascii_values_are_redacted_in_either_escaping(self):
        value = "pässwörd-secret"
        for line in (json.dumps({"m": value}), json.dumps({"m": value}, ensure_ascii=False)):
            self.assertNotIn("secret", ev.redact(line, [value]))

    def test_ordinary_fields_and_text_are_untouched(self):
        line = json.dumps({"author": "Jane Austen", "keyboard": "portable keyboard", "token_count": 12345678,
                           "api_key": "not known here"})
        self.assertEqual(ev.redact_line(line, [SECRET, NUMERIC]), line)
        self.assertEqual(ev.redact_line(line, []), line)
        self.assertEqual(ev.redact("password=whatever", [SECRET]), "password=whatever")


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

    def test_no_room_at_all_gives_no_transcript_instead_of_failing(self):
        self.assertEqual(ev.gzip_lines(["x"], 0), (None, 1))

    def test_an_oversized_incompressible_bundle_is_cut_to_the_cap_while_written(self):
        with tempfile.TemporaryDirectory() as root:
            workspace = make_workspace(root)
            trial = Path(root, "trial")
            trial.mkdir()
            rng = random.Random(2)
            lines = [json.dumps({"p": rng.randbytes(20_000).hex()}) for _ in range(40)]
            (trial / "native-stdout.jsonl").write_text("\n".join(lines) + "\n")
            (workspace / "noise.txt").write_text(rng.randbytes(200_000).hex())
            huge = {"workflow_error": rng.randbytes(ev.STATUS_STRING_BYTES).hex()}
            with unittest.mock.patch.object(ev, "BUNDLE_CAP_BYTES", 20_000):
                size = ev.write_bundle(trial, "native", huge, GRADE, workspace, [])
            files = [path for path in (trial / "evidence").rglob("*") if path.is_file()]
            self.assertEqual(size, sum(path.stat().st_size for path in files))
            self.assertLessEqual(size, 20_000)
            manifest = json.loads((trial / "evidence" / "manifest.json").read_text())
            self.assertIn("status.json", manifest["shortened"])
            self.assertTrue(json.loads((trial / "evidence" / "status.json").read_text())["truncated"])

    def test_the_sink_shortens_a_write_that_would_pass_the_cap(self):
        with tempfile.TemporaryDirectory() as root:
            sink = ev._Sink(Path(root), [], ev.MANIFEST_RESERVE_BYTES + 1000)
            sink.text("a.txt", "x" * 600, 10_000)
            sink.text("b.txt", "y" * 600, 10_000)
            sink.data("c.bin", b"z" * 600)
            self.assertIn("truncated", Path(root, "b.txt").read_text())
            self.assertFalse(Path(root, "c.bin").exists())
            self.assertIn("c.bin", sink.shortened)
            self.assertLessEqual(sum(path.stat().st_size for path in Path(root).iterdir()), 1000)

    def test_an_evidence_failure_is_a_flag_and_never_changes_the_grade(self):
        row, grade_result = {"workflow_status": "completed"}, dict(GRADE)
        arm = {"harness": "native"}
        with unittest.mock.patch.object(release_bench_trial, "write_bundle", side_effect=OSError("disk full")):
            release_bench_trial._keep_evidence(Path("/nonexistent"), arm, row, grade_result, Path("/x"), [])
        self.assertEqual(row["evidence_error"], "OSError: disk full")
        self.assertEqual(grade_result, GRADE)
        self.assertNotIn("evidence_bytes", row)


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
        stream = [json.dumps({"type": "system", "env": f"ANTHROPIC_API_KEY={SECRET}", "author": "Jane Austen"}),
                  json.dumps({"type": "result", "result": "I could not fix it"})]
        (self.trial / "native-stdout.jsonl").write_text("\n".join(stream) + "\n")
        (self.trial / "native-stderr.log").write_text("warn\n")
        row = {"workflow_status": "failed", "workflow_error": "E" * 5000, "exit_code": 1}
        grade_result = {**GRADE, "details": {"Checks.test_bad": f"{SECRET} " + "q" * 5000}}
        size = ev.write_bundle(self.trial, "native", row, grade_result, self.workspace, [SECRET])
        out = self.trial / "evidence"
        self.assertLessEqual(size, ev.BUNDLE_CAP_BYTES)
        checks = json.loads((out / "checks.json").read_text())
        self.assertEqual(checks["passed_names"], ["Checks.test_good"])
        self.assertNotIn("word-9f2c", checks["failed"][0]["output"])
        self.assertLessEqual(len(checks["failed"][0]["output"]), ev.CHECK_OUTPUT_BYTES + 100)
        status = json.loads((out / "status.json").read_text())
        self.assertEqual(status["last_message"], "I could not fix it")
        self.assertEqual(len(status["workflow_error"]), 5000, "the error is kept whole")
        diff = (out / "diff.patch").read_text()
        self.assertIn("+x = 3", diff)
        self.assertIn("new.py", diff)
        transcript = "\n".join(read_gz(out / "transcripts" / "stdout.jsonl.gz"))
        self.assertNotIn("word-9f2c", transcript)
        self.assertIn(ev.REDACTED, transcript)
        self.assertIn("Jane Austen", transcript)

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
        ev.write_bundle(self.trial, "archon-new", row, GRADE, self.workspace, [])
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

    def test_a_known_value_spanning_lines_of_the_native_stream_is_redacted(self):
        secret = "abcd\nefgh-multiline"
        (self.trial / "native-stdout.jsonl").write_text(f"start {secret} end\n")
        (self.trial / "native-stderr.log").write_text(f"err {secret}\n")
        ev.write_bundle(self.trial, "native", {}, GRADE, self.workspace, [secret])
        for name in ("stdout", "stderr"):
            text = "\n".join(read_gz(self.trial / "evidence" / "transcripts" / f"{name}.jsonl.gz"))
            self.assertNotIn("efgh-multiline", text)
            self.assertEqual(json.loads(text), {"redacted_lines": 2}, "both lines the value touches")

    def test_a_multi_line_value_holding_the_marker_still_keeps_the_bundle(self):
        secret = f"abcd\n{ev.REDACTED}-multiline"
        (self.trial / "native-stdout.jsonl").write_text('{"type":"result","result":"done"}\n')
        (self.trial / "native-stderr.log").write_text(f"err {secret}\n")
        ev.write_bundle(self.trial, "native", {}, GRADE, self.workspace, [secret])
        stderr = "\n".join(read_gz(self.trial / "evidence" / "transcripts" / "stderr.jsonl.gz"))
        self.assertEqual(json.loads(stderr), {"redacted_lines": 2})
        self.assertEqual(json.loads((self.trial / "evidence" / "status.json").read_text())["last_message"], "done")

    def test_a_numeric_known_value_in_the_native_stream_keeps_its_lines_json(self):
        event = json.dumps({"type": "result", "result": "done", "count": int(NUMERIC)})
        (self.trial / "native-stdout.jsonl").write_text(event + "\n")
        ev.write_bundle(self.trial, "native", {}, GRADE, self.workspace, [NUMERIC, "abcd\nefgh-multiline"])
        lines = read_gz(self.trial / "evidence" / "transcripts" / "stdout.jsonl.gz")
        self.assertEqual(json.loads(lines[0])["count"], ev.REDACTED)
        self.assertEqual(json.loads((self.trial / "evidence" / "status.json").read_text())["last_message"], "done")

    def test_a_value_spanning_records_keeps_every_line_json_and_the_final_message(self):
        secret = '}\n{"type"'
        (self.trial / "native-stdout.jsonl").write_text('{"type":"x"}\n{"type":"result","result":"done"}\n')
        ev.write_bundle(self.trial, "native", {}, GRADE, self.workspace, [secret])
        lines = read_gz(self.trial / "evidence" / "transcripts" / "stdout.jsonl.gz")
        self.assertEqual([json.loads(line) for line in lines], [{"redacted_lines": 2}])
        self.assertEqual(json.loads((self.trial / "evidence" / "status.json").read_text())["last_message"], "done")

    def test_a_huge_transcript_keeps_the_bundle_under_its_cap(self):
        rng = random.Random(0)
        noise = [json.dumps({"n": index, "p": rng.randbytes(300).hex()}) for index in range(12_000)]
        (self.trial / "native-stdout.jsonl").write_text("\n".join(noise) + "\n")
        size = ev.write_bundle(self.trial, "native", {}, GRADE, self.workspace, [])
        self.assertLessEqual(size, ev.BUNDLE_CAP_BYTES)
        manifest = json.loads((self.trial / "evidence" / "manifest.json").read_text())
        self.assertGreater(manifest["dropped_lines"]["stdout.jsonl.gz"], 0)

    def test_the_diff_is_truncated(self):
        (self.workspace / "big.txt").write_text("line\n" * 100_000)
        ev.write_bundle(self.trial, "native", {}, GRADE, self.workspace, [])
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
        self.assertNotIn("t2 ·", text)
        leaked = ev.failure_details([{**records[0], "workflow_error": "boom raw-unredacted-error"}])
        self.assertNotIn("raw-unredacted-error", leaked, "only the redacted bundle is read")
        self.assertIn(f"error: {ev.REDACTED} failed", self._details_with_error(root_error=f"{ev.REDACTED} failed"))
        self.assertIn("haiku/new · t3 · r0", text)
        self.assertIn("Infrastructure failure, not counted in the pass rate", text)

    def _details_with_error(self, root_error):
        with tempfile.TemporaryDirectory() as root:
            (Path(root) / "evidence").mkdir()
            (Path(root) / "evidence" / "status.json").write_text(json.dumps({"workflow_error": root_error}))
            record = {"arm": "a", "task": "t", "repeat": 0, "checks_passed": 0, "checks_total": 1,
                      "workflow": "failed", "workflow_error": "raw", "passed": False, "trial_dir": root}
            return ev.failure_details([record])


if __name__ == "__main__":
    unittest.main()
