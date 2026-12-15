"""Prepare images, run the three arms, and resume from their atomic journals."""

import argparse
import asyncio
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import uuid
from pathlib import Path

from .common import (
    ARMS,
    CACHE,
    DATASET,
    DATASET_SIZE,
    EFFORT,
    HARBOR,
    HERE,
    MODEL,
    REVISION,
    VERSIONS,
    PilotError,
    atomic_json,
    atomic_text,
    check_disk,
    choose_tasks,
    command,
    docker_root,
    file_lock,
    host_env,
    memory_sample,
    task_catalog,
)
from .secrets import OAUTH, read_oauth, scan_directory
from .source import prepare, prepared_images


def file_hash(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def toolchain():
    binaries = {}
    for binary, expected in VERSIONS.items():
        found = shutil.which(binary)
        if not found:
            raise PilotError(f"{binary} is required on PATH")
        path = Path(found).resolve(strict=True)
        version = command(str(path), "--version").splitlines()[0]
        if not re.search(rf"(?<![0-9.]){re.escape(expected)}(?![0-9.])", version):
            raise PilotError(f"Expected {binary} {expected}, got {version}")
        binaries[binary] = {
            "source": path,
            "version": version,
            "sha256": file_hash(path),
        }
    exe = Path(command("uv", "python", "find", "--managed-python", "3.12")).resolve(
        strict=True
    )
    python = {
        "path": str(exe.parents[1]),
        "version": command(str(exe), "--version"),
        "sha256": file_hash(exe),
    }
    assert exe.name == "python3.12" and exe.parent.name == "bin"
    return binaries, python


def bundle_tools(binaries):
    sdk = HERE.parents[1] / "clients" / "python" / "aether"
    files = {
        Path("inside.py"): HERE / "inside.py",
        Path("evals/aether_client.py"): HERE.parent / "aether_client.py",
        Path("evals/harness_bench_wait.py"): HERE.parent / "harness_bench_wait.py",
        Path("archon_files.py"): HERE / "archon_files.py",
        Path("deadline_recovery.py"): HERE / "deadline_recovery.py",
        **{Path("bin") / name: entry["source"] for name, entry in binaries.items()},
        **{
            Path("clients/python") / path.relative_to(sdk.parent): path
            for path in sdk.rglob("*.py")
        },
    }
    assert sdk.is_dir() and Path("clients/python/aether/client.py") in files
    hashes = {str(name): file_hash(source) for name, source in files.items()}
    bundle = (
        CACHE
        / "tools"
        / hashlib.sha256(json.dumps(hashes, sort_keys=True).encode()).hexdigest()
    )
    for relative, source in files.items():
        target, expected = bundle / relative, hashes[str(relative)]
        if not target.exists() or file_hash(target) != expected:
            target.parent.mkdir(parents=True, exist_ok=True)
            staging = target.with_name(f".{target.name}-{os.getpid()}")
            shutil.copy2(source, staging)
            if file_hash(staging) != expected:
                staging.unlink()
                raise PilotError(f"{source.name} changed during the copy")
            os.replace(staging, target)
    assert (bundle / "bin").is_dir()
    return bundle


async def freeze_manifest(path, tasks):
    binaries, python = toolchain()
    images = prepared_images(tasks)
    async with file_lock(CACHE / "tools.lock"):
        bundle = bundle_tools(binaries)
    expected = {
        "dataset": DATASET,
        "dataset_revision": REVISION,
        "dataset_size": DATASET_SIZE,
        "tasks": tasks,
        "excluded": task_catalog()[1],
        "harbor": HARBOR,
        "model": MODEL,
        "effort": EFFORT,
        "harness_sha256": {
            file: file_hash(HERE / file)
            for file in (
                "common.py",
                "source.py",
                "worker.py",
                "adapter.py",
                "driver.py",
                "secrets.py",
            )
        },
        "images": images,
        "bundle": str(bundle),
        "python": python,
        "binaries": {
            name: {k: v for k, v in data.items() if k != "source"}
            for name, data in binaries.items()
        },
    }
    for value in ("tasks", "images"):
        assert set(expected[value]) == set(tasks)
    if path.exists():
        existing = json.loads(path.read_text())
        prefix = existing.pop("prefix")
        if existing != expected:
            raise PilotError(
                "Resume requires the same tasks and pinned images and tools"
            )
    else:
        prefix = f"tb2-{uuid.uuid4().hex[:20]}"
        atomic_json(path, dict(expected, prefix=prefix))
    return dict(expected, prefix=prefix)


def journal(path, tasks):
    if not path.exists():
        return {}
    index = {}
    for line in path.read_text().splitlines():
        row = json.loads(line)
        task = row["task"]
        if task not in tasks or task in index:
            raise PilotError(f"Unexpected or duplicate task in {path.name}")
        index[task] = row
    assert list(index) == [task for task in tasks if task in index]
    return index


def persist_row(path, rows, row, tasks, oauth):
    task = row["task"]
    assert task in tasks and task not in rows
    assert row["error_class"] in ("agent", "harness", "infra", None)
    updated = dict(rows, **{task: row})
    content = (
        "\n".join(
            json.dumps(updated[name], allow_nan=False)
            for name in tasks
            if name in updated
        )
        + "\n"
    )
    clean = oauth.redact(content)
    oauth.verify(clean)
    atomic_text(path, clean)
    rows[task] = row


async def launch_trial(run_id, arm, task, lock_fd, ordered, oauth):
    trial_dir = CACHE / "runs" / run_id / arm / "trials" / task
    trial_dir.mkdir(parents=True, exist_ok=False)
    async with ordered:
        process = await asyncio.create_subprocess_exec(
            sys.executable,
            "-m",
            "evals.terminal_bench.worker",
            run_id,
            arm,
            task,
            cwd=HERE.parents[1],
            env=host_env(),
            pass_fds=(lock_fd,),
            start_new_session=True,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        stderr = asyncio.create_task(process.stderr.read())
        try:
            process.stdin.write(oauth.pipe_message())
            await process.stdin.drain()
            first = await process.stdout.readline()
        except BaseException:
            process.stdin.close()
            await process.wait()
            await stderr
            raise
    try:
        remainder = await process.stdout.read()
        diagnostics = oauth.redact((await stderr).decode(errors="replace"))
        code = await process.wait()
        if code:
            raise PilotError(
                f"{arm} {task} worker exited {code}: {diagnostics.strip()[-1200:]}"
            )
        if diagnostics:
            oauth.verify(diagnostics)
            atomic_text(
                CACHE
                / "runs"
                / run_id
                / arm
                / "trials"
                / task
                / "evidence"
                / "worker.log",
                diagnostics,
            )
        row = json.loads(remainder if first == b"START\n" else first + remainder)
        if row["task"] != task:
            raise PilotError("Worker returned a result for the wrong task")
        return row
    finally:
        process.stdin.close()
        await process.wait()
        await stderr


async def run_arm(args, tasks, arm, out, lock_fd):
    path = out / arm / "results.jsonl"
    rows = journal(path, tasks)
    ordered = asyncio.Lock()
    slots = asyncio.Semaphore(args.n_concurrent)

    async def run_one(task):
        async with slots:
            oauth = read_oauth(args.credentials)
            row = await launch_trial(args.run_id, arm, task, lock_fd, ordered, oauth)
            persist_row(path, rows, row, tasks, oauth)
            result = row["error_class"] or ("pass" if row["passed"] else "fail")
            print(f"{arm} {task} {result} {row['seconds']:.1f}s", flush=True)

    async with asyncio.TaskGroup() as group:
        for task in tasks:
            if task not in rows:
                group.create_task(run_one(task))
    assert rows.keys() == set(tasks)


async def watch_host(root, out, done):
    path = out / "host.json"
    total, available = memory_sample()
    baseline = total - available
    previous = json.loads(path.read_text()) if path.exists() else {}
    peak = max(baseline, previous.get("peak_used_bytes", 0))
    last_reported = None
    while True:
        check_disk(root, out)
        total, available = memory_sample()
        peak = max(peak, total - available)
        if peak != last_reported:
            atomic_json(
                path,
                {
                    "first_baseline_used_bytes": previous.get(
                        "first_baseline_used_bytes", baseline
                    ),
                    "peak_used_bytes": peak,
                    "total_bytes": total,
                },
            )
            last_reported = peak
        if done.is_set():
            return
        try:
            await asyncio.wait_for(done.wait(), timeout=1)
        except TimeoutError:
            continue


async def run_pilot(args, tasks):
    from .worker import cleanup, trial_name

    out = CACHE / "runs" / args.run_id
    out.mkdir(mode=0o700, parents=True, exist_ok=True)
    check_disk(docker_root(), out)
    if not stat.S_ISDIR(out.lstat().st_mode) or out.stat().st_mode & 0o077:
        raise PilotError("Run directory must be private and must not be a symlink")
    async with file_lock(out / "run.lock") as lock_fd:
        # Child workers hold the same open file description until they have cleaned up.
        oauth = read_oauth(args.credentials)
        manifest = await freeze_manifest(out / "manifest.json", tasks)
        for arm in ARMS:
            completed = journal(out / arm / "results.jsonl", tasks)
            for task in tasks:
                trial_dir = out / arm / "trials" / task
                if trial_dir.exists() and task not in completed:
                    cleanup(trial_name(manifest["prefix"], task, arm))
                    shutil.rmtree(trial_dir)
        done = asyncio.Event()

        async def run_all(lock_fd):
            async with asyncio.TaskGroup() as group:
                for arm in ARMS:
                    group.create_task(run_arm(args, tasks, arm, out, lock_fd))
            done.set()

        async with asyncio.TaskGroup() as group:
            group.create_task(watch_host(docker_root(), out, done))
            group.create_task(run_all(lock_fd))
        scan_directory(out, oauth)
        scan_directory(out, read_oauth(args.credentials))
        print(f"OAuth output scan passed for {out}")
        check_grades(out, tasks, require_grade=args.smoke)


def check_grades(out, tasks, *, require_grade):
    failures = []
    for arm in ARMS:
        rows = journal(out / arm / "results.jsonl", tasks)
        assert set(rows) == set(tasks)
        failures.extend(
            f"{arm}/{task}"
            for task, row in rows.items()
            if row["error_class"] == "harness"
            or (
                require_grade
                and (row["reward"] is None or row["error_class"] == "infra")
            )
        )
    if failures:
        raise PilotError(
            "Ungraded smoke trials or harness errors: " + ", ".join(failures)
        )


def parser():
    cli = argparse.ArgumentParser(description=__doc__)
    sub = cli.add_subparsers(dest="action", required=True)
    prepare_cli = sub.add_parser(
        "prepare", help="populate the shared Docker image cache"
    )
    run = sub.add_parser("run", help="run or resume a named pilot")
    for cmd in (prepare_cli, run):
        cmd.add_argument(
            "--task", action="append", help="select a task ID (repeatable)"
        )
        cmd.add_argument(
            "--smoke", action="store_true", help="select the three smoke tasks"
        )
    run.add_argument("--run-id", required=True)
    run.add_argument(
        "--n-concurrent", type=int, default=2, help="concurrent trials in each arm"
    )
    run.add_argument(
        "--credentials",
        type=Path,
        default=Path.home() / ".claude" / ".credentials.json",
    )
    run.add_argument(
        "--dry-run",
        action="store_true",
        help="print the frozen task order without starting trials",
    )
    return cli


def issues(error):
    if isinstance(error, BaseExceptionGroup):
        for child in error.exceptions:
            yield from issues(child)
    else:
        yield OAUTH.sub("[redacted]", str(error))


def main():
    args = parser().parse_args()
    try:
        tasks = choose_tasks(args.task, smoke=args.smoke)
        if args.action == "prepare":
            result = asyncio.run(prepare(tasks))
            print(json.dumps(result, indent=2))
            return 1 if result["stopped"] else 0
        elif (
            not re.fullmatch(r"[a-z0-9][a-z0-9-]{0,39}", args.run_id)
            or args.n_concurrent < 1
        ):
            raise PilotError(
                "Use a lowercase run ID of up to 40 characters and positive --n-concurrent"
            )
        elif args.dry_run:
            print(
                json.dumps(
                    {
                        "dataset": DATASET,
                        "revision": REVISION,
                        "tasks": tasks,
                        "arms": ARMS,
                        "excluded": task_catalog()[1],
                    },
                    indent=2,
                )
            )
        else:
            asyncio.run(run_pilot(args, tasks))
    except KeyboardInterrupt:
        return 130
    except (
        ExceptionGroup,
        PilotError,
        OSError,
        subprocess.SubprocessError,
        ValueError,
    ) as error:
        for detail in issues(error):
            print(detail, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
