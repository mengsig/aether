"""Harbor's local Docker environment and one installed adapter for all arms."""

import asyncio
import json
import math
import os
import re
import shlex
import signal
import subprocess
import time
from contextlib import AsyncExitStack, asynccontextmanager, suppress
from contextvars import ContextVar
from ipaddress import IPv4Network

from harbor.agents.base import BaseAgent
from harbor.environments.base import ExecResult
from harbor.environments.docker.docker import DockerEnvironment

from .common import (
    CACHE,
    LOAD_MAX,
    MEM_MIN,
    PilotError,
    atomic_json,
    atomic_text,
    check_disk,
    command,
    file_lock,
    host_env,
    memory_sample,
    tool_versions,
)
from .secrets import LOG_LIMIT, CredentialUnavailable, checked_codex_bytes, redact
from .token_guard import TOKEN_FIELDS
from .treatment import CODEX_AUTH_MOUNT

MOUNT = "/opt/tb"
LOGS = "/tmp/tb-logs"
PYTHON_MOUNT = "/opt/tb-python"
PYTHON = f"{PYTHON_MOUNT}/bin/python3.12"
TRIAL_POOL = IPv4Network("198.18.0.0/15")


class SetupFailed(PilotError):
    """The benchmark's common in-container runtime could not start."""


class DeadlineRecoveryError(PilotError):
    """The stopped trial could not be made ready for verification."""


class ContainerUnavailable(PilotError):
    """Docker did not start or retain the expected container."""


@asynccontextmanager
async def admission():
    while True:
        async with file_lock(CACHE / "admission.lock"):
            check_disk(CACHE)
            if memory_sample()[1] >= MEM_MIN and os.getloadavg()[0] <= LOAD_MAX:
                yield
                return
        await asyncio.sleep(1)


class TrialAdmission:
    def __init__(self, trial_dir):
        self.trial_dir = trial_dir
        self.lease = AsyncExitStack()
        self.held = False
        self.first_admitted_at = None
        self.wait_seconds = 0.0

    async def acquire(self):
        assert not self.held
        assert self.trial_dir.is_absolute()
        started = time.monotonic()
        try:
            await self.lease.enter_async_context(admission())
        finally:
            now = time.monotonic()
            self.wait_seconds += now - started
        self.held = True
        if self.first_admitted_at is None:
            self.first_admitted_at = now

    async def release(self):
        await self.lease.aclose()
        self.held = False


# Harbor constructs the separate verifier internally, after its start hook.
trial_admission = ContextVar("terminal_bench_trial_admission")


class AdmittedDocker(DockerEnvironment):
    def __init__(self, *args, **kwargs):
        if not kwargs.get("extra_docker_compose"):
            kwargs["mounts"] = []
            overlay = kwargs["trial_paths"].trial_dir / "verifier-compose.json"
            atomic_json(
                overlay,
                {
                    "services": {
                        "main": {"logging": {"driver": "none"}, "pull_policy": "never"}
                    }
                },
            )
            kwargs["extra_docker_compose"] = [overlay]
        super().__init__(*args, **kwargs)

    redact_compose_output = staticmethod(redact)

    async def start(self, force_build):
        gate = trial_admission.get()
        assert gate.held and gate.trial_dir == self.trial_paths.trial_dir
        try:
            (overlay,) = self.extra_docker_compose_paths
            config = json.loads(overlay.read_text())
            config["networks"] = {
                "default": {"ipam": {"config": [{"subnet": str(subnet())}]}}
            }
            atomic_json(overlay, config)
            await super().start(force_build)
        except RuntimeError as error:
            raise ContainerUnavailable(str(error)) from error
        finally:
            await gate.release()

    async def _run_docker_compose_command(
        self,
        command,
        check=True,
        timeout_sec=None,
        stdin_data=None,
        on_output=None,
    ):
        assert command
        if command[0] == "build":
            raise ContainerUnavailable("Trial builds are disabled. Run prepare first")
        if command[0] not in {"up", "down"}:
            try:
                return await super()._run_docker_compose_command(
                    command,
                    check=check,
                    timeout_sec=timeout_sec,
                    stdin_data=stdin_data,
                    on_output=on_output,
                )
            except RuntimeError as error:
                message = self.redact_compose_output(str(error))
                if message == str(error):
                    raise
                raise RuntimeError(message) from None

        assert stdin_data is None and on_output is None
        assert self.session_id.startswith("tb2-")
        runtime = type(self).runtime()
        args = [
            *runtime.compose,
            "--project-name",
            self.session_id,
            "--project-directory",
            str(self.environment_dir.resolve()),
        ]
        for file in self._docker_compose_paths:
            args.extend(["-f", str(file.resolve())])
        args.extend(
            ["up", "--no-build", *command[1:]] if command[0] == "up" else command
        )
        timeout = timeout_sec or (
            30 if command[0] == "down" else self.task_env_config.build_timeout_sec
        )
        done = await compose_lifecycle(
            args,
            self._compose_env_vars(include_os_env=True),
            self.environment_dir,
            timeout,
        )
        if check and done.return_code:
            output = self.redact_compose_output(done.stdout)
            raise ContainerUnavailable(
                f"Docker compose {command[0]} exited {done.return_code}: {output}"
            )
        return done


async def compose_lifecycle(args, env, cwd, timeout):
    assert args and timeout > 0
    process = await asyncio.create_subprocess_exec(
        *args,
        cwd=cwd,
        env=env,
        start_new_session=True,
        stdin=asyncio.subprocess.DEVNULL,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.STDOUT,
    )
    try:
        stdout, _ = await asyncio.wait_for(process.communicate(), timeout=timeout)
    except (asyncio.CancelledError, TimeoutError):
        # Docker CLI may still have a Compose plugin child holding the pipes.
        with suppress(ProcessLookupError):
            os.killpg(process.pid, signal.SIGKILL)
        await asyncio.wait_for(process.communicate(), timeout=5)
        raise
    assert process.returncode is not None
    return ExecResult(
        stdout=stdout.decode(errors="replace"),
        stderr=None,
        return_code=process.returncode,
    )


def subnet():
    routes = json.loads(command("ip", "-4", "-j", "route", "show", "table", "all"))
    occupied = [
        IPv4Network(route["dst"])
        for route in routes
        if route.get("dst") not in (None, "default")
    ]
    assert isinstance(routes, list) and occupied
    active = [route for route in occupied if TRIAL_POOL.overlaps(route)]
    for candidate in TRIAL_POOL.subnets(new_prefix=28):
        if all(not candidate.overlaps(route) for route in active):
            assert candidate.num_addresses >= 16
            return candidate
    raise ContainerUnavailable("No unused Docker subnet in the benchmark address pool")


def docker_objects(kind, project, *, service=None):
    assert project.startswith("tb2-")
    assert re.fullmatch(
        r"tb2-[a-z0-9._-]+__(?:env|verifier|verifier__trial|[0-9a-f]{8})", project
    )
    args = [
        "docker",
        kind,
        "ls",
        "-q",
        "--filter",
        f"label=com.docker.compose.project={project}",
    ]
    if kind == "container":
        args.extend(["--all", "--no-trunc"])
    if service:
        args.extend(["--filter", f"label=com.docker.compose.service={service}"])
    return command(*args).splitlines()


def clear_project(project):
    for kind in ("container", "network", "volume"):
        ids = docker_objects(kind, project)
        if ids:
            flags = ["-f", "-v"] if kind == "container" else []
            command("docker", kind, "rm", *flags, *ids)
        if docker_objects(kind, project):
            raise ContainerUnavailable(f"Remaining {kind} objects for {project}")


def container_id(project, image):
    ids = docker_objects("container", project, service="main")
    if len(ids) != 1:
        raise ContainerUnavailable(f"Expected one main container in {project}")
    cid = ids[0]
    state, actual_image, logging = command(
        "docker",
        "inspect",
        "--format",
        "{{.State.Running}} {{.Image}} {{.HostConfig.LogConfig.Type}}",
        cid,
    ).split()
    if state != "true" or actual_image != image or logging != "none":
        raise ContainerUnavailable(
            "Container has unexpected state, image or logging configuration"
        )
    assert len(cid) >= 12 and cid.isalnum()
    return cid


async def pipe_exec(cid, args, *, stdin=None, cwd=None, user=None, captured=None):
    docker_args = ["docker", "exec", "-i"]
    if cwd is not None:
        docker_args.extend(["-w", cwd])
    if user is not None:
        docker_args.extend(["-u", str(user)])
    process = await asyncio.create_subprocess_exec(
        *docker_args,
        cid,
        *args,
        env=host_env(),
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.STDOUT,
    )
    output = captured if captured is not None else bytearray()
    assert not output and process.stdin is not None and process.stdout is not None
    try:
        if stdin is not None:
            process.stdin.write(stdin)
            await process.stdin.drain()
        process.stdin.close()
        while len(output) <= LOG_LIMIT:
            chunk = await process.stdout.read(min(65536, LOG_LIMIT + 1 - len(output)))
            if not chunk:
                return await process.wait(), output.decode("utf-8", errors="replace")
            output.extend(chunk)
        raise SetupFailed("Container output exceeded the text limit")
    finally:
        if process.returncode is None:
            with suppress(ProcessLookupError):
                process.kill()
            await process.communicate()


def restart_for_grade(cid, project, image):
    assert len(cid) >= 12 and cid.isalnum()
    try:
        if cid not in docker_objects("container", project, service="main"):
            raise ContainerUnavailable(
                "Trial container disappeared before verification"
            )
        command("docker", "stop", "--time", "0", cid, timeout=20)
        if (
            command(
                "docker", "inspect", "--format", "{{.State.Running}}", cid, timeout=10
            )
            != "false"
        ):
            raise ContainerUnavailable(
                "Trial container did not stop before verification"
            )
        command("docker", "start", cid, timeout=20)
        if container_id(project, image) != cid:
            raise ContainerUnavailable("Trial container changed during restart")
    except (OSError, subprocess.SubprocessError) as error:
        raise ContainerUnavailable(
            "Could not quiesce the trial before verification"
        ) from error


async def finish_cleanup(cleanup):
    # Harbor must not reach the verifier while Docker stop or recovery is pending.
    task = asyncio.create_task(cleanup)
    cancelled = False
    while not task.done():
        try:
            await asyncio.shield(task)
        except asyncio.CancelledError:
            cancelled = True
    task.result()
    if cancelled:
        raise asyncio.CancelledError


class InstalledArm(BaseAgent):
    def configure(
        self,
        arm,
        oauth,
        image,
        timeout,
        output,
        instruction_path,
        interrupted=None,
        *,
        treatment,
        capture_wire=False,
    ):
        assert (
            arm
            in ("native", "aether", "archon", "aether-noprompt", "aether-noprompt-bash")
            and timeout > 0
        )
        assert output.parent.is_dir()
        assert (treatment.cli == "codex") == (oauth.codex_source is not None)
        assert (treatment.cli == "codex") == (oauth.codex_mount_source is not None)
        self.arm = arm
        self.oauth = oauth
        self.image = image
        self.timeout = timeout
        self.output = output
        self.instruction_path = instruction_path
        self.interrupted = interrupted
        self.treatment = treatment
        self.capture_wire = capture_wire

    @staticmethod
    def name():
        return "terminal-bench-installed"

    def version(self):
        return tool_versions(self.treatment)[
            {
                "native": self.treatment.cli,
                "aether-noprompt": "aether",
                "aether-noprompt-bash": "aether",
            }.get(self.arm, self.arm)
        ]

    async def setup(self, environment):
        assert isinstance(environment, AdmittedDocker)
        self.cid = container_id(environment.session_id, self.image)
        if self.treatment.cli == "codex":
            await self.check_auth_mount(environment.default_user)
        setup = """
set -eu
missing=
command -v git >/dev/null || missing="git"
test -s /etc/ssl/certs/ca-certificates.crt || missing="$missing ca-certificates"
if [ -n "$missing" ]; then
    apt-get -qq update
    DEBIAN_FRONTEND=noninteractive apt-get -qq install --no-install-recommends $missing
fi
"""
        code, output = await pipe_exec(self.cid, ["sh", "-c", setup], user=0)
        self.save("setup.log", output)
        if code:
            raise SetupFailed(f"Common runtime setup exited {code}")
        for binary, version in tool_versions(self.treatment).items():
            code, output = await pipe_exec(
                self.cid, [f"{MOUNT}/bin/{binary}", "--version"]
            )
            if (
                code
                or (binary != "aether" or self.treatment.effort != "high")
                and version not in output
            ):
                self.save(f"{binary}-version.log", output)
                raise SetupFailed(f"Expected {binary} {version} in container")

    async def check_auth_mount(self, user):
        assert self.treatment.cli == "codex"
        verify_auth_mount(self.cid, self.oauth.codex_mount_source)
        try:
            code, _ = await pipe_exec(
                self.cid,
                [
                    "sh",
                    "-c",
                    'test -s "$1" && cat "$1" >/dev/null',
                    "tb-auth-check",
                    str(CODEX_AUTH_MOUNT),
                ],
                user=user,
            )
        except OSError as error:
            raise CredentialUnavailable(
                "Could not check the Codex login as the agent user"
            ) from error
        if code:
            raise CredentialUnavailable(
                "Codex auth.json is unreadable by the task's agent user"
            )

    def save(self, name, text):
        content = self.oauth.redact(text)
        self.oauth.verify(content)
        atomic_text(self.output / name, content)

    async def run(self, instruction, environment, context):
        assert isinstance(environment, AdmittedDocker)
        assert isinstance(instruction, str)
        started = time.monotonic()
        # Reserve time first for daemon shutdown and materialization, then for Docker stop.
        stop_at = started + self.timeout - min(15, self.timeout * 0.1)
        solve_until = stop_at - min(30, self.timeout * 0.2)
        cwd = environment.task_env_config.workdir
        user = environment.default_user
        captured = bytearray()
        try:
            async with asyncio.timeout(stop_at - time.monotonic()):
                await self.launch(
                    environment, context, cwd, user, solve_until, captured
                )
        except (asyncio.CancelledError, TimeoutError):
            await finish_cleanup(
                self.stop_and_recover(environment, context, cwd, user, captured)
            )
            raise
        except (OSError, SetupFailed):
            await finish_cleanup(self.quiesce(environment))
            raise

    async def launch(self, environment, context, cwd, user, solve_until, captured):
        assert math.isfinite(solve_until) and solve_until > 0
        assert not captured
        target = "/tmp/tb-instruction.md"
        await environment.upload_file(self.instruction_path, target)
        args = [
            "env",
            f"PYTHONPATH={MOUNT}/evals",
            f"TB_AGENT_TIMEOUT_MS={math.ceil(self.timeout * 1000)}",
            f"TB_CAPTURE_WIRE={int(self.capture_wire)}",
            PYTHON,
            f"{MOUNT}/inside.py",
            self.arm,
            target,
            str(solve_until),
            self.treatment.model,
        ]
        auth_input = self.oauth.access or self.oauth.codex_sha256
        assert auth_input and "\n" not in auth_input
        code, output = await pipe_exec(
            self.cid,
            args,
            stdin=(auth_input + "\n").encode("ascii"),
            cwd=cwd,
            user=user,
            captured=captured,
        )
        self.save("launcher.log", output)
        if code:
            raise SetupFailed(f"Container launcher exited {code}")
        context.metadata = launcher_result(output, self.treatment.model)
        if context.metadata["timed_out"]:
            raise TimeoutError("Launcher reached the agent deadline")
        await self.collect_logs(user)
        if context.metadata["error_class"] == "harness":
            raise SetupFailed(
                context.metadata["detail"] or "Launcher rejected the trial"
            )
        if context.metadata.get("token_cap_hit"):
            await self.quiesce(environment)

    async def quiesce(self, environment):
        await asyncio.to_thread(
            restart_for_grade, self.cid, environment.session_id, self.image
        )
        if self.treatment.cli == "codex":
            await asyncio.to_thread(
                verify_auth_mount, self.cid, self.oauth.codex_mount_source
            )
            try:
                checked_codex_bytes(self.oauth)
            except CredentialUnavailable as error:
                raise DeadlineRecoveryError(str(error)) from error

    async def stop_and_recover(self, environment, context, cwd, user, captured):
        await self.quiesce(environment)
        if self.interrupted is not None and self.interrupted.is_set():
            return
        self.save("launcher.log", captured.decode("utf-8", errors="replace"))
        await self.recover_deadline(context, cwd, user)

    async def recover_deadline(self, context, cwd, user):
        assert self.arm in (
            "native",
            "aether",
            "archon",
            "aether-noprompt",
            "aether-noprompt-bash",
        )
        assert (self.oauth.codex_sha256 is not None) == (self.treatment.cli == "codex")
        args = [PYTHON, f"{MOUNT}/deadline_recovery.py", self.arm, self.treatment.model]
        fingerprint = self.oauth.codex_sha256
        stdin = (fingerprint + "\n").encode("ascii") if fingerprint else None
        try:
            async with asyncio.timeout(60):
                code, output = await pipe_exec(
                    self.cid, args, stdin=stdin, cwd=cwd, user=user
                )
                self.save("deadline.log", output)
                if code:
                    raise DeadlineRecoveryError(f"Deadline recovery exited {code}")
                context.metadata = launcher_result(output, self.treatment.model)
                if context.metadata["error_class"] == "harness":
                    raise DeadlineRecoveryError(
                        context.metadata["detail"]
                        or "Deadline recovery rejected the trial"
                    )
                await self.collect_logs(user)
        except (ValueError, OSError, SetupFailed, TimeoutError) as error:
            raise DeadlineRecoveryError(
                "Could not collect the stopped trial for verification"
            ) from error

    async def collect_logs(self, user):
        for name in ("cli.log", "trajectory.jsonl", "wire.json"):
            file = f"{LOGS}/{name}"
            read = f"test ! -L {shlex.quote(file)} && if test -f {shlex.quote(file)}; then cat {shlex.quote(file)}; fi"
            log_code, log = await pipe_exec(self.cid, ["sh", "-c", read], user=user)
            if log_code:
                raise SetupFailed(f"Container could not read {name}")
            if log:
                self.save(name, log)


def verify_auth_mount(cid, source):
    assert source is not None and source.is_absolute()
    assert len(cid) >= 12 and cid.isalnum()
    try:
        mounts = json.loads(
            command("docker", "inspect", "--format", "{{json .Mounts}}", cid)
        )
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        raise CredentialUnavailable(
            "Could not verify the Codex auth.json mount"
        ) from error
    if not isinstance(mounts, list) or any(
        not isinstance(mount, dict) for mount in mounts
    ):
        raise CredentialUnavailable("Docker returned invalid credential mount metadata")
    matches = [
        mount for mount in mounts if mount.get("Destination") == str(CODEX_AUTH_MOUNT)
    ]
    if len(matches) != 1 or any(
        matches[0].get(key) != value
        for key, value in {"Type": "bind", "Source": str(source), "RW": False}.items()
    ):
        raise CredentialUnavailable(
            "Codex requires its validated auth.json as a read-only runtime bind mount"
        )


def launcher_result(text, model):
    data = json.loads(text)
    if not isinstance(data, dict):
        raise SetupFailed("Launcher result must be a JSON object")
    if data.get("model") != model:
        raise SetupFailed(f"Launcher did not confirm the pinned model {model}")
    if type(data.get("timed_out")) is not bool:
        raise SetupFailed("Launcher did not confirm its deadline status")
    token_cap_hit = data.get("token_cap_hit", False)
    if type(token_cap_hit) is not bool:
        raise SetupFailed("Invalid launcher token cap status")
    tokens, cost = data.get("tokens"), data.get("cost")
    breakdown = data.get("token_breakdown")
    if breakdown is not None and (
        not isinstance(breakdown, dict)
        or set(breakdown) != set(TOKEN_FIELDS)
        or any(type(v) is not int or v < 0 for v in breakdown.values())
    ):
        raise SetupFailed("Invalid launcher token breakdown")
    error, detail = data.get("error_class"), data.get("detail")
    if (
        error not in (None, "harness", "agent", "infra")
        or detail is not None
        and not isinstance(detail, str)
    ):
        raise SetupFailed("Invalid launcher error metadata")
    counters = {field: data.get(field) for field in ("model_turns", "tool_calls")}
    counters["tokens"] = tokens
    for field, value in counters.items():
        if value is not None and (type(value) is not int or value < 0):
            raise SetupFailed(f"Invalid launcher {field} counter")
    if breakdown is not None and tokens != sum(breakdown.values()):
        raise SetupFailed("Launcher token total disagrees with its breakdown")
    if cost is not None and (
        type(cost) not in (float, int) or not math.isfinite(cost) or cost < 0
    ):
        raise SetupFailed("Invalid launcher cost counter")
    return {
        **counters,
        "token_breakdown": breakdown,
        "cost": cost,
        "error_class": error,
        "detail": detail,
        "timed_out": data["timed_out"],
        **({"token_cap_hit": token_cap_hit} if "token_cap_hit" in data else {}),
    }
