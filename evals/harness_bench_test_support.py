"""Shared offline benchmark-test fixtures."""
import json
import os
import shutil
import tempfile
from pathlib import Path
from unittest.mock import patch

import harness_bench as hb
from bench_suite import SUITE_ENV

TEST_SCRATCH = Path(hb.REPO_ROOT) / "target/hb-tests"
TEST_SCRATCH.mkdir(parents=True, exist_ok=True)


def node(agent_id, state, children=(), model=None, effort=None, role="coder"):
    return {"agent": {"id": agent_id, "role": role, "model": model or {"provider": "claude-code", "model": "sonnet"},
                       "config": {"effort": effort}, "status": ({"state": state, "condition": {"on": "inbox"}} if state == "waiting" else {"state": state})},
            "children": list(children)}


# ----- neutral benchmark suite: a stand-in for the external suite, with no real task content -----

_WIDGET_SOURCE = "def double(value):\n    return value + value if value > 0 else value\n"
_WIDGET_FIXED = "def double(value):\n    return value + value\n"
_HIDDEN_TESTS = '''import unittest
from widgetlib import double


class HiddenTests(unittest.TestCase):
    def test_positive(self):
        self.assertEqual(double(2), 4)

    def test_zero(self):
        self.assertEqual(double(0), 0)

    def test_negative(self):
        self.assertEqual(double(-3), -6)
'''
_VISIBLE_TESTS = '''import unittest
from widgetlib import double


class VisibleTests(unittest.TestCase):
    def test_positive(self):
        self.assertEqual(double(2), 4)
'''
NEUTRAL_CASE = "widget"
NEUTRAL_CASES = (NEUTRAL_CASE, "gadget")
NEUTRAL_PACKAGE = "widgetlib"
NEUTRAL_HIDDEN_COUNT = 3
NEUTRAL_OBJECTIVE = "Repair the widgetlib package so it satisfies CONTRACT.md; keep the visible tests passing."


def write_neutral_suite(root, widget_source=_WIDGET_SOURCE):
    """Create a minimal suite under root: a catalog and, per case, a buggy starter, hidden tests and a reference."""
    evals = Path(root) / "evals"
    for case_id in NEUTRAL_CASES:
        case = evals / "fixtures" / "harness_bench" / case_id
        for relative, text in {
            "starter/CONTRACT.md": "double(value) returns twice value.\n",
            f"starter/{NEUTRAL_PACKAGE}/__init__.py": widget_source,
            "starter/tests/test_visible.py": _VISIBLE_TESTS,
            "hidden_tests/test_hidden.py": _HIDDEN_TESTS,
            f"reference/{NEUTRAL_PACKAGE}/__init__.py": _WIDGET_FIXED,
        }.items():
            (case / relative).parent.mkdir(parents=True, exist_ok=True)
            (case / relative).write_text(text, encoding="utf-8")
    spec = {"package": NEUTRAL_PACKAGE, "hidden_test_count": NEUTRAL_HIDDEN_COUNT, "objective": NEUTRAL_OBJECTIVE}
    (evals / "harness_bench_catalog.json").write_text(json.dumps({case_id: spec for case_id in NEUTRAL_CASES}),
                                                      encoding="utf-8")
    return Path(root)


def use_neutral_suite(test_case):
    """Point AETHER_BENCH_SUITE_DIR at a fresh neutral suite for one test; returns the suite root."""
    root = Path(tempfile.mkdtemp(dir=TEST_SCRATCH, prefix="neutral-suite-"))
    test_case.addCleanup(shutil.rmtree, root, ignore_errors=True)
    write_neutral_suite(root)
    patcher = patch.dict(os.environ, {SUITE_ENV: str(root)})
    patcher.start()
    test_case.addCleanup(patcher.stop)
    return root


def neutral_reference_package(suite_root):
    return Path(suite_root) / "evals/fixtures/harness_bench" / NEUTRAL_CASE / "reference" / NEUTRAL_PACKAGE


# ----- neutral comparison manifests -----

_USAGE_FIELDS = ("uncached_input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens")
_COST_FIELD = "api_equivalent_cost_usd"


def usage_report(tokens, cost, cost_basis="billed"):
    """A complete usage report; cost None is an unpriced figure."""
    usage = dict(zip(_USAGE_FIELDS, tokens))
    usage.update(total_tokens=sum(tokens), **{_COST_FIELD: cost})
    coverage = {field: {"reported": 1, "terminal": 1, "units": 1, "complete": True}
                for field in (*_USAGE_FIELDS, "total_tokens")}
    priced = cost is not None
    coverage[_COST_FIELD] = {"reported": int(priced), "terminal": int(priced), "units": 1,
                             "billed": int(priced and cost_basis == "billed"),
                             "estimated": int(priced and cost_basis == "estimated"),
                             "unpriced": int(not priced), "complete": priced}
    return {"usage": usage, "coverage": coverage}


def _trial(short_id, condition, case, run, seconds, grade, report, *, model, kind, metadata, **extra):
    status = "failed" if grade is None or grade["passed"] < grade["total"] else "completed"
    trial = {"short_id": short_id, "condition": condition, "case": case, "run": run,
             "trial_dir": f"target/hb/{short_id}", "workflow_status": "completed", "solve_seconds": seconds,
             "requested_treatment": {"kind": kind, "model": model, "effort": "low"},
             "resolved_metadata": metadata, "success": status == "completed", "status": status}
    if grade is not None:
        trial["grade"] = {**grade, "errors": []}
    if report is not None:
        trial["usage_report"] = report
    trial.update(extra)
    return trial


def _native_meta(model, effort=None, session="s", source="native system.init"):
    return [{"source": source, "model": model, "effort": effort, "session_id": session}]


def _aether_meta(model, session="s", with_rollout=False):
    meta = [{"source": "aether engine.session", "agent_id": "a", "session_id": session, "model": model,
             "effort": None}]
    if with_rollout:
        meta.append({"source": "native rollout turn_context", "session_id": session, "model": model,
                     "effort": "low", "agent_id": "a"})
    return meta


def _grade(passed, total):
    return {"passed": passed, "total": total}


def neutral_haiku_manifest():
    """Two cases, native beside Aether; the Aether side has a reconciled receipt and one timed-out trial."""
    native, aether = "claude-haiku-5-5", "claude-code/claude-haiku-5-5"
    reconciled = usage_report((90, 900, 4000, 100), 0.04)
    reconciliation = usage_report((120, 1100, 5500, 250), 0.06)
    trials = [
        _trial("h1", "native-haiku-low", "beta", 1, 200.0, _grade(72, 80), usage_report((100, 1000, 5000, 200), 0.05),
               model=native, kind="native-claude", metadata=_native_meta(native)),
        _trial("h2", "aether-single-haiku-low", "beta", 1, 230.0, _grade(76, 80), reconciled, model=aether,
               kind="aether-single", metadata=_aether_meta(native),
               claude_reconciliation={"full_process_usage": reconciliation["usage"],
                                      "coverage": reconciliation["coverage"]}),
        _trial("h3", "native-haiku-low", "alpha", 1, 300.0, _grade(60, 100), usage_report((200, 2000, 7000, 300), 0.07),
               model=native, kind="native-claude", metadata=_native_meta(native)),
        _trial("h4", "aether-single-haiku-low", "alpha", 1, 310.0, _grade(50, 100), None, model=aether,
               kind="aether-single", metadata=_aether_meta(native), usage_error="no terminal usage was recorded"),
    ]
    trials[3]["workflow_status"] = "timeout"
    return {"note": "Synthetic manifest for report tests.", "pilot": False, "jobs": 4, "seed": 3, "runs": 1,
            "trials": trials}


def neutral_luna_manifest():
    """Native beside Aether with an unpriced Aether cell, an ungraded native run, a blocked trial and an unmatched cell."""
    luna, aether = "gpt-6-luna", "codex/gpt-6-luna"
    native_meta = [{"source": "native rollout turn_context", "session_id": "t", "model": luna, "effort": "low"}]
    ungraded = _trial("l3", "native-luna-low", "gamma", 2, 61.0, None, usage_report((1200, 700, 9100, 0), 0.01, "estimated"),
                      model=luna, kind="native-claude", metadata=native_meta, grade_error="grade() raised ValueError")
    blocked = _trial("l4", "aether-single-luna-low", "gamma", 2, 5.0, _grade(3, 22), usage_report((50, 10, 0, 0), None),
                     model=aether, kind="aether-single", metadata=_aether_meta(luna, "t", True))
    blocked["status"] = "blocked"
    trials = [
        _trial("l1", "native-luna-low", "gamma", 1, 60.0, _grade(22, 22), usage_report((1000, 500, 9000, 0), 0.01, "estimated"),
               model=luna, kind="native-claude", metadata=native_meta),
        _trial("l2", "aether-single-luna-low", "gamma", 1, 66.0, _grade(22, 22), usage_report((1100, 550, 9500, 0), None),
               model=aether, kind="aether-single", metadata=_aether_meta(luna, "t", True)),
        ungraded, blocked,
        _trial("l5", "native-claude", "gamma", 1, 90.0, _grade(22, 22), usage_report((10, 10, 10, 10), 0.5),
               model=None, kind="native-claude", metadata=_native_meta("claude-haiku-5-5")),
    ]
    return {"note": "Synthetic manifest for report tests.", "pilot": False, "jobs": 1, "seed": 3, "runs": 2,
            "trials": trials}


def write_neutral_manifests(test_case):
    """Write both manifests under <scratch>/harness_bench_compare/ and return their paths."""
    root = Path(tempfile.mkdtemp(dir=TEST_SCRATCH, prefix="neutral-compare-"))
    test_case.addCleanup(shutil.rmtree, root, ignore_errors=True)
    directory = root / "harness_bench_compare"
    directory.mkdir()
    paths = []
    for name, manifest in (("haiku-block.json", neutral_haiku_manifest()), ("luna-block.json", neutral_luna_manifest())):
        paths.append(directory / name)
        paths[-1].write_text(json.dumps(manifest), encoding="utf-8")
    return paths


def neutral_price_inventory():
    """`list_models` rows for the two runner models, with one configured row and unconfigured aliases each."""
    cost = {"input_per_mtok": 0.1, "output_per_mtok": 0.5, "cache_read_per_mtok": 0.01, "cache_write_per_mtok": 0.125}

    def row(provider, model, configured, aliases, **extra):
        capabilities = {"context_window": 200000, "max_output_tokens": 64000, "tools": True, "parallel_tools": True,
                        "vision": True, "thinking": "adaptive", "effort": True, "prompt_caching": True,
                        "structured_output": False, "strict_tools": False, "cost": dict(cost), "extensions": {}}
        return {"model": {"provider": provider, "model": model}, "aliases": aliases, "name": model,
                "provider_name": provider, "capabilities": capabilities, "configured": configured,
                "is_default": False, **extra}
    return {"binary_sha256": "0" * 64, "source": "neutral inventory", "models": [
        row("claude-code", "claude-haiku-5-5", True, ["haiku"], auth_source="login"),
        row("codex", "gpt-6-luna", True, ["luna"], auth_source="login"),
        row("anthropic", "claude-haiku-5-5", False, ["haiku"]),
        row("openai", "gpt-6-luna", False, ["luna"]),
    ]}
