"""Re-grading saved trials with a corrected set: workspaces, saved diffs, kept harness outcomes, no agent run."""
import errno
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from release_bench_evidence import diff_text
from release_bench_regrade import regrade_row, regraded, run_digests, same_tasks, saved_workspace, summarize
from release_bench_tasks import load_set, materialize, write_set

TOOL = Path(__file__).resolve().parent / "release_bench_regrade.py"
CHECKS = '''
import unittest
from pkg.mod import value


class Checks(unittest.TestCase):
    def test_value(self):
        self.assertEqual(value(), 2)

    def test_{name}(self):
        {body}
'''
# The source set's second check is the grader bug: it insists on an attribute its doc never defines.
BUGGY = CHECKS.format(name="dead_attribute", body="import pkg.mod\n        self.assertTrue(hasattr(pkg.mod, 'cache'))")
FIXED = CHECKS.format(name="value_is_an_int", body="self.assertIs(type(value()), int)")
SPEC = {"id": "tiny-0", "family": "f", "template": "tiny", "seed": 0, "prompt": "make value() return 2",
        "files": {"pkg/__init__.py": "", "pkg/mod.py": "cache = {}\n\n\ndef value():\n    return 1\n"},
        "history": [{"message": "docs", "files": {"README.md": "value() returns 2\n"}}], "tags": {}, "meta": {},
        "checks": 2, "solution": {"pkg/mod.py": "cache = {}\n\n\ndef value():\n    return 2\n"}}
# A doc-faithful solution that also drops the undocumented `cache`: the buggy check fails it, the fixed one not.
CLEAN = "def value():\n    return 2\n"


def row(task_dir, repeat, **extra):
    return {"task": "tiny-0", "arm": "haiku/new", "model": "haiku", "harness": "new", "repeat": repeat,
            "passed": False, "checks_passed": 1, "checks_total": 2, "fraction": 0.5, "grade_error": None,
            "infra_error": None, "harness_failure": None, "harness_cleanup": None, "cost_usd": 0.01,
            "trial_dir": str(task_dir), **extra}


class RegradeToolTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="regrade-test-"))
        self.addCleanup(subprocess.run, ["rm", "-rf", str(self.root)], check=True)
        write_set(self.root / "v1", [{**SPEC, "hidden": BUGGY}], {"version": "v1"})
        write_set(self.root / "v1.1", [{**SPEC, "hidden": FIXED}], {"version": "v1.1"})

    def trial(self, repeat, workspace_text=None, diff=None, keep_workspace=True):
        """A trial directory whose result.json names a workspace holding `workspace_text` as pkg/mod.py."""
        trial_dir = self.root / "run" / "trials" / f"t{repeat}"
        workspace = self.root / "work" / f"t{repeat}" / "workspace"
        (trial_dir / "evidence").mkdir(parents=True)
        materialize({**SPEC, "hidden": BUGGY}, workspace)
        if workspace_text is not None:
            (workspace / "pkg" / "mod.py").write_text(workspace_text)
            (workspace / "pkg" / "__pycache__").mkdir()
            (workspace / "pkg" / "__pycache__" / "mod.cpython-313.pyc").write_bytes(b"\x00stale")
        (trial_dir / "evidence" / "diff.patch").write_text(diff if diff is not None else diff_text(workspace))
        (trial_dir / "result.json").write_text(json.dumps({"workspace": str(workspace)}))
        if not keep_workspace:
            subprocess.run(["rm", "-rf", str(workspace)], check=True)
        return trial_dir

    def invoke(self, rows, *flags, output=None, from_set="v1", cwd=None):
        results = self.root / "results.jsonl"
        results.write_text("".join(json.dumps(item) + "\n" for item in rows))
        source = ["--from-set", str(self.root / from_set)] if from_set else []
        return subprocess.run([sys.executable, str(TOOL), str(results), "--set", str(self.root / "v1.1"), *source,
                               "--output", str(output or self.root / "out.jsonl"), *flags],
                              capture_output=True, text=True, timeout=120, check=False, cwd=cwd)

    def run_tool(self, rows, *flags, from_set="v1", cwd=None):
        done = self.invoke(rows, *flags, from_set=from_set, cwd=cwd)
        self.assertEqual(done.returncode, 0, done.stderr)
        output = self.root / "out.jsonl"
        return [json.loads(line) for line in output.read_text().splitlines()], done.stdout

    def config(self, set_name):
        manifest = json.loads((self.root / set_name / "manifest.json").read_text())
        (self.root / "run" / "config.json").write_text(json.dumps({"set": {"sha256": manifest["set_sha256"]}}))

    def test_saved_workspaces_and_saved_diffs_are_graded_by_the_new_checks(self):
        rows = [row(self.trial(0, CLEAN), 0),
                row(self.trial(1, CLEAN, keep_workspace=False), 1),
                row(self.trial(2, "def value():\n    return 2.0\n"), 2, passed=True, checks_passed=2)]
        out, table = self.run_tool(rows)
        self.assertEqual([item["regrade_source"] for item in out], ["workspace", "diff", "workspace"])
        self.assertEqual([item["passed"] for item in out], [True, True, False])
        self.assertEqual(out[2]["failed_checks"], ["Checks.test_value_is_an_int"])
        for before, after in zip(rows, out):
            self.assertEqual((after["arm"], after["task"], after["repeat"], after["cost_usd"]),
                             (before["arm"], before["task"], before["repeat"], before["cost_usd"]))
            self.assertEqual((after["set"], after["regraded_from"]), ("v1.1", "v1"))
            self.assertEqual(after["before"]["passed"], before["passed"])
        self.assertIn("| haiku/new | 3 | 3 | 1 | 2 | 2 | 1 | 0 | 0 |", table)
        self.assertTrue(Path(self.root, "work", "t0", "workspace", "pkg", "__pycache__").is_dir(), "left intact")

    def test_from_diff_rebuilds_even_when_the_workspace_exists(self):
        out, _ = self.run_tool([row(self.trial(0, CLEAN), 0)], "--from-diff")
        self.assertEqual((out[0]["regrade_source"], out[0]["passed"]), ("diff", True))

    def test_harness_outcomes_stay_and_lost_evidence_is_an_infra_error(self):
        truncated = "diff --git a/pkg/mod.py b/pkg/mod.py\n[... 9 bytes truncated]"
        rows = [row(self.trial(0, CLEAN), 0, harness_failure="memory limit: trial service was killed"),
                row(self.trial(1, CLEAN, diff=truncated, keep_workspace=False), 1),
                row(self.root / "run" / "trials" / "gone", 2),
                row(self.root / "run" / "trials" / "gone", 3, infra_error="provider: 529")]
        out, table = self.run_tool(rows)
        self.assertEqual((out[0]["checks_passed"], out[0]["passed"]), (2, False), "a memory kill never passes")
        self.assertIn("truncated", out[1]["infra_error"])
        self.assertTrue(out[2]["infra_error"].startswith("regrade: no workspace"))
        self.assertEqual(out[3]["infra_error"], "provider: 529", "an earlier infra error is kept")
        self.assertIn("| haiku/new | 4 | 1 | 0 | 0 | 0 | 0 | 1 | 3 |", table)

    def test_a_damaged_result_json_falls_back_to_the_saved_diff(self):
        # The tool runs inside a failing workspace: grading its cwd instead of the saved diff would fail rows.
        decoy = self.root / "decoy"
        materialize({**SPEC, "hidden": BUGGY}, decoy)
        damaged = ["{not json", "[]", json.dumps({"workspace": ""}), json.dumps({"workspace": "pkg"}),
                   json.dumps({"workspace": "/" + "x" * 300}), json.dumps({"workspace": 7}),
                   json.dumps({"workspace": str(decoy)}), json.dumps({"workspace": str(self.root)})]
        rows = []
        for repeat, text in enumerate(damaged):
            trial_dir = self.trial(repeat, CLEAN)
            (trial_dir / "result.json").write_text(text)
            rows.append(row(trial_dir, repeat))
        for flags in ((), ("--from-diff",)):
            with self.subTest(flags=flags):
                (self.root / "out.jsonl").unlink(missing_ok=True)
                out, _ = self.run_tool(rows, *flags, cwd=decoy)
                self.assertEqual(len(out), len(damaged))
                self.assertEqual({(item["regrade_source"], item["passed"], item["infra_error"]) for item in out},
                                 {("diff", True, None)})

    def test_a_workspace_path_is_dir_raises_on_falls_back_to_the_saved_diff(self):
        trial_dir = self.trial(0, CLEAN)
        overlong = "/" + "x" * 300
        (trial_dir / "result.json").write_text(json.dumps({"workspace": overlong}))
        real_is_dir = Path.is_dir

        def is_dir(path, *args, **kwargs):
            if str(path) == overlong:
                raise OSError(errno.ENAMETOOLONG, "File name too long", str(path))
            return real_is_dir(path, *args, **kwargs)

        _, v1 = load_set(self.root / "v1")
        _, v1_1 = load_set(self.root / "v1.1")
        source, target = {spec["id"]: spec for spec in v1}, {spec["id"]: spec for spec in v1_1}
        with mock.patch("pathlib.Path.is_dir", is_dir):
            self.assertIsNone(saved_workspace(trial_dir))
            new = regrade_row(row(trial_dir, 0), source, target, ("v1", "v1.1"), False)
        self.assertEqual((new["regrade_source"], new["passed"], new["infra_error"]), ("diff", True, None))

    @unittest.skipIf(os.geteuid() == 0, "root reads a mode-000 directory")
    def test_a_saved_workspace_that_cannot_be_copied_falls_back_to_the_saved_diff(self):
        good, trial_dir = self.trial(0, CLEAN), self.trial(1, CLEAN)
        locked = Path(json.loads((trial_dir / "result.json").read_text())["workspace"]) / "pkg"
        locked.chmod(0)
        self.addCleanup(locked.chmod, 0o755)
        done = self.invoke([row(good, 0), row(trial_dir, 1)], cwd=self.root)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("could not be copied", done.stderr)
        out = [json.loads(line) for line in (self.root / "out.jsonl").read_text().splitlines()]
        self.assertEqual([(item["regrade_source"], item["passed"], item["infra_error"]) for item in out],
                         [("workspace", True, None), ("diff", True, None)])

    @unittest.skipIf(os.geteuid() == 0, "root reads a mode-000 file")
    def test_a_partial_copy_with_a_read_only_directory_still_falls_back_to_the_saved_diff(self):
        good, trial_dir = self.trial(0, CLEAN), self.trial(1, CLEAN)
        workspace = Path(json.loads((trial_dir / "result.json").read_text())["workspace"])
        read_only, unreadable = workspace / "pkg", workspace / "README.md"
        read_only.chmod(0o555)
        unreadable.chmod(0)
        self.addCleanup(read_only.chmod, 0o755)
        self.addCleanup(unreadable.chmod, 0o644)
        done = self.invoke([row(good, 0), row(trial_dir, 1)], cwd=self.root)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("could not be copied", done.stderr)
        out = [json.loads(line) for line in (self.root / "out.jsonl").read_text().splitlines()]
        self.assertEqual([(item["regrade_source"], item["passed"], item["infra_error"]) for item in out],
                         [("workspace", True, None), ("diff", True, None)])

    def test_an_unreadable_absolute_trial_dir_is_an_infra_row_not_a_batch_stop(self):
        good = self.trial(0, CLEAN)
        self.config("v1")
        overlong = self.root / ("x" * 300) / "trials" / "t1"
        rows = [row(good, 0), row(overlong, 1)]
        out, _ = self.run_tool(rows, cwd=self.root)
        self.assertEqual([item["passed"] for item in out], [True, False])
        self.assertTrue(out[1]["infra_error"].startswith("regrade: "), out[1]["infra_error"])
        real_is_dir = Path.is_dir

        def is_dir(path, *args, **kwargs):
            if str(path).startswith(str(self.root / ("x" * 300))):
                raise OSError(errno.ENAMETOOLONG, "File name too long", str(path))
            return real_is_dir(path, *args, **kwargs)

        with mock.patch("pathlib.Path.is_dir", is_dir):
            self.assertEqual(list(run_digests(rows)), [self.root / "run"], "the unreadable run is left out")

    def test_a_failed_rebuild_or_grader_start_is_an_infra_row(self):
        trial_dir = self.trial(0, CLEAN)
        _, v1 = load_set(self.root / "v1")
        _, v1_1 = load_set(self.root / "v1.1")
        source, target = {spec["id"]: spec for spec in v1}, {spec["id"]: spec for spec in v1_1}
        failures = [("release_bench_regrade.materialize", RuntimeError("git init failed")),
                    ("release_bench_regrade.grade", OSError(errno.ENOMEM, "Cannot allocate memory"))]
        for target_name, error in failures:
            with self.subTest(patched=target_name), mock.patch(target_name, side_effect=error):
                new = regrade_row(row(trial_dir, 0), source, target, ("v1", "v1.1"), True)
                self.assertFalse(new["passed"])
                self.assertTrue(new["infra_error"].startswith("regrade: "), new["infra_error"])
                self.assertIn(str(error.args[-1]), new["infra_error"])

    def test_a_row_that_cannot_be_recovered_never_stops_the_batch(self):
        good = self.trial(0, CLEAN)
        rows = [row(good, 0), row(good, 1, trial_dir=None), row(good, 2, trial_dir=""), row("run/trials/t0", 3), row(good, 4)]
        out, _ = self.run_tool(rows, cwd=self.root)
        self.assertEqual([item["repeat"] for item in out], [0, 1, 2, 3, 4], "every row is written, in order")
        self.assertEqual([item["passed"] for item in out], [True, False, False, False, True])
        for item in out[1:4]:
            self.assertEqual(item["regrade_source"], "none")
            self.assertTrue(item["infra_error"].startswith("regrade: the row names no absolute trial_dir"))

    def test_outputs_never_overwrite_a_file(self):
        rows = [row(self.trial(0, CLEAN), 0)]
        results, output = self.root / "results.jsonl", self.root / "out.jsonl"
        for target, summary in ((output, results), (output, output), (results, None)):
            with self.subTest(output=target.name, summary=summary and summary.name):
                flags = ("--summary", str(summary)) if summary else ()
                done = self.invoke(rows, *flags, output=target)
                self.assertEqual(done.returncode, 2, done.stderr)
                self.assertFalse(output.exists(), "nothing was written")
                self.assertEqual(json.loads(results.read_text())["task"], "tiny-0", "the input is intact")
        output.write_text("kept\n")
        self.assertEqual(self.invoke(rows).returncode, 2)
        self.assertEqual(output.read_text(), "kept\n")

    def test_the_source_set_must_match_what_the_run_recorded(self):
        rows = [row(self.trial(0, CLEAN), 0)]
        self.config("v1.1")
        done = self.invoke(rows)
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("config.json records", done.stderr)
        self.assertFalse((self.root / "out.jsonl").exists())
        for unusable in ("", None, [], "abc"):
            (self.root / "run" / "config.json").write_text(json.dumps({"set": {"sha256": unusable}}))
            done = self.invoke(rows)
            self.assertNotEqual(done.returncode, 0, unusable)
            self.assertIn("no usable set digest", done.stderr)
        self.assertFalse((self.root / "out.jsonl").exists())
        self.config("v1")
        out, _ = self.run_tool(rows)
        self.assertEqual(out[0]["regraded_from"], "v1")

    def test_an_unusable_digest_or_set_name_rejects_the_batch_before_any_output(self):
        self.trial(0, CLEAN)
        self.config("v1")
        shutil.copytree(self.root / "run", self.root / "run2")
        rows = [row(self.root / "run" / "trials" / "t0", 0), row(self.root / "run2" / "trials" / "t0", 1)]
        for unusable in ("", None, [], 7):
            (self.root / "run2" / "config.json").write_text(json.dumps({"set": {"sha256": unusable}}))
            for from_set in (None, "v1"):
                with self.subTest(digest=unusable, from_set=from_set):
                    done = self.invoke(rows, "--from-diff", from_set=from_set)
                    self.assertEqual(done.returncode, 1, done.stderr)
                    self.assertIn("run2/config.json records no usable set digest", done.stderr)
                    self.assertFalse((self.root / "out.jsonl").exists())
        self.config("v1")
        for from_set in ("", "  "):
            done = subprocess.run([sys.executable, str(TOOL), str(self.root / "results.jsonl"), "--set", "v1.1",
                                   "--from-set", from_set, "--output", str(self.root / "out.jsonl")],
                                  capture_output=True, text=True, timeout=60, check=False)
            self.assertEqual(done.returncode, 2, done.stderr)
            self.assertIn("--from-set names no set", done.stderr)
        self.assertFalse((self.root / "out.jsonl").exists())

    def test_trials_of_another_task_are_refused(self):
        source = {"tiny-0": {**SPEC, "hidden": BUGGY}}
        same_tasks(source, {"tiny-0": {**SPEC, "hidden": FIXED}})
        with self.assertRaises(SystemExit):
            same_tasks(source, {"tiny-0": {**SPEC, "prompt": "another task", "hidden": FIXED}})
        with self.assertRaises(SystemExit):
            same_tasks(source, {"tiny-1": {**SPEC, "id": "tiny-1", "seed": 1, "hidden": FIXED}})


class SummaryTests(unittest.TestCase):
    def test_flips_are_counted_per_task_and_unexpected_ones_are_named(self):
        def pair(task, before, after):
            original = row("t", 0, task=task, passed=before)
            grade = {"passed": 2 if after else 1, "total": 2, "failed": [] if after else ["x"], "error": None}
            return original, regraded(original, grade, "v1", "v1.1", "workspace")
        pairs = [pair("a", False, True), pair("a", True, False), pair("b", True, True), pair("c", False, True)]
        summary = summarize(pairs, changed_tasks={"a", "b"})
        self.assertEqual(summary["arms"]["haiku/new"]["fail_to_pass"], 2)
        self.assertEqual(summary["arms"]["haiku/new"]["pass_to_fail"], 1)
        self.assertEqual(summary["unexpected_flip_tasks"], ["c"])


if __name__ == "__main__":
    unittest.main()
