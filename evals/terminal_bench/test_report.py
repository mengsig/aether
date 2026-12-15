import json
import subprocess
import sys
from pathlib import Path

import pytest

from terminal_bench.report import (
    ARMS,
    load_manifest,
    load_results,
    render_report,
    sign_test,
)


def row(task, passed, *, error=None, seconds=10):
    return {
        "task": task,
        "passed": passed,
        "reward": None,
        "seconds": seconds,
        "tokens": None,
        "cost": None,
        "error_class": error,
    }


def write_run(tmp_path, tasks, results, excluded=None):
    manifest = {
        "dataset": "terminal-bench@2.0",
        "dataset_revision": "abc",
        "tasks": tasks,
        "dataset_size": 89,
        "excluded": excluded or {},
    }
    (tmp_path / "manifest.json").write_text(json.dumps(manifest))
    for arm, arm_rows in results.items():
        (tmp_path / arm).mkdir()
        (tmp_path / arm / "results.jsonl").write_text(
            "\n".join(json.dumps(r) for r in arm_rows)
        )
    return manifest


def test_partial_run_excludes_infra_globally_and_shows_missing(tmp_path):
    tasks = ["win", "infra", "missing", "harness", "excluded"]
    manifest = write_run(
        tmp_path,
        tasks,
        {
            "native": [
                row("win", True, seconds=4),
                row("infra", True),
                row("missing", True),
                row("harness", True),
                row("excluded", True),
            ],
            "aether": [
                row("win", False),
                row("infra", None, error="infra"),
                row("harness", True, error="harness"),
            ],
            "archon": [
                row("win", True, seconds=8),
                row("infra", True),
                row("missing", None),
                row("harness", False),
            ],
        },
        {"excluded": "not supported"},
    )
    rows = {arm: load_results(tmp_path, arm, set(tasks)) for arm in ARMS}
    report = render_report(manifest, rows)
    assert "5 of 89 tasks, 1 excluded: excluded" in report
    assert "native | 3 / 3 | 10" in report
    assert "aether | 0 / 1 | 10" in report
    assert "missing | pass | missing | incomplete" in report
    assert "harness | pass | harness | fail" in report
    assert "excluded | pass | missing | missing | not supported" in report
    assert "native vs aether: 1–0 wins, 0 ties, p=1" in report
    assert "native vs archon: 1–0 wins, 1 ties, p=1" in report
    assert "Infra tasks: infra" in report


def test_sign_test_mixed_pairs_and_ties(tmp_path):
    tasks = ["a", "b", "c", "d", "e", "f"]
    manifest = write_run(
        tmp_path,
        tasks,
        {
            "native": [row(t, True) for t in tasks],
            "aether": [row(t, t == "f") for t in tasks],
            "archon": [row(t, t != "a") for t in tasks],
        },
    )
    rows = {arm: load_results(tmp_path, arm, set(tasks)) for arm in ARMS}
    report = render_report(manifest, rows)
    assert "native vs aether: 5–0 wins, 1 ties, p=0.0625" in report
    assert "aether vs archon: 0–4 wins, 2 ties, p=0.125" in report
    assert sign_test(3, 1) == 0.625
    assert sign_test(0, 0) == 1


def test_missing_files_and_cli(tmp_path):
    write_run(tmp_path, ["pending"], {})
    result = subprocess.run(
        [sys.executable, "-m", "terminal_bench.report", str(tmp_path)],
        cwd=Path(__file__).resolve().parents[1],
        text=True,
        capture_output=True,
        check=True,
    )
    assert "1 of 89 tasks, 0 excluded: none" in result.stdout
    assert "pending | missing | missing | missing" in result.stdout
    assert "native | 0 / 0 | n/a" in result.stdout


def test_duplicate_rows_and_bad_input_are_rejected(tmp_path):
    write_run(tmp_path, ["a"], {"native": [row("a", True), row("a", False)]})
    with pytest.raises(ValueError, match="duplicate task"):
        load_results(tmp_path, "native", {"a"})
    (tmp_path / "manifest.json").write_text('{"dataset": "other"}')
    with pytest.raises(ValueError, match="dataset_size"):
        load_manifest(tmp_path)
