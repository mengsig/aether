"""Luna routing and authentication tests with synthetic credentials."""

import asyncio
import base64
import hashlib
import io
import json
import os
import socket
import stat
import subprocess
import sys
import time
import tomllib
import traceback
import uuid
from contextlib import ExitStack, chdir, contextmanager, redirect_stdout
from pathlib import Path
from types import SimpleNamespace

import pytest

from evals.terminal_bench import (
    adapter,
    deadline_recovery,
    driver,
    engine_gate,
    inside,
    worker,
)
from evals.terminal_bench.adapter import (
    AdmittedDocker,
    ContainerUnavailable,
    InstalledArm,
)
from evals.terminal_bench.common import PilotError, command
from evals.terminal_bench.secrets import CredentialUnavailable, scan_directory
from evals.terminal_bench.source import image_id
from evals.terminal_bench.treatment import CODEX_AUTH_MOUNT, HAIKU, LUNA

ACCOUNT_ID = "11111111-2222-4333-8444-555555555555"
CLAIM_ID = "synthetic-codex-claim-account"
REFRESH = "synthetic_codex_refresh_never_issued"
FAKE_KEY = "sk-proj-synthetic-only-never-issued"
IMAGE = "alexgshaw/custom-memory-heap-crash:20251031"


def encode_claims(claims):
    payload = base64.urlsafe_b64encode(json.dumps(claims).encode()).decode().rstrip("=")
    return f"eyJhbGciOiJub25lIn0.{payload}.synthetic-signature"


@pytest.fixture
def auth_fixture(tmp_path):
    auth = {
        "auth_mode": "chatgpt",
        "OPENAI_API_KEY": None,
        "tokens": {
            "access_token": encode_claims({"sub": "synthetic"}),
            "id_token": encode_claims(
                {"https://api.openai.com/auth": {"chatgpt_account_id": CLAIM_ID}}
            ),
            "refresh_token": REFRESH,
            "account_id": ACCOUNT_ID,
        },
    }
    path = tmp_path / "auth.json"
    path.write_text(json.dumps(auth))
    path.chmod(0o600)
    return path, auth


def test_run_selects_one_model_and_dry_run_needs_no_login(capsys, monkeypatch):
    parser = driver.parser()
    assert parser.parse_args(["run", "--run-id", "default"]).model == "haiku"
    args = [
        "driver",
        "run",
        "--run-id",
        "probe",
        "--model",
        "luna",
        "--task",
        "log-summary-date-ranges",
        "--dry-run",
    ]
    monkeypatch.setattr(sys, "argv", args)
    monkeypatch.setattr(
        driver, "read_run_auth", lambda selection: pytest.fail("Dry run read auth")
    )
    assert driver.main() == 0
    output = json.loads(capsys.readouterr().out)
    assert output["model"] == LUNA.model
    assert output["arms"] == ["native", "aether", "archon"]
    assert output["tasks"] == ["log-summary-date-ranges"]


def test_codex_oauth_redacts_tokens_and_account_ids(
    auth_fixture, tmp_path, monkeypatch
):
    path, auth = auth_fixture
    monkeypatch.setenv("CODEX_HOME", str(path.parent))
    monkeypatch.setenv("OPENAI_API_KEY", FAKE_KEY)
    oauth = driver.read_run_auth(SimpleNamespace(model="luna", credentials=None))
    secrets = (*auth["tokens"].values(), CLAIM_ID)
    assert oauth.access is None and oauth.codex_source == path
    assert json.loads(oauth.pipe_message()) == str(path)
    for secret in secrets:
        assert secret not in oauth.pipe_message().decode()
        assert oauth.redact(f"prefix {secret} suffix") == "prefix [redacted] suffix"
        with pytest.raises(PilotError, match="prefix remains"):
            oauth.verify(secret[:22])
    out = tmp_path / "results" / "results.jsonl"
    row = {
        "task": "first",
        "model": LUNA.model,
        "error_class": None,
        "detail": " ".join(secrets),
    }
    driver.persist_row(out, {}, row, ["first"], oauth)
    scan_directory(out.parent, oauth)
    stored = driver.journal(out, ["first"], LUNA.model)["first"]
    assert stored["detail"] == " ".join(["[redacted]"] * len(secrets))
    assert stored["model"] == LUNA.model


@pytest.mark.parametrize(
    "change", [{"auth_mode": "apikey"}, {"OPENAI_API_KEY": FAKE_KEY}]
)
def test_codex_api_credentials_rejected_without_echoing(auth_fixture, change):
    path, auth = auth_fixture
    path.write_text(json.dumps(dict(auth, **change)))
    with pytest.raises(PilotError, match="Codex ChatGPT OAuth") as rejected:
        driver.read_run_auth(SimpleNamespace(model="luna", credentials=path))
    assert FAKE_KEY not in str(rejected.value)


def test_codex_mount_must_match_validated_login(auth_fixture, monkeypatch):
    path, auth = auth_fixture
    digest = hashlib.sha256(path.read_bytes()).hexdigest().encode() + b"\n"
    monkeypatch.setattr(inside, "CODEX_AUTH_MOUNT", path)
    checked = inside.read_trial_auth(LUNA, io.BytesIO(digest))
    assert checked.codex_source == path and checked.access is None
    path.write_text(json.dumps(dict(auth, last_refresh="2026-01-01T00:00:00Z")))
    with pytest.raises(inside.TrialError, match="changed before mount validation"):
        inside.read_trial_auth(LUNA, io.BytesIO(digest))


def test_deadline_recovery_revalidates_login_before_using_finished_receipt(
    auth_fixture, tmp_path, monkeypatch
):
    path, auth = auth_fixture
    monkeypatch.setattr(inside, "CODEX_AUTH_MOUNT", path)
    monkeypatch.setattr(inside, "LOG_DIR", tmp_path / "logs")
    inside.control_dir().mkdir()
    finished = inside.control_dir() / "complete.json"
    receipt = inside.outcome(category="agent", treatment=LUNA, timed_out=True)
    inside.write_control(finished, receipt)
    fingerprint = hashlib.sha256(path.read_bytes()).hexdigest().encode() + b"\n"
    assert deadline_recovery.recover("native", LUNA, io.BytesIO(fingerprint)) == receipt
    rotate_login(path, auth)
    with pytest.raises(inside.TrialError, match="changed before mount validation"):
        deadline_recovery.recover("native", LUNA, io.BytesIO(fingerprint))


def test_codex_auth_is_only_a_read_only_runtime_mount(
    auth_fixture, tmp_path, monkeypatch
):
    path, auth = auth_fixture
    monkeypatch.setattr(driver, "CACHE", tmp_path / "cache")
    binaries = {}
    for name in ("codex", "aether", "archon"):
        executable = tmp_path / name
        executable.write_text("#!/bin/sh\nexit 0\n")
        binaries[name] = {"source": executable}
    bundle = driver.bundle_tools(binaries)
    task = tmp_path / "task"
    build_context = task / "environment"
    build_context.mkdir(parents=True)
    (build_context / "Dockerfile").write_text("FROM scratch\n")
    with (
        worker.worker_oauth(LUNA, str(path)) as oauth,
        worker.stage_codex_login(oauth, tmp_path) as trial_oauth,
    ):
        config = worker.trial_config(
            task,
            "tb2-fixture",
            tmp_path,
            bundle,
            tmp_path / "python",
            LUNA,
        )
        worker.write_agent_overlay(config, trial_oauth)
        copy = trial_oauth.codex_mount_source
        overlay = config.environment.extra_docker_compose[0].read_text()
        (mount,) = json.loads(overlay)["services"]["main"]["volumes"]
        assert mount == {
            "type": "bind",
            "source": str(copy),
            "target": str(CODEX_AUTH_MOUNT),
            "read_only": True,
            "bind": {"create_host_path": False},
        }
        assert stat.S_IMODE(copy.parent.stat().st_mode) == 0o700
        assert stat.S_IMODE(copy.stat().st_mode) == 0o444
        assert stat.S_IMODE(path.stat().st_mode) == 0o600
        assert copy.read_bytes() == path.read_bytes() and not copy.samefile(path)
        private = (*auth["tokens"].values(), str(path), oauth.codex_sha256)
        assert all(
            value not in config.model_dump_json() for value in (*private, str(copy))
        )
        assert all(value not in overlay for value in private)
    assert not copy.parent.exists()
    for directory in (bundle, build_context):
        for file in directory.rglob("*"):
            if file.is_file():
                assert all(
                    secret.encode() not in file.read_bytes()
                    for secret in auth["tokens"].values()
                )
    assert sorted(path.name for path in (bundle / "bin").iterdir()) == [
        "aether",
        "archon",
        "codex",
    ]


def test_compose_disallows_trial_builds():
    environment = AdmittedDocker.__new__(AdmittedDocker)
    with pytest.raises(ContainerUnavailable, match="Trial builds are disabled"):
        asyncio.run(environment._run_docker_compose_command(["build"]))


def test_codex_teardown_revokes_copy_even_if_mount_still_references_it(
    auth_fixture, tmp_path
):
    path, _ = auth_fixture
    with ExitStack() as mount, worker.worker_oauth(LUNA, str(path)) as oauth:
        with worker.stage_codex_login(oauth, tmp_path) as trial_oauth:
            copy = trial_oauth.codex_mount_source
            mounted_file = mount.enter_context(copy.open("rb"))
            assert copy.stat().st_size > 0
        assert not copy.parent.exists()
        assert mounted_file.read() == b""
        assert path.stat().st_size > 0


@pytest.mark.parametrize("readable", [True, False])
def test_codex_mount_is_checked_as_non_root_before_launch(
    auth_fixture, tmp_path, monkeypatch, readable
):
    path, _ = auth_fixture
    with (
        worker.worker_oauth(LUNA, str(path)) as oauth,
        worker.stage_codex_login(oauth, tmp_path) as trial_oauth,
    ):
        copy = trial_oauth.codex_mount_source
        mount = {
            "Destination": str(CODEX_AUTH_MOUNT),
            "Source": str(copy),
            "Type": "bind",
            "RW": False,
        }
        monkeypatch.setattr(adapter, "container_id", lambda *_: "a" * 64)
        monkeypatch.setattr(adapter, "command", lambda *_: json.dumps([mount]))
        observations = []

        async def exec_probe(cid, args, *, user=None):
            observations.append(user)
            if len(observations) == 1:
                assert user == 65534 and args[-1] == str(CODEX_AUTH_MOUNT)
                assert copy.stat().st_mode & stat.S_IROTH
                assert not copy.stat().st_mode & (
                    stat.S_IWUSR | stat.S_IWGRP | stat.S_IWOTH
                )
                return (0 if readable else 1), copy.read_text()
            return 0, ""

        monkeypatch.setattr(adapter, "pipe_exec", exec_probe)
        monkeypatch.setattr(adapter, "tool_versions", lambda _: {})
        trial = InstalledArm.__new__(InstalledArm)
        trial.configure(
            "native", trial_oauth, "image", 5, tmp_path, path, treatment=LUNA
        )
        env = AdmittedDocker.__new__(AdmittedDocker)
        env.session_id, env.default_user = "tb2-probe__env", 65534
        if readable:
            asyncio.run(trial.setup(env))
            assert observations == [65534, 0]
            assert (tmp_path / "setup.log").read_text() == ""
        else:
            with pytest.raises(
                CredentialUnavailable, match="unreadable by the task's agent user"
            ):
                asyncio.run(trial.setup(env))
            assert observations == [65534]
            assert not (tmp_path / "setup.log").exists()


def test_codex_runtime_path_and_contents_are_redacted_at_output_boundaries(
    auth_fixture, tmp_path, monkeypatch
):
    path, auth = auth_fixture
    retained = tmp_path / "retained"
    retained.mkdir()
    results = tmp_path / "results.jsonl"
    with (
        worker.worker_oauth(LUNA, str(path)) as oauth,
        worker.stage_codex_login(oauth, tmp_path) as trial_oauth,
    ):
        copy = trial_oauth.codex_mount_source
        private = (
            str(copy),
            str(path),
            str(CODEX_AUTH_MOUNT),
            trial_oauth.codex_sha256,
            *auth["tokens"].values(),
        )
        diagnostic = f"mount error for {copy} and {path} at {CODEX_AUTH_MOUNT}\n{copy.read_text()}\n{trial_oauth.codex_sha256}"

        async def failed_compose(*args, **kwargs):
            raise RuntimeError(diagnostic)

        monkeypatch.setattr(
            adapter.DockerEnvironment, "_run_docker_compose_command", failed_compose
        )
        env = AdmittedDocker.__new__(AdmittedDocker)
        env.redact_compose_output = trial_oauth.redact
        with pytest.raises(RuntimeError, match="mount error for ") as error:
            asyncio.run(env._run_docker_compose_command(["stop", "main"]))
        trial_oauth.verify("".join(traceback.format_exception(error.value)))
        trial = InstalledArm.__new__(InstalledArm)
        trial.configure(
            "native", trial_oauth, "image", 5, retained, path, treatment=LUNA
        )
        trial.save("harbor-error.log", diagnostic)
        worker.seal_artifacts(retained, tmp_path / "evidence", trial_oauth)
        row = {"task": "probe", "error_class": "infra", "detail": diagnostic}
        driver.persist_row(results, {}, row, ["probe"], trial_oauth)
        for output in (results, tmp_path / "evidence" / "harbor-error.log"):
            text = output.read_text()
            assert "mount error for [redacted] and [redacted] at [redacted]" in text
            assert all(value not in text for value in private)
        scan_directory(tmp_path / "evidence", trial_oauth)
    assert not copy.exists()


def install_fake_codex(
    directory, models, reported_model, python=sys.executable, *, stall=False
):
    binary = directory / "codex"
    binary.write_text(
        f"""#!{python}
import json, os, sys, time, tomllib
from pathlib import Path
if sys.argv[1:] == ['--version']:
    print('codex-cli 0.175.0')
    sys.exit(0)
if sys.argv[1:] == ['debug', 'models', '--bundled']:
    assert 'CODEX_HOME' not in os.environ
    print(json.dumps({{'models': {models!r}}}))
    sys.exit(0)

assert sys.argv[1] == 'exec' and '--json' in sys.argv and '--ephemeral' not in sys.argv
assert sys.argv[sys.argv.index('--model') + 1] == {LUNA.model!r}
assert 'model_reasoning_effort="low"' in sys.argv
assert sys.stdin.buffer.read() == b'Synthetic task'
assert not set(os.environ) & {{'OPENAI_API_KEY', 'CODEX_ACCESS_TOKEN', 'CLAUDE_CODE_OAUTH_TOKEN'}}
home = Path(os.environ['CODEX_HOME'])
config = tomllib.loads((home / 'config.toml').read_text())
assert config['forced_login_method'] == 'chatgpt'
assert config['model'] == {LUNA.model!r}
assert [m['slug'] for m in json.loads(Path(config['model_catalog_json']).read_text())['models']] == [{LUNA.model!r}]
assert (home / 'auth.json').is_symlink()
if (home / 'auth.json').readlink() == Path({str(CODEX_AUTH_MOUNT)!r}):
    try:
        fd = os.open(home / 'auth.json', os.O_WRONLY)
    except OSError:
        pass
    else:
        os.close(fd)
        raise AssertionError('Codex auth mount was writable')
auth = json.loads((home / 'auth.json').read_text())
print(auth['tokens']['refresh_token'], file=sys.stderr)
print(json.dumps({{'type': 'thread.started', 'model': {reported_model!r}, 'account': auth['tokens']['account_id']}}))
usage = {{'input_tokens': 8, 'cached_input_tokens': 3, 'cache_write_input_tokens': 4, 'output_tokens': 2}}
print(json.dumps({{'type': 'turn.completed', 'usage': usage}}))
sessions = home / 'sessions'
sessions.mkdir()
records = [
    {{'type': 'event_msg', 'payload': {{'type': 'token_count', 'info': {{'total_token_usage': usage}}}}}},
    {{'type': 'response_item', 'payload': {{'type': 'function_call', 'call_id': 'one'}}}},
]
(sessions / 'rollout-fake.jsonl').write_text(''.join(json.dumps(record) + '\\n' for record in records))
Path('fake-agent-ran').touch()
if {stall!r}:
    time.sleep(30)
""",
        encoding="utf-8",
    )
    binary.chmod(0o700)


@pytest.mark.parametrize(
    "available, reported, error",
    [
        (True, LUNA.model, None),
        (False, LUNA.model, "must advertise"),
        (True, "unselected-model", "outside the pilot treatment"),
    ],
)
def test_native_uses_only_pinned_codex_model(
    auth_fixture, tmp_path, monkeypatch, available, reported, error
):
    auth_path, auth = auth_fixture
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    models = [{"slug": "unselected-model"}]
    if available:
        models.append({"slug": LUNA.model})
    install_fake_codex(bin_dir, models, reported)
    logs = tmp_path / "logs"
    instruction = tmp_path / "instruction.md"
    instruction.write_bytes(b"Synthetic task")
    monkeypatch.chdir(tmp_path)
    monkeypatch.setattr(inside, "BIN", bin_dir)
    monkeypatch.setattr(inside, "LOG_DIR", logs)
    monkeypatch.setattr(inside, "STATE_DIR", tmp_path)
    monkeypatch.setattr(inside, "CODEX_STATE_DIR", tmp_path)
    monkeypatch.setattr(inside, "CODEX_AUTH_MOUNT", auth_path)
    monkeypatch.setenv("OPENAI_API_KEY", FAKE_KEY)
    output = io.StringIO()
    with redirect_stdout(output):
        inside.main(
            ["native", str(instruction), str(time.monotonic() + 3), LUNA.model],
            io.BytesIO(
                hashlib.sha256(auth_path.read_bytes()).hexdigest().encode() + b"\n"
            ),
        )
    result = json.loads(output.getvalue())
    assert result["model"] == LUNA.model
    assert (tmp_path / "fake-agent-ran").exists() == available
    if error:
        assert result["error_class"] == "harness" and error in result["detail"]
    else:
        assert result["error_class"] is None and result["tokens"] == 14
        assert result["token_breakdown"] == {
            "input": 5,
            "output": 2,
            "cache_read": 3,
            "cache_write": 4,
        }
        assert (result["model_turns"], result["tool_calls"]) == (1, 1)
        for log in logs.iterdir():
            content = log.read_text()
            assert all(secret not in content for secret in auth["tokens"].values())
            if log.name == "cli.log":
                assert "[redacted]" in content


@pytest.fixture
def luna_trial(tmp_path):
    state, logs = (tmp_path / name for name in ("state", "logs"))
    state.mkdir()
    logs.mkdir()
    instruction = tmp_path / "instruction.md"
    instruction.write_text("Synthetic task")
    return inside.Trial(
        tmp_path,
        instruction,
        time.monotonic() + 3,
        state,
        logs,
        inside.child_environment(state, {}),
        None,
        LUNA,
    )


def test_aether_creates_only_a_luna_leaf(luna_trial, monkeypatch):
    class Client:
        def __init__(self, address):
            assert address == luna_trial.env["AETHER_SOCKET"]

        def subscribe(self):
            pass

        def request(self, request):
            assert request["model"] == LUNA.model_ref()
            assert request["start"] and request["config"]["leaf"]
            assert request["config"]["effort"] == "low"
            return {"data": {"id": "agent"}}

        def close(self):
            pass

    @contextmanager
    def daemon(trial, tool, address):
        assert trial is luna_trial and tool == "aether"
        config = Path(trial.env["AETHER_CONFIG_DIR"]) / "config.toml"
        model = tomllib.loads(config.read_text())["model"]
        assert model["default"] == model["compactor"] == LUNA.ref
        with socket.socket(socket.AF_UNIX) as server:
            with chdir(address.parent):
                server.bind(address.name)
            yield

    monkeypatch.setattr(inside, "daemon", daemon)
    monkeypatch.setitem(
        sys.modules,
        "aether_client",
        SimpleNamespace(
            AetherClient=Client,
            AetherError=RuntimeError,
            protocol=SimpleNamespace(create_agent=lambda **request: request),
        ),
    )
    monkeypatch.setitem(
        sys.modules,
        "harness_bench_wait",
        SimpleNamespace(
            wait_for_run_terminal=lambda client, agent, timeout: (
                "completed",
                None,
                None,
            ),
        ),
    )
    inside.aether(luna_trial)


def test_archon_pins_stage_workers_reviewers_and_orchestrator(luna_trial):
    data, address, plan = inside.configure_archon(luna_trial)
    config = Path(luna_trial.env["ARCHON_CONFIG_DIR"])
    settings = tomllib.loads((config / "config.toml").read_text())
    assert settings["orchestrator"]["model"] == LUNA.ref
    assert settings["models"]["allow"] == [LUNA.ref]
    pin = [{"model": LUNA.ref, "effort": "low"}]
    assert json.loads(plan.read_text()) == {
        "build": pin,
        "build.workers": pin,
        "build.review": pin,
    }
    dedicated = config / "aether"
    dedicated.mkdir()
    inside.write_aether_model_config(dedicated, HAIKU)
    with (
        pytest.raises(inside.TreatmentMismatch, match="must pin codex/gpt-6-luna"),
        inside.archon_daemons(luna_trial, data, address),
    ):
        pytest.fail("A daemon started with the wrong model")


@pytest.mark.parametrize("treatment", [HAIKU, LUNA])
def test_gate_requires_explicit_cli_pin(treatment):
    args = ["--model", treatment.model]
    engine_gate.check_cli_model(args, treatment)
    with pytest.raises(engine_gate.ModelRefused, match=treatment.ref):
        engine_gate.check_cli_model([], treatment)
    with pytest.raises(engine_gate.ModelRefused, match=treatment.ref):
        engine_gate.check_cli_model([*args, "--model=another-model"], treatment)


@pytest.mark.parametrize(
    "args, passes",
    [
        (["auth", "status"], True),
        (["auth", "login"], False),
        (["auth", "logout"], False),
        (["auth", "setup-token"], False),
        (["auth", "status", "--foo"], False),
        (["-p", "Synthetic task"], False),
    ],
)
def test_gate_passes_only_the_claude_auth_probe(monkeypatch, capsys, args, passes):
    executed = []
    monkeypatch.setattr(engine_gate.os, "execv", lambda *call: executed.append(call))
    binary = engine_gate.ENGINES / "claude"
    if passes:
        engine_gate.main(["claude", *args])
        assert executed == [(binary, [str(binary), *args])]
    else:
        assert engine_gate.main(["claude", *args]) == 2
        assert not executed and HAIKU.ref in capsys.readouterr().err


def test_gate_refuses_the_claude_auth_probe_for_codex(monkeypatch, capsys):
    executed = []
    monkeypatch.setattr(engine_gate.os, "execv", lambda *call: executed.append(call))
    assert engine_gate.main(["codex", "auth", "status"]) == 2
    assert not executed and "expected Codex exec" in capsys.readouterr().err


def replay_on_synthetic_peer(tmp_path, requests):
    binary = tmp_path / "codex"
    assert binary.is_absolute() and requests
    binary.write_text(
        f"#!{sys.executable}\n"
        "import sys\n"
        "for request in sys.stdin:\n"
        '    print(request, end="", flush=True)\n',
        encoding="utf-8",
    )
    binary.chmod(0o700)
    invoke = (
        "from pathlib import Path\n"
        "from evals.terminal_bench import engine_gate\n"
        f"engine_gate.ENGINES = Path({str(tmp_path)!r})\n"
        "raise SystemExit(engine_gate.main(['codex', 'app-server']))\n"
    )
    return subprocess.run(
        [sys.executable, "-c", invoke],
        input="".join(json.dumps(request) + "\n" for request in requests),
        text=True,
        capture_output=True,
        timeout=3,
        check=False,
    )


def test_gate_rejects_out_of_treatment_rpc_before_forwarding(tmp_path):
    invalid = {"id": 2, "method": "turn/start", "params": {"model": "another-model"}}
    result = replay_on_synthetic_peer(tmp_path, [invalid])
    assert result.returncode and not result.stdout
    assert LUNA.ref in result.stderr


@pytest.mark.parametrize("method", ["thread/start", "thread/resume"])
def test_gate_allows_pinned_aether_rpc_startup_sequence(tmp_path, method):
    filters = {"OPENAI_API_KEY": "exclude", "ANTHROPIC_API_KEY": "exclude"}
    config = {"shell_environment_policy": {"filters": filters}}
    requests = [
        {"id": 1, "method": "initialize"},
        {"method": "initialized"},
        {"id": 2, "method": "config/read"},
        {"id": 3, "method": method, "params": {"model": LUNA.model, "config": config}},
        {
            "id": 4,
            "method": "mcpServerStatus/list",
            "params": {"threadId": "synthetic-thread"},
        },
        {
            "id": 5,
            "method": "mcpServerStatus/list",
            "params": {"threadId": "synthetic-thread", "cursor": "next"},
        },
        {
            "id": 6,
            "method": "mcpServerStatus/list",
            "params": {"threadId": "synthetic-thread"},
        },
        {
            "id": 7,
            "method": "turn/start",
            "params": {"model": LUNA.model, "threadId": "synthetic-thread"},
        },
    ]
    result = replay_on_synthetic_peer(tmp_path, requests)
    assert result.returncode == 0, result.stderr
    assert [json.loads(line) for line in result.stdout.splitlines()] == requests


@pytest.mark.parametrize(
    "config",
    [
        {"model": "another-model"},
        {"shell_environment_policy": {"filters": {"OPENAI_API_KEY": "include"}}},
        {
            "shell_environment_policy": {
                "filters": {},
                "set": {"OPENAI_API_KEY": FAKE_KEY},
            }
        },
    ],
)
def test_gate_only_permits_exclusion_filters_in_thread_config(config):
    with pytest.raises(
        engine_gate.ModelRefused, match="unexpected Codex thread configuration"
    ) as refused:
        engine_gate.check_request(
            json.dumps(
                {
                    "method": "thread/start",
                    "params": {"model": LUNA.model, "config": config},
                }
            )
        )
    assert FAKE_KEY not in str(refused.value)


@pytest.mark.skipif(
    os.environ.get("RUN_TB2_DOCKER_TEST") != "1",
    reason="requires prepared smoke images",
)
@pytest.mark.parametrize(
    "rotate", [False, True], ids=["read-only", "rotated-after-timeout"]
)
def test_docker_luna_uses_read_only_host_login(
    auth_fixture, tmp_path, monkeypatch, rotate
):
    path, auth = auth_fixture
    monkeypatch.setattr(adapter, "LOAD_MAX", float("inf"))
    image = image_id(IMAGE)
    assert image is not None
    bundle, python = luna_probe_tools(tmp_path, monkeypatch, stall=rotate)
    task = tmp_path / "task"
    make_luna_probe_task(task, user="root" if rotate else "nobody")
    monkeypatch.setattr(worker, "unpack_task", lambda key, root: task)
    if rotate:
        restart = adapter.restart_for_grade

        def replace_before_restart(cid, project, image):
            rotate_login(path, auth)
            return restart(cid, project, image)

        monkeypatch.setattr(adapter, "restart_for_grade", replace_before_restart)
    args = SimpleNamespace(arm="native", task="synthetic-luna-probe")
    manifest = {
        "prefix": f"tb2-{uuid.uuid4().hex[:20]}",
        "model": LUNA.model,
        "model_option": "luna",
        "bundle": str(bundle),
        "python": {"path": str(python)},
        "images": {args.task: {"id": image}},
    }
    try:
        with worker.worker_oauth(LUNA, str(path)) as oauth:
            trial = worker.run_harbor(args, oauth, manifest, tmp_path, interrupted=None)
            row = asyncio.run(asyncio.wait_for(trial, timeout=40))
            assert row["model"] == LUNA.model
            retained = tmp_path / "retained"
            if rotate:
                assert row["error_class"] == "harness" and row["passed"] is None, row
                assert "changed before mount validation" in row["detail"]
                assert not (retained / "verifier.log").exists()
                current = driver.read_run_auth(
                    SimpleNamespace(model="luna", credentials=path)
                )
                scan_directory(retained, current)
            else:
                assert row["error_class"] is None, row["detail"]
                assert row["tokens"] == 14 and row["passed"] is True
                assert (row["model_turns"], row["tool_calls"]) == (1, 1)
                assert json.loads(path.read_text()) == auth
            scan_directory(retained, worker.runtime_oauth(oauth, tmp_path))
            assert not (tmp_path / "codex-login").exists()
    finally:
        worker.cleanup(worker.trial_name(manifest["prefix"], args.task, args.arm))


def rotate_login(path, auth):
    assert path.is_file() and auth["tokens"]["account_id"] == ACCOUNT_ID
    tokens = dict(
        auth["tokens"],
        refresh_token="opaque_rotated_test_login_only",
        account_id="aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
    )
    candidate = path.with_suffix(".next")
    candidate.write_text(json.dumps(dict(auth, tokens=tokens)))
    candidate.replace(path)
    assert json.loads(path.read_text())["tokens"] == tokens


def luna_probe_tools(tmp_path, monkeypatch, *, stall):
    monkeypatch.setattr(driver, "CACHE", tmp_path / "cache")
    python = Path(command("uv", "python", "find", "--managed-python", "3.12")).resolve()
    install_fake_codex(
        tmp_path,
        [{"slug": LUNA.model}],
        LUNA.model,
        "/opt/tb-python/bin/python3.12",
        stall=stall,
    )
    (tmp_path / "codex").chmod(0o755)
    for tool, version in (("aether", "1.5.3"), ("archon", "1.7.1")):
        fake = tmp_path / tool
        fake.write_text(f"#!/bin/sh\necho {tool} {version}\n")
        fake.chmod(0o755)
    assert (tmp_path / "codex").stat().st_mode & 0o100 and python.name == "python3.12"
    binaries = {
        tool: {"source": tmp_path / tool} for tool in ("codex", "aether", "archon")
    }
    return driver.bundle_tools(binaries), python.parents[1]


def make_luna_probe_task(task, user):
    (task / "environment").mkdir(parents=True)
    (task / "tests").mkdir()
    (task / "instruction.md").write_text("Synthetic task")
    (task / "task.toml").write_text(
        f'[agent]\ntimeout_sec = 10\nuser = "{user}"\n[verifier]\ntimeout_sec = 5\n'
        f'[environment]\ndocker_image = "{IMAGE}"\nworkdir = "/tmp"\n'
    )
    report = {
        "results": {
            "tests": [{"status": "passed"}],
            "summary": {
                "tests": 1,
                "passed": 1,
                "failed": 0,
                "skipped": 0,
                "pending": 0,
                "other": 0,
                "start": 1,
                "stop": 2,
            },
        }
    }
    (task / "tests" / "test.sh").write_text(
        "#!/bin/sh\nset -eu\ntest -f /tmp/fake-agent-ran\n"
        "echo 1 > /logs/verifier/reward.txt\n"
        f"echo '{json.dumps(report)}' > /logs/verifier/ctrf.json\n"
    )
