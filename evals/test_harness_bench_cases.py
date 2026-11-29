"""Proves the generic harness_bench grader on a neutral suite: the buggy starter fails it, the
reference passes it fully, prepare() and grade() behave per their contract, and a hanging, missing,
or import-failing candidate gets a failure report instead of hanging or crashing. The real
benchmark cases are validated by the archived baseline, not here. Run with:

    python3 -m unittest discover -s evals -p test_harness_bench_cases.py
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).parent))

import harness_bench_assets as assets
import harness_bench_cases as hb
from bench_suite import SUITE_ENV, SuiteError
from harness_bench_test_support import (
    NEUTRAL_CASE, NEUTRAL_CASES, NEUTRAL_HIDDEN_COUNT, NEUTRAL_OBJECTIVE, NEUTRAL_PACKAGE, TEST_SCRATCH,
    neutral_reference_package, use_neutral_suite,
)

_SHORT_TIMEOUT = 5  # seconds; keeps the hang test fast without being flaky
_STARTER_PASSED = 2
_HANGING_TEST = "test_zero"
_HANG_IN_ONE_TEST = """

_real_double = double


def double(value):
    if value == 0:
        while True:
            pass
    return _real_double(value)
"""
_HANG_IN_EVERY_CALL = """

def double(value):
    while True:
        pass
"""


class SuiteTestCase(unittest.TestCase):
    def setUp(self):
        self.suite = use_neutral_suite(self)

    def workspace(self):
        path = Path(tempfile.mkdtemp(dir=TEST_SCRATCH, prefix="hb-cases-"))
        self.addCleanup(shutil.rmtree, path, ignore_errors=True)
        return path

    def starter(self):
        workspace = self.workspace()
        hb.prepare(NEUTRAL_CASE, workspace)
        return workspace

    def reference(self, appended=""):
        workspace = self.workspace()
        shutil.copytree(neutral_reference_package(self.suite), workspace / NEUTRAL_PACKAGE)
        with (workspace / NEUTRAL_PACKAGE / "__init__.py").open("a") as init:
            init.write(appended)
        return workspace

    def package_workspace(self, source):
        workspace = self.workspace()
        (workspace / NEUTRAL_PACKAGE).mkdir()
        (workspace / NEUTRAL_PACKAGE / "__init__.py").write_text(source)
        return workspace


class CatalogTests(SuiteTestCase):
    def test_multiple_failing_subtests_count_as_one_failed_test(self):
        class CandidateChecks(unittest.TestCase):
            def test_failure(self):
                for value in range(3):
                    with self.subTest(value=value):
                        self.fail("injected")

            def test_success(self):
                self.assertTrue(True)

        result = hb._GradingResult()
        unittest.defaultTestLoader.loadTestsFromTestCase(CandidateChecks).run(result)
        self.assertEqual(result.testsRun, 2)
        self.assertEqual(len(result.failures), 3)
        self.assertEqual(result.passed, 1)

    def test_cases_come_from_the_external_catalog(self):
        self.assertEqual(hb.cases(), [{"id": case_id, "objective": NEUTRAL_OBJECTIVE} for case_id in NEUTRAL_CASES])

    def test_catalog_order_is_the_case_order(self):
        catalog = {name: {"package": "p", "hidden_test_count": 1, "objective": "o"} for name in ("zeta", "alpha", "mid")}
        (self.suite / "evals/harness_bench_catalog.json").write_text(json.dumps(catalog))
        self.assertEqual([case["id"] for case in hb.cases()], ["zeta", "alpha", "mid"])

    def test_a_catalog_given_as_a_list_keeps_its_order(self):
        entries = [{"id": name, "package": "p", "hidden_test_count": 1, "objective": "o"} for name in ("b", "a")]
        (self.suite / "evals/harness_bench_catalog.json").write_text(json.dumps(entries))
        self.assertEqual([case["id"] for case in hb.cases()], ["b", "a"])

    def test_a_malformed_catalog_is_a_suite_error_naming_the_entry(self):
        broken = {NEUTRAL_CASE: {"package": "p", "hidden_test_count": 0, "objective": "o"}}
        (self.suite / "evals/harness_bench_catalog.json").write_text(json.dumps(broken))
        with self.assertRaisesRegex(SuiteError, NEUTRAL_CASE):
            hb.cases()
        (self.suite / "evals/harness_bench_catalog.json").write_text("{not json")
        with self.assertRaisesRegex(SuiteError, "cannot read the case catalog"):
            hb.cases()
        (self.suite / "evals/harness_bench_catalog.json").write_text("{}")
        with self.assertRaisesRegex(SuiteError, "lists no cases"):
            hb.cases()

    def test_a_missing_suite_fails_clearly(self):
        with patch.dict(os.environ, {SUITE_ENV: str(self.suite / "absent")}):
            with self.assertRaisesRegex(SuiteError, SUITE_ENV):
                hb.cases()
        with patch.dict(os.environ):
            os.environ.pop(SUITE_ENV)
            with self.assertRaisesRegex(SuiteError, f"Set {SUITE_ENV}"):
                hb.prepare(NEUTRAL_CASE, self.workspace())

    def test_grade_rejects_an_unknown_case_id(self):
        with self.assertRaises(KeyError):
            hb.grade("no-such-case", Path("/nonexistent"))


class PrepareCopiesOnlyStarterTests(SuiteTestCase):
    def test_prepare_gives_the_case_a_contract_package_and_visible_tests(self):
        workspace = self.starter()
        self.assertTrue((workspace / NEUTRAL_PACKAGE).is_dir())
        self.assertTrue((workspace / "CONTRACT.md").is_file())
        self.assertTrue(list((workspace / "tests").glob("test_*.py")))
        self.assertFalse((workspace / "hidden_tests").exists())
        self.assertFalse((workspace / "reference").exists())

    def test_prepare_never_hands_out_the_reference_implementation(self):
        workspace = self.starter()
        reference = (neutral_reference_package(self.suite) / "__init__.py").read_text()
        self.assertNotEqual((workspace / NEUTRAL_PACKAGE / "__init__.py").read_text(), reference)

    def test_prepare_does_not_copy_pycache_directories(self):
        stray = self.suite / "evals/fixtures/harness_bench" / NEUTRAL_CASE / "starter" / NEUTRAL_PACKAGE / "__pycache__"
        stray.mkdir()
        (stray / "x.cpython-000.pyc").write_bytes(b"not a real pyc")
        self.assertFalse((self.starter() / NEUTRAL_PACKAGE / "__pycache__").exists())

    def test_prepare_fails_clearly_for_a_case_without_a_starter(self):
        shutil.rmtree(self.suite / "evals/fixtures/harness_bench" / NEUTRAL_CASE / "starter")
        with self.assertRaises(AssertionError):
            hb.prepare(NEUTRAL_CASE, self.workspace())


class GraderHonestyTests(SuiteTestCase):
    def test_the_starter_fails_some_hidden_tests_and_says_why(self):
        report = hb.grade(NEUTRAL_CASE, self.starter())
        self.assertEqual((report["passed"], report["total"]), (_STARTER_PASSED, NEUTRAL_HIDDEN_COUNT))
        self.assertTrue(report["errors"])

    def test_visible_tests_pass_on_the_starter(self):
        result = subprocess.run([sys.executable, "-m", "unittest", "discover", "-s", "tests"],
                                cwd=self.starter(), capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_the_reference_passes_every_hidden_test(self):
        report = hb.grade(NEUTRAL_CASE, self.reference())
        self.assertEqual(report, {"passed": NEUTRAL_HIDDEN_COUNT, "total": NEUTRAL_HIDDEN_COUNT, "errors": []})

    def test_the_declared_hidden_test_count_is_what_the_oracle_runs(self):
        declared = hb.grade(NEUTRAL_CASE, self.workspace())
        self.assertEqual((declared["passed"], declared["total"]), (0, hb.grade(NEUTRAL_CASE, self.reference())["total"]))


class GradeIsolationTests(SuiteTestCase):
    def test_grading_the_reference_after_the_starter_still_sees_the_bug_free_result(self):
        self.assertLess(hb.grade(NEUTRAL_CASE, self.starter())["passed"], NEUTRAL_HIDDEN_COUNT)
        self.assertEqual(hb.grade(NEUTRAL_CASE, self.reference())["passed"], NEUTRAL_HIDDEN_COUNT)

    def test_grading_does_not_touch_this_processs_sys_path(self):
        before = list(sys.path)
        hb.grade(NEUTRAL_CASE, self.starter())
        self.assertEqual(sys.path, before)

    def test_a_missing_package_grades_as_a_failure_report_not_a_crash(self):
        report = hb.grade(NEUTRAL_CASE, self.workspace())
        self.assertEqual((report["passed"], report["total"]), (0, NEUTRAL_HIDDEN_COUNT))
        self.assertTrue(report["errors"])

    def test_an_import_error_candidate_grades_as_a_failure_report_not_a_crash(self):
        report = hb.grade(NEUTRAL_CASE, self.package_workspace("raise RuntimeError('boom at import time')\n"))
        self.assertEqual((report["passed"], report["total"]), (0, NEUTRAL_HIDDEN_COUNT))
        self.assertIn("boom at import time", report["errors"][0])

    def test_a_hanging_candidate_times_out_into_a_failure_report_not_a_hang(self):
        report = hb.grade(NEUTRAL_CASE, self.package_workspace("while True:\n    pass\n"), timeout_seconds=_SHORT_TIMEOUT)
        self.assertEqual((report["passed"], report["total"]), (0, NEUTRAL_HIDDEN_COUNT))
        self.assertIn("timed out", report["errors"][0])

    def test_a_candidate_that_exits_the_process_grades_as_a_failure_report(self):
        report = hb.grade(NEUTRAL_CASE, self.package_workspace("import sys\nsys.exit(1)\n"))
        self.assertEqual((report["passed"], report["total"]), (0, NEUTRAL_HIDDEN_COUNT))
        self.assertTrue(report["errors"])


class TestByTestGradeTests(SuiteTestCase):
    """The second grade stands beside the counted one and never replaces it."""

    def test_a_hang_in_one_hidden_test_counts_zero_and_all_but_one_test_by_test(self):
        workspace = self.reference(_HANG_IN_ONE_TEST)
        counted, by_test = hb.grade_with_tests(NEUTRAL_CASE, workspace, timeout_seconds=_SHORT_TIMEOUT,
                                               per_test_seconds=2, by_test_total_seconds=60)
        self.assertEqual(counted, {"passed": 0, "total": NEUTRAL_HIDDEN_COUNT,
                                   "errors": [f"hidden tests timed out after {_SHORT_TIMEOUT}s"]})
        self.assertEqual({key: by_test[key] for key in ("passed", "failed", "hung", "not_run", "total")},
                         {"passed": NEUTRAL_HIDDEN_COUNT - 1, "failed": 0, "hung": 1, "not_run": 0,
                          "total": NEUTRAL_HIDDEN_COUNT})
        self.assertEqual(by_test["hung_tests"], [f"test_hidden.HiddenTests.{_HANGING_TEST}"])
        self.assertEqual(by_test["source"], hb.BY_TEST_FROM_PROCESSES)

    def test_the_counted_grade_of_that_solution_is_what_grade_returns(self):
        self.assertEqual(hb.grade(NEUTRAL_CASE, self.reference(_HANG_IN_ONE_TEST), timeout_seconds=_SHORT_TIMEOUT),
                         {"passed": 0, "total": NEUTRAL_HIDDEN_COUNT,
                          "errors": [f"hidden tests timed out after {_SHORT_TIMEOUT}s"]})

    def test_a_solution_without_a_hang_gives_equal_fields(self):
        for workspace, passed in ((self.reference(), NEUTRAL_HIDDEN_COUNT), (self.starter(), _STARTER_PASSED)):
            counted, by_test = hb.grade_with_tests(NEUTRAL_CASE, workspace)
            self.assertEqual((counted["passed"], counted["total"]), (passed, NEUTRAL_HIDDEN_COUNT))
            self.assertEqual(by_test, {"passed": passed, "failed": NEUTRAL_HIDDEN_COUNT - passed, "hung": 0,
                                       "not_run": 0, "total": NEUTRAL_HIDDEN_COUNT, "hung_tests": [],
                                       "errors": [], "source": hb.BY_TEST_FROM_COUNTED})

    def test_the_total_limit_bounds_a_solution_that_hangs_in_every_test(self):
        workspace = self.reference(_HANG_IN_EVERY_CALL)
        started = time.monotonic()
        counted, by_test = hb.grade_with_tests(NEUTRAL_CASE, workspace, timeout_seconds=_SHORT_TIMEOUT,
                                               per_test_seconds=1, by_test_total_seconds=2)
        self.assertLess(time.monotonic() - started, _SHORT_TIMEOUT + 2 + 5)
        self.assertEqual(counted["passed"], 0)
        self.assertGreater(by_test["not_run"], 0)
        self.assertLessEqual(by_test["hung"], 2)
        self.assertEqual(by_test["passed"] + by_test["failed"] + by_test["hung"] + by_test["not_run"],
                         NEUTRAL_HIDDEN_COUNT)

    def test_a_solution_that_hangs_at_import_is_reported_as_not_run_not_as_failed(self):
        counted, by_test = hb.grade_with_tests(NEUTRAL_CASE, self.package_workspace("while True:\n    pass\n"),
                                               timeout_seconds=_SHORT_TIMEOUT, per_test_seconds=1,
                                               by_test_total_seconds=2)
        self.assertEqual((counted["passed"], counted["total"]), (0, NEUTRAL_HIDDEN_COUNT))
        self.assertEqual((by_test["passed"], by_test["failed"], by_test["hung"], by_test["not_run"]),
                         (0, 0, 0, NEUTRAL_HIDDEN_COUNT))
        self.assertIn("could not be listed", by_test["errors"][0])


class GradeWrapperTests(SuiteTestCase):
    """The wrapper the runner calls: a failure of the test-by-test half never touches the counted grade."""

    def _counted_under_a_short_limit(self):
        real = hb.grade_counted
        return patch.object(hb, "grade_counted",
                            side_effect=lambda case_id, workspace: real(case_id, workspace, _SHORT_TIMEOUT))

    def _starter_grade(self, counted):
        self.assertEqual((counted["passed"], counted["total"]), (_STARTER_PASSED, NEUTRAL_HIDDEN_COUNT))

    def test_a_test_by_test_half_that_raises_after_a_timeout_leaves_the_counted_zero(self):
        workspace = self.reference(_HANG_IN_ONE_TEST)
        with self._counted_under_a_short_limit(), \
             patch.object(hb, "_grade_test_by_test", side_effect=OSError("cannot fork")) as by_test_half:
            counted, by_test, error, by_test_error = assets.run_grade_with_tests(NEUTRAL_CASE, workspace)
        self.assertEqual(by_test_half.call_count, 1)
        self.assertEqual(counted, {"passed": 0, "total": NEUTRAL_HIDDEN_COUNT,
                                   "errors": [f"hidden tests timed out after {_SHORT_TIMEOUT}s"]})
        self.assertIsNone(error)
        self.assertIsNone(by_test)
        self.assertEqual(by_test_error, "grade_by_test() raised OSError: cannot fork")

    def test_a_test_by_test_half_that_raises_without_a_timeout_leaves_the_counted_grade(self):
        with patch.object(hb, "grade_by_test", side_effect=RuntimeError("boom")):
            counted, by_test, error, by_test_error = assets.run_grade_with_tests(NEUTRAL_CASE, self.starter())
        self._starter_grade(counted)
        self.assertEqual((by_test, error), (None, None))
        self.assertEqual(by_test_error, "grade_by_test() raised RuntimeError: boom")

    def test_a_test_by_test_grade_that_does_not_add_up_is_unknown_and_not_a_grade(self):
        workspace = self.starter()
        short = {"passed": 2, "failed": 0, "hung": 0, "not_run": 0, "total": NEUTRAL_HIDDEN_COUNT}
        for wrong, reason in ((short, "ValueError: the test-by-test grade does not add up to its total"),
                              ({"passed": 8}, "KeyError: 'failed'"), (None, "TypeError: ")):
            with patch.object(hb, "grade_by_test", return_value=wrong):
                counted, by_test, error, by_test_error = assets.run_grade_with_tests(NEUTRAL_CASE, workspace)
            self._starter_grade(counted)
            self.assertEqual((by_test, error), (None, None), reason)
            self.assertIn(f"grade_by_test() raised {reason}", by_test_error)

    def test_a_test_by_test_count_that_is_no_integer_within_the_total_is_unknown(self):
        workspace = self.starter()
        right = {"passed": 2, "failed": 1, "hung": 0, "not_run": 0, "total": NEUTRAL_HIDDEN_COUNT}
        not_an_integer = "ValueError: the test-by-test grade holds a count that is not an integer"
        out_of_range = "ValueError: the test-by-test grade holds a count outside 0 to its total"
        for change, reason in (({"passed": 2.0}, not_an_integer), ({"hung": True, "failed": 0}, not_an_integer),
                               ({"not_run": None}, not_an_integer), ({"total": 3.0}, not_an_integer),
                               ({"passed": 4, "failed": -1}, out_of_range),
                               ({"passed": 30, "failed": -27}, out_of_range)):
            with patch.object(hb, "grade_by_test", return_value={**right, **change}):
                counted, by_test, error, by_test_error = assets.run_grade_with_tests(NEUTRAL_CASE, workspace)
            self._starter_grade(counted)
            self.assertEqual((by_test, error), (None, None), change)
            self.assertEqual(by_test_error, f"grade_by_test() raised {reason}", change)
        with patch.object(hb, "grade_by_test", return_value=dict(right)):
            self.assertEqual(assets.run_grade_with_tests(NEUTRAL_CASE, workspace)[1:], (right, None, None))

    def test_a_failed_counted_grade_is_reported_as_before_and_is_not_graded_test_by_test(self):
        failures = (({"side_effect": RuntimeError("boom")}, "grade() raised RuntimeError: boom"),
                    ({"return_value": ({"passed": 1}, False)}, "grade() raised ValueError: grade() contract violated"),
                    ({"return_value": ({"passed": 3, "total": 2, "errors": []}, False)},
                     "grade() raised ValueError: grade() returned impossible counters"))
        for behaviour, expected in failures:
            with patch.object(hb, "grade_counted", **behaviour), patch.object(hb, "grade_by_test") as by_test_half:
                graded = assets.run_grade_with_tests(NEUTRAL_CASE, Path("unused"))
                alone = assets.run_grade(NEUTRAL_CASE, Path("unused"))
            self.assertEqual(graded, (None, None, expected, assets.BY_TEST_NEEDS_COUNTED))
            self.assertEqual(alone, (None, expected))
            self.assertEqual(by_test_half.call_count, 0)

    def test_the_wrapper_keeps_the_counted_grade_for_starter_and_reference(self):
        for workspace, passed in ((self.starter(), _STARTER_PASSED), (self.reference(), NEUTRAL_HIDDEN_COUNT)):
            counted, by_test, error, by_test_error = assets.run_grade_with_tests(NEUTRAL_CASE, workspace)
            self.assertEqual((error, by_test_error), (None, None))
            self.assertEqual((counted["passed"], counted["total"]), (passed, NEUTRAL_HIDDEN_COUNT))
            self.assertEqual(sorted(counted), ["errors", "passed", "total"])
            self.assertEqual((by_test["passed"], by_test["failed"], by_test["hung"], by_test["not_run"]),
                             (passed, NEUTRAL_HIDDEN_COUNT - passed, 0, 0))

    def test_the_counted_half_alone_gives_the_same_grade(self):
        workspace = self.starter()
        counted, error = assets.run_grade(NEUTRAL_CASE, workspace)
        self.assertIsNone(error)
        self._starter_grade(counted)
        self.assertEqual(counted, hb.grade(NEUTRAL_CASE, workspace))


if __name__ == "__main__":
    unittest.main()
