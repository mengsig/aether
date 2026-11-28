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
from release_bench_outcomes import native_parity, native_parity_line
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


class NativeParityTests(unittest.TestCase):
    def test_aether_level_with_native_meets_it(self):
        records = matrix({"haiku/native": lambda i: i % 2 == 0, "haiku/new": lambda i: i % 2 == 0})
        result = native_parity(records, "haiku")
        self.assertEqual(result["status"], "MET")
        self.assertIn("Aether >= native within noise: PASS", native_parity_line(result))

    def test_aether_well_below_native_is_below_beyond_noise(self):
        records = matrix({"haiku/native": lambda i: i < 16, "haiku/new": lambda i: i < 6})
        result = native_parity(records, "haiku")
        self.assertEqual(result["status"], "BELOW")
        self.assertLess(result["comparison"]["pass"][2], 0)
        self.assertIn("Aether >= native within noise: FAIL", native_parity_line(result))

    def test_a_small_loss_inside_the_noise_still_meets_it(self):
        records = matrix({"haiku/native": lambda i: i < 11, "haiku/new": lambda i: i < 10})
        self.assertEqual(native_parity(records, "haiku")["status"], "MET")
        self.assertEqual(native_parity([], "luna")["status"], "UNKNOWN")

    def test_below_native_fails_the_aether_release_even_when_the_gate_passes(self):
        outcomes = {"haiku/native": lambda i: i < 18, "haiku/old": lambda i: i < 6, "haiku/new": lambda i: i < 6}
        report = render(matrix(outcomes), ["- header"], MODELS, {}, plan(NATIVE_AND_NEW))
        self.assertEqual(report["verdicts"]["haiku"]["verdict"], "PASS")
        self.assertEqual(report["products"]["aether"], "FAIL")
        self.assertIn("haiku: Aether >= native within noise: FAIL", report["text"])

    def test_the_verdict_combines_the_gate_and_the_native_parity(self):
        met, below, unknown = {"status": "MET"}, {"status": "BELOW"}, {"status": "UNKNOWN"}
        passed = {"haiku": {"verdict": "PASS"}}
        self.assertEqual(aether_verdict(passed, {"haiku": met}), "PASS")
        self.assertEqual(aether_verdict(passed, {"haiku": below}), "FAIL")
        self.assertEqual(aether_verdict(passed, {"haiku": unknown}), "INCONCLUSIVE")
        self.assertEqual(aether_verdict({}, {"haiku": met}), "INCONCLUSIVE")
        self.assertIsNone(aether_verdict({}, {}))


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
