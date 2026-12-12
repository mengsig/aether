"""Pins, host resources and atomic output shared by the commands."""

import asyncio
import contextlib
import fcntl
import json
import os
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

if __package__:
    from .treatment import SONNET
else:
    from treatment import SONNET

HERE = Path(__file__).resolve().parent
CACHE = HERE.parents[1] / "target" / "terminal-bench"
DATASET = "terminal-bench@2.0"
DATASET_SIZE = 89
REVISION = "69671fbaac6d67a7ef0dfec016cc38a64ef7a77c"
DATASET_URL = "https://github.com/laude-institute/terminal-bench-2.git"
HARBOR = "0.28.0"
ARMS = ("native", "aether", "archon")
FRONTIER_ARMS = ("aether", "aether-noprompt", "aether-noprompt-bash")
SONNET_ABLATIONS = ("aether-noprompt", "archon-noprompt")
ALL_ARMS = tuple(dict.fromkeys((*ARMS, *FRONTIER_ARMS, *SONNET_ABLATIONS)))


def arms_for(treatment):
    assert treatment.effort in {"low", "high"}
    assert treatment.cli in {"claude", "codex"}
    if treatment == SONNET:
        return (*ARMS, *SONNET_ABLATIONS)
    return FRONTIER_ARMS if treatment.effort == "high" else ARMS


VERSIONS = {"claude": "2.1.339", "aether": "1.5.3", "archon": "1.7.1"}
CODEX_VERSION = "0.175.0"
SMOKE = (
    "constraints-scheduling",
    "custom-memory-heap-crash",
    "log-summary-date-ranges",
)
GIB = 1024**3
DISK_MIN = 15 * GIB
MEM_MIN = 3 * GIB
LOAD_MAX = 10.0
TASK_ID = re.compile(r"[a-z0-9]+(?:[.-][a-z0-9]+)*")
DOCKER_ENV = {"DOCKER_HOST": "unix:///var/run/docker.sock"}


class PilotError(RuntimeError):
    """Configuration or host failure that requires stopping the pilot."""


class DiskLow(PilotError):
    """Stop before the benchmark exhausts the shared filesystem."""


def tool_versions(treatment):
    assert treatment.cli in {"claude", "codex"}
    assert "aether" in VERSIONS and "archon" in VERSIONS
    if treatment.cli == "claude":
        return VERSIONS.copy()
    return {
        "codex": CODEX_VERSION,
        "aether": VERSIONS["aether"],
        "archon": VERSIONS["archon"],
    }


def host_env():
    keys = ("HOME", "PATH", "LANG", "LC_ALL", "SSL_CERT_FILE", "SSL_CERT_DIR")
    env = {key: os.environ[key] for key in keys if key in os.environ}
    return dict(env, **DOCKER_ENV)


def command(*args, timeout=60):
    return subprocess.run(
        args,
        env=host_env(),
        stdin=subprocess.DEVNULL,
        capture_output=True,
        check=True,
        text=True,
        timeout=timeout,
    ).stdout.strip()


def task_catalog():
    tasks = (HERE / "tasks.txt").read_text().splitlines()
    exclusions = dict(
        line.split(": ", 1)
        for line in (HERE / "excluded_tasks.txt").read_text().splitlines()
        if line and not line.startswith("#")
    )
    assert len(tasks) == len(set(tasks)) == DATASET_SIZE, (
        "the registry pin must list 89 unique tasks"
    )
    assert tasks == sorted(tasks) and all(TASK_ID.fullmatch(task) for task in tasks)
    assert exclusions.keys() <= set(tasks) and all(exclusions.values())
    return tasks, exclusions


def choose_tasks(requested=None, *, smoke=False):
    tasks, exclusions = task_catalog()
    if smoke and requested:
        raise PilotError("Use --smoke or --task, or omit both for the eligible dataset")
    chosen = SMOKE if smoke else requested
    if chosen is None:
        return [task for task in tasks if task not in exclusions]
    for task in chosen:
        if task in exclusions:
            raise PilotError(f"Excluded task {task}: {exclusions[task]}")
        if task not in tasks:
            raise PilotError(f"Unknown {DATASET} task: {task}")
    assert chosen and len(set(chosen)) <= DATASET_SIZE
    return [task for task in tasks if task in chosen]


def atomic_text(path, content):
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, name = tempfile.mkstemp(prefix=".write-", dir=path.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(content)
            f.flush()
            os.fsync(f.fileno())
        os.replace(name, path)
        directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
    finally:
        if os.path.exists(name):
            os.unlink(name)


def atomic_json(path, data):
    atomic_text(path, json.dumps(data, ensure_ascii=False, allow_nan=False) + "\n")


def docker_root():
    root = Path(command("docker", "info", "--format", "{{.DockerRootDir}}"))
    if not root.is_absolute() or not root.is_dir():
        raise PilotError("The local Docker data directory is unavailable")
    return root


def check_disk(*paths):
    for path in paths:
        free = shutil.disk_usage(path).free
        if free < DISK_MIN:
            raise DiskLow(
                f"{free / GIB:.2f} GiB free on the filesystem containing {path}. The pilot floor is 15 GiB."
            )


def memory_sample():
    fields = {}
    with open("/proc/meminfo", encoding="ascii") as f:
        for line in f:
            name, value = line.split(":", 1)
            if name in ("MemTotal", "MemAvailable"):
                fields[name] = int(value.split()[0]) * 1024
    total, available = fields["MemTotal"], fields["MemAvailable"]
    assert total > 0 and 0 <= available <= total, "invalid host memory reading"
    return total, available


@contextlib.asynccontextmanager
async def file_lock(path, *, wait=True):
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a+b") as f:
        while True:
            try:
                fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError as error:
                if not wait:
                    raise PilotError(f"Another operation holds {path}") from error
                await asyncio.sleep(0.2)
        yield f.fileno()
