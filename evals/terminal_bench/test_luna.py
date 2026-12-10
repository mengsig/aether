"""Luna routing and authentication tests with synthetic credentials."""

import asyncio
import base64
import hashlib
import io
import json
import os
import socket
import subprocess
import sys
import time
import tomllib
import uuid
from contextlib import chdir, contextmanager, redirect_stdout
from pathlib import Path
from types import SimpleNamespace

import pytest

from evals.terminal_bench import driver, engine_gate, inside, worker
from evals.terminal_bench.adapter import AdmittedDocker, ContainerUnavailable
from evals.terminal_bench.common import PilotError, command
from evals.terminal_bench.secrets import scan_directory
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
    with worker.worker_oauth(LUNA, str(path)) as oauth:
        config = worker.trial_config(
            task,
            "tb2-fixture",
            tmp_path,
            bundle,
            tmp_path / "python",
            LUNA,
            oauth.codex_source,
        )
        (mount,) = [
            volume
            for volume in config.environment.mounts
            if volume["target"] == str(CODEX_AUTH_MOUNT)
        ]
        assert mount["read_only"]
        assert mount["bind"]["create_host_path"] is False
        assert Path(mount["source"]).samefile(path)
        config_text = config.model_dump_json()
        assert all(secret not in config_text for secret in auth["tokens"].values())
        assert oauth.codex_sha256 not in config_text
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
    environment = AdmittedDocker.__new__(AdmittedDocker)
    with pytest.raises(ContainerUnavailable, match="Trial builds are disabled"):
        asyncio.run(environment._run_docker_compose_command(["build"]))


def install_fake_codex(directory, models, reported_model, python=sys.executable):
    binary = directory / "codex"
    binary.write_text(
        f"""#!{python}
import json, os, sys, tomllib
from pathlib import Path
if sys.argv[1:] == ['--version']:
    print('codex-cli 0.175.0')
    sys.exit(0)
if sys.argv[1:] == ['debug', 'models', '--bundled']:
    assert 'CODEX_HOME' not in os.environ
    print(json.dumps({{'models': {models!r}}}))
    sys.exit(0)

assert sys.argv[1] == 'exec' and '--json' in sys.argv and '--ephemeral' in sys.argv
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
print(json.dumps({{'type': 'turn.completed', 'usage': {{'input_tokens': 8, 'cached_input_tokens': 3, 'output_tokens': 2}}}}))
Path('fake-agent-ran').touch()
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
        assert result["error_class"] is None and result["tokens"] == 10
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


@pytest.mark.parametrize("method", ["thread/start", "thread/resume", "turn/start"])
def test_gate_rejects_out_of_treatment_rpc_before_forwarding(tmp_path, method):
    binary = tmp_path / "codex"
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
    valid = {"id": 1, "method": method, "params": {"model": LUNA.model}}
    invalid = {"id": 2, "method": method, "params": {"model": "another-model"}}
    good = subprocess.run(
        [sys.executable, "-c", invoke],
        input=json.dumps(valid) + "\n",
        text=True,
        capture_output=True,
        timeout=3,
        check=True,
    )
    assert json.loads(good.stdout) == valid
    bad = subprocess.run(
        [sys.executable, "-c", invoke],
        input=json.dumps(invalid) + "\n",
        text=True,
        capture_output=True,
        timeout=3,
        check=False,
    )
    assert bad.returncode and not bad.stdout
    assert LUNA.ref in bad.stderr


@pytest.mark.skipif(
    os.environ.get("RUN_TB2_DOCKER_TEST") != "1",
    reason="requires prepared smoke images",
)
def test_docker_luna_uses_read_only_host_login(auth_fixture, tmp_path, monkeypatch):
    path, auth = auth_fixture
    image = image_id(IMAGE)
    assert image is not None
    bundle, python = luna_probe_tools(tmp_path, monkeypatch)
    task = tmp_path / "task"
    make_luna_probe_task(task)
    monkeypatch.setattr(worker, "unpack_task", lambda key, root: task)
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
            assert row["error_class"] is None, row
            assert row["model"] == LUNA.model and row["tokens"] == 10
            assert row["passed"] is True
            scan_directory(tmp_path / "retained", oauth)
    finally:
        worker.cleanup(worker.trial_name(manifest["prefix"], args.task, args.arm))
    assert json.loads(path.read_text()) == auth


def luna_probe_tools(tmp_path, monkeypatch):
    monkeypatch.setattr(driver, "CACHE", tmp_path / "cache")
    python = Path(command("uv", "python", "find", "--managed-python", "3.12")).resolve()
    install_fake_codex(
        tmp_path, [{"slug": LUNA.model}], LUNA.model, "/opt/tb-python/bin/python3.12"
    )
    for tool, version in (("aether", "1.5.3"), ("archon", "1.7.1")):
        fake = tmp_path / tool
        fake.write_text(f"#!/bin/sh\necho {tool} {version}\n")
        fake.chmod(0o700)
    assert (tmp_path / "codex").stat().st_mode & 0o100 and python.name == "python3.12"
    binaries = {
        tool: {"source": tmp_path / tool} for tool in ("codex", "aether", "archon")
    }
    return driver.bundle_tools(binaries), python.parents[1]


def make_luna_probe_task(task):
    (task / "environment").mkdir(parents=True)
    (task / "tests").mkdir()
    (task / "instruction.md").write_text("Synthetic task")
    (task / "task.toml").write_text(
        "[agent]\ntimeout_sec = 10\n[verifier]\ntimeout_sec = 5\n"
        f'[environment]\ndocker_image = "{IMAGE}"\n'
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
        "#!/bin/sh\nset -eu\ntest -f /app/fake-agent-ran\n"
        "echo 1 > /logs/verifier/reward.txt\n"
        f"echo '{json.dumps(report)}' > /logs/verifier/ctrf.json\n"
    )
