"""Direct API parity uses the candidate daemon and its durable usage receipts."""
import json
import sqlite3
import tempfile
import threading
import tomllib
import unittest
from pathlib import Path
from unittest.mock import patch

import harness_bench
from release_bench_arms import build_arm, parse_arms
from release_bench_report import render
from release_bench_spend import DirectApiStoreProbe, SpendGuard, max_call_usd
from release_bench_trial import _guarded_solve, _price, record
from test_release_bench_shared import rec


def price_table():
    caps = {"context_window": 1_000_000, "max_output_tokens": 128_000,
            "cost": {"input_per_mtok": 1, "output_per_mtok": 5, "cache_write_per_mtok": 1.25}}
    return {"binary_sha256": "a" * 64, "models": [
        {"model": {"provider": "anthropic", "model": "claude-haiku-5-5"}, "capabilities": caps},
        {"model": {"provider": "claude-code", "model": "claude-haiku-5-5"},
         "capabilities": {**caps, "context_window": 200_000, "max_output_tokens": 64_000}},
    ]}


class DirectApiTests(unittest.TestCase):
    def test_explicit_arms_match_candidate_treatments(self):
        models = {"haiku": "anthropic/claude-haiku-5-5", "luna": "openai-responses/gpt-6-luna",
                  "sol": "openai-responses/gpt-6.2-sol"}
        for model, model_ref in models.items():
            key = f"{model}/direct-api"
            with self.subTest(model=model):
                self.assertEqual(parse_arms(key), [key])
                self.assertNotIn(key, parse_arms("all"))
                self.assertNotIn(key, parse_arms(model))
                for delegation in (False, True):
                    api = build_arm(model, "direct-api", allow_delegation=delegation)
                    cli = build_arm(model, "new", allow_delegation=delegation)
                    self.assertEqual(api["binary_role"], "new")
                    self.assertEqual(api["max_agents"], cli["max_agents"])
                    self.assertEqual(api["allowance_usd"], cli["allowance_usd"])
                    self.assertEqual(api["condition"], {**cli["condition"], "model": model_ref, "direct_api": True})

    def test_direct_daemon_uses_no_cli_and_reserves_for_the_api_context(self):
        arm = build_arm("haiku", "direct-api", allow_delegation=True)
        context = {"timeout": 60, "binaries": {"new": "candidate"}, "price_manifest": {"price_table": price_table()}}
        with tempfile.TemporaryDirectory() as directory, \
                patch.object(harness_bench, "install_claude_receipt_proxy") as proxy, \
                patch.object(harness_bench, "stop_daemon", return_value=None), \
                patch.object(harness_bench, "start_daemon", side_effect=RuntimeError("fixture startup")) as start:
            result = {}
            _guarded_solve(arm, "generic task", Path(directory), directory, context, result, "fixture", {})
            providers = tomllib.loads(Path(directory, "config", "providers.toml").read_text())["providers"]
            self.assertEqual(providers, {cli: {"enabled": False} for cli in ("claude-code", "codex")})
            self.assertEqual(start.call_args.args[0], "candidate")
            proxy.assert_not_called()
        self.assertEqual(result["spend_guard"]["allowance_usd"], arm["allowance_usd"])
        self.assertIn("fixture startup", result["workflow_error"])
        self.assertAlmostEqual(max_call_usd(price_table(), "haiku", api_model=arm["condition"]["model"]), 1.89)
        self.assertAlmostEqual(max_call_usd(price_table(), "haiku"), 0.57)

    def test_report_pairs_on_task_and_repeat(self):
        cli, api = "luna/new", "luna/direct-api"
        records = [rec("generic-1", cli, True), rec("generic-1", api, True),
                   rec("generic-1", cli, True, repeat=1), rec("generic-2", api, False, repeat=1)]
        expected = {"arms": [cli, api], "tasks": ["generic-1", "generic-2"], "repeats": 2}
        report = render(records, [], ("luna",), {}, expected)
        self.assertIn("## Direct API comparison", report["text"])
        self.assertIn("luna/direct-api vs luna/new, 1 tasks, 1 pairs", report["text"])
        self.assertFalse(report["verdicts"])


class DirectApiAccountingTests(unittest.TestCase):
    EMPTY = {"input_tokens": 0, "output_tokens": 0, "cache_read_tokens": 0, "cache_write_tokens": 0,
             "cost_usd": 0.0, "cost_complete": True, "cost_basis": "unknown"}
    RECEIPT = {"input_tokens": 100, "output_tokens": 20, "cache_read_tokens": 40, "cache_write_tokens": 10,
               "reasoning_tokens": 5, "cost_usd": 0.00022, "cost_complete": True, "cost_basis": "list_price"}

    def setUp(self):
        self.trial_dir = Path(self.enterContext(tempfile.TemporaryDirectory()))
        data = self.trial_dir / "data"
        data.mkdir()
        self.probe = DirectApiStoreProbe(data)
        self.assertIsNone(self.probe(), "no database yet")
        self.db = sqlite3.connect(data / "aether.db")
        self.addCleanup(self.db.close)
        self.db.executescript("""
            CREATE TABLE agents (id TEXT PRIMARY KEY, status TEXT, body TEXT);
            CREATE TABLE snapshots (id TEXT PRIMARY KEY, agent_id TEXT, turn INTEGER);
            CREATE TABLE invocations (snapshot_id TEXT, agent_id TEXT, turn INTEGER);
        """)
        self.assertEqual(self.probe(), 0, "initialized database before any spend")

    def write_agent(self, agent, state, usage):
        with self.db:
            self.db.execute("INSERT OR REPLACE INTO agents VALUES (?, ?, ?)",
                            (agent, state, json.dumps({"stats": {"usage": usage}})))

    def price(self):
        row = {"trial_dir": self.trial_dir, "workflow_status": "completed", "started_at": "fixture"}
        cost, tokens = _price(row, build_arm("haiku", "direct-api"), {})
        return row, cost, tokens

    def test_compact_record_carries_durable_tokens_cache_and_cost(self):
        arm = build_arm("haiku", "direct-api")
        spec = {"id": "generic-1", "family": "generic", "template": "generic", "checks": 2}
        grade = {"passed": 2, "total": 2, "error": None}
        self.write_agent("root", "completed", self.RECEIPT)
        self.write_agent("child", "completed", {**self.RECEIPT, "cost_basis": "provider_reported"})
        self.write_agent("unused", "cancelled", self.EMPTY)
        self.assertEqual(self.probe(), 0.00044)
        row, cost, tokens = self.price()
        coverage = row["usage_report"]["coverage"]["api_equivalent_cost_usd"]
        self.assertEqual((coverage["estimated"], coverage["billed"], coverage["unpriced"]), (1, 1, 0))
        result = record(spec, arm, 0, row, grade, cost, tokens)
        self.assertTrue(result["passed"])
        self.assertEqual((result["tokens"], result["cost_usd"], result["input_tokens"]), (340, 0.00044, 300))
        self.assertEqual((result["output_tokens"], result["reasoning_tokens"]), (40, 10))
        self.assertEqual((result["cache_read_tokens"], result["cache_write_tokens"]), (80, 20))
        row.pop("usage_report")
        self.assertIsNone(record(spec, arm, 0, row, grade, None, None)["cache_read_tokens"])
        cli = build_arm("haiku", "new")
        self.assertNotIn("cache_read_tokens", record(spec, cli, 0, row, grade, None, None))

    def test_interrupted_call_preserves_observed_usage_without_settling_cost(self):
        self.write_agent("root", "running", self.EMPTY)
        with self.db:
            self.db.execute("INSERT INTO snapshots VALUES ('first', 'root', 1)")
        self.assertEqual(self.probe(), 0, "the live guard allows its first invocation to finish")
        row, cost, tokens = self.price()
        self.assertEqual((cost, tokens), (None, None))
        self.assertIsNone(row["usage_report"]["usage"]["cache_read_tokens"])

        self.write_agent("root", "cancelled", self.RECEIPT)
        with self.db:
            self.db.execute("INSERT INTO invocations VALUES ('first', 'root', 1)")
            self.db.execute("INSERT INTO snapshots VALUES ('second', 'root', 2)")
        row, cost, tokens = self.price()
        self.assertEqual((cost, tokens), (None, 170))
        self.assertEqual(row["usage_report"]["usage"]["api_equivalent_cost_usd"], 0.00022)
        self.assertFalse(row["usage_report"]["coverage"]["api_equivalent_cost_usd"]["complete"])

    def test_committed_cost_counts_even_when_tokens_and_basis_are_missing(self):
        self.write_agent("root", "completed", {**self.RECEIPT, "cost_usd": 0.25})
        self.write_agent("child", "completed", {**self.EMPTY, "cost_usd": 0.75})
        self.assertEqual(self.probe(), 1.0)
        row, cost, tokens = self.price()
        self.assertEqual((cost, tokens), (1.0, 170))
        child = next(unit for unit in row["usage_report"]["units"] if unit["agent_id"] == "child")
        self.assertIsNone(child["usage"]["total_tokens"])
        self.assertEqual(child["cost_basis"], "unknown")

    def test_live_guard_times_out_incomplete_spend_and_trips_at_its_floor(self):
        for floor in (0.0, 0.2, 0.5):
            with self.subTest(floor=floor):
                self.write_agent("root", "running", {**self.RECEIPT, "cost_usd": floor, "cost_complete": False})
                stopped = threading.Event()
                guard = SpendGuard(self.probe, 0.5, "fixture", poll_seconds=0.01,
                                   stop=lambda _: stopped.set(), unobservable_seconds=0.05)
                with guard:
                    self.assertTrue(stopped.wait(1), "the guard must stop without an operator")
                self.assertEqual(guard.peak_usd, floor)
                self.assertEqual(guard.unobserved, floor < 0.5)
                self.assertIn("incomplete cost" if floor < 0.5 else "reached the runaway allowance", guard.tripped)
