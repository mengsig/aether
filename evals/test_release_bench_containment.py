"""Per-trial memory containment, including descendants and parallel trials."""
import concurrent.futures
import os
import subprocess
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

import release_bench_containment
from release_bench_containment import run_contained, stop_contained_trials
from release_bench_arms import build_arm
from release_bench_trial import _solve, harness_failure, infra_error
from test_release_bench_run import PRICE_TABLE


def grade_payload(root, hidden):
    return {"operation": "grade", "workspace": str(root), "hidden_source": hidden, "expected_checks": 1,
            "scratch_dir": str(Path(root, "grade")), "environment": dict(os.environ)}


class ContainmentTests(unittest.TestCase):
    def test_missing_systemd_is_a_visible_error(self):
        with tempfile.TemporaryDirectory() as root, patch("release_bench_containment.subprocess.run") as run:
            run.side_effect = [subprocess.CompletedProcess([], 1, "", "systemd unavailable"),
                               subprocess.CompletedProcess([], 0, "success\n", ""),
                               subprocess.CompletedProcess([], 0, "", ""),
                               subprocess.CompletedProcess([], 0, "", "")]
            with self.assertRaisesRegex(RuntimeError, "systemd unavailable"):
                run_contained({}, root, 5)

    def test_existing_seccomp_sandbox_is_not_dropped(self):
        with patch("release_bench_containment.Path") as path:
            path.return_value.read_text.return_value = "Seccomp:\t2\nNoNewPrivs:\t1\n"
            with self.assertRaisesRegex(RuntimeError, "cannot preserve"):
                run_contained({}, "/unused", 5)

    def test_memory_limit_counts_as_its_own_failure_for_each_arm(self):
        row = {"memory_stop": "limit reached", "workflow_status": "failed"}
        for harness in ("native", "new", "archon-new"):
            self.assertIsNone(infra_error(row, harness))
            self.assertIn("memory limit", harness_failure(row, harness))

    def test_native_solver_runs_contained_without_a_budget_note(self):
        try:
            probe = subprocess.run(["systemd-run", "--user", "--wait", "--pipe", "--quiet", "true"],
                                   capture_output=True, timeout=10, check=False)
        except FileNotFoundError:
            self.skipTest("systemd-run is unavailable")
        if probe.returncode:
            self.skipTest("a user systemd manager is unavailable")
        with tempfile.TemporaryDirectory() as root:
            trial = Path(root, "trial")
            trial.mkdir()
            fake = Path(root, "claude")
            tmp_record = Path(root, "solver-tmp")
            fake.write_text(f'#!/bin/sh\nprintf %s "$TMPDIR" > "{tmp_record}"\necho "{{}}"\n')
            fake.chmod(0o755)
            context = {"timeout": 10, "price_manifest": {"price_table": PRICE_TABLE}}
            row = {}
            with patch.dict(os.environ, {"PATH": f"{root}:{os.environ['PATH']}"}):
                _solve(build_arm("haiku", "native"), "solve this", root, str(trial), context, row, "test-marker-unique")
            self.assertEqual(row["workflow_status"], "completed")
            self.assertNotIn("--max-budget-usd", row["command"])
            self.assertFalse(Path(tmp_record.read_text()).exists())
            self.assertIn("spend_guard", row)

    def test_solver_oom_cleans_its_private_tmpdir(self):
        try:
            probe = subprocess.run(["systemd-run", "--user", "--wait", "--pipe", "--quiet", "true"],
                                   capture_output=True, timeout=10, check=False)
        except FileNotFoundError:
            self.skipTest("systemd-run is unavailable")
        if probe.returncode:
            self.skipTest("a user systemd manager is unavailable")
        with tempfile.TemporaryDirectory() as root:
            trial = Path(root, "trial")
            trial.mkdir()
            tmp_record = Path(root, "solver-tmp")
            fake = Path(root, "claude")
            fake.write_text(f"#!/usr/bin/python3\nimport os\nopen({str(tmp_record)!r}, 'w').write(os.environ['TMPDIR'])\n"
                            "data = os.urandom(200 * 1024 * 1024)\n")
            fake.chmod(0o755)
            context = {"timeout": 10, "price_manifest": {"price_table": PRICE_TABLE}}
            row = {}
            limited = lambda payload, path, timeout: run_contained(payload, path, timeout, 64 * 1024 ** 2)
            with patch.dict(os.environ, {"PATH": f"{root}:{os.environ['PATH']}"}), \
                    patch("release_bench_trial.run_contained", limited):
                _solve(build_arm("haiku", "native"), "solve this", root, str(trial), context, row, "oom-marker-unique")
            self.assertIn("memory_stop", row)
            self.assertFalse(Path(tmp_record.read_text()).exists())
            self.assertIsNone(infra_error(row, "native"))

    def test_interrupt_stops_a_running_trial_service(self):
        try:
            probe = subprocess.run(["systemd-run", "--user", "--wait", "--pipe", "--quiet", "true"],
                                   capture_output=True, timeout=10, check=False)
        except FileNotFoundError:
            self.skipTest("systemd-run is unavailable")
        if probe.returncode:
            self.skipTest("a user systemd manager is unavailable")
        with tempfile.TemporaryDirectory() as root, patch.object(release_bench_containment, "_SHUTTING_DOWN", False):
            marker = Path(root, "grader.pid")
            hidden = ("import os, time, unittest\nclass T(unittest.TestCase):\n def test_wait(self):\n"
                      f"  open({str(marker)!r}, 'w').write(str(os.getpid()))\n  time.sleep(30)\n")
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                future = pool.submit(run_contained, grade_payload(root, hidden), root, 30, 128 * 1024 ** 2)
                deadline = time.monotonic() + 5
                while not marker.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                self.assertTrue(marker.exists(), "grader did not start")
                stop_contained_trials()
                with self.assertRaises(RuntimeError):
                    future.result(timeout=5)
            pid = int(marker.read_text())
            stat = Path(f"/proc/{pid}/stat")
            self.assertTrue(not stat.exists() or stat.read_text().split()[2] == "Z")

    def test_real_limit_kills_descendants_without_harming_another_trial(self):
        try:
            probe = subprocess.run(["systemd-run", "--user", "--wait", "--pipe", "--quiet", "true"],
                                   capture_output=True, timeout=10, check=False)
        except FileNotFoundError:
            self.skipTest("systemd-run is unavailable")
        if probe.returncode:
            self.skipTest("a user systemd manager is unavailable")
        normal = "import unittest\nclass T(unittest.TestCase):\n def test_ok(self): self.assertTrue(True)\n"
        with tempfile.TemporaryDirectory() as root:
            first, second = Path(root, "first"), Path(root, "second")
            first.mkdir()
            second.mkdir()
            pid_file = first / "child.pid"
            hidden = ("import os, subprocess, sys, unittest\nclass T(unittest.TestCase):\n def test_oom(self):\n"
                      f"  p=subprocess.Popen([sys.executable, '-c', 'import os,time; x=os.urandom(200*1024*1024); time.sleep(30)'], start_new_session=True)\n"
                      f"  open({str(pid_file)!r}, 'w').write(str(p.pid))\n  p.wait()\n")
            with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
                oom = pool.submit(run_contained, grade_payload(first, hidden), first, 10, 64 * 1024 ** 2)
                healthy = pool.submit(run_contained, grade_payload(second, normal), second, 10, 128 * 1024 ** 2)
                result, other = oom.result(timeout=20), healthy.result(timeout=20)
            self.assertIn("memory_stop", result)
            self.assertEqual(other["passed"], 1)
            pid = int(pid_file.read_text())
            for _ in range(50):
                stat = Path(f"/proc/{pid}/stat")
                if not stat.exists() or stat.read_text().split()[2] == "Z":
                    break
                time.sleep(0.02)
            else:
                self.fail(f"contained child {pid} is still running")


if __name__ == "__main__":
    unittest.main()
