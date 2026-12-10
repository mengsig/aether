#!/usr/bin/env python3
"""Re-grade saved release-bench trials with a corrected set's hidden checks; no agent runs again.

A corrected set (such as v3.1) holds the same tasks as the set its trials ran on: every file, prompt and
commit a solver saw is identical, only the hidden checks and reference solutions differ. Each row's final
workspace is graded again: the copy its trial left under the run's work root (trial_dir/result.json names
it), or, when that is gone or with --from-diff, the task's starter with the trial's evidence/diff.patch
applied (__pycache__ excluded; a truncated diff cannot be rebuilt). A row keeps its arm, task, repeat,
cost and harness outcome (memory, spend and hang stops included); only its grade is new, and
`regraded_from` names the set it ran on. A row that cannot be graded again becomes an infra error.

Usage:
  python3 evals/release_bench_regrade.py RESULTS.jsonl --set v3.1 --output OUT.jsonl [--from-diff]
"""
import argparse
import json
import os
import re
import resource
import shutil
import subprocess
import sys
import tempfile
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from release_bench_grade import grade
from release_bench_tasks import load_set, materialize

REPO_ROOT = Path(__file__).resolve().parent.parent
SET_ROOT = REPO_ROOT / "bench" / "release-set"
# Everything a solver sees; a re-grade is only fair when the two sets agree on all of it.
SOLVER_FIELDS = ("prompt", "files", "history", "tags", "meta")
TRUNCATED = re.compile(r"\n\[\.\.\. \d+ bytes truncated\]\n?$")
GRADE_FIELDS = ("passed", "checks_passed", "checks_total", "grade_error")
GRADE_MEMORY_BYTES = 4 * 1024 ** 3


class RegradeError(RuntimeError):
    """A row whose final workspace cannot be recovered."""


def resolve_set(value):
    """A bundled set name (v3.1) or a set directory."""
    path = Path(value)
    bundled = SET_ROOT / value
    return bundled if value == path.name and (bundled / "manifest.json").is_file() else path


def set_version(manifest, directory):
    return manifest.get("version") or Path(directory).name


def bundled_set_of(sha256):
    """The bundled set directory whose digest is `sha256`."""
    for manifest_path in sorted(SET_ROOT.glob("*/manifest.json")):
        if json.loads(manifest_path.read_text())["set_sha256"] == sha256:
            return manifest_path.parent
    raise SystemExit(f"no bundled set has the digest {sha256}; name the trials' set with --from-set")


def run_set_of(rows):
    """The one set every row's run was configured with, read from each run's config.json."""
    digests = set()
    for run_dir in {Path(row["trial_dir"]).parent.parent for row in rows}:
        config = run_dir / "config.json"
        if not config.is_file():
            raise SystemExit(f"{config} is missing; name the trials' set with --from-set")
        digests.add(json.loads(config.read_text())["set"]["sha256"])
    if len(digests) != 1:
        raise SystemExit(f"the rows ran on {len(digests)} different sets; re-grade them one set at a time")
    return bundled_set_of(digests.pop())


def same_tasks(source, target):
    """Raise unless every source task is in the target with identical solver-visible fields."""
    assert source and target, "both sets hold tasks"
    for task_id, spec in source.items():
        if task_id not in target:
            raise SystemExit(f"{task_id} is not in the target set")
        changed = [field for field in SOLVER_FIELDS if spec[field] != target[task_id][field]]
        if changed:
            raise SystemExit(f"{task_id}: the sets differ in {changed}, so its trials solved another task")


def _git(workspace, *args, stdin=None):
    done = subprocess.run(["git", "-C", str(workspace), *args], input=stdin, capture_output=True, text=True,
                          check=False, timeout=60)
    if done.returncode:
        raise RegradeError(f"git {args[0]} failed: {done.stderr.strip()[:300]}")
    return done.stdout


def rebuild_from_diff(trial_dir, spec, workspace):
    """The task's first commit in `workspace` with the trial's saved diff applied, bytecode left out."""
    patch_path = Path(trial_dir, "evidence", "diff.patch")
    if not patch_path.is_file():
        raise RegradeError(f"no workspace and no {patch_path}")
    patch = patch_path.read_text(encoding="utf-8")
    if TRUNCATED.search(patch):
        raise RegradeError("the saved diff was truncated, so the workspace cannot be rebuilt")
    materialize(spec, workspace)
    # The evidence diff runs from the first commit, so later history commits are part of it.
    first = _git(workspace, "rev-list", "--max-parents=0", "HEAD").split()
    assert len(first) == 1, "a materialized task has one root commit"
    _git(workspace, "reset", "-q", "--hard", first[0])
    if patch.strip():
        _git(workspace, "apply", "--whitespace=nowarn", "--exclude=*__pycache__*", "-", stdin=patch)
    assert (workspace / ".git").is_dir(), "the rebuilt workspace is the task's repository"
    return workspace


def final_workspace(row, spec, scratch, from_diff):
    """(a private copy of the trial's final workspace, how it was recovered)."""
    target = Path(scratch, "workspace")
    assert not target.exists(), "each row gets a fresh scratch directory"
    result_path = Path(row["trial_dir"], "result.json")
    saved = json.loads(result_path.read_text()).get("workspace") if result_path.is_file() else None
    if saved and Path(saved).is_dir() and not from_diff:
        # A copy keeps the saved evidence untouched; stale bytecode is left behind like in a rebuild.
        shutil.copytree(saved, target, symlinks=True, ignore=shutil.ignore_patterns("__pycache__", ".git"))
        return target, "workspace"
    return rebuild_from_diff(row["trial_dir"], spec, target), "diff"


def regraded(row, grade_result, source_version, target_version, how):
    """The row with its grade from the target set; the harness's own outcome is kept as recorded."""
    assert grade_result["total"] > 0, "a grade covers at least one check"
    error, failure = row.get("infra_error"), row.get("harness_failure")
    if error is None and failure is None and grade_result["error"]:
        if grade_result["error"].startswith("regrade:"):
            error = grade_result["error"]
        elif row.get("harness_cleanup"):
            error = f"cleanup prevented grading ({grade_result['error'][:200]}): {row['harness_cleanup']}"
    passed = error is None and failure is None and grade_result["passed"] == grade_result["total"]
    new = {**row, "passed": passed, "checks_passed": grade_result["passed"], "checks_total": grade_result["total"],
           "fraction": grade_result["passed"] / grade_result["total"], "grade_error": grade_result["error"],
           "infra_error": error, "failed_checks": grade_result["failed"], "set": target_version,
           "regraded_from": source_version, "regrade_source": how,
           "before": {field: row.get(field) for field in GRADE_FIELDS}}
    assert (new["arm"], new["task"], new["repeat"]) == (row["arm"], row["task"], row["repeat"]), "same trial"
    return new


def regrade_row(row, source, target, versions, from_diff):
    """One row graded by the target set's checks, in a scratch directory removed afterwards."""
    if row.get("set", versions[0]) != versions[0]:
        raise SystemExit(f"{row['task']} {row['arm']} r{row['repeat']} ran on {row['set']}, not {versions[0]}")
    spec = target[row["task"]]
    with tempfile.TemporaryDirectory(prefix="regrade-") as scratch:
        try:
            workspace, how = final_workspace(row, source[row["task"]], scratch, from_diff)
        except RegradeError as error:
            ungraded = {"passed": 0, "total": spec["checks"], "failed": ["*"], "error": f"regrade: {error}"}
            return regraded(row, ungraded, *versions, "none")
        result = grade(workspace, spec["hidden"], spec["checks"], Path(scratch, "grade"))
    return regraded(row, result, *versions, how)


def summarize(pairs, changed_tasks):
    """Per-arm counts and per (task, arm) flips; a flip on a task whose checks did not change is unexpected."""
    arms, flips = {}, Counter()
    for before, after in pairs:
        stats = arms.setdefault(before["arm"], Counter())
        stats["rows"] += 1
        if after["infra_error"]:
            stats["infra"] += 1
            continue
        stats["counted"] += 1
        stats["memory_stops"] += (before.get("harness_failure") or "").startswith("memory limit")
        stats["before_pass"] += bool(before["passed"])
        stats["after_pass"] += bool(after["passed"])
        if bool(before["passed"]) != bool(after["passed"]):
            direction = "fail_to_pass" if after["passed"] else "pass_to_fail"
            stats[direction] += 1
            flips[(before["task"], before["arm"], direction)] += 1
    unexpected = sorted({task for task, _, _ in flips if task not in changed_tasks})
    return {"arms": {arm: dict(stats) for arm, stats in sorted(arms.items())},
            "flips": [{"task": task, "arm": arm, "direction": direction, "count": count}
                      for (task, arm, direction), count in sorted(flips.items())],
            "unexpected_flip_tasks": unexpected}


def render(summary, source_version, target_version):
    lines = [f"| arm | rows | counted | {source_version} pass | {target_version} pass | fail->pass | pass->fail "
             "| memory stops | infra |", "|---|---:|---:|---:|---:|---:|---:|---:|---:|"]
    for arm, stats in summary["arms"].items():
        cells = [stats.get(key, 0) for key in ("rows", "counted", "before_pass", "after_pass", "fail_to_pass",
                                               "pass_to_fail", "memory_stops", "infra")]
        lines.append(f"| {arm} | " + " | ".join(str(cell) for cell in cells) + " |")
    lines += ["", "| task | arm | flip | blocks |", "|---|---|---|---:|"]
    lines += [f"| {flip['task']} | {flip['arm']} | {flip['direction']} | {flip['count']} |"
              for flip in summary["flips"]]
    if summary["unexpected_flip_tasks"]:
        lines += ["", f"UNEXPECTED: outcome changed on tasks whose checks did not: {summary['unexpected_flip_tasks']}"]
    return "\n".join(lines)


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("results", type=Path, help="a run's results.jsonl (or a copy of its rows)")
    parser.add_argument("--set", required=True, help="the corrected set: a bundled name such as v3.1, or a directory")
    parser.add_argument("--from-set", help="the set the trials ran on (default: read from each run's config.json)")
    parser.add_argument("--output", type=Path, required=True, help="where the re-graded rows go (JSON lines)")
    parser.add_argument("--summary", type=Path, help="also write the per-arm counts and flips here as JSON")
    parser.add_argument("--from-diff", action="store_true",
                        help="rebuild every workspace from its evidence/diff.patch, even when the saved one exists")
    parser.add_argument("--jobs", type=int, default=4, help="workspaces graded at once")
    parser.add_argument("--grade-memory", type=int, default=GRADE_MEMORY_BYTES,
                        help="address-space limit in bytes for the grader and its checks (default 4 GiB)")
    args = parser.parse_args(argv)
    if args.jobs < 1 or args.grade_memory < 1024 ** 3:
        parser.error("--jobs must be at least 1 and --grade-memory at least 1 GiB")
    if args.output.exists() or args.output.resolve() == args.results.resolve():
        parser.error(f"{args.output} exists; re-graded rows never overwrite a file")
    return args


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    rows = [json.loads(line) for line in args.results.read_text(encoding="utf-8").splitlines() if line.strip()]
    if not rows:
        raise SystemExit(f"{args.results} holds no rows")
    source_dir = resolve_set(args.from_set) if args.from_set else run_set_of(rows)
    source_manifest, source_specs = load_set(source_dir)
    target_manifest, target_specs = load_set(resolve_set(args.set))
    source = {spec["id"]: spec for spec in source_specs}
    target = {spec["id"]: spec for spec in target_specs}
    same_tasks(source, target)
    versions = (set_version(source_manifest, source_dir), set_version(target_manifest, args.set))
    if versions[0] == versions[1]:
        raise SystemExit(f"the trials already ran on {versions[0]}")
    # Agent-written code runs in the checks: lower its priority and cap its memory, inherited by every grader.
    os.nice(10)
    resource.setrlimit(resource.RLIMIT_AS, (args.grade_memory, args.grade_memory))
    with ThreadPoolExecutor(args.jobs) as pool:
        new_rows = list(pool.map(lambda row: regrade_row(row, source, target, versions, args.from_diff), rows))
    args.output.write_text("".join(json.dumps(row, sort_keys=True) + "\n" for row in new_rows), encoding="utf-8")
    changed = {task_id for task_id in source if source[task_id]["hidden"] != target[task_id]["hidden"]}
    summary = summarize(list(zip(rows, new_rows)), changed)
    if args.summary:
        args.summary.write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    sources = Counter(row["regrade_source"] for row in new_rows)
    print(f"{len(new_rows)} rows of {args.results} re-graded {versions[0]} -> {versions[1]} "
          f"(workspaces: {dict(sources)}); written to {args.output}\n")
    print(render(summary, *versions))
    return 1 if summary["unexpected_flip_tasks"] else 0


if __name__ == "__main__":
    raise SystemExit(main())
