"""Exercise the Harbor trial boundaries without Docker or model calls."""

import asyncio
import json
from contextlib import asynccontextmanager
from types import SimpleNamespace

import pytest
from harbor.models.task.verifier_mode import resolve_verifier_environment_definition
from harbor.models.verifier.result import VerifierResult
from harbor.trial.single_step import SingleStepTrial

from evals.terminal_bench import adapter, worker
from evals.terminal_bench.common import arms_for
from evals.terminal_bench.secrets import OAuth
from evals.terminal_bench.treatment import ASTRA, HAIKU, OPUS

TOKEN = "sk-ant-oat01-synthetic-admission-probe"
BUILD_TIMEOUT = 0.15


def local_trial(tmp_path, monkeypatch, task_config, model="haiku", arm="native"):
    task = tmp_path / "probe"
    (task / "environment").mkdir(parents=True)
    (task / "tests").mkdir()
    (task / "tests" / "test.sh").write_text("exit 1\n")
    (task / "instruction.md").write_text("Synthetic task\n")
    (task / "task.toml").write_text(task_config)
    monkeypatch.setattr(worker, "unpack_task", lambda *args, **kwargs: task)
    args = SimpleNamespace(arm=arm, task=task.name)
    manifest = {
        "prefix": "tb2-00000000000000000000",
        "model": worker.TREATMENTS[model].model,
        "model_option": model,
        "bundle": str(tmp_path / "bundle"),
        "agent_timeout_sec": 5,
        "python": {"path": str(tmp_path / "python")},
        "images": {task.name: {"id": "synthetic-image"}},
    }
    oauth = OAuth(TOKEN, (TOKEN,))
    return asyncio.run(
        asyncio.wait_for(
            worker.run_harbor(args, oauth, manifest, tmp_path, interrupted=None),
            timeout=10,
        )
    )


@pytest.mark.parametrize(
    "model,arm",
    [
        (model, arm)
        for model, treatment in (("haiku", HAIKU), ("opus", OPUS), ("astra", ASTRA))
        for arm in arms_for(treatment)
    ],
)
@pytest.mark.parametrize(
    "task_config, phase",
    [
        ('[environment]\nnetwork_mode = "no-network"\n', "agent environment"),
        ('[agent]\nnetwork_mode = "no-network"\n', "agent phase"),
        ('[verifier]\nnetwork_mode = "no-network"\n', "verifier phase"),
        (
            '[verifier]\nenvironment_mode = "separate"\nnetwork_mode = "no-network"\n',
            "verifier phase",
        ),
        (
            '[verifier.environment]\nnetwork_mode = "no-network"\n',
            "separate verifier environment",
        ),
    ],
)
def test_no_network_is_refused_before_trial_creation(
    tmp_path, monkeypatch, model, arm, task_config, phase
):
    async def create(*args):
        pytest.fail("The network policy must be refused before Harbor creates a trial")

    monkeypatch.setattr(worker.Trial, "create", create)
    row = local_trial(tmp_path, monkeypatch, task_config, model, arm)
    assert row["error_class"] == "infra" and row["passed"] is None
    assert row["reward"] is None and row["tokens"] is None
    assert row["admission_wait_seconds"] == 0
    assert "network_mode='no-network'" in row["detail"] and phase in row["detail"]


def fake_container_start(monkeypatch, events, *, stall_verifier=False):
    @asynccontextmanager
    async def admit():
        events.append("waiting")
        await asyncio.sleep(0)
        events.append("admitted")
        try:
            yield
        finally:
            events.append("released")

    async def start(self, force_build):
        if "__verifier__" in self.session_id:
            events.append("verifier start")
            if stall_verifier:
                await asyncio.Event().wait()
        else:
            events.append("agent start")

    async def stop(self, delete):
        assert delete

    monkeypatch.setattr(adapter, "admission", admit)
    monkeypatch.setattr(adapter, "subnet", lambda: "198.18.0.0/28")
    monkeypatch.setattr(adapter.DockerEnvironment, "start", start)
    monkeypatch.setattr(adapter.DockerEnvironment, "stop", stop)


def fake_agent_and_verifier(monkeypatch, events):
    async def run(self):
        events.append("agent finished")
        await self._run_verifier()

    async def separate_verifier(self, *, key, **kwargs):
        definition = resolve_verifier_environment_definition(
            self.task.config, self.task.paths
        )
        assert definition is not None and key == "trial"
        async with self._separate_verifier_env(
            definition, key=key, plan=self._network_plan(env_config=definition.config)
        ):
            assert events[-1] == "released"
            events.append("graded")
            self.paths.verifier_dir.joinpath("ctrf.json").write_text(
                json.dumps(
                    {
                        "results": {
                            "summary": {
                                "tests": 1,
                                "passed": 1,
                                "failed": 0,
                                "pending": 0,
                                "skipped": 0,
                                "other": 0,
                                "start": 0,
                                "stop": 1,
                            },
                            "tests": [{"status": "passed"}],
                        }
                    }
                )
            )
            return VerifierResult(rewards={"reward": 1})

    async def recover_outputs(self):
        assert self.result.exception_info is not None

    monkeypatch.setattr(
        SingleStepTrial, "_prepare", SingleStepTrial._setup_agent_environment
    )
    monkeypatch.setattr(SingleStepTrial, "_run", run)
    monkeypatch.setattr(SingleStepTrial, "_run_separate_verifier", separate_verifier)
    monkeypatch.setattr(SingleStepTrial, "_recover_outputs", recover_outputs)


@pytest.mark.parametrize("slow_verifier", [False, True])
def test_separate_verifier_wait_is_outside_start_timeout(
    tmp_path, monkeypatch, slow_verifier
):
    events = []
    timeout = asyncio.timeout

    def observe_timeout(seconds):
        if seconds == BUILD_TIMEOUT:
            events.append("verifier timer armed")
        return timeout(seconds)

    monkeypatch.setattr(asyncio, "timeout", observe_timeout)
    fake_container_start(monkeypatch, events, stall_verifier=slow_verifier)
    fake_agent_and_verifier(monkeypatch, events)
    row = local_trial(
        tmp_path,
        monkeypatch,
        f"[environment]\nbuild_timeout_sec = {BUILD_TIMEOUT}\n"
        '[verifier]\nenvironment_mode = "separate"\n',
    )
    if not slow_verifier:
        assert row["error_class"] is None and row["passed"] is True, row["detail"]
    assert events[:10] == [
        "waiting",
        "admitted",
        "agent start",
        "released",
        "agent finished",
        "waiting",
        "admitted",
        "verifier timer armed",
        "verifier start",
        "released",
    ]
    if slow_verifier:
        assert row["error_class"] == "infra" and row["reward"] is None
        assert "EnvironmentStartTimeoutError" in row["detail"]
        assert "graded" not in events
    else:
        assert events[-1] == "graded"


def test_failed_verifier_creation_releases_admission(tmp_path, monkeypatch):
    events = []
    fake_container_start(monkeypatch, events)
    fake_agent_and_verifier(monkeypatch, events)

    async def fail_before_start(self, **kwargs):
        assert adapter.trial_admission.get().held
        raise adapter.ContainerUnavailable("Synthetic verifier creation failure")

    monkeypatch.setattr(SingleStepTrial, "_run_separate_verifier", fail_before_start)
    row = local_trial(
        tmp_path, monkeypatch, '[verifier]\nenvironment_mode = "separate"\n'
    )
    assert row["error_class"] == "infra" and row["reward"] is None
    assert events[-3:] == ["waiting", "admitted", "released"]
