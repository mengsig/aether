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
from dataclasses import replace
from pathlib import Path

from harbor.models.task.config import NetworkMode, VerifierEnvironmentMode
from harbor.models.task.config import TaskConfig as TaskSpec
from harbor.models.task.verifier_mode import resolve_task_verifier_mode
from harbor.models.trial.config import (
    AgentConfig,
    EnvironmentConfig,
    TaskConfig,
    TrialConfig,
)
from harbor.models.trial.error_policy import ErrorPolicyOverride
from harbor.trial.hooks import TrialEvent
from harbor.trial.network_policy import resolve_trial_network_plan
from harbor.trial.trial import Trial

from . import tb4
from .adapter import (
    MOUNT,
    PYTHON_MOUNT,
    AdmittedDocker,
    InstalledArm,
    TrialAdmission,
    clear_project,
    trial_admission,
)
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
from .secrets import (
    CredentialUnavailable,
    OAuth,
    checked_codex_bytes,
    codex_oauth,
    open_codex_auth,
    redact,
    safe_text,
)
from .source import unpack_task
from .treatment import CODEX_AUTH_MOUNT, TREATMENTS

CLASS = {
    "AgentTimeoutError": "agent",
    "AgentSetupTimeoutError": "harness",
    "ContainerUnavailable": "infra",
    "CredentialUnavailable": "infra",
    "DeadlineRecoveryError": "harness",
    "EnvironmentStartTimeoutError": "infra",
    "HealthcheckError": "infra",
    "VerifierTimeoutError": "infra",
    "RewardFileNotFoundError": "infra",
    "RewardFileEmptyError": "infra",
    "UnsupportedNetworkPolicy": "infra",
    "VerifierOutputParseError": "infra",
}
PREFIX = re.compile(r"tb2-[0-9a-f]{20}")


class UnsupportedNetworkPolicy(PilotError):
    """This harness cannot run the task's requested network policy."""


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


def trial_config(task_dir, name, scratch, bundle, python, treatment, timeout=None):
    assert bundle.is_absolute() and python.is_absolute()
    assert task_dir.is_dir() and scratch.is_absolute()
    overlay = scratch / "compose.json"
    mounts = [
        {"type": "bind", "source": str(bundle), "target": MOUNT, "read_only": True},
        {
            "type": "bind",
            "source": str(python),
            "target": PYTHON_MOUNT,
            "read_only": True,
        },
    ]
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
            for kind in (
                "ContainerUnavailable",
                "CredentialUnavailable",
                "DeadlineRecoveryError",
                "SetupFailed",
            )
        },
        environment=EnvironmentConfig(
            import_path="evals.terminal_bench.adapter:AdmittedDocker",
            mounts=mounts,
            extra_docker_compose=[overlay],
            delete=True,
        ),
    )


def preflight_network(task_dir, config):
    assert config.task.path == task_dir
    task = TaskSpec.model_validate_toml((task_dir / "task.toml").read_text())
    if task.steps:
        raise PilotError("Terminal-Bench trials require a single-step task")
    verifier_mode = resolve_task_verifier_mode(task)
    plan = resolve_trial_network_plan(
        task,
        config.agent,
        config.environment,
        config.verifier,
        None,
        verifier_mode=verifier_mode,
    )
    assert (plan.verifier_env_baseline is not None) == (
        verifier_mode == VerifierEnvironmentMode.SEPARATE
    )
    for phase, policy in (
        ("agent environment", plan.agent_env_baseline),
        ("agent phase", plan.agent_phase),
        ("separate verifier environment", plan.verifier_env_baseline),
        ("verifier phase", plan.verifier_phase),
    ):
        if policy is not None and policy.network_mode == NetworkMode.NO_NETWORK:
            raise UnsupportedNetworkPolicy(
                f"Terminal-Bench Docker harness does not support network_mode='no-network' for the {phase}"
            )


def runtime_oauth(oauth, scratch):
    assert scratch.is_absolute()
    assert oauth.codex_mount_source is None
    if oauth.codex_source is None:
        return oauth
    return replace(oauth, codex_mount_source=scratch / "codex-login" / "auth.json")


@contextlib.contextmanager
def stage_codex_login(oauth, scratch):
    if oauth.codex_mount_source is None:
        oauth = runtime_oauth(oauth, scratch)
    source = oauth.codex_mount_source
    if source is None:
        yield oauth
        return

    parent = source.parent
    assert parent.parent == scratch and source != oauth.codex_source
    raw = checked_codex_bytes(oauth)
    try:
        parent.mkdir(mode=0o700)
    except OSError as error:
        raise CredentialUnavailable(
            "Could not create the private Codex login directory"
        ) from error
    try:
        with contextlib.ExitStack() as cleanup:
            try:
                fd = os.open(source, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
                cleanup.callback(os.close, fd)
                # A delayed Docker teardown can keep the original inode mounted.
                cleanup.callback(os.ftruncate, fd, 0)
                with os.fdopen(fd, "wb", closefd=False) as stream:
                    stream.write(raw)
                    stream.flush()
                    os.fchmod(fd, 0o444)
            except OSError as error:
                raise CredentialUnavailable(
                    "Could not stage the Codex login for the task user"
                ) from error
            yield oauth
    finally:
        shutil.rmtree(parent)


def write_agent_overlay(config, oauth):
    (overlay,) = config.environment.extra_docker_compose
    assert overlay.is_absolute()
    assert (oauth.codex_mount_source is None) == (oauth.codex_source is None)
    service = {"logging": {"driver": "none"}, "pull_policy": "never"}
    if oauth.codex_mount_source is not None:
        service["volumes"] = [
            {
                "type": "bind",
                "source": str(oauth.codex_mount_source),
                "target": str(CODEX_AUTH_MOUNT),
                "read_only": True,
                "bind": {"create_host_path": False},
            }
        ]
    atomic_json(overlay, {"services": {"main": service}})


def trial_outcome(result, meta, verified, treatment, preflight_error):
    assert (result is None) == (preflight_error is not None)
    assert result is None or result.finished_at is not None
    reward = (
        (result.verifier_result.rewards or {}).get("reward")
        if result and result.verifier_result
        else None
    )
    error_class = meta.get("error_class")
    detail = meta.get("detail") or ""
    error = result.exception_info if result else None
    agent_timeout = error is not None and error.exception_type == "AgentTimeoutError"
    if preflight_error is not None:
        name = type(preflight_error).__name__
        error_class, detail = CLASS[name], f"{name}: {preflight_error}"
    elif error and (not agent_timeout or error_class not in ("infra", "harness")):
        error_class = CLASS.get(error.exception_type, "harness")
        detail = f"{error.exception_type}: {error.exception_message}"
    timed_out = bool(meta.get("timed_out")) or agent_timeout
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
    return reward, error_class, detail, timed_out, token_cap_hit


def summarize(
    task,
    result,
    started,
    oauth,
    verified,
    treatment,
    wait_seconds=0.0,
    *,
    preflight_error=None,
):
    assert result is None or result.step_results is None
    assert math.isfinite(wait_seconds) and wait_seconds >= 0
    meta = result.agent_result.metadata or {} if result and result.agent_result else {}
    reward, error_class, detail, timed_out, token_cap_hit = trial_outcome(
        result, meta, verified, treatment, preflight_error
    )
    return {
        "task": task,
        "model": treatment.model,
        "passed": pass_flag(reward, error_class),
        "reward": reward,
        "seconds": round(time.monotonic() - started, 3),
        "admission_wait_seconds": round(wait_seconds, 3),
        "tokens": meta.get("tokens"),
        "token_breakdown": meta.get("token_breakdown"),
        "model_turns": meta.get("model_turns"),
        "tool_calls": meta.get("tool_calls"),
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
        manifest.get("agent_timeout_sec"),
    )
    try:
        preflight_network(task_dir, config)
        with stage_codex_login(oauth, scratch) as trial_oauth:
            trial = await configure_trial(
                args, trial_oauth, manifest, config, output, interrupted, treatment
            )
            gate = TrialAdmission(trial.paths.trial_dir)
            result = await run_admitted(trial, gate)
            return save_trial_result(
                args.task, trial, result, started, trial_oauth, treatment, gate
            )
    except (UnsupportedNetworkPolicy, CredentialUnavailable) as error:
        return summarize(
            args.task, None, started, oauth, False, treatment, preflight_error=error
        )


async def configure_trial(
    args, oauth, manifest, config, output, interrupted, treatment
):
    write_agent_overlay(config, oauth)
    trial = await Trial.create(config)
    assert isinstance(trial.agent, InstalledArm)
    assert not trial.task.has_steps
    assert isinstance(trial.agent_environment, AdmittedDocker)
    trial.agent_environment.redact_compose_output = oauth.redact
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
        trial.task.paths.instruction_path,
        interrupted,
        treatment=treatment,
        capture_wire=manifest.get("capture_wire", False),
    )
    return trial


async def run_admitted(trial, gate):
    assert gate.trial_dir == trial.paths.trial_dir
    assert trial.agent.timeout > 0

    async def notify_start(event):
        assert event.event == TrialEvent.AGENT_START
        print("START", flush=True)

    async def await_host(event):
        assert event.event in (
            TrialEvent.ENVIRONMENT_START,
            TrialEvent.VERIFICATION_START,
        )
        await gate.acquire()

    trial.add_hook(TrialEvent.AGENT_START, notify_start)
    trial.add_hook(TrialEvent.ENVIRONMENT_START, await_host)
    if (
        resolve_task_verifier_mode(trial.task.config)
        == VerifierEnvironmentMode.SEPARATE
    ):
        trial.add_hook(TrialEvent.VERIFICATION_START, await_host)
    token = trial_admission.set(gate)
    try:
        return await trial.run()
    finally:
        trial_admission.reset(token)
        if gate.held:
            await gate.release()
        await gate.release()


def save_trial_result(task, trial, result, started, oauth, treatment, gate):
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
    return summarize(
        task,
        result,
        gate.first_admitted_at or started,
        oauth,
        valid_ctrf(evidence),
        treatment,
        gate.wait_seconds,
    )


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


async def supervised(args, oauth, manifest, name, scratch):
    assert scratch.parent == Path("/dev/shm") and scratch.name.endswith(name)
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
    name = trial_name(manifest["prefix"], args.task, args.arm)
    scratch = Path("/dev/shm") / f"aether-{os.getuid()}-{name}"
    oauth = runtime_oauth(oauth, scratch)
    try:
        row = asyncio.run(supervised(args, oauth, manifest, name, scratch))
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
