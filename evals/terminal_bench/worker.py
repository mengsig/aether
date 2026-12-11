"""An isolated Harbor trial. The driver's pipe is also its lifetime signal."""

import argparse
import asyncio
import contextlib
import hashlib
import json
import math
import os
import re
import shutil
import sys
import tempfile
import time
from collections import Counter
from pathlib import Path

from harbor.models.trial.config import (
    AgentConfig,
    EnvironmentConfig,
    TaskConfig,
    TrialConfig,
)
from harbor.models.trial.error_policy import ErrorPolicyOverride
from harbor.trial.hooks import TrialEvent
from harbor.trial.trial import Trial

from . import tb4
from .adapter import MOUNT, PYTHON_MOUNT, AdmittedDocker, InstalledArm, clear_project
from .common import (
    ALL_ARMS as ARMS,
)
from .common import (
    CACHE,
    PilotError,
    atomic_json,
    atomic_text,
    choose_tasks,
)
from .secrets import OAuth, codex_oauth, open_codex_auth, redact, safe_text
from .source import unpack_task
from .treatment import CODEX_AUTH_MOUNT, TREATMENTS

CLASS = {
    "AgentTimeoutError": "agent",
    "AgentSetupTimeoutError": "harness",
    "ContainerUnavailable": "infra",
    "DeadlineRecoveryError": "harness",
    "EnvironmentStartTimeoutError": "infra",
    "HealthcheckError": "infra",
    "VerifierTimeoutError": "infra",
    "RewardFileNotFoundError": "infra",
    "RewardFileEmptyError": "infra",
    "VerifierOutputParseError": "infra",
}
PREFIX = re.compile(r"tb2-[0-9a-f]{20}")


def trial_name(prefix, task, arm):
    assert PREFIX.fullmatch(prefix)
    assert arm in ARMS
    return f"{prefix}-{arm}-{task.replace('.', '-')}"


def cleanup(name):
    clear_project(f"{name}__env")
    raw = f"{name}__verifier__trial"
    verifier = (
        raw
        if len(raw) <= 63
        else f"{raw[:53].rstrip('-._')}__{hashlib.sha1(raw.encode()).hexdigest()[:8]}"
    )
    clear_project(verifier)


def trial_config(
    task_dir, name, scratch, bundle, python, treatment, auth_source, timeout=None
):
    assert (treatment.cli == "codex") == (auth_source is not None)
    assert bundle.is_absolute() and python.is_absolute()
    overlay = scratch / "compose.json"
    atomic_json(
        overlay,
        {"services": {"main": {"logging": {"driver": "none"}, "pull_policy": "never"}}},
    )
    mounts = [
        {"type": "bind", "source": str(bundle), "target": MOUNT, "read_only": True},
        {
            "type": "bind",
            "source": str(python),
            "target": PYTHON_MOUNT,
            "read_only": True,
        },
    ]
    if auth_source is not None:
        assert auth_source.is_absolute()
        mounts.append(
            {
                "type": "bind",
                "source": str(auth_source),
                "target": str(CODEX_AUTH_MOUNT),
                "read_only": True,
                "bind": {"create_host_path": False},
            }
        )
    return TrialConfig(
        task=TaskConfig(path=task_dir),
        trial_name=name,
        trials_dir=scratch / "harbor",
        agent=AgentConfig(
            import_path=InstalledArm.import_path(),
            model_name=treatment.model,
            skip_model_parsing=True,
            override_timeout_sec=timeout,
        ),
        override_error_policy={
            kind: ErrorPolicyOverride(should_grade=False, has_valid_reward=False)
            for kind in ("ContainerUnavailable", "DeadlineRecoveryError", "SetupFailed")
        },
        environment=EnvironmentConfig(
            import_path="evals.terminal_bench.adapter:AdmittedDocker",
            mounts=mounts,
            extra_docker_compose=[overlay],
            delete=True,
        ),
    )


def summarize(task, result, started, oauth, verified, treatment):
    assert result.finished_at is not None
    assert result.step_results is None, "The selected tasks are single-step"
    meta = (
        result.agent_result.metadata
        if result.agent_result and result.agent_result.metadata
        else {}
    )
    reward = (
        (result.verifier_result.rewards or {}).get("reward")
        if result.verifier_result
        else None
    )
    error_class = meta.get("error_class")
    detail = meta.get("detail") or ""
    if (error := result.exception_info) and (
        error.exception_type != "AgentTimeoutError"
        or error_class not in ("infra", "harness")
    ):
        error_class = CLASS.get(error.exception_type, "harness")
        detail = f"{error.exception_type}: {error.exception_message}"
    timed_out = bool(meta.get("timed_out")) or bool(
        result.exception_info
        and result.exception_info.exception_type == "AgentTimeoutError"
    )
    token_cap_hit = bool(meta.get("token_cap_hit"))
    if treatment.effort == "high" and (timed_out or token_cap_hit):
        if error_class in ("infra", "harness"):
            reward = None
        else:
            detail = detail if token_cap_hit else "Trial hit the agent time cap"
            reward, error_class = 0, "agent"
    elif reward is not None and not verified:
        error_class = "infra"
        detail = "Verifier wrote a reward without a consistent completed pytest report"
        reward = None
    if reward is None and error_class is None:
        error_class, detail = "harness", "Harbor returned no reward or error"
    return {
        "task": task,
        "model": treatment.model,
        "passed": pass_flag(reward, error_class),
        "reward": reward,
        "seconds": round(time.monotonic() - started, 3),
        "tokens": meta.get("tokens"),
        "token_breakdown": meta.get("token_breakdown"),
        "cost": meta.get("cost"),
        "timed_out": timed_out,
        **(
            {"token_cap_hit": token_cap_hit, "verification_valid": verified}
            if treatment.effort == "high"
            else {}
        ),
        "error_class": error_class,
        "detail": oauth.redact(detail)[:800] or None,
    }


def pass_flag(reward, error_class):
    if reward is None or error_class in ("infra", "harness"):
        return None
    return reward == 1


def valid_ctrf(text):
    statuses = ("passed", "failed", "skipped", "pending", "other")
    try:
        results = json.loads(text)["results"]
        summary, tests = results["summary"], results["tests"]
        if not isinstance(tests, list) or type(summary["tests"]) is not int:
            return False
        observed = Counter(test["status"] for test in tests)
        if observed.keys() - set(statuses) or observed["pending"]:
            return False
        if not all(
            type(summary[key]) is int and summary[key] == observed[key]
            for key in statuses
        ):
            return False
        start, stop = summary["start"], summary["stop"]
        if not all(
            type(value) in (int, float) and math.isfinite(value)
            for value in (start, stop)
        ):
            return False
        return (
            summary["tests"] == len(tests)
            and start <= stop
            and observed["passed"] + observed["failed"] > 0
        )
    except (TypeError, KeyError, ValueError):
        return False


async def run_harbor(args, oauth, manifest, scratch, interrupted):
    treatment = manifest_treatment(manifest)
    name = trial_name(manifest["prefix"], args.task, args.arm)
    output = scratch / "retained"
    output.mkdir()
    started = time.monotonic()
    task_dir = (
        unpack_task(args.task, scratch / "task-source", frontier=True)
        if treatment.effort == "high"
        else unpack_task(args.task, scratch / "task-source")
    )
    config = trial_config(
        task_dir,
        name,
        scratch,
        Path(manifest["bundle"]),
        Path(manifest["python"]["path"]),
        treatment,
        oauth.codex_source,
        manifest.get("agent_timeout_sec"),
    )
    trial = await Trial.create(config)
    assert isinstance(trial.agent, InstalledArm)
    assert not trial.task.has_steps
    timeout = trial.agent_timeout_sec
    if timeout is None or not math.isfinite(timeout) or timeout <= 0:
        raise PilotError("Terminal-Bench trials require a finite agent deadline")
    image = manifest["images"][args.task]["id"]
    trial.agent.configure(
        args.arm,
        oauth,
        image,
        timeout,
        output,
        task_dir / "instruction.md",
        interrupted,
        treatment=treatment,
        capture_wire=manifest.get("capture_wire", False),
    )
    result = await run_admitted(trial)
    started = getattr(trial.agent_environment, "admitted_at", started)
    return save_trial_result(args.task, trial, result, started, oauth, treatment)


async def run_admitted(trial):
    environment = trial.agent_environment
    assert isinstance(environment, AdmittedDocker)
    assert trial.agent.timeout > 0

    async def notify_start(event):
        assert event.event == TrialEvent.AGENT_START
        print("START", flush=True)

    trial.add_hook(TrialEvent.AGENT_START, notify_start)
    async with contextlib.AsyncExitStack() as lease:

        async def await_host(event):
            assert event.event == TrialEvent.ENVIRONMENT_START
            await environment.acquire_admission(lease)

        trial.add_hook(TrialEvent.ENVIRONMENT_START, await_host)
        return await trial.run()


def save_trial_result(task, trial, result, started, oauth, treatment):
    assert trial.agent.model_name == treatment.model
    assert result.finished_at is not None
    if result.exception_info:
        trial.agent.save("harbor-error.log", result.exception_info.exception_traceback)
    if (
        trial.paths.test_stdout_path.is_file()
        and not trial.paths.test_stdout_path.is_symlink()
    ):
        trial.agent.save("verifier.log", safe_text(trial.paths.test_stdout_path))
    ctrf = trial.paths.verifier_dir / "ctrf.json"
    evidence = safe_text(ctrf) if ctrf.is_file() and not ctrf.is_symlink() else ""
    if evidence:
        trial.agent.save("verifier-ctrf.json", evidence)
    return summarize(task, result, started, oauth, valid_ctrf(evidence), treatment)


async def watch_driver(task, interrupted):
    loop = asyncio.get_running_loop()
    eof = loop.create_future()
    fd = sys.stdin.fileno()

    def read():
        if os.read(fd, 4096) == b"" and not eof.done():
            eof.set_result(None)

    loop.add_reader(fd, read)
    try:
        await eof
        interrupted.set()
        task.cancel()
    finally:
        loop.remove_reader(fd)


async def supervised(args, oauth, manifest):
    name = trial_name(manifest["prefix"], args.task, args.arm)
    scratch = Path("/dev/shm") / f"aether-{os.getuid()}-{name}"
    if scratch.exists():
        shutil.rmtree(scratch)
    scratch.mkdir(mode=0o700)
    # Harbor's transient logs, configs and compose files have no persistent destination.
    tempfile.tempdir = str(scratch)
    interrupted = asyncio.Event()
    task = asyncio.create_task(run_harbor(args, oauth, manifest, scratch, interrupted))
    watcher = asyncio.create_task(watch_driver(task, interrupted))
    try:
        try:
            row = await task
        finally:
            watcher.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await watcher
            cleanup(name)
        out = CACHE / "runs" / args.run_id / args.arm / "trials" / args.task
        seal_artifacts(scratch / "retained", out / "evidence", oauth)
        return row
    finally:
        shutil.rmtree(scratch)


def seal_artifacts(source, destination, oauth):
    assert source.is_dir() and destination.parent.is_dir()
    assert not destination.exists()
    with tempfile.TemporaryDirectory(
        prefix=".attempt-", dir=destination.parent
    ) as staging:
        for file in source.iterdir():
            data = safe_text(file)
            oauth.verify(data)
            atomic_text(Path(staging) / file.name, data)
        os.replace(staging, destination)


def manifest_treatment(manifest):
    treatment = TREATMENTS.get(manifest.get("model_option"))
    if treatment is None or treatment.model != manifest.get("model"):
        raise PilotError("Invalid model selection in the frozen run manifest")
    return treatment


@contextlib.contextmanager
def worker_oauth(treatment, message):
    if treatment.cli == "claude":
        access, values = message
        yield OAuth(access, tuple(values))
        return
    assert treatment.cli == "codex"
    if not isinstance(message, str) or not Path(message).is_absolute():
        raise PilotError("Expected an absolute path to the Codex ChatGPT auth.json")
    with open_codex_auth(Path(message)) as stream:
        oauth = codex_oauth(stream, Path(message))
    yield oauth


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("run_id")
    parser.add_argument("arm", choices=ARMS)
    parser.add_argument("task")
    args = parser.parse_args()
    if not re.fullmatch(r"[a-z0-9][a-z0-9-]{0,39}", args.run_id):
        raise PilotError("Invalid run ID")
    manifest = json.loads((CACHE / "runs" / args.run_id / "manifest.json").read_text())
    if manifest_treatment(manifest).effort == "high":
        tb4.choose_tasks([args.task])
    else:
        choose_tasks([args.task])
    if args.arm not in manifest.get("arms", ARMS):
        raise PilotError("Arm is not in the frozen run manifest")
    if args.task not in manifest["tasks"]:
        raise PilotError("Task is not in the frozen run manifest")
    # os.read in the watcher sees EOF on driver exit, including SIGKILL.
    message = json.loads(sys.stdin.buffer.readline(128 * 1024))
    with worker_oauth(manifest_treatment(manifest), message) as oauth:
        return run_worker(args, oauth, manifest)


def run_worker(args, oauth, manifest):
    try:
        row = asyncio.run(supervised(args, oauth, manifest))
        data = oauth.redact(json.dumps(row, allow_nan=False))
        oauth.verify(data)
        print(data)
    except asyncio.CancelledError:
        return 130
    except Exception as error:  # noqa: BLE001 - redact failures before the worker exits
        # The only stderr boundary. Unknown worker failures stay visible to the driver.
        message = oauth.redact(f"{type(error).__name__}: {error}")
        oauth.verify(message)
        print(message, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, TypeError, ValueError, PilotError) as error:
        print(redact(f"{type(error).__name__}: {error}"), file=sys.stderr)
        raise SystemExit(1) from None
