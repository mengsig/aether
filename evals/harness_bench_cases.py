"""Generic preparation and grading of the Python benchmark cases that compare
native Claude/Codex against Aether single-agent and coordinator runs.

The case catalog (harness_bench_catalog.json) and the fixtures (one directory
per case with starter/ and hidden_tests/) live in the external benchmark suite
selected by AETHER_BENCH_SUITE_DIR; see bench_suite.py. A missing suite fails
with a SuiteError before anything is run.

Public API:
    cases() -> list[{"id": str, "objective": str}]
    prepare(case_id: str, workspace: Path) -> None
        Copies the case's starter code (and only the starter code - never
        the reference implementation or hidden tests) into `workspace`.
    grade(case_id: str, workspace: Path) -> dict
        Runs the held-out oracle tests against `workspace`'s package in a
        separate, time-bounded subprocess (so a hanging, os._exit()-ing, or
        globally-mutating candidate can never hang or corrupt this process)
        and returns {"passed": int, "total": int, "errors": [str, ...]}.
    grade_with_tests(case_id: str, workspace: Path) -> (dict, dict)
        The same counted grade, and beside it a test-by-test grade that is
        never the counted one: when the one-process run timed out, every
        hidden test is run again in a process of its own.
    grade_counted(case_id: str, workspace: Path) -> (dict, bool)
    grade_by_test(case_id, workspace, counted, timed_out) -> dict
        The two halves of grade_with_tests(), for a caller that must keep
        the counted grade when the test-by-test half fails.

Each case's starter holds the CONTRACT.md a solution must satisfy.
evals/test_harness_bench_cases.py proves the generic grader on neutral fixtures.

This module also serves as its own subprocess grading entry point: it is
invoked as `python3 harness_bench_cases.py --run-hidden <case_id> <workspace>
<hidden_dir>` by grade() below. That subprocess imports the candidate
package fresh and prints one line, `HARNESS_BENCH_REPORT:<json>`, which is
the only thing grade() trusts from its stdout. The test-by-test grade uses
the same entry point with `--list-hidden` and with one test id appended.
"""
import importlib
import json
import re
import shutil
import subprocess
import sys
import time
import unittest
from pathlib import Path

from bench_suite import SuiteError, suite_path

CATALOG_NAME = "harness_bench_catalog.json"
_SPEC_KEYS = ("package", "hidden_test_count", "objective")
_REPORT_MARKER = "HARNESS_BENCH_REPORT:"
_DEFAULT_TIMEOUT_SECONDS = 60
# The test-by-test grade: each hidden test's own limit, and the limit on all of them together.
_PER_TEST_SECONDS = 5
_BY_TEST_TOTAL_SECONDS = 120
_TIMED_OUT = "timed out"
BY_TEST_FROM_COUNTED = "the counted one-process run"
BY_TEST_FROM_PROCESSES = "one hidden test per process"


def _catalog_path():
    return suite_path("evals", CATALOG_NAME)


def _fixtures_root():
    return suite_path("evals", "fixtures", "harness_bench")


def load_catalog(path=None):
    """The ordered case specs {case_id: {"package", "hidden_test_count", "objective"}} of the external catalog."""
    path = Path(path) if path else _catalog_path()
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        raise SuiteError(f"cannot read the case catalog {path}: {error}") from error
    if isinstance(raw, list):
        entries = [(entry.get("id") if isinstance(entry, dict) else None, entry) for entry in raw]
    elif isinstance(raw, dict):
        entries = list(raw.items())
    else:
        raise SuiteError(f"the case catalog {path} must hold a mapping or a list")
    catalog = {}
    for case_id, spec in entries:
        _check_spec(path, case_id, spec)
        if case_id in catalog:
            raise SuiteError(f"the case catalog {path} lists {case_id!r} twice")
        catalog[case_id] = {key: spec[key] for key in _SPEC_KEYS}
    if not catalog:
        raise SuiteError(f"the case catalog {path} lists no cases")
    return catalog


def _check_spec(path, case_id, spec):
    if not isinstance(case_id, str) or not re.fullmatch(r"[a-zA-Z0-9_-]+", case_id) or not isinstance(spec, dict):
        raise SuiteError(f"the case catalog {path} has a malformed entry for {case_id!r}")
    missing = [key for key in _SPEC_KEYS if key not in spec]
    count = spec.get("hidden_test_count")
    bad_types = (not isinstance(spec.get("package"), str) or not isinstance(spec.get("objective"), str)
                 or not isinstance(count, int) or isinstance(count, bool) or count <= 0)
    if missing or bad_types:
        raise SuiteError(f"the case catalog {path} entry {case_id!r} needs {list(_SPEC_KEYS)} "
                         f"(missing {missing or 'none'}, valid types and a positive count)")
    if not spec["package"].isidentifier() or not spec["objective"].strip():
        raise SuiteError(f"the case catalog {path} entry {case_id!r} needs a package name and a non-empty objective")


def cases():
    """Return the benchmark case list as [{"id", "objective"}, ...]."""
    return [{"id": case_id, "objective": spec["objective"]} for case_id, spec in load_catalog().items()]


def prepare(case_id, workspace):
    """Copy case_id's starter code (only) into workspace. Idempotent."""
    spec = _require_case(case_id)
    starter = _fixtures_root() / case_id / "starter"
    assert starter.is_dir(), f"missing starter fixture for {case_id!r}: {starter}"
    workspace = Path(workspace)
    workspace.mkdir(parents=True, exist_ok=True)
    ignore = shutil.ignore_patterns("__pycache__", "*.pyc")
    for item in starter.iterdir():
        dest = workspace / item.name
        if item.is_dir():
            shutil.copytree(item, dest, dirs_exist_ok=True, ignore=ignore)
        else:
            shutil.copy2(item, dest)
    assert (workspace / spec["package"]).is_dir(), (
        f"prepare({case_id!r}) did not produce a {spec['package']!r} package in {workspace}"
    )


def grade(case_id, workspace, timeout_seconds=_DEFAULT_TIMEOUT_SECONDS):
    """Run the held-out oracle against workspace's package in a subprocess.

    Returns {"passed": int, "total": int, "errors": [str, ...]}. Never
    raises for an ordinary grading failure (bad/missing/hanging/os._exit()-
    ing solution code): that shows up as a low passed count and populated
    errors instead, because the candidate code never runs in this process.
    """
    counted, _timed_out = grade_counted(case_id, workspace, timeout_seconds)
    return counted


def grade_counted(case_id, workspace, timeout_seconds=_DEFAULT_TIMEOUT_SECONDS):
    """Return (counted, timed_out): grade()'s report, and whether its one process reached the limit."""
    spec = _require_case(case_id)
    workspace = Path(workspace)
    hidden_dir = _fixtures_root() / case_id / "hidden_tests"
    assert hidden_dir.is_dir(), f"missing hidden tests for {case_id!r}: {hidden_dir}"
    assert timeout_seconds > 0, f"timeout_seconds must be positive, got {timeout_seconds!r}"
    return _run_hidden_tests_in_subprocess(case_id, spec, workspace, hidden_dir, timeout_seconds)


def grade_by_test(case_id, workspace, counted, timed_out,
                  per_test_seconds=_PER_TEST_SECONDS, by_test_total_seconds=_BY_TEST_TOTAL_SECONDS):
    """The test-by-test grade beside a report of grade_counted(); it is never the counted grade.

    Returns {"passed", "failed", "hung", "not_run", "total", "hung_tests", "errors", "source"}.
    It repeats the counted report unless the one-process run timed out; then each hidden test
    runs in a process of its own under per_test_seconds, all of them under by_test_total_seconds.
    """
    _require_case(case_id)
    hidden_dir = _fixtures_root() / case_id / "hidden_tests"
    assert hidden_dir.is_dir(), f"missing hidden tests for {case_id!r}: {hidden_dir}"
    assert 0 < per_test_seconds <= by_test_total_seconds, "a test's limit lies within the total limit"
    if not timed_out:
        return _by_test_report(counted["total"], {"passed": counted["passed"],
                                                  "failed": counted["total"] - counted["passed"]},
                               [], [], BY_TEST_FROM_COUNTED)
    return _grade_test_by_test(case_id, Path(workspace), hidden_dir, per_test_seconds, by_test_total_seconds)


def grade_with_tests(case_id, workspace, timeout_seconds=_DEFAULT_TIMEOUT_SECONDS,
                     per_test_seconds=_PER_TEST_SECONDS, by_test_total_seconds=_BY_TEST_TOTAL_SECONDS):
    """Return (counted, by_test): the report of grade_counted() and the one of grade_by_test()."""
    assert 0 < per_test_seconds <= by_test_total_seconds, "a test's limit lies within the total limit"
    counted, timed_out = grade_counted(case_id, workspace, timeout_seconds)
    return counted, grade_by_test(case_id, workspace, counted, timed_out, per_test_seconds, by_test_total_seconds)


def _require_case(case_id):
    catalog = load_catalog()
    if case_id not in catalog:
        raise KeyError(f"unknown harness_bench case: {case_id!r}; known: {sorted(catalog)}")
    return catalog[case_id]


def _run_hidden_tests_in_subprocess(case_id, spec, workspace, hidden_dir, timeout_seconds):
    command = [sys.executable, str(Path(__file__).resolve()), "--run-hidden",
               case_id, str(workspace), str(hidden_dir)]
    try:
        completed = subprocess.run(command, capture_output=True, text=True,
                                    timeout=timeout_seconds)
    except subprocess.TimeoutExpired:
        return _failure_report(spec, [f"hidden tests timed out after {timeout_seconds}s"]), True
    report = _parse_subprocess_report(completed.stdout)
    if report is None:
        return _failure_report(spec, [_summarize_subprocess_failure(completed)]), False
    return report, False


def _grade_test_by_test(case_id, workspace, hidden_dir, per_test_seconds, total_seconds):
    """Each hidden test in its own process, so a hanging test costs itself and no other."""
    deadline = time.monotonic() + total_seconds
    base = [sys.executable, str(Path(__file__).resolve())]
    where = [case_id, str(workspace), str(hidden_dir)]
    listed, error = _run_bounded([*base, "--list-hidden", *where], total_seconds)
    test_ids = (listed or {}).get("tests")
    if not isinstance(test_ids, list) or not test_ids:
        total = _require_case(case_id)["hidden_test_count"]
        return _by_test_report(total, {}, [], [f"hidden tests could not be listed: {error or 'no test ids'}"],
                               BY_TEST_FROM_PROCESSES)
    counts, hung = {"passed": 0, "failed": 0}, []
    for test_id in test_ids:
        # A test that cannot have its full limit is left not run rather than called hung.
        if deadline - time.monotonic() < per_test_seconds:
            break
        report, error = _run_bounded([*base, "--run-hidden", *where, test_id], per_test_seconds)
        if error == _TIMED_OUT:
            hung.append(test_id)
            continue
        passed = report is not None and report.get("passed") == 1 and report.get("total") == 1
        counts["passed" if passed else "failed"] += 1
    return _by_test_report(len(test_ids), counts, hung, [], BY_TEST_FROM_PROCESSES)


def _run_bounded(command, timeout_seconds):
    """(report, error) of one grading subprocess; a report is None when the process gave none."""
    assert command and timeout_seconds > 0, "a grading subprocess needs a command and a limit"
    try:
        completed = subprocess.run(command, capture_output=True, text=True, timeout=timeout_seconds)
    except subprocess.TimeoutExpired:
        return None, _TIMED_OUT
    report = _parse_subprocess_report(completed.stdout)
    if report is None:
        return None, _summarize_subprocess_failure(completed)
    assert isinstance(report, dict), f"a grading report is a mapping, got {type(report).__name__}"
    return report, None


def _by_test_report(total, counts, hung_tests, errors, source):
    passed, failed = counts.get("passed", 0), counts.get("failed", 0)
    not_run = total - passed - failed - len(hung_tests)
    assert min(passed, failed, not_run) >= 0, f"impossible test-by-test grade: {counts} of {total}"
    assert source in (BY_TEST_FROM_COUNTED, BY_TEST_FROM_PROCESSES), f"unknown source {source!r}"
    return {"passed": passed, "failed": failed, "hung": len(hung_tests), "not_run": not_run, "total": total,
            "hung_tests": list(hung_tests), "errors": list(errors), "source": source}


def _summarize_subprocess_failure(completed):
    tail = completed.stderr.strip().splitlines()
    detail = tail[-1] if tail else f"exit code {completed.returncode}, no stderr output"
    return f"hidden test subprocess produced no report: {detail}"


def _failure_report(spec, errors):
    return {"passed": 0, "total": spec["hidden_test_count"], "errors": errors}


def _parse_subprocess_report(stdout):
    for line in stdout.splitlines():
        if line.startswith(_REPORT_MARKER):
            try:
                return json.loads(line[len(_REPORT_MARKER):])
            except json.JSONDecodeError:
                return None
    return None


class _GradingResult(unittest.TestResult):
    def __init__(self):
        super().__init__()
        self.passed = 0

    def addSuccess(self, test):
        super().addSuccess(test)
        self.passed += 1


def _discover(hidden_dir):
    return unittest.TestLoader().discover(str(hidden_dir), pattern="test_*.py",
                                          top_level_dir=str(hidden_dir))


def _test_ids(suite):
    for item in suite:
        if isinstance(item, unittest.TestSuite):
            yield from _test_ids(item)
        else:
            yield item.id()


def _discover_and_run(hidden_dir, test_id=None):
    suite = _discover(hidden_dir) if test_id is None else unittest.TestLoader().loadTestsFromName(test_id)
    result = _GradingResult()
    suite.run(result)
    errors = [_format_case_error(case, trace) for case, trace in result.errors + result.failures]
    total = result.testsRun
    # Several failing subtests still represent one failed top-level test.
    # Count reported successes, not failures subtracted from testsRun.
    passed = result.passed
    assert 0 <= passed <= total, f"impossible grade: passed={passed} total={total}"
    return {"passed": passed, "total": total, "errors": errors}


def _format_case_error(case, trace):
    return f"{case.id()}: {trace.strip().splitlines()[-1]}"


def _format_import_error(exc):
    return f"could not import solution package: {exc!r}"


def _main_run_hidden(case_id, workspace, hidden_dir, test_id=None):
    """Subprocess entry point (see module docstring). Runs entirely inside a
    fresh interpreter, so a candidate that hangs, calls sys.exit(), or
    mutates global/builtin state can never affect the grading process."""
    spec = _require_case(case_id)
    sys.path.insert(0, str(hidden_dir))
    sys.path.insert(0, str(workspace))
    try:
        importlib.import_module(spec["package"])
    except BaseException as exc:  # noqa: BLE001 - report any import failure, incl. SystemExit
        report = {"passed": 0, "total": spec["hidden_test_count"],
                  "errors": [_format_import_error(exc)]}
    else:
        report = _discover_and_run(hidden_dir, test_id)
    print(_REPORT_MARKER + json.dumps(report))


def _main_list_hidden(case_id, workspace, hidden_dir):
    """Subprocess entry point: the ids of the hidden tests, in the order the one-process run takes them."""
    _require_case(case_id)
    sys.path.insert(0, str(hidden_dir))
    sys.path.insert(0, str(workspace))
    tests = list(_test_ids(_discover(hidden_dir)))
    assert len(set(tests)) == len(tests), "hidden test ids must be unique"
    print(_REPORT_MARKER + json.dumps({"tests": tests}))


if __name__ == "__main__":
    if len(sys.argv) in (5, 6) and sys.argv[1] == "--run-hidden":
        _main_run_hidden(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]), *sys.argv[5:])
    elif len(sys.argv) == 5 and sys.argv[1] == "--list-hidden":
        _main_list_hidden(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    else:
        raise SystemExit(
            "usage: harness_bench_cases.py --run-hidden|--list-hidden <case_id> <workspace> <hidden_dir> [test_id]"
        )
