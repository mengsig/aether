"""Trial memory containment, including descendants and the shared run slice."""
import concurrent.futures
import os
import subprocess
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

import release_bench_containment
from release_bench_containment import run_contained, run_memory_slice, stop_contained_trials
from release_bench_arms import build_arm
from release_bench_trial import _solve, harness_failure, infra_error
from test_release_bench_run import PRICE_TABLE


def grade_payload(root, hidden):
    return {"operation": "grade", "workspace": str(root), "hidden_source": hidden, "expected_checks": 1,
            "scratch_dir": str(Path(root, "grade")), "environment": dict(os.environ)}


class ContainmentTests(unittest.TestCase):
    def test_trial_service_properties_and_memory_stop(self):
        with tempfile.TemporaryDirectory() as root, patch("release_bench_containment.subprocess.run") as run:
            run.side_effect = [subprocess.CompletedProcess([], 1, "", ""),
                               subprocess.CompletedProcess([], 0, "oom-kill\n", ""),
                               subprocess.CompletedProcess([], 0, "", ""),
                               subprocess.CompletedProcess([], 0, "", "")]
            row = run_contained({}, root, 5, 512 * 1024 ** 2, slice_unit="releasebenchfake.slice")
        command = run.call_args_list[0].args[0]
        self.assertEqual(command[0], "systemd-run")
        self.assertIn("--slice=releasebenchfake.slice", command)
        self.assertIn("--property=MemoryMax=536870912", command)
        self.assertIn("--property=MemorySwapMax=0", command)
        self.assertIn("--property=OOMPolicy=kill", command)
        self.assertEqual(command[-2:], ["536870912", "releasebenchfake.slice"])
        self.assertIn("memory_stop", row)

    def test_a_hung_solver_service_is_a_hang_guard_stop_not_a_bench_error(self):
        with tempfile.TemporaryDirectory() as root, patch("release_bench_containment.subprocess.run") as run:
            run.side_effect = [subprocess.CompletedProcess([], 1, "", ""),
                               subprocess.CompletedProcess([], 0, "timeout\n", ""),
                               subprocess.CompletedProcess([], 0, "", ""),
                               subprocess.CompletedProcess([], 0, "", "")]
            contained = run_contained({}, root, 5, 512 * 1024 ** 2)
        self.assertIn("service_timeout", contained)
        arm = build_arm("haiku", "new")
        context = {"timeout": 5, "price_manifest": {"price_table": PRICE_TABLE}}
        with tempfile.TemporaryDirectory() as root, \
                patch("release_bench_trial.run_contained", return_value=dict(contained)), \
                patch("release_bench_trial.stop_marked", return_value=[]):
            row = {}
            _solve(arm, "task", root, root, context, row, "test-hung-service")
        self.assertEqual(row["workflow_status"], "timeout")
        self.assertIsNone(infra_error(row, "new"))
        self.assertTrue(harness_failure(row, "native").startswith("hang guard: "))

    def test_run_slice_verification_failure_prevents_workers_and_stops_slice(self):
        with patch("release_bench_containment._systemd") as systemd, \
                patch("release_bench_containment._verify_memory", side_effect=RuntimeError("wrong limit")) as verify:
            def control(command, *_args, **_kwargs):
                if "show" in command:
                    return f"/user.slice/{command[3]}"
                return ""
            systemd.side_effect = control
            with self.assertRaisesRegex(RuntimeError, "wrong limit"):
                with run_memory_slice(512 * 1024 ** 2):
                    self.fail("an unverified slice cannot start workers")
        create = systemd.call_args_list[0].args[0]
        self.assertEqual(create[-7:], ["MemoryMax", "t", "536870912", "MemorySwapMax", "t", "0", "0"])
        unit = create[-10]
        verify.assert_called_once_with(Path("/user.slice", unit), 512 * 1024 ** 2, oom_group="0")
        self.assertEqual(systemd.call_args.args[0], ["systemctl", "--user", "stop", unit])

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

    def test_a_hung_grader_service_leaves_the_trial_ungraded_with_a_bench_error(self):
        from release_bench_trial import _grade_workspace

        ungraded = {"passed": 0, "total": 1, "failed": ["*"], "error": "not graded"}
        hung = {"service_timeout": "trial service ran past 1830s and was stopped"}
        with tempfile.TemporaryDirectory() as root, patch("release_bench_trial.run_contained", return_value=hung):
            row = {}
            grade = _grade_workspace({"hidden": "", "checks": 1}, Path(root), Path(root, "trial"), row, ungraded, {})
        self.assertIs(grade, ungraded, "a hung grader yields the fallback grade, never the timeout object")
        self.assertIn("grading hung", row["bench_error"])
        self.assertNotIn("hang_stop", row, "a grader hang is the bench's, not the harness's")
        self.assertTrue(infra_error(row, "new").startswith("bench: "))

    def test_solver_and_grader_use_the_same_limits_and_parent(self):
        from release_bench_trial import _grade_workspace

        limit, unit = 512 * 1024 ** 2, "releasebenchfake.slice"
        context = {"timeout": 10, "trial_memory": limit, "memory_slice": unit}
        with tempfile.TemporaryDirectory() as root, patch("release_bench_trial.run_contained", return_value={}) as run:
            workspace, trial = Path(root), Path(root, "trial")
            trial.mkdir()
            _solve(build_arm("haiku", "new"), "", workspace, trial, context, {}, "test-marker-unique")
            _grade_workspace({"hidden": "", "checks": 1}, workspace, trial, {}, {"error": "ungraded", "passed": 0},
                             context)
        solve, grade = run.call_args_list
        self.assertEqual([call.args[0]["operation"] for call in (solve, grade)], ["solve", "grade"])
        self.assertEqual(solve.args[0]["env"]["AETHER_ENGINE_SCOPE"], "0")
        for call in (solve, grade):
            self.assertEqual(call.args[3], limit)
            self.assertEqual(call.kwargs["slice_unit"], unit)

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
            context["trial_memory"] = 64 * 1024 ** 2
            with patch.dict(os.environ, {"PATH": f"{root}:{os.environ['PATH']}"}):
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
        with tempfile.TemporaryDirectory() as root, patch.object(release_bench_containment, "_SHUTTING_DOWN", False), \
                patch.object(release_bench_containment, "SERVICE_SLACK_SECONDS", 0), \
                run_memory_slice(256 * 1024 ** 2) as unit:
            marker = Path(root, "grader.pid")
            hidden = ("import os, time, unittest\nclass T(unittest.TestCase):\n def test_wait(self):\n"
                      f"  open({str(marker)!r}, 'w').write(str(os.getpid()))\n  time.sleep(30)\n")
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                future = pool.submit(run_contained, grade_payload(root, hidden), root, 10, 128 * 1024 ** 2,
                                     slice_unit=unit)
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
        state = subprocess.run(["systemctl", "--user", "show", unit, "--property=ActiveState", "--value"],
                               text=True, capture_output=True, timeout=5, check=True)
        self.assertEqual(state.stdout.strip(), "inactive")

    def test_run_limit_kills_descendants_without_harming_another_trial(self):
        try:
            probe = subprocess.run(["systemd-run", "--user", "--wait", "--pipe", "--quiet", "true"],
                                   capture_output=True, timeout=10, check=False)
        except FileNotFoundError:
            self.skipTest("systemd-run is unavailable")
        if probe.returncode:
            self.skipTest("a user systemd manager is unavailable")
        with tempfile.TemporaryDirectory() as root:
            first, second = Path(root, "first"), Path(root, "second")
            first.mkdir()
            second.mkdir()
            pid_file = first / "child.pid"
            ready, release = second / "ready", second / "release"
            os.mkfifo(release)
            normal = ("import unittest\nfrom pathlib import Path\nclass T(unittest.TestCase):\n"
                      " def test_ok(self):\n"
                      f"  with open({str(release)!r}, 'rb', buffering=0) as pipe:\n"
                      f"   Path({str(ready)!r}).touch()\n"
                      "   self.assertEqual(pipe.read(1), b'x')\n")
            hidden = ("import os, subprocess, sys, unittest\nclass T(unittest.TestCase):\n def test_oom(self):\n"
                      f"  p=subprocess.Popen([sys.executable, '-c', 'import os; x=os.urandom(200*1024*1024)'], start_new_session=True)\n"
                      f"  open({str(pid_file)!r}, 'w').write(str(p.pid))\n  p.wait()\n")
            with run_memory_slice(128 * 1024 ** 2) as unit, \
                    patch.object(release_bench_containment, "SERVICE_SLACK_SECONDS", 0), \
                    concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                limit = 256 * 1024 ** 2
                healthy = pool.submit(run_contained, grade_payload(second, normal), second, 10, limit, slice_unit=unit)
                # Keep cleanup nonblocking even if the healthy grader exits before reading.
                release_fd = os.open(release, os.O_RDWR | os.O_NONBLOCK)
                try:
                    deadline = time.monotonic() + 5
                    while not ready.exists() and time.monotonic() < deadline:
                        time.sleep(0.02)
                    self.assertTrue(ready.exists(), "sibling grader did not start")
                    result = run_contained(grade_payload(first, hidden), first, 5, limit, slice_unit=unit)
                finally:
                    try:
                        os.write(release_fd, b"x")
                    finally:
                        os.close(release_fd)
                other = healthy.result(timeout=10)
            self.assertIn("memory_stop", result)
            self.assertEqual(other.get("passed"), 1, other)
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
