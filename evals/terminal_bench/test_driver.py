import asyncio
import json
import os
import subprocess
import sys
import time
import uuid

import pytest

from . import driver
from .adapter import docker_objects
from .common import ARMS, CACHE, VERSIONS, PilotError, choose_tasks, file_lock, host_env
from .secrets import TOKEN_ENV, OAuth, read_oauth, scan_directory

ENV_TOKEN = "sk-ant-oat01-synthetic-environment-credential"
FILE_TOKEN = "sk-ant-oat01-synthetic-file-credential"
FILE_REFRESH = "synthetic-refresh-credential"
OTHER_TOKEN = "sk-ant-ort01-synthetic-unknown-credential"
PROBE_TASK = "custom-memory-heap-crash"


def credentials_file(path):
    path.write_text(
        json.dumps(
            {"claudeAiOauth": {"accessToken": FILE_TOKEN, "refreshToken": FILE_REFRESH}}
        ),
        encoding="utf-8",
    )
    return path


def test_task_catalog_refuses_explicit_exclusions():
    selected = choose_tasks()
    assert len(selected) == 83
    assert len(choose_tasks(smoke=True)) == 3
    assert choose_tasks([selected[-1], selected[0], selected[-1]]) == [
        selected[0],
        selected[-1],
    ]
    with pytest.raises(PilotError, match="Excluded task"):
        choose_tasks(["vulnerable-secret"])


def test_real_secrets_are_disallowed_as_api_keys(tmp_path):
    path = credentials_file(tmp_path / "credentials.json")
    with pytest.raises(PilotError, match="OAuth"):
        read_oauth(path, {TOKEN_ENV: "sk-ant-api03-synthetic-api-key"})
    assert read_oauth(path, {}).access == FILE_TOKEN
    assert read_oauth(path, {TOKEN_ENV: ENV_TOKEN}).access == ENV_TOKEN


def test_atomic_journal_redacts_env_file_and_other_oauth(tmp_path):
    path = credentials_file(tmp_path / "credentials.json")
    oauth = read_oauth(path, {TOKEN_ENV: ENV_TOKEN})
    tasks = ["first", "second"]
    result = tmp_path / "out" / "results.jsonl"
    rows = {}
    second = {
        "task": "second",
        "error_class": "agent",
        "detail": f"{ENV_TOKEN} {FILE_TOKEN} {OTHER_TOKEN}",
    }
    driver.persist_row(result, rows, second, tasks, oauth)
    driver.persist_row(
        result,
        rows,
        {"task": "first", "error_class": None, "detail": FILE_REFRESH},
        tasks,
        oauth,
    )
    restored = driver.journal(result, tasks)
    assert list(restored) == tasks
    assert restored["first"]["detail"] == "[redacted]"
    assert restored["second"]["detail"] == "[redacted] [redacted] [redacted]"
    scan_directory(result.parent, oauth)


def test_run_lock_blocks_new_owner(tmp_path):
    async def check():
        path = tmp_path / "run.lock"
        async with file_lock(path) as fd:
            assert fd >= 0
            with pytest.raises(PilotError, match="Another operation"):
                async with file_lock(path, wait=False):
                    pytest.fail("Blocking lock was granted to a second opener")
        async with file_lock(path, wait=False) as fd:
            assert fd >= 0

    asyncio.run(check())


def make_probe_bundle(path):
    (path / "bin").mkdir(parents=True)
    for binary, version in VERSIONS.items():
        executable = path / "bin" / binary
        executable.write_text(f"#!/bin/sh\nprintf '%s\\n' '{binary} {version}'\n")
        executable.chmod(0o755)
    inside = f"""
import json, pathlib, sys, time
token = sys.stdin.readline().strip()
assert token == {ENV_TOKEN!r}
log = pathlib.Path("/tmp/tb-logs")
log.mkdir(exist_ok=True)
(log / "cli.log").write_text(" ".join([token, {FILE_TOKEN!r}, {FILE_REFRESH!r}]))
(log / "trajectory.jsonl").write_text(json.dumps({{"known": token, "unknown": {OTHER_TOKEN!r}}}))
if sys.argv[1] != "native" and not pathlib.Path("/opt/tb/resume").exists():
    time.sleep(55)
print(json.dumps({{"tokens": 1, "cost": None, "error_class": None, "detail": token}}))
"""
    (path / "inside.py").write_text(inside)


def start_probe(run_id, bundle, credentials):
    script = """
from pathlib import Path
import sys
from evals.terminal_bench import driver
bundle = Path(sys.argv.pop(1))
driver.bundle_tools = lambda binaries: bundle
raise SystemExit(driver.main())
"""
    return subprocess.Popen(
        [
            sys.executable,
            "-c",
            script,
            str(bundle),
            "run",
            "--run-id",
            run_id,
            "--task",
            PROBE_TASK,
            "--n-concurrent",
            "1",
            "--credentials",
            str(credentials),
        ],
        env=dict(host_env(), **{TOKEN_ENV: ENV_TOKEN}),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )


def trial_projects(out):
    prefix = json.loads((out / "manifest.json").read_text())["prefix"]
    assert prefix.startswith("tb2-") and len(prefix) == 24
    return {arm: f"{prefix}-{arm}-{PROBE_TASK}__env" for arm in ARMS}


def wait_for_interruption_point(process, out):
    deadline = time.monotonic() + 45
    first = out / "native" / "results.jsonl"
    while time.monotonic() < deadline:
        if process.poll() is not None:
            stdout, stderr = process.communicate()
            pytest.fail(
                f"Probe driver exited early with {process.returncode}: {stdout} {stderr}"
            )
        if first.is_file() and docker_objects(
            "container", trial_projects(out)["archon"]
        ):
            return first.read_bytes()
        time.sleep(0.2)
    pytest.fail("Probe did not reach a live trial and one completed journal row")


def stop_probe(process):
    if process is not None and process.poll() is None:
        process.send_signal(2)
        process.communicate(timeout=50)


@pytest.mark.skipif(
    os.environ.get("RUN_TB2_DOCKER_TEST") != "1",
    reason="requires prepared smoke images",
)
def test_docker_interrupt_replays_only_missing(tmp_path):
    bundle = tmp_path / "bundle"
    make_probe_bundle(bundle)
    creds = credentials_file(tmp_path / "credentials.json")
    run_id = f"interrupt-test-{uuid.uuid4().hex[:12]}"
    out = CACHE / "runs" / run_id
    first = start_probe(run_id, bundle, creds)
    resumed = None
    try:
        original = wait_for_interruption_point(first, out)
        first.kill()
        first.communicate(timeout=10)
        (bundle / "resume").touch()
        resumed = start_probe(run_id, bundle, creds)
        stdout, stderr = resumed.communicate(timeout=60)
        assert resumed.returncode == 0, (stdout, stderr)
        assert (out / "native" / "results.jsonl").read_bytes() == original
        for arm, project in trial_projects(out).items():
            rows = driver.journal(out / arm / "results.jsonl", [PROBE_TASK])
            assert rows.keys() == {PROBE_TASK}
            assert rows[PROBE_TASK]["reward"] is not None, rows[PROBE_TASK]
            assert all(
                not docker_objects(kind, project)
                for kind in ("container", "network", "volume")
            )
            assert (
                "[redacted]"
                in (out / arm / "trials" / PROBE_TASK / "cli.log").read_text()
            )
        scan_directory(
            out, OAuth(ENV_TOKEN, (ENV_TOKEN, FILE_TOKEN, FILE_REFRESH, OTHER_TOKEN))
        )
        assert "[redacted]" not in stdout + stderr
    finally:
        stop_probe(first)
        stop_probe(resumed)
