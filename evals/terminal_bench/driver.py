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

from . import tb4
from .common import (
    ALL_ARMS,
    ARMS,
    CACHE,
    DATASET,
    DATASET_SIZE,
    HARBOR,
    HERE,
    REVISION,
    PilotError,
    arms_for,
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
    tool_versions,
)
from .secrets import codex_oauth, open_codex_auth, read_oauth, redact, scan_directory
from .source import prepare, prepared_images
from .treatment import HAIKU, LUNA, SONNET, TREATMENTS

CODEX_CODE_MODE_HOST = "codex-code-mode-host"


def file_hash(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def toolchain(treatment=HAIKU, aether_binary=None):
    if (treatment == SONNET or treatment.effort == "high") and aether_binary is None:
        raise PilotError(
            f"{treatment.model} runs require --aether-binary with an absolute "
            "branch-built binary path"
        )
    if aether_binary is not None and not aether_binary.is_absolute():
        raise PilotError("--aether-binary must be an absolute path")
    binaries = {}
    for binary, expected in tool_versions(treatment).items():
        found = (
            str(aether_binary)
            if binary == "aether" and aether_binary
            else shutil.which(binary)
        )
        if not found:
            raise PilotError(f"{binary} is required on PATH")
        path = Path(found).resolve(strict=True)
        version = command(str(path), "--version").splitlines()[0]
        if not (binary == "aether" and aether_binary) and not re.search(
            rf"(?<![0-9.]){re.escape(expected)}(?![0-9.])", version
        ):
            raise PilotError(f"Expected {binary} {expected}, got {version}")
        binaries[binary] = {
            "source": path,
            "version": version,
            "sha256": file_hash(path),
        }
    if treatment.cli == LUNA.cli and treatment.effort == "high":
        host = binaries[treatment.cli]["source"].with_name(CODEX_CODE_MODE_HOST)
        if not host.is_file() or not os.access(host, os.X_OK):
            raise PilotError(f"The pinned Codex package must provide executable {host}")
        binaries[CODEX_CODE_MODE_HOST] = {"source": host, "sha256": file_hash(host)}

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
    (engine,) = set(binaries) & {HAIKU.cli, LUNA.cli}
    required = {engine, "aether", "archon"}
    assert required <= binaries.keys() <= required | {CODEX_CODE_MODE_HOST}
    host = binaries.get(CODEX_CODE_MODE_HOST)
    assert host is None or engine == LUNA.cli
    files = {
        Path("inside.py"): HERE / "inside.py",
        Path("common.py"): HERE / "common.py",
        Path("tb_secrets.py"): HERE / "secrets.py",
        Path("treatment.py"): HERE / "treatment.py",
        Path("engine_gate.py"): HERE / "engine_gate.py",
        Path("bin") / engine: HERE / "engine-entry.sh",
        Path("engines") / engine: binaries[engine]["source"],
        Path("evals/aether_client.py"): HERE.parent / "aether_client.py",
        Path("evals/harness_bench_wait.py"): HERE.parent / "harness_bench_wait.py",
        Path("archon_files.py"): HERE / "archon_files.py",
        Path("deadline_recovery.py"): HERE / "deadline_recovery.py",
        Path("wire.py"): HERE / "wire.py",
        Path("token_guard.py"): HERE / "token_guard.py",
        **{
            Path("bin") / name: binaries[name]["source"]
            for name in ("aether", "archon")
        },
        **{
            Path("clients/python") / path.relative_to(sdk.parent): path
            for path in sdk.rglob("*.py")
        },
    }
    host_path = Path("engines") / CODEX_CODE_MODE_HOST
    if host is not None:
        files[host_path] = host["source"]
    assert sdk.is_dir() and Path("clients/python/aether/client.py") in files
    hashes = {str(name): file_hash(source) for name, source in files.items()}
    if host is not None and hashes[str(host_path)] != host["sha256"]:
        raise PilotError("Codex code-mode host changed during toolchain resolution")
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


def harness_hashes():
    files = (
        "common.py",
        "source.py",
        "worker.py",
        "adapter.py",
        "driver.py",
        "secrets.py",
        "treatment.py",
        "tb4.py",
    )
    assert len(files) == len(set(files))
    assert all((HERE / file).is_file() for file in files)
    return {file: file_hash(HERE / file) for file in files}


async def freeze_manifest(
    path,
    tasks,
    model_option,
    subset=None,
    capture_wire=False,
    aether_binary=None,
    arms=None,
    smoke=False,
):
    treatment = TREATMENTS[model_option]
    binaries, python = toolchain(treatment, aether_binary)
    frontier = treatment.effort == "high"
    images = prepared_images(tasks, frontier) if frontier else prepared_images(tasks)
    async with file_lock(CACHE / "tools.lock"):
        bundle = bundle_tools(binaries)
    expected = {
        "dataset": tb4.DATASET if frontier else DATASET,
        "dataset_revision": tb4.REVISION if frontier else REVISION,
        "dataset_size": tb4.DATASET_SIZE if frontier else DATASET_SIZE,
        "tasks": tasks,
        "sampling": {
            "subset": subset,
            "seed": tb4.SEED if frontier else None,
            "strata": {key: list(value) for key, value in tb4.POOLS.items()}
            if frontier
            else None,
        },
        "excluded": {} if frontier else task_catalog()[1],
        "harbor": HARBOR,
        "model": treatment.model,
        "model_option": model_option,
        "effort": treatment.effort,
        "arms": list(arms or arms_for(treatment)),
        "agent_timeout_sec": (1800 if smoke else 5400) if frontier else None,
        "capture_wire": capture_wire,
        "harness_sha256": harness_hashes(),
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
            raise PilotError("Resume requires the same model, tasks, images and tools")
    else:
        prefix = f"tb2-{uuid.uuid4().hex[:20]}"
        atomic_json(path, dict(expected, prefix=prefix))
    return dict(expected, prefix=prefix)


def journal(path, tasks, model=None):
    if not path.exists():
        return {}
    index = {}
    for line in path.read_text().splitlines():
        row = json.loads(line)
        task = row["task"]
        if task not in tasks or task in index:
            raise PilotError(f"Unexpected or duplicate task in {path.name}")
        if model is not None and row.get("model") != model:
            raise PilotError(f"Result for {task} in {path.name} must use {model}")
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


def read_run_auth(args):
    if TREATMENTS[args.model].cli == "claude":
        path = args.credentials or Path.home() / ".claude" / ".credentials.json"
        return read_oauth(path)
    assert TREATMENTS[args.model].cli == "codex"
    home = Path(os.environ.get("CODEX_HOME") or Path.home() / ".codex")
    try:
        path = (args.credentials or home / "auth.json").resolve(strict=True)
    except OSError as error:
        raise PilotError("Codex ChatGPT auth.json was not found") from error
    with open_codex_auth(path) as stream:
        return codex_oauth(stream, path)


async def run_arm(args, tasks, arm, out, lock_fd, *, slots=None):
    path = out / arm / "results.jsonl"
    model = TREATMENTS[args.model].model
    rows = journal(path, tasks, model)
    ordered = asyncio.Lock()
    if slots is None:
        slots = asyncio.Semaphore(args.n_concurrent)

    async def run_one(task):
        async with slots:
            oauth = read_run_auth(args)
            row = await launch_trial(args.run_id, arm, task, lock_fd, ordered, oauth)
            if row.get("model") != model:
                raise PilotError(f"{arm} {task} must use {model}")
            persist_row(path, rows, row, tasks, oauth)
            reject_harness(arm, row, oauth)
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
        oauth = read_run_auth(args)
        manifest = await freeze_manifest(
            out / "manifest.json",
            tasks,
            args.model,
            getattr(args, "subset", None),
            getattr(args, "capture_wire", False),
            getattr(args, "aether_binary", None),
            getattr(args, "arms", None),
            args.smoke or (TREATMENTS[args.model].effort == "high" and len(tasks) == 1),
        )
        print(f"Run {args.run_id} model {manifest['model']}", flush=True)
        for arm in manifest["arms"]:
            completed = journal(out / arm / "results.jsonl", tasks, manifest["model"])
            for row in completed.values():
                reject_harness(arm, row, oauth)
            for task in tasks:
                trial_dir = out / arm / "trials" / task
                if trial_dir.exists() and task not in completed:
                    cleanup(trial_name(manifest["prefix"], task, arm))
                    shutil.rmtree(trial_dir)
        done = asyncio.Event()

        async def run_all(lock_fd):
            slots = (
                {"slots": asyncio.Semaphore(args.n_concurrent)}
                if TREATMENTS[args.model].effort == "high"
                else {}
            )
            async with asyncio.TaskGroup() as group:
                for arm in manifest["arms"]:
                    group.create_task(run_arm(args, tasks, arm, out, lock_fd, **slots))
            done.set()

        async with asyncio.TaskGroup() as group:
            group.create_task(watch_host(docker_root(), out, done))
            group.create_task(run_all(lock_fd))
        scan_directory(out, oauth)
        scan_directory(out, read_run_auth(args))
        print(f"OAuth output scan passed for {out}")
        check_grades(out, tasks, require_grade=args.smoke, arms=manifest["arms"])


def reject_harness(arm, row, oauth):
    assert arm in ALL_ARMS and row["model"] in {t.model for t in TREATMENTS.values()}
    if row["error_class"] == "harness":
        detail = oauth.redact(row["detail"] or "unknown error")
        raise PilotError(
            f"{arm}/{row['task']} harness error for {row['model']}: {detail}"
        )


def check_grades(out, tasks, *, require_grade, arms=ARMS):
    failures = []
    for arm in arms:
        rows = journal(out / arm / "results.jsonl", tasks)
        assert set(rows) == set(tasks)
        failures.extend(
            f"{arm}/{task}"
            for task, row in rows.items()
            if row["error_class"] == "harness"
            or (
                require_grade
                and (
                    row["reward"] is None
                    or row["error_class"] == "infra"
                    or row.get("verification_valid") is False
                )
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
        cmd.add_argument("--model", choices=TREATMENTS, default="haiku")
        cmd.add_argument(
            "--task", action="append", help="select a task ID (repeatable)"
        )
        cmd.add_argument(
            "--smoke", action="store_true", help="select the three smoke tasks"
        )
        cmd.add_argument("--subset", choices=("freehand-12",))
    run.add_argument("--run-id", required=True)
    run.add_argument("--capture-wire", action="store_true")
    run.add_argument("--aether-binary", type=Path)
    run.add_argument("--arm", dest="arms", action="append", choices=ALL_ARMS)
    run.add_argument(
        "--n-concurrent", type=int, default=2, help="concurrent trials in each arm"
    )
    run.add_argument(
        "--credentials",
        type=Path,
        help="existing subscription login file for the selected CLI",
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
        yield redact(str(error))


def print_plan(args, tasks, frontier):
    assert tasks and len(tasks) == len(set(tasks))
    assert args.model in TREATMENTS
    print(
        json.dumps(
            {
                "dataset": tb4.DATASET if frontier else DATASET,
                "revision": tb4.REVISION if frontier else REVISION,
                "model": TREATMENTS[args.model].model,
                "tasks": tasks,
                "sampling": {
                    "subset": args.subset,
                    "seed": tb4.SEED if frontier else None,
                },
                "arms": args.arms or arms_for(TREATMENTS[args.model]),
                "excluded": {} if frontier else task_catalog()[1],
            },
            indent=2,
        )
    )


def main():
    args = parser().parse_args()
    try:
        frontier = TREATMENTS[args.model].effort == "high"
        tasks = (
            tb4.choose_tasks(args.task, smoke=args.smoke, subset=args.subset)
            if frontier
            else choose_tasks(args.task, smoke=args.smoke)
        )
        if args.subset and not frontier:
            raise PilotError("--subset freehand-12 requires a frontier model")
        if args.action == "run" and args.arms:
            valid = {"native", *arms_for(TREATMENTS[args.model])}
            if len(set(args.arms)) != len(args.arms) or not set(args.arms) <= valid:
                raise PilotError("Invalid or duplicate arm selection for model")
        if args.action == "prepare":
            result = asyncio.run(
                prepare(tasks, frontier=True) if frontier else prepare(tasks)
            )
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
            print_plan(args, tasks, frontier)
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
