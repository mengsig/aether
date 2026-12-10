"""Re-grading saved trials with a corrected set: workspaces, saved diffs, kept harness outcomes, no agent run."""
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from release_bench_evidence import diff_text
from release_bench_regrade import regraded, same_tasks, summarize
from release_bench_tasks import materialize, write_set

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

    def run_tool(self, rows, *flags):
        results = self.root / "results.jsonl"
        results.write_text("".join(json.dumps(item) + "\n" for item in rows))
        output = self.root / "out.jsonl"
        done = subprocess.run([sys.executable, str(TOOL), str(results), "--set", str(self.root / "v1.1"),
                               "--from-set", str(self.root / "v1"), "--output", str(output), *flags],
                              capture_output=True, text=True, timeout=120, check=False)
        self.assertEqual(done.returncode, 0, done.stderr)
        return [json.loads(line) for line in output.read_text().splitlines()], done.stdout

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
