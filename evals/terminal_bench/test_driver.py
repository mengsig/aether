import asyncio
import json
import os
import shutil
import subprocess
import sys
import time
import uuid
from pathlib import Path
from types import SimpleNamespace

import pytest

from evals.terminal_bench import driver, worker
from evals.terminal_bench.adapter import (
    compose_lifecycle,
    docker_objects,
    finish_cleanup,
)
from evals.terminal_bench.common import (
    ARMS,
    CACHE,
    HERE,
    VERSIONS,
    PilotError,
    choose_tasks,
    command,
    file_lock,
    host_env,
    tool_versions,
)
from evals.terminal_bench.secrets import TOKEN_ENV, OAuth, read_oauth, scan_directory
from evals.terminal_bench.source import image_id
from evals.terminal_bench.treatment import ASTRA, HAIKU
from evals.terminal_bench.worker import pass_flag, valid_ctrf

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


def test_frontier_codex_bundle_freezes_the_pinned_code_mode_host(tmp_path, monkeypatch):
    versions = tool_versions(ASTRA)
    executables = {name: tmp_path / name for name in versions}
    for executable in executables.values():
        executable.touch()
    python = tmp_path / "bin" / "python3.12"
    python.parent.mkdir()
    python.touch()

    def command_version(program, *args):
        if program == "uv":
            assert args == ("python", "find", "--managed-python", "3.12")
            return str(python)
        path = Path(program)
        return "Python 3.12.0" if path == python else versions[path.name]

    monkeypatch.setattr(driver.shutil, "which", lambda name: str(executables[name]))
    monkeypatch.setattr(driver, "command", command_version)
    monkeypatch.setattr(driver, "CACHE", tmp_path / "cache")
    host_name = driver.CODEX_CODE_MODE_HOST
    host = executables["codex"].with_name(host_name)
    with pytest.raises(PilotError, match="pinned Codex package"):
        driver.toolchain(ASTRA, executables["aether"])

    host.write_bytes(b"pinned host")
    host.chmod(0o755)
    binaries, _ = driver.toolchain(ASTRA, executables["aether"])
    assert binaries[host_name] == {"source": host, "sha256": driver.file_hash(host)}
    bundled = driver.bundle_tools(binaries) / "engines" / host_name
    assert bundled.read_bytes() == b"pinned host"
    assert os.access(bundled, os.X_OK)
    assert bundled.with_name("codex").is_file()

    host.write_bytes(b"changed host")
    with pytest.raises(PilotError, match="changed during toolchain resolution"):
        driver.bundle_tools(binaries)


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
    time.sleep(120)
print(json.dumps({{"model": sys.argv[4], "timed_out": False, "tokens": 1, "cost": None, "error_class": None, "detail": token}}))
"""
    (path / "inside.py").write_text(inside)


def make_probe_worker(path):
    # Keep the end-to-end interruption probe independent of package download latency.
    report = {
        "results": {
            "tests": [{"status": "failed"}],
            "summary": {
                "tests": 1,
                "passed": 0,
                "failed": 1,
                "skipped": 0,
                "pending": 0,
                "other": 0,
                "start": 1,
                "stop": 2,
            },
        }
    }
    verifier = (
        "#!/bin/bash\n"
        "printf '0\\n' > /logs/verifier/reward.txt\n"
        f"printf '%s\\n' '{json.dumps(report)}' > /logs/verifier/ctrf.json\n"
    )
    path.write_text(
        f"#!{sys.executable}\n"
        + f"""
from pathlib import Path
import sys
sys.path.insert(0, str(Path.cwd()))
from evals.terminal_bench import worker
assert sys.argv[1:3] == ["-m", "evals.terminal_bench.worker"]
del sys.argv[1:3]
unpack = worker.unpack_task
def unpack_fixture(task, root):
    path = unpack(task, root)
    (path / "tests" / "test.sh").write_text({verifier!r})
    return path
worker.unpack_task = unpack_fixture
raise SystemExit(worker.main())
"""
    )
    path.chmod(0o700)


def start_probe(run_id, bundle, credentials):
    script = """
from pathlib import Path
import sys
from evals.terminal_bench import driver
bundle = Path(sys.argv.pop(1))
sys.executable = str(bundle / "probe-worker")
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
    deadline = time.monotonic() + 65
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
    make_probe_worker(bundle / "probe-worker")
    creds = credentials_file(tmp_path / "credentials.json")
    run_id = f"interrupt-test-{uuid.uuid4().hex[:12]}"
    out = CACHE / "runs" / run_id
    first = start_probe(run_id, bundle, creds)
    resumed = None
    try:
        original = wait_for_interruption_point(first, out)
        first.kill()
        first.communicate(timeout=10)
        stale = out / "archon" / "trials" / PROBE_TASK / "evidence"
        stale.mkdir()
        (stale / "stale.log").write_text("Earlier attempt")
        (bundle / "resume").touch()
        resumed = start_probe(run_id, bundle, creds)
        stdout, stderr = resumed.communicate(timeout=90)
        assert resumed.returncode == 0, (stdout, stderr)
        assert (out / "native" / "results.jsonl").read_bytes() == original
        assert not (stale / "stale.log").exists()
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
                in (
                    out / arm / "trials" / PROBE_TASK / "evidence" / "cli.log"
                ).read_text()
            )
        scan_directory(
            out, OAuth(ENV_TOKEN, (ENV_TOKEN, FILE_TOKEN, FILE_REFRESH, OTHER_TOKEN))
        )
        assert "[redacted]" not in stdout + stderr
    finally:
        stop_probe(first)
        stop_probe(resumed)


def test_smoke_rejects_grade_after_infra_error(tmp_path):
    task = "test-task"
    for arm in ARMS:
        journal = tmp_path / arm / "results.jsonl"
        journal.parent.mkdir()
        journal.write_text(
            json.dumps({"task": task, "reward": 0, "error_class": "infra"}) + "\n"
        )
    with pytest.raises(PilotError, match="Ungraded smoke"):
        driver.check_grades(tmp_path, [task], require_grade=True)
    assert pass_flag(1, "infra") is None
    assert pass_flag(None, "agent") is None
    assert pass_flag(0, "agent") is False


def test_ctrf_validates_completed_report():
    report = {
        "results": {
            "tests": [{"status": "failed"}],
            "summary": {
                "tests": 1,
                "passed": 0,
                "failed": 1,
                "skipped": 0,
                "pending": 0,
                "other": 0,
                "start": 1,
                "stop": 2,
            },
        }
    }
    assert valid_ctrf(json.dumps(report))
    assert not valid_ctrf("")
    assert not valid_ctrf('{"results":')
    report["results"]["tests"][0]["status"] = ""
    assert not valid_ctrf(json.dumps(report))
    report["results"]["tests"][0]["status"] = "passed"
    assert not valid_ctrf(json.dumps(report))
    report["results"]["tests"][0]["status"] = "pending"
    report["results"]["summary"].update(failed=0, pending=1)
    assert not valid_ctrf(json.dumps(report))
    report["results"]["summary"]["tests"] = 2
    assert not valid_ctrf(json.dumps(report))


def test_compose_deadline_reaps_process_group(tmp_path):
    async def check():
        # A descendant owning the pipe would keep communicate alive after killing the shell alone.
        with pytest.raises(TimeoutError):
            await asyncio.wait_for(
                compose_lifecycle(
                    ["sh", "-c", "sleep 10 & wait"], host_env(), tmp_path, 0.05
                ),
                timeout=2,
            )

    started = time.monotonic()
    asyncio.run(check())
    assert time.monotonic() - started < 1


def test_cleanup_finishes_under_repeated_cancellation():
    async def run():
        started, finished = asyncio.Event(), asyncio.Event()

        async def cleanup():
            started.set()
            await asyncio.sleep(0.05)
            finished.set()

        task = asyncio.create_task(finish_cleanup(cleanup()))
        await started.wait()
        for _ in range(2):
            task.cancel()
            await asyncio.sleep(0)
            assert not task.done()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert finished.is_set()

    asyncio.run(asyncio.wait_for(run(), timeout=2))


def make_timeout_launcher(bundle, ignore_deadline):
    make_probe_bundle(bundle)
    for name in (
        "deadline_recovery.py",
        "archon_files.py",
        "common.py",
        "treatment.py",
        "engine_gate.py",
    ):
        shutil.copyfile(HERE / name, bundle / name)
    shutil.copyfile(HERE / "secrets.py", bundle / "tb_secrets.py")
    if not ignore_deadline:
        shutil.copyfile(HERE / "inside.py", bundle / "inside.py")
        make_detached_claude(bundle / "bin" / "claude")
        return
    shutil.copyfile(HERE / "inside.py", bundle / "real_inside.py")
    (bundle / "inside.py").write_text(
        """
if __name__ == "inside":
    from real_inside import *
else:
    import json, subprocess, sys, time
    from pathlib import Path

    token = sys.stdin.readline().strip()
    state = Path("/var/tmp/tb-probe")
    logs = Path("/tmp/tb-logs")
    control = Path("/tmp/tb-logs-control")
    for directory in (state, logs, control):
        directory.mkdir()
    (control / "active.json").write_text(json.dumps({
        "state": str(state), "workspace": str(Path.cwd()), "arm": "native", "model": sys.argv[4],
    }))
    (logs / "trajectory.jsonl").write_text(json.dumps({
        "type": "result", "modelUsage": {"claude-haiku-5-5": {"inputTokens": 42}},
    }) + "\\n")
    (logs / "cli.log").write_text("CLI before cutoff " + token)
    Path("/app/workspace-writes").write_text("before cutoff\\n")
    subprocess.Popen(
        ["sh", "-c", "while :; do echo write >> /app/workspace-writes; sleep .1; done"],
        start_new_session=True,
    )
    print("launcher before cutoff " + token, flush=True)
    with Path("/app/launcher-writes").open("w") as writes:
        for _ in range(150):
            writes.write("write\\n")
            writes.flush()
            time.sleep(.1)
""",
        encoding="utf-8",
    )


def make_detached_claude(binary):
    assert binary.is_file()
    binary.write_text(
        """#!/opt/tb-python/bin/python3.12
import json, os, subprocess, sys, time
from pathlib import Path
if sys.argv[1:] == ["--version"]:
    print("claude 2.1.339")
    sys.exit(0)
print("CLI before cutoff " + os.environ["CLAUDE_CODE_OAUTH_TOKEN"], file=sys.stderr, flush=True)
print(json.dumps({"type": "assistant", "message": {
    "id": "partial", "model": "claude-haiku-5-5", "usage": {"input_tokens": 42},
}}), flush=True)
subprocess.Popen(
    ["sh", "-c", "while :; do echo write >> /app/workspace-writes; sleep .1; done"],
    start_new_session=True, stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
)
with Path("/app/launcher-writes").open("w") as writes:
    for _ in range(150):
        writes.write("write\\n")
        writes.flush()
        time.sleep(.1)
""",
        encoding="utf-8",
    )
    assert os.access(binary, os.X_OK)


def timeout_task(root, image):
    (root / "environment").mkdir(parents=True)
    (root / "tests").mkdir()
    (root / "instruction.md").write_text("Synthetic timeout check\n")
    (root / "task.toml").write_text(
        "[agent]\ntimeout_sec = 3\n[verifier]\ntimeout_sec = 5\n"
        f'[environment]\ndocker_image = "{image}"\n'
    )
    (root / "tests" / "test.sh").write_text(
        """#!/bin/sh
set -eu
before=$(wc -l /app/workspace-writes /app/launcher-writes)
sleep 0.7
test "$(wc -l < /app/workspace-writes)" -gt 1
test "$before" = "$(wc -l /app/workspace-writes /app/launcher-writes)"
printf 'Workspace stable throughout verification\\n'
echo 1 > /logs/verifier/reward.txt
printf '%s\\n' '{"results":{"tests":[{"status":"passed"}],"summary":{"tests":1,"passed":1,"failed":0,"skipped":0,"pending":0,"other":0,"start":1,"stop":2}}}' > /logs/verifier/ctrf.json
"""
    )


@pytest.mark.skipif(
    os.environ.get("RUN_TB2_DOCKER_TEST") != "1",
    reason="requires prepared smoke images",
)
@pytest.mark.parametrize(
    "ignore_deadline", [True, False], ids=["harbor-cutoff", "launcher-cutoff"]
)
def test_docker_timeout_stops_launcher_before_grading(
    tmp_path, monkeypatch, ignore_deadline
):
    image = "alexgshaw/custom-memory-heap-crash:20251031"
    digest = image_id(image)
    assert digest is not None, "prepare the smoke image before the timeout test"
    root = tmp_path / "task"
    timeout_task(root, image)
    bundle = tmp_path / "bundle"
    make_timeout_launcher(bundle, ignore_deadline)
    python = command("uv", "python", "find", "--managed-python", "3.12")
    manifest = {
        "prefix": f"tb2-{uuid.uuid4().hex[:20]}",
        "model": HAIKU.model,
        "model_option": "haiku",
        "bundle": str(bundle),
        "python": {"path": str(Path(python).resolve().parents[1])},
        "images": {PROBE_TASK: {"id": digest}},
    }
    monkeypatch.setattr(worker, "unpack_task", lambda task, directory: root)
    args = SimpleNamespace(arm="native", task=PROBE_TASK)
    oauth = OAuth(ENV_TOKEN, (ENV_TOKEN,))
    try:
        run = worker.run_harbor(args, oauth, manifest, tmp_path, interrupted=None)
        # This cap includes Docker startup and cleanup around the 3-second deadline.
        row = asyncio.run(asyncio.wait_for(run, timeout=45))
        out = tmp_path / "retained"
        assert row["error_class"] == "agent", row
        assert "AgentTimeoutError" in row["detail"]
        assert row["passed"] and row["tokens"] == 42
        assert "Workspace stable" in (out / "verifier.log").read_text()
        launcher_log = (out / "launcher.log").read_text()
        if ignore_deadline:
            assert "launcher before cutoff [redacted]" in launcher_log
        else:
            logged = json.loads(launcher_log)
            assert logged["timed_out"] and logged["tokens"] == 42
        assert "CLI before cutoff [redacted]" in (out / "cli.log").read_text()
        assert "42" in (out / "trajectory.jsonl").read_text()
        scan_directory(out, oauth)
    finally:
        worker.cleanup(worker.trial_name(manifest["prefix"], PROBE_TASK, args.arm))
