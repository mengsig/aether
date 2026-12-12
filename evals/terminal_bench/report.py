"""Report paired Terminal-Bench outcomes from an interrupted or completed run."""

import argparse
import itertools
import json
import math
import statistics
from collections import defaultdict
from pathlib import Path

from . import tb4
from .token_guard import TOKEN_FIELDS
from .treatment import HAIKU, MODELS, TREATMENTS

ARMS = ("native", "aether", "archon")
DATASET = "terminal-bench@2.0"
DATASET_SIZE = 89
SCORED = {"pass", "fail"}
PAPER_ROWS = (
    "",
    "Freehand v1 paper rows (direction-only comparison; different sample, 8-hour task deadlines and methods):",
    "Model | Harness | Pass rate | Notional cost/task | Minutes/task",
    "--- | --- | --- | --- | ---",
    "Opus | native | 54.9% | $4.91 | 43.6",
    "Opus | Freehand | 61.9% | $3.38 | 39.3",
    "Astra | native | 54.6% | $5.88 | 19.0",
    "Astra | Freehand | 57.1% | $3.12 | 18.7",
)


def load_manifest(run_dir):
    path = run_dir / "manifest.json"
    manifest = json.loads(path.read_text())
    if not isinstance(manifest, dict):
        raise TypeError(f"{path}: expected an object")
    tasks = manifest.get("tasks")
    excluded = manifest.get("excluded")
    dataset = manifest.get("dataset")
    size = manifest.get("dataset_size")
    if (dataset, size) not in (
        (DATASET, DATASET_SIZE),
        (tb4.DATASET, tb4.DATASET_SIZE),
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
    if len(set(tasks)) != len(tasks) or len(tasks) > size:
        raise ValueError(
            f"{path}: tasks must be unique and no more than {DATASET_SIZE}"
        )
    if not isinstance(excluded, dict) or any(
        not isinstance(k, str) or not k or not isinstance(v, str) or not v
        for k, v in excluded.items()
    ):
        raise ValueError(f"{path}: excluded must map task IDs to reasons")
    if "model_option" in manifest:
        treatment = TREATMENTS.get(manifest["model_option"])
        if treatment is None or treatment.model != manifest.get("model"):
            raise ValueError(f"{path}: invalid model selection")
    elif manifest.get("model", HAIKU.model) != HAIKU.model:
        raise ValueError(f"{path}: model_option is required for Luna results")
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
    if "tokens" not in row:
        raise ValueError(f"{context}: missing tokens")
    for key in ("tokens", "model_turns", "tool_calls"):
        value = row.get(key)
        if value is not None and (type(value) is not int or value < 0):
            raise ValueError(f"{context}: {key} must be a non-negative integer or null")
    assert row["task"] in tasks
    assert row["seconds"] >= 0


def load_results(run_dir, arm, tasks, model=None):
    path = run_dir / arm / "results.jsonl"
    if not path.exists():
        return {}
    rows = {}
    for line_number, line in enumerate(path.read_text().splitlines(), 1):
        if not line.strip():
            continue
        row = json.loads(line)
        validate_row(row, path, line_number, tasks)
        if model is not None and row.get("model") != model:
            raise ValueError(f"{path}:{line_number}: expected model {model}")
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
    if row["passed"] is None or row["reward"] is None:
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


def pair_summary(paired, states, left, right):
    assert left != right
    assert set(paired) <= states.keys()
    left_wins = right_wins = ties = 0
    for task in paired:
        a, b = states[task][left], states[task][right]
        assert a in SCORED and b in SCORED
        if a == b:
            ties += 1
        elif a == "pass":
            left_wins += 1
        else:
            right_wins += 1
    assert left_wins + right_wins + ties == len(paired)
    return left_wins, right_wins, ties, sign_test(left_wins, right_wins)


def paired_tasks(states, excluded):
    paired = []
    reasons = defaultdict(list)
    for task, reason in sorted(excluded.items()):
        reasons[f"dataset: {reason}"].append(task)
    for task, arms in states.items():
        if task in excluded:
            continue
        unscored = set(arms.values()) - SCORED
        if unscored:
            for reason in unscored:
                reasons[reason].append(task)
        else:
            paired.append(task)
    assert set(paired).isdisjoint(excluded)
    assert all(all(state in SCORED for state in states[t].values()) for t in paired)
    return paired, reasons


def notional_cost(model, breakdown):
    if breakdown is None:
        return None
    if not isinstance(breakdown, dict) or set(breakdown) != set(TOKEN_FIELDS):
        raise ValueError("invalid token breakdown")
    if any(type(value) is not int or value < 0 for value in breakdown.values()):
        raise ValueError("invalid token counter")
    if model is None:
        return None
    rates = (4, 0.2, 5, 20) if model == "claude-opus-5-5" else (10, 1, 10, 50)
    return (
        sum(
            breakdown[key] * rate for key, rate in zip(TOKEN_FIELDS, rates, strict=True)
        )
        / 1_000_000
    )


def token_lines(tasks, arms, rows, model):
    assert rows.keys() == set(arms)
    assert model is None or MODELS[model].effort == "high"
    columns = (
        "Task | Arm | Uncached input | Cache read | Cache write | Output | "
        "I/O tokens | Cache-inclusive tokens | Model turns | Tool calls"
    )
    if model:
        columns += " | Notional USD"
    lines = [
        "",
        "Per-task usage" + (" and paper notional cost (USD)" if model else ""),
        columns,
        " | ".join("---" for _ in columns.split(" | ")),
    ]
    for task in tasks:
        for arm in arms:
            row = rows[arm].get(task, {})
            usage = row.get("token_breakdown")
            cost = notional_cost(model, usage)
            counts = (
                [None] * 6
                if usage is None
                else [
                    *(usage[key] for key in TOKEN_FIELDS),
                    usage["input"] + usage["output"],
                    sum(usage.values()),
                ]
            )
            counts += [row.get("model_turns"), row.get("tool_calls")]
            cells = [
                task,
                arm,
                *(str(count) if count is not None else "n/a" for count in counts),
            ]
            if model:
                cells.append(f"{cost:.4f}" if cost is not None else "n/a")
            lines.append(" | ".join(cells))
    assert len(lines) == 4 + len(tasks) * len(arms)
    return lines


def render_report(manifest, rows):
    tasks = manifest["tasks"]
    excluded = manifest["excluded"]
    arms = tuple(manifest.get("arms", ARMS))
    frontier = manifest["dataset"] == tb4.DATASET
    model = manifest["model"] if frontier else manifest.get("model", HAIKU.model)
    assert rows.keys() == set(arms)
    states = {t: {arm: outcome(rows[arm].get(t)) for arm in arms} for t in tasks}
    paired, reasons = paired_tasks(states, excluded)
    lines = [
        f"Dataset: {manifest['dataset']} (revision {manifest['dataset_revision']})",
        f"Model: {model}",
        f"{len(tasks)} of {manifest['dataset_size']} tasks selected, {len(paired)} scored in every arm.",
        "Elapsed time covers trial admission through verification and cleanup.",
        "",
        "Arm | Passes / scored | Median minutes | Time cap hits | Token cap hits"
        if frontier
        else "Arm | Passes / scored | Median seconds",
        "--- | --- | --- | --- | ---" if frontier else "--- | --- | ---",
    ]
    for arm in arms:
        scored = [rows[arm][t] for t in paired]
        median = (
            f"{statistics.median(row['seconds'] for row in scored) / (60 if frontier else 1):g}"
            if scored
            else "n/a"
        )
        line = f"{arm} | {sum(row['passed'] is True for row in scored)} / {len(scored)} | {median}"
        if frontier:
            caps = (
                sum(bool(row.get(key)) for row in rows[arm].values())
                for key in ("timed_out", "token_cap_hit")
            )
            line += "".join(f" | {hits}" for hits in caps)
        lines.append(line)
    lines += [
        "",
        " | ".join(("Task", *arms, "exclusion")),
        " | ".join("---" for _ in range(len(arms) + 2)),
    ]
    for task, task_arms in states.items():
        reason = excluded.get(task) or ", ".join(
            sorted(set(task_arms.values()) - SCORED)
        )
        lines.append(" | ".join((task, *task_arms.values(), reason or "-")))
    lines += ["", "Exact two-sided sign tests (ties omitted from p-value):"]
    for left, right in itertools.combinations(arms, 2):
        a, b, ties, p = pair_summary(paired, states, left, right)
        lines.append(f"{left} vs {right}: {a}–{b} wins, {ties} ties, p={p:.6g}")
    lines += ["", "Excluded from the paired set by reason"]
    lines.extend(
        f"- {reason}: {', '.join(ids)}" for reason, ids in sorted(reasons.items())
    )
    if not reasons:
        lines.append("- none")
    lines.extend(token_lines(tasks, arms, rows, model if frontier else None))
    if frontier:
        lines.extend(PAPER_ROWS)
    assert len(paired) <= len(tasks)
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run_dir", type=Path)
    args = parser.parse_args()
    try:
        manifest = load_manifest(args.run_dir)
        tasks = set(manifest["tasks"])
        model = manifest["model"] if "model_option" in manifest else None
        rows = {
            arm: load_results(args.run_dir, arm, tasks, model)
            for arm in manifest.get("arms", ARMS)
        }
        print(render_report(manifest, rows))
    except (OSError, ValueError, TypeError) as exc:
        parser.exit(2, f"error: {exc}\n")


if __name__ == "__main__":
    main()
