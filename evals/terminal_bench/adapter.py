"""Harbor's local Docker environment and one installed adapter for all arms."""

import asyncio
import json
import math
import os
import shlex
import time
from contextlib import suppress
from ipaddress import IPv4Network

from harbor.agents.base import BaseAgent
from harbor.environments.docker.docker import DockerEnvironment

from .common import (
    CACHE,
    LOAD_MAX,
    MEM_MIN,
    VERSIONS,
    PilotError,
    atomic_json,
    atomic_text,
    check_disk,
    command,
    file_lock,
    host_env,
    memory_sample,
)
from .secrets import LOG_LIMIT

MOUNT = "/opt/tb"
LOGS = "/tmp/tb-logs"
PYTHON_MOUNT = "/opt/tb-python"
PYTHON = f"{PYTHON_MOUNT}/bin/python3.12"
TRIAL_POOL = IPv4Network("198.18.0.0/15")


class SetupFailed(PilotError):
    """The benchmark's common in-container runtime could not start."""


class ContainerUnavailable(PilotError):
    """Docker did not start or retain the expected container."""


class AdmittedDocker(DockerEnvironment):
    async def start(self, force_build):
        while True:
            async with file_lock(CACHE / "admission.lock"):
                check_disk(CACHE)
                if memory_sample()[1] >= MEM_MIN and os.getloadavg()[0] <= LOAD_MAX:
                    await self._start_under_lock(force_build)
                    return
            await asyncio.sleep(1)

    async def _start_under_lock(self, force_build):
        # Complete the compose transaction before cancellation can start teardown.
        (overlay,) = self.extra_docker_compose_paths
        config = json.loads(overlay.read_text())
        config["networks"] = {
            "default": {"ipam": {"config": [{"subnet": str(subnet())}]}}
        }
        atomic_json(overlay, config)
        self.admitted_at = time.monotonic()
        start = asyncio.create_task(super().start(force_build))
        try:
            await asyncio.shield(start)
        except asyncio.CancelledError:
            await start
            raise
        except RuntimeError as error:
            raise ContainerUnavailable(str(error)) from error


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
    assert project.endswith(("__env", "__verifier"))
    args = [
        "docker",
        kind,
        "ls",
        "-q",
        "--filter",
        f"label=com.docker.compose.project={project}",
    ]
    if kind == "container":
        args.append("--all")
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


async def pipe_exec(cid, args, *, stdin=None, cwd=None, user=None):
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
    try:
        if stdin is not None:
            process.stdin.write(stdin)
            await process.stdin.drain()
        process.stdin.close()
        output = await process.stdout.readexactly(LOG_LIMIT + 1)
        assert len(output) > LOG_LIMIT
        raise SetupFailed("Container output exceeded the text limit")
    except asyncio.IncompleteReadError as eof:
        result = await process.wait()
        return result, eof.partial.decode("utf-8", errors="replace")
    finally:
        if process.returncode is None:
            with suppress(ProcessLookupError):
                process.kill()
            await process.communicate()


class InstalledArm(BaseAgent):
    def configure(self, arm, oauth, image, timeout, output, instruction_path):
        assert arm in ("native", "aether", "archon") and timeout > 0
        assert output.parent.is_dir()
        self.arm = arm
        self.oauth = oauth
        self.image = image
        self.timeout = timeout
        self.output = output
        self.instruction_path = instruction_path

    @staticmethod
    def name():
        return "terminal-bench-installed"

    def version(self):
        return VERSIONS[{"native": "claude"}.get(self.arm, self.arm)]

    async def setup(self, environment):
        assert isinstance(environment, AdmittedDocker)
        self.cid = container_id(environment.session_id, self.image)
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
        for binary, version in VERSIONS.items():
            code, output = await pipe_exec(
                self.cid, [f"{MOUNT}/bin/{binary}", "--version"]
            )
            if code or version not in output:
                self.save(f"{binary}-version.log", output)
                raise SetupFailed(f"Expected {binary} {version} in container")

    def save(self, name, text):
        content = self.oauth.redact(text)
        self.oauth.verify(content)
        atomic_text(self.output / name, content)

    async def run(self, instruction, environment, context):
        assert isinstance(environment, AdmittedDocker)
        assert isinstance(instruction, str)
        target = "/tmp/tb-instruction.md"
        await environment.upload_file(self.instruction_path, target)
        cwd = environment.task_env_config.workdir
        user = environment.default_user
        args = [PYTHON, f"{MOUNT}/inside.py", self.arm, target, str(self.timeout)]
        code, output = await pipe_exec(
            self.cid,
            args,
            stdin=(self.oauth.access + "\n").encode("ascii"),
            cwd=cwd,
            user=user,
        )
        self.save("launcher.log", output)
        for name in ("cli.log", "trajectory.jsonl"):
            file = f"{LOGS}/{name}"
            read = f"test ! -L {shlex.quote(file)} && if test -f {shlex.quote(file)}; then cat {shlex.quote(file)}; fi"
            log_code, log = await pipe_exec(self.cid, ["sh", "-c", read], user=user)
            if log_code:
                raise SetupFailed(f"Container could not read {name}")
            if log:
                self.save(name, log)
        if code:
            raise SetupFailed(f"Container launcher exited {code}")
        context.metadata = launcher_result(output)


def launcher_result(text):
    data = json.loads(text)
    tokens, cost = data.get("tokens"), data.get("cost")
    error, detail = data.get("error_class"), data.get("detail")
    if (
        error not in (None, "harness", "agent", "infra")
        or detail is not None
        and not isinstance(detail, str)
    ):
        raise SetupFailed("Invalid launcher error metadata")
    if tokens is not None and (type(tokens) is not int or tokens < 0):
        raise SetupFailed("Invalid launcher token counter")
    if cost is not None and (
        type(cost) not in (float, int) or not math.isfinite(cost) or cost < 0
    ):
        raise SetupFailed("Invalid launcher cost counter")
    return {"tokens": tokens, "cost": cost, "error_class": error, "detail": detail}
