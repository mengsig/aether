"""The native-parity study: ablation arms, the "Aether >= native within noise" verdict and input capture."""
import json
import os
import subprocess
import sys
import tempfile
import unittest
import unittest.mock
from pathlib import Path

from release_bench_arms import ABLATION_ENV, build_arm, parse_arms
from release_bench_capture import CAPTURE_TASK_ENV, capture_env, wants_capture
from release_bench_outcomes import PARITY_MIN_TRIALS, native_parity, native_parity_line, parity_shortfall
from release_bench_parity import failure_lines
from release_bench_report import aether_verdict, render
from test_release_bench_shared import MODELS, matrix, plan, rec

NATIVE_AND_NEW = ("haiku/native", "haiku/old", "haiku/new")


class AblationArmTests(unittest.TestCase):
    def test_an_ablation_arm_runs_the_candidate_with_its_switches(self):
        arm = build_arm("luna", "new-no-mcp")
        self.assertEqual((arm["binary_role"], arm["condition"]["ablate"]), ("new", ["mcp"]))
        self.assertEqual(build_arm("haiku", "new-bare")["condition"]["ablate"],
                         ["system_prompt", "envelope", "mcp", "compaction", "approval"])
        self.assertNotIn("ablate", build_arm("haiku", "new")["condition"])
        self.assertEqual(parse_arms("haiku/new-no-sysprompt"), ["haiku/new-no-sysprompt"])
        self.assertEqual(ABLATION_ENV, "AETHER_PARITY_ABLATE")

    def test_an_unknown_ablation_is_refused(self):
        with self.assertRaises(AssertionError):
            build_arm("haiku", "new-no-everything")


def native_and_new(native, new, tasks=PARITY_MIN_TRIALS):
    return matrix({"haiku/native": native, "haiku/new": new}, tasks=tasks)


class NativeParityTests(unittest.TestCase):
    def test_aether_level_with_native_on_enough_trials_passes(self):
        result = native_parity(native_and_new(lambda i: i % 2 == 0, lambda i: i % 2 == 0), "haiku")
        self.assertEqual((result["status"], result["reasons"]), ("PASS", []))
        line = native_parity_line(result)
        for part in ("Aether >= native within noise: PASS", "new - native +0.0%", "lower bound +0.0%",
                     "200 paired trials"):
            self.assertIn(part, line)

    def test_a_small_sample_with_a_large_gap_fails(self):
        result = native_parity(native_and_new(lambda i: i < 6, lambda i: i < 2, tasks=10), "haiku")
        self.assertEqual(result["status"], "FAIL")
        point, low, high = result["comparison"]["pass"]
        self.assertAlmostEqual(point, -0.4)
        self.assertLess(low, -0.10)
        self.assertEqual(len(result["reasons"]), 2)
        line = native_parity_line(result)
        for part in ("Aether >= native within noise: FAIL", "new - native -40.0%", "10 paired trials"):
            self.assertIn(part, line)

    def test_a_bound_at_or_below_the_margin_fails_even_when_the_interval_covers_zero(self):
        # 10 points fewer passes with much disagreement: the old "upper bound below 0" rule passed this.
        result = native_parity(native_and_new(lambda i: i % 10 < 5, lambda i: i % 10 in (0, 1, 5, 6)), "haiku")
        self.assertLess(result["comparison"]["pass"][1], -0.10)
        self.assertEqual(result["reasons"], ["the lower bound is not above -10%"])

    def test_an_inconclusive_comparison_is_a_failure(self):
        tie = native_and_new(lambda i: True, lambda i: True, tasks=PARITY_MIN_TRIALS - 1)
        self.assertEqual(native_parity(tie, "haiku")["status"], "FAIL")
        empty = native_parity([], "luna")
        self.assertEqual(empty["status"], "FAIL")
        self.assertIn("no task was counted", native_parity_line(empty))

    def test_below_native_fails_the_aether_release_even_when_the_gate_passes(self):
        outcomes = {"haiku/native": lambda i: i < 180, "haiku/old": lambda i: i < 60, "haiku/new": lambda i: i < 60}
        report = render(matrix(outcomes, tasks=200), ["- header"], MODELS, {}, plan(NATIVE_AND_NEW, tasks=200))
        self.assertEqual(report["verdicts"]["haiku"]["verdict"], "PASS")
        self.assertEqual(report["products"]["aether"], "FAIL")
        self.assertIn("haiku: Aether >= native within noise: FAIL", report["text"])

    def test_the_verdict_combines_the_gate_and_the_native_parity(self):
        met, failed = {"status": "PASS"}, {"status": "FAIL"}
        passed = {"haiku": {"verdict": "PASS"}}
        self.assertEqual(aether_verdict(passed, {"haiku": met}), "PASS")
        self.assertEqual(aether_verdict(passed, {"haiku": failed}), "FAIL")
        self.assertEqual(aether_verdict(passed, {}), "FAIL", "a gate without a native arm cannot pass")
        self.assertEqual(aether_verdict({}, {"haiku": met}), "INCONCLUSIVE")
        self.assertIsNone(aether_verdict({}, {}))

    def test_a_matrix_too_small_to_pass_is_named_before_the_run(self):
        arms = ["haiku/native", "haiku/new", "luna/new"]
        self.assertEqual(parity_shortfall(arms, 110, 2), [])
        [warning] = parity_shortfall(arms, 20, 2)
        self.assertIn("haiku: 40 trials per arm", warning)
        self.assertIn("--repeats 10", warning)


class FailureTableTests(unittest.TestCase):
    def test_timeouts_are_counted_apart_from_wrong_answers(self):
        records = [rec("t-0", "haiku/new", False, load_at_start=12.0),
                   rec("t-1", "haiku/new", False, workflow="timeout", load_at_start=40.0),
                   rec("t-2", "haiku/new", False, harness_failure="crash", load_at_start=20.0),
                   rec("t-3", "haiku/new", True, load_at_start=8.0),
                   rec("t-4", "haiku/new", False, infra_error="outage")]
        row = failure_lines(records, ["haiku/new"])[2]
        self.assertEqual(row, "| haiku/new | 3 | 1 | 1 | 1 | 16.0 [40.0] |")


class CaptureTests(unittest.TestCase):
    def test_only_the_chosen_tasks_first_repeat_is_captured(self):
        with unittest.mock.patch.dict(os.environ, {CAPTURE_TASK_ENV: "bundle-1"}):
            self.assertTrue(wants_capture("/x/bundle-1--haiku-new--r0"))
            self.assertFalse(wants_capture("/x/bundle-1--haiku-new--r1"))
            self.assertFalse(wants_capture("/x/bundle-10--haiku-new--r0"))
        with unittest.mock.patch.dict(os.environ, {CAPTURE_TASK_ENV: ""}):
            self.assertFalse(wants_capture("/x/anything"))

    def test_the_shim_runs_the_real_program_and_records_no_secret(self):
        with tempfile.TemporaryDirectory() as root:
            real = Path(root, "real")
            real.write_text("#!/bin/sh\ncat\necho \"args $#\"\n")
            real.chmod(0o755)
            trial = Path(root, "t--haiku-new--r0")
            trial.mkdir()
            with unittest.mock.patch("shutil.which", return_value=str(real)):
                env, claude = capture_env({"PATH": os.environ["PATH"]}, trial, str(real))
            line = json.dumps({"api_key": "SECRET-1", "text": "hi"}) + "\n"
            done = subprocess.run([claude, "--token", "SECRET-2", '["--token","SECRET-3"]'], input=line,
                                  capture_output=True, text=True, env={**os.environ, **env}, timeout=30)
            self.assertEqual(done.stdout, line + "args 3\n")
            self.assertTrue(env["PATH"].startswith(str(trial / "capture-bin")))
            records = [path.read_text() for path in (trial / "capture").glob("*.json")]
            self.assertEqual(len(records), 1)
            self.assertNotIn("SECRET", records[0])
            record = json.loads(records[0])
            self.assertEqual(record["argv"][1], "<redacted>")
            self.assertIn("PATH", record["env_names"])


if __name__ == "__main__":
    unittest.main(argv=sys.argv[:1])
