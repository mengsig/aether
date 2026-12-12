"""Offline checks for the pinned frontier trial configuration."""

import asyncio
import time
from types import SimpleNamespace

import pytest

from . import driver, inside, tb4, worker
from .adapter import AdmittedDocker
from .common import PilotError, arms_for
from .report import notional_cost, render_report
from .secrets import OAuth
from .treatment import ASTRA, HAIKU, OPUS


def test_stratified_selection_and_smoke():
    selected = tb4.subset_tasks()
    assert len(selected) == len(set(selected)) == 12
    assert all(len(set(selected) & set(pool)) == 2 for pool in tb4.POOLS.values())
    assert tb4.choose_tasks(smoke=True) == ["music-harmony"]
    assert tb4.choose_tasks(subset="freehand-12") == selected
    with pytest.raises(PilotError):
        tb4.choose_tasks(["nonexistent"])


TOKEN = "sk-ant-oat01-SYNTHETIC1234567890000000"


@pytest.mark.parametrize("flag", ["timed_out", "token_cap_hit"])
@pytest.mark.parametrize("error_class", ["harness", "infra", None])
def test_capped_trial_keeps_harness_and_infra_errors(flag, error_class):
    result = SimpleNamespace(
        finished_at=1,
        step_results=None,
        agent_result=SimpleNamespace(
            metadata={flag: True, "error_class": error_class, "detail": "Audit failed"}
        ),
        verifier_result=SimpleNamespace(rewards={"reward": 1}),
        exception_info=None,
    )
    row = worker.summarize(
        "task", result, time.monotonic(), OAuth(TOKEN, (TOKEN,)), False, OPUS
    )
    if error_class is None:
        assert (row["error_class"], row["reward"], row["passed"]) == ("agent", 0, False)
    else:
        assert (row["error_class"], row["reward"], row["passed"]) == (
            error_class,
            None,
            None,
        )
        assert row["detail"] == "Audit failed"


def test_frontier_arms_and_notional_prices():
    assert arms_for(HAIKU) == ("native", "aether", "archon")
    assert (
        arms_for(OPUS)
        == arms_for(ASTRA)
        == ("aether", "aether-noprompt", "aether-noprompt-bash")
    )
    counts = {
        key: 1_000_000 for key in ("input", "cache_read", "cache_write", "output")
    }
    assert notional_cost(OPUS.model, counts) == pytest.approx(29.2)
    assert notional_cost(ASTRA.model, counts) == pytest.approx(71)
    assert notional_cost(OPUS.model, None) is None


def test_frontier_report_renders_paired_results_and_tokens():
    arms = ("native", "aether", "archon", "aether-noprompt", "aether-noprompt-bash")
    manifest = {
        "dataset": tb4.DATASET,
        "dataset_size": 63,
        "dataset_revision": tb4.REVISION,
        "tasks": ["music-harmony"],
        "excluded": {},
        "model": OPUS.model,
        "arms": list(arms),
    }
    usage = {key: 1_000_000 for key in ("input", "cache_read", "cache_write", "output")}
    row = {
        "passed": True,
        "reward": 1,
        "error_class": None,
        "seconds": 60,
        "token_breakdown": usage,
        "model_turns": 3,
        "tool_calls": 5,
        "timed_out": False,
    }
    report = render_report(manifest, {arm: {"music-harmony": row} for arm in arms})
    assert "aether | 1 / 1 | 1 | 0" in report
    assert "I/O tokens | Cache-inclusive tokens | Model turns | Tool calls" in report
    for arm in arms:
        assert (
            f"music-harmony | {arm} | 1000000 | 1000000 | 1000000 | 1000000 | 2000000 | 4000000 | 3 | 5 | 29.2000"
            in report
        )
    assert "direction-only" in report


def test_ablation_is_scoped_to_daemon_environment(monkeypatch, tmp_path):
    monkeypatch.setenv("TB_AGENT_TIMEOUT_MS", "5400000")
    trial = inside.Trial(tmp_path, tmp_path, 1, tmp_path, tmp_path, {}, object(), OPUS)
    inside.configure_ablation(trial, "aether-noprompt-bash")
    assert trial.env["AETHER_PARITY_ABLATE"] == "vendor_prompt,bash_only"
    assert trial.env["AETHER_PARITY_BASH_TIMEOUT_MS"] == "5400000"
    for arm in ("aether-noprompt", "archon-noprompt"):
        prompt_only = inside.Trial(
            tmp_path, tmp_path, 1, tmp_path, tmp_path, {}, object(), OPUS
        )
        inside.configure_ablation(prompt_only, arm)
        assert prompt_only.env == {"AETHER_PARITY_ABLATE": "vendor_prompt"}
    native = inside.Trial(tmp_path, tmp_path, 1, tmp_path, tmp_path, {}, object(), OPUS)
    inside.configure_ablation(native, "native")
    assert "AETHER_PARITY_ABLATE" not in native.env
    assert "AETHER_PARITY_BASH_TIMEOUT_MS" not in native.env


def test_verifier_never_inherits_runtime_mounts(monkeypatch, tmp_path):
    observed = {}

    def initialize(_self, *args, **kwargs):
        observed.update(kwargs)

    monkeypatch.setattr(
        "evals.terminal_bench.adapter.DockerEnvironment.__init__", initialize
    )
    AdmittedDocker(
        trial_paths=SimpleNamespace(trial_dir=tmp_path),
        mounts=[{"target": "/secret"}],
        extra_docker_compose=[],
    )
    assert observed["mounts"] == []
    assert len(observed["extra_docker_compose"]) == 1
    assert observed["extra_docker_compose"][0].is_file()


def test_frontier_smoke_limits_concurrency_across_all_arms(monkeypatch, tmp_path):
    arms = arms_for(OPUS)
    token = "sk-ant-oat01-synthetic-frontier-token"
    manifest = {"arms": arms, "model": OPUS.model, "prefix": "synthetic"}
    args = SimpleNamespace(run_id="smoke", model="opus", smoke=True, n_concurrent=1)
    active = peak = 0
    seen = []

    async def freeze(*_):
        return manifest

    async def launch(_run, arm, task, *_):
        nonlocal active, peak
        active += 1
        peak = max(peak, active)
        seen.append(arm)
        await asyncio.sleep(0)
        active -= 1
        return {
            "task": task,
            "model": OPUS.model,
            "seconds": 1,
            "error_class": None,
            "reward": 1,
            "passed": True,
        }

    monkeypatch.setattr(driver, "CACHE", tmp_path)
    monkeypatch.setattr(driver, "docker_root", lambda: tmp_path)
    monkeypatch.setattr(driver, "read_run_auth", lambda _: OAuth(token, (token,)))
    monkeypatch.setattr(driver, "freeze_manifest", freeze)
    monkeypatch.setattr(driver, "launch_trial", launch)
    asyncio.run(driver.run_pilot(args, [tb4.SMOKE]))
    assert peak == 1
    assert seen == list(arms)
