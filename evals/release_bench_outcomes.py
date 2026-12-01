"""Archon parity, Aether's native parity and the failure digest of a release-bench run.

Parity holds Archon to the operator's standing rule: on every model tier, the
Archon candidate (`archon-new`) passes at least as often as the plain Aether
candidate (`new`) on the same (task, repeat) cells.

The failure digest says, per arm, why its trials did not pass, by category
only. It names no task, family, prompt or check, so it can be handed to the
people fixing Aether or Archon without showing them the set. Beside the
categories it counts counted trials whose teardown failed after grading: a
flag on the harness, never a change to the trial's verdict.
"""
import re
from collections import Counter

from release_bench_stats import compare, paired_cells

REVIEW_CAP = re.compile(r"review round cap", re.IGNORECASE)
# An Archon stage that hands the work back (ESCALATE:) or names a missing prerequisite (BLOCKED:).
HANDED_BACK = re.compile(r"\b(ESCALATE|BLOCKED):")
# The harness_failure prefixes of a trial a guard stopped; "spend guard" names the spend guard in older records.
SPEND_GUARD = "runaway spend guard"
HANG_GUARD = "hang guard"
LEGACY_SPEND_GUARD = "spend guard"
DIGEST_CATEGORIES = (
    "excluded: infrastructure or provider outage",
    "runaway spend guard",
    "hang guard",
    "review rounds exhausted",
    "escalated or blocked",
    "harness error (crash, no model output, telemetry)",
    "run ended in error, its workspace graded",
    "result not gradable",
    "wrong result: no hidden check passes",
    "wrong result: under half the hidden checks pass",
    "wrong result: half or more of the hidden checks pass",
    "memory limit reached",
)


def parity(records, model):
    """{"status": MET, MISSED or UNKNOWN, rates and the tasks `new` passed more often than `archon-new`}.

    Compared on the (task, repeat) cells both arms counted, so an outage on one arm is no loss."""
    new_arm, archon_arm = f"{model}/new", f"{model}/archon-new"
    cells = paired_cells(records, new_arm, archon_arm)
    pairs = [pair for task_cells in cells.values() for pair in task_cells]
    result = {"model": model, "pairs": len(pairs), "new": None, "archon_new": None, "behind": []}
    if not pairs:
        return {**result, "status": "UNKNOWN"}
    result["new"] = sum(new["passed"] for new, _ in pairs) / len(pairs)
    result["archon_new"] = sum(archon["passed"] for _, archon in pairs) / len(pairs)
    result["behind"] = sorted(task for task, task_cells in cells.items()
                              if sum(new["passed"] for new, _ in task_cells)
                              > sum(archon["passed"] for _, archon in task_cells))
    met = result["archon_new"] >= result["new"]
    assert met or result["behind"], "a parity miss is carried by at least one task"
    return {**result, "status": "MET" if met else "MISSED"}


def parity_line(result):
    """One line per tier: PARITY MET, PARITY MISSED with the tasks, or why it is unknown."""
    model = result["model"]
    if result["status"] == "UNKNOWN":
        return f"- **{model}: PARITY UNKNOWN**: no (task, repeat) cell was counted on both new and archon-new"
    rates = (f"archon-new {result['archon_new']:.0%} vs new {result['new']:.0%} "
             f"over {result['pairs']} paired trials")
    if result["status"] == "MET":
        return f"- **{model}: PARITY MET**: {rates}"
    return f"- **{model}: PARITY MISSED**: {rates}; new passed more often on: {', '.join(result['behind'])}"


# "Aether >= native within noise", the operator's release rule: non-inferiority, so too little evidence fails.
PARITY_CONFIDENCE = 0.95
PARITY_MARGIN = 0.10
# Minimum paired trials per tier; docs/release-bench.md derives it (an equal Aether then passes ~77% of the time).
PARITY_MIN_TRIALS = 200


def native_parity(records, model, seed=0, planned_trials=None):
    """Aether against the plain CLI on one tier.

    An unfinished plan is INCONCLUSIVE. A finished plan needs at least PARITY_MIN_TRIALS
    paired trials and a one-sided lower bound of new - native above -PARITY_MARGIN."""
    comparison = compare(records, f"{model}/native", f"{model}/new", 2 * PARITY_CONFIDENCE - 1, seed)
    trials, reasons = comparison["pairs"], []
    if planned_trials is not None:
        assert 0 <= trials <= planned_trials and planned_trials > 0, "pairs fit the planned matrix"
        if trials < planned_trials:
            return {"model": model, "status": "INCONCLUSIVE", "comparison": comparison,
                    "reasons": [f"{trials} of {planned_trials} planned trials paired"]}
    if trials < PARITY_MIN_TRIALS:
        reasons.append(f"{trials} paired trials, needs at least {PARITY_MIN_TRIALS}")
    if comparison["pass"] is None:
        reasons.append("no task was counted on both native and new")
    else:
        point, low, _ = comparison["pass"]
        assert low <= point, "the lower bound is at or below the point estimate"
        if low <= -PARITY_MARGIN:
            reasons.append(f"the lower bound is not above -{PARITY_MARGIN:.0%}")
    assert reasons or trials >= PARITY_MIN_TRIALS, "a PASS rests on enough trials"
    return {"model": model, "status": "FAIL" if reasons else "PASS", "reasons": reasons, "comparison": comparison}


def native_parity_line(result):
    """The tier's "Aether >= native within noise" line: point difference, lower bound and trial count."""
    assert (result["status"] == "PASS") != bool(result["reasons"]), "nonpassing results say why"
    model, comparison = result["model"], result["comparison"]
    line = f"- **{model}: Aether >= native within noise: {result['status']}**"
    if comparison["pass"] is not None:
        point, low, _ = comparison["pass"]
        line += (f": new - native {point:+.1%}, one-sided {PARITY_CONFIDENCE:.0%} lower bound {low:+.1%} (must be "
                 f"above -{PARITY_MARGIN:.0%}), {comparison['pairs']} paired trials over {comparison['tasks']} tasks; "
                 f"McNemar native-only {comparison['old_only']} / new-only {comparison['new_only']}, "
                 f"p = {comparison['mcnemar_p']:.3f}")
    return line + (f". {result['status'].capitalize()}: {'; '.join(result['reasons'])}" if result["reasons"] else "")


def parity_shortfall(arm_keys, tasks, repeats):
    """Why the planned matrix cannot pass the native rule, per tier with both arms; [] when it can."""
    assert tasks > 0 and repeats > 0, "a matrix has tasks and repeats"
    planned = tasks * repeats
    tiers = sorted(model for model in {key.split("/")[0] for key in arm_keys}
                   if {f"{model}/native", f"{model}/new"} <= set(arm_keys))
    if planned >= PARITY_MIN_TRIALS:
        return []
    return [f"{model}: {planned} trials per arm planned; 'Aether >= native' needs {PARITY_MIN_TRIALS} paired "
            f"trials and will FAIL (use --repeats {-(-PARITY_MIN_TRIALS // tasks)})" for model in tiers]


def failure_category(item):
    """The digest category of a trial that did not pass, or None for a pass."""
    if item["infra_error"]:
        return DIGEST_CATEGORIES[0]
    if item["passed"]:
        return None
    failure = item.get("harness_failure") or ""
    if failure.startswith((SPEND_GUARD, LEGACY_SPEND_GUARD)):
        return DIGEST_CATEGORIES[1]
    if failure.startswith("memory limit"):
        return DIGEST_CATEGORIES[11]
    if failure.startswith(HANG_GUARD) or item.get("workflow") == "timeout":
        return DIGEST_CATEGORIES[2]
    error = item.get("workflow_error") or ""
    if REVIEW_CAP.search(error):
        return DIGEST_CATEGORIES[3]
    if HANDED_BACK.search(error):
        return DIGEST_CATEGORIES[4]
    if failure:
        return DIGEST_CATEGORIES[5]
    if item.get("workflow") == "failed":
        return DIGEST_CATEGORIES[6]
    if item.get("grade_error"):
        return DIGEST_CATEGORIES[7]
    return _wrong_result(item)


def _wrong_result(item):
    total, passed = item["checks_total"], item["checks_passed"]
    assert total > 0 and 0 <= passed <= total, "a graded trial has checks"
    if passed == 0:
        return DIGEST_CATEGORIES[8]
    return DIGEST_CATEGORIES[9] if passed * 2 < total else DIGEST_CATEGORIES[10]


def failure_digest(records, arms):
    """{arm: {"trials", "passed", "categories": Counter}} for every planned arm, records or not."""
    digest = {arm: {"trials": 0, "passed": 0, "cleanup_flags": 0, "categories": Counter()} for arm in arms}
    for item in records:
        row = digest[item["arm"]]
        row["trials"] += 1
        if item.get("harness_cleanup") and not item["infra_error"]:
            row["cleanup_flags"] += 1
        category = failure_category(item)
        if category is None:
            row["passed"] += 1
        else:
            row["categories"][category] += 1
    assert all(row["passed"] + sum(row["categories"].values()) == row["trials"] for row in digest.values()), \
        "every trial is a pass or in exactly one category"
    return digest


def guard_trips(records, arms):
    """{arm: {"spend": trips, "hang": trips}}: trials the runaway spend guard or the hang guard stopped."""
    trips = {arm: {"spend": 0, "hang": 0} for arm in arms}
    for item in records:
        failure = item.get("harness_failure") or ""
        if failure.startswith((SPEND_GUARD, LEGACY_SPEND_GUARD)):
            trips[item["arm"]]["spend"] += 1
        elif failure.startswith(HANG_GUARD):
            trips[item["arm"]]["hang"] += 1
    assert all(row["spend"] + row["hang"] <= sum(item["arm"] == arm for item in records)
               for arm, row in trips.items()), "a trial trips at most one guard"
    return trips


def guard_lines(trips, guards):
    """The guard trips as Markdown, one row per arm, under the guards' values (`guards`, one line of text)."""
    assert all("/" in arm for arm in trips), "guard rows are arm keys"
    lines = [guards, "", "| Arm | Runaway spend guard stops | Hang guard stops |", "|---|---:|---:|"]
    lines += [f"| {arm} | {row['spend']} | {row['hang']} |" for arm, row in sorted(trips.items())]
    return lines


def digest_lines(digest):
    """The digest as Markdown: arm, trials, passes and a count per category. No task content."""
    lines = ["| Arm | Trials | Passed | Teardown failed after grading | Why the others did not pass |",
             "|---|---:|---:|---:|---|"]
    for arm, row in sorted(digest.items()):
        reasons = "; ".join(f"{category} {row['categories'][category]}" for category in DIGEST_CATEGORIES
                            if row["categories"][category]) or "–"
        lines.append(f"| {arm} | {row['trials']} | {row['passed']} | {row['cleanup_flags']} | {reasons} |")
    return lines


def digest_document(digest, provenance):
    """A stand-alone digest for the people fixing a harness: categories per arm, nothing about the tasks."""
    assert all("/" in arm for arm in digest), "digest rows are arm keys"
    return "\n".join(["# Release bench failure digest", "",
                      "Counts per arm of why trials did not pass. It names no task, prompt or check.", "",
                      *provenance, "", *digest_lines(digest), ""])

