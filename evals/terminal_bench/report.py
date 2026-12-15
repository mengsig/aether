"""Report paired Terminal-Bench outcomes from an interrupted or completed run."""

import argparse
import itertools
import json
import math
import statistics
from pathlib import Path

ARMS = ("native", "aether", "archon")
DATASET = "terminal-bench@2.0"
DATASET_SIZE = 89


def load_manifest(run_dir):
    path = run_dir / "manifest.json"
    manifest = json.loads(path.read_text())
    if not isinstance(manifest, dict):
        raise TypeError(f"{path}: expected an object")
    tasks = manifest.get("tasks")
    excluded = manifest.get("excluded")
    if (
        manifest.get("dataset") != DATASET
        or manifest.get("dataset_size") != DATASET_SIZE
    ):
        raise ValueError(f"{path}: expected {DATASET} with dataset_size {DATASET_SIZE}")
    if (
        not isinstance(manifest.get("dataset_revision"), str)
        or not manifest["dataset_revision"]
    ):
        raise ValueError(f"{path}: dataset_revision must be a non-empty string")
    if not isinstance(tasks, list) or any(
        not isinstance(t, str) or not t for t in tasks
    ):
        raise ValueError(f"{path}: tasks must be a list of non-empty strings")
    if len(set(tasks)) != len(tasks) or len(tasks) > DATASET_SIZE:
        raise ValueError(
            f"{path}: tasks must be unique and no more than {DATASET_SIZE}"
        )
    if not isinstance(excluded, dict) or any(
        not isinstance(k, str) or not k or not isinstance(v, str) or not v
        for k, v in excluded.items()
    ):
        raise ValueError(f"{path}: excluded must map task IDs to reasons")
    assert len(tasks) == len(set(tasks))
    assert all(isinstance(reason, str) for reason in excluded.values())
    return manifest


def validate_row(row, path, line, tasks):
    context = f"{path}:{line}"
    if (
        not isinstance(row, dict)
        or not isinstance(row.get("task"), str)
        or row["task"] not in tasks
    ):
        raise ValueError(f"{context}: unknown or missing task")
    if type(row.get("passed")) is not bool and row.get("passed") is not None:
        raise ValueError(f"{context}: passed must be boolean or null")
    if "passed" not in row or row.get("error_class") not in (
        None,
        "agent",
        "harness",
        "infra",
    ):
        raise ValueError(f"{context}: missing passed or invalid error_class")
    if "error_class" not in row:
        raise ValueError(f"{context}: missing error_class")
    for key in ("seconds", "reward", "cost"):
        value = row.get(key)
        if key not in row or (value is None and key == "seconds"):
            raise ValueError(f"{context}: missing {key}")
        if value is not None and (
            type(value) not in (int, float) or not math.isfinite(value)
        ):
            raise ValueError(f"{context}: {key} must be a finite number or null")
        if key in ("seconds", "cost") and value is not None and value < 0:
            raise ValueError(f"{context}: {key} cannot be negative")
    tokens = row.get("tokens")
    if "tokens" not in row or (
        tokens is not None and (type(tokens) is not int or tokens < 0)
    ):
        raise ValueError(f"{context}: tokens must be a non-negative integer or null")
    assert row["task"] in tasks
    assert row["seconds"] >= 0


def load_results(run_dir, arm, tasks):
    path = run_dir / arm / "results.jsonl"
    if not path.exists():
        return {}
    rows = {}
    for line_number, line in enumerate(path.read_text().splitlines(), 1):
        if not line.strip():
            continue
        row = json.loads(line)
        validate_row(row, path, line_number, tasks)
        task = row["task"]
        if task in rows:
            raise ValueError(f"{path}:{line_number}: duplicate task {task!r}")
        rows[task] = row
    assert len(rows) <= len(tasks)
    assert rows.keys() <= tasks
    return rows


def outcome(row):
    if row is None:
        return "missing"
    if row["error_class"] in ("harness", "infra"):
        return row["error_class"]
    if row["passed"] is None:
        return "incomplete"
    return "pass" if row["passed"] else "fail"


def sign_test(left_wins, right_wins):
    assert left_wins >= 0 and right_wins >= 0
    n = left_wins + right_wins
    if not n:
        return 1.0
    p = min(
        1.0,
        2 * sum(math.comb(n, k) for k in range(min(left_wins, right_wins) + 1)) / 2**n,
    )
    assert 0 <= p <= 1
    return p


def pair_summary(tasks, rows, excluded, left, right):
    left_wins = right_wins = ties = 0
    for task in tasks:
        if task in excluded:
            continue
        a = outcome(rows[left].get(task))
        b = outcome(rows[right].get(task))
        if a not in ("pass", "fail") or b not in ("pass", "fail"):
            continue
        if a == b:
            ties += 1
        elif a == "pass":
            left_wins += 1
        else:
            right_wins += 1
    assert left_wins + right_wins + ties <= len(tasks)
    assert left != right
    return left_wins, right_wins, ties, sign_test(left_wins, right_wins)


def render_report(manifest, rows):
    tasks = manifest["tasks"]
    infra = {
        task
        for arm in ARMS
        for task, row in rows[arm].items()
        if row["error_class"] == "infra"
    }
    excluded = set(manifest["excluded"]) | infra
    lines = [
        f"Dataset: {manifest['dataset']} (revision {manifest['dataset_revision']})",
        f"{len(tasks)} of {DATASET_SIZE} tasks, {len(manifest['excluded'])} excluded: "
        + (", ".join(sorted(manifest["excluded"])) or "none"),
        "Scores cover completed grades. Missing rows are pending.",
        "Infra in any arm excludes that task globally. Medians use scored, non-excluded rows.",
        "",
        "Arm | Passes / scored | Median seconds",
        "--- | --- | ---",
    ]
    for arm in ARMS:
        scored = [
            rows[arm][t]
            for t in tasks
            if t not in excluded and outcome(rows[arm].get(t)) in ("pass", "fail")
        ]
        median = (
            f"{statistics.median(row['seconds'] for row in scored):g}"
            if scored
            else "n/a"
        )
        lines.append(
            f"{arm} | {sum(row['passed'] is True for row in scored)} / {len(scored)} | {median}"
        )
    lines += [
        "",
        "Task | native | aether | archon | exclusion",
        "--- | --- | --- | --- | ---",
    ]
    for task in tasks:
        states = [outcome(rows[arm].get(task)) for arm in ARMS]
        reason = manifest["excluded"].get(task, "")
        if task in infra:
            reason = f"{reason}, infra" if reason else "infra"
        lines.append(" | ".join((task, *states, reason or "-")))
    lines += ["", "Exact two-sided sign tests (ties omitted from p-value):"]
    for left, right in itertools.combinations(ARMS, 2):
        a, b, ties, p = pair_summary(tasks, rows, excluded, left, right)
        lines.append(f"{left} vs {right}: {a}–{b} wins, {ties} ties, p={p:.6g}")
    lines += ["", "Infra tasks: " + (", ".join(sorted(infra)) or "none")]
    assert infra <= excluded
    assert len(rows) == len(ARMS)
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run_dir", type=Path)
    args = parser.parse_args()
    try:
        manifest = load_manifest(args.run_dir)
        tasks = set(manifest["tasks"])
        rows = {arm: load_results(args.run_dir, arm, tasks) for arm in ARMS}
        print(render_report(manifest, rows))
    except (OSError, ValueError, TypeError) as exc:
        parser.exit(2, f"error: {exc}\n")


if __name__ == "__main__":
    main()
