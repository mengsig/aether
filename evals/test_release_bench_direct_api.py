"""Direct API parity uses the candidate daemon and its durable usage receipts."""
import json
import sqlite3
import tempfile
import tomllib
import unittest
from contextlib import closing
from pathlib import Path
from unittest.mock import patch

import harness_bench
from release_bench_arms import build_arm, parse_arms
from release_bench_report import render
from release_bench_spend import DirectApiStoreProbe, max_call_usd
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

    def test_compact_record_carries_durable_tokens_cache_and_cost(self):
        arm = build_arm("haiku", "direct-api")
        raw = {"input_tokens": 100, "output_tokens": 20, "cache_read_tokens": 40, "cache_write_tokens": 10,
               "reasoning_tokens": 5, "cost_usd": 0.00022, "cost_complete": True}
        spec = {"id": "generic-1", "family": "generic", "template": "generic", "checks": 2}
        grade = {"passed": 2, "total": 2, "error": None}
        with tempfile.TemporaryDirectory() as directory:
            data_dir = Path(directory, "data")
            data_dir.mkdir()
            probe = DirectApiStoreProbe(data_dir)
            self.assertIsNone(probe(), "no database yet")
            with closing(sqlite3.connect(data_dir / "aether.db")) as db:
                db.execute("CREATE TABLE agents (id TEXT PRIMARY KEY, body TEXT)")
                self.assertEqual(probe(), 0, "initialized database before any spend")
                db.executemany("INSERT INTO agents VALUES (?, ?)", [
                    (agent, json.dumps({"stats": {"usage": raw}})) for agent in ("root", "child")])
                db.commit()
                self.assertEqual(probe(), 0.00044)
            row = {"trial_dir": directory, "workflow_status": "completed", "started_at": "fixture"}
            cost, tokens = _price(row, arm, {})
            result = record(spec, arm, 0, row, grade, cost, tokens)
            self.assertTrue(result["passed"])
            self.assertEqual((result["tokens"], result["cost_usd"], result["input_tokens"]), (340, 0.00044, 300))
            self.assertEqual((result["output_tokens"], result["reasoning_tokens"]), (40, 10))
            self.assertEqual((result["cache_read_tokens"], result["cache_write_tokens"]), (80, 20))
            row.pop("usage_report")
            self.assertIsNone(record(spec, arm, 0, row, grade, None, None)["cache_read_tokens"])
            cli = build_arm("haiku", "new")
            self.assertNotIn("cache_read_tokens", record(spec, cli, 0, row, grade, None, None))

    def test_report_pairs_on_task_and_repeat(self):
        cli, api = "luna/new", "luna/direct-api"
        records = [rec("generic-1", cli, True), rec("generic-1", api, True),
                   rec("generic-1", cli, True, repeat=1), rec("generic-2", api, False, repeat=1)]
        expected = {"arms": [cli, api], "tasks": ["generic-1", "generic-2"], "repeats": 2}
        report = render(records, [], ("luna",), {}, expected)
        self.assertIn("## Direct API comparison", report["text"])
        self.assertIn("luna/direct-api vs luna/new, 1 tasks, 1 pairs", report["text"])
        self.assertFalse(report["verdicts"])
