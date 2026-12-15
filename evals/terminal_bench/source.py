"""Materialize pinned task files and prepare the shared Docker image cache."""

import asyncio
import io
import json
import re
import shutil
import subprocess
import tarfile
import time
import tomllib
from contextlib import suppress

from .common import (
    CACHE,
    DATASET,
    DATASET_URL,
    REVISION,
    DiskLow,
    PilotError,
    atomic_json,
    check_disk,
    command,
    docker_root,
    file_lock,
    host_env,
)

DATA_GIT = CACHE / "dataset.git"
PREPARED = CACHE / "images.json"
DOCKER_ID = re.compile(r"sha256:[a-f0-9]{64}")


def ensure_dataset():
    CACHE.mkdir(parents=True, exist_ok=True)
    check_disk(CACHE)
    if not DATA_GIT.exists():
        command("git", "init", "--bare", str(DATA_GIT))
    git = ("git", "-C", str(DATA_GIT))
    if subprocess.run(
        (*git, "cat-file", "-e", f"{REVISION}^{{commit}}"),
        env=host_env(),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    ).returncode:
        command(*git, "fetch", "--depth=1", DATASET_URL, REVISION, timeout=180)
    assert command(*git, "rev-parse", f"{REVISION}^{{commit}}") == REVISION
    assert DATA_GIT.is_dir()


def unpack_task(task, root):
    # Callers select tasks from the pinned registry before reaching this boundary.
    git = ("git", "-C", str(DATA_GIT))
    archive = subprocess.run(
        (*git, "archive", "--format=tar", REVISION, task),
        env=host_env(),
        check=True,
        capture_output=True,
        timeout=120,
    ).stdout
    with tarfile.open(fileobj=io.BytesIO(archive), mode="r:") as f:
        f.extractall(root, filter="data")
    path = root / task
    assert (path / "instruction.md").is_file() and (path / "task.toml").is_file()
    return path


def task_image(task):
    raw = command("git", "-C", str(DATA_GIT), "show", f"{REVISION}:{task}/task.toml")
    task_config = tomllib.loads(raw)
    image = task_config["environment"].get("docker_image")
    if not image:
        raise PilotError(f"Missing official Docker image for {task}")
    assert ":" in image and image.startswith("alexgshaw/")
    return image


def image_id(image):
    output = subprocess.run(
        ("docker", "image", "inspect", "--format", "{{.Id}}", image),
        env=host_env(),
        capture_output=True,
        text=True,
        timeout=20,
        check=False,
    )
    if output.returncode:
        if "No such image" in output.stderr:
            return None
        raise PilotError(f"Docker could not inspect image {image}")
    value = output.stdout.strip()
    if not DOCKER_ID.fullmatch(value):
        raise PilotError(f"Docker returned no recognized image ID for {image}")
    return value


async def pull(image, root):
    process = await asyncio.create_subprocess_exec(
        "docker",
        "pull",
        image,
        env=host_env(),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=asyncio.subprocess.PIPE,
    )
    read = asyncio.create_task(process.communicate())
    try:
        async with asyncio.timeout(900):
            while not read.done():
                check_disk(root, CACHE)
                await asyncio.wait((read,), timeout=1)
        _, stderr = read.result()
        if process.returncode:
            raise PilotError(
                f"Docker pull failed for {image}: {stderr.decode(errors='replace').strip()}"
            )
    finally:
        if process.returncode is None:
            with suppress(ProcessLookupError):
                process.terminate()
            await read


def load_images():
    if not PREPARED.exists():
        return {}
    manifest = json.loads(PREPARED.read_text())
    if manifest["dataset"] != DATASET or manifest["dataset_revision"] != REVISION:
        raise PilotError("Prepared image cache belongs to a different dataset revision")
    return manifest["images"]


def prepared_images(tasks):
    images = load_images()
    missing = [
        task
        for task in tasks
        if task not in images or images[task]["id"] != image_id(task_image(task))
    ]
    if missing:
        raise PilotError(
            f"Run prepare for the missing or changed images: {', '.join(missing)}"
        )
    assert all(DOCKER_ID.fullmatch(images[task]["id"]) for task in tasks)
    return {task: images[task] for task in tasks}


async def prepare(tasks):
    started = time.monotonic()
    root = docker_root()
    before = shutil.disk_usage(root)
    ready = 0
    stopped = None
    try:
        async with file_lock(CACHE / "prepare.lock"):
            check_disk(root, CACHE)
            ensure_dataset()
            images = load_images()
            for task in tasks:
                check_disk(root, CACHE)
                name = task_image(task)
                found = image_id(name)
                if found is None:
                    await pull(name, root)
                    found = image_id(name)
                if found is None:
                    raise PilotError(f"Pulled image unavailable for {task}")
                images[task] = {"tag": name, "id": found}
                ready += 1
                atomic_json(
                    PREPARED,
                    {
                        "dataset": DATASET,
                        "dataset_revision": REVISION,
                        "images": images,
                    },
                )
            check_disk(root, CACHE)
    except DiskLow as error:
        stopped = str(error)
    assert 0 <= ready <= len(tasks)
    assert stopped is not None or ready == len(tasks)
    after = shutil.disk_usage(root)
    disk = json.loads(
        command("docker", "system", "df", "--format", "{{json .}}").splitlines()[0]
    )
    assert disk["Type"] == "Images", "expected the Docker image cache summary"
    result = {
        "images": ready,
        "requested_images": len(tasks),
        "stopped": stopped,
        "seconds": round(time.monotonic() - started, 2),
        "docker_image_cache": disk["Size"],
        "docker_filesystem_used_delta_bytes": after.used - before.used,
        "docker_filesystem_free_bytes": after.free,
    }
    return result
