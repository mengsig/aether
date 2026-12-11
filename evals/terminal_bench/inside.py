"""Run one Terminal-Bench agent in the task image's working directory."""

import json
import math
import os
import re
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
from concurrent.futures import Future
from contextlib import ExitStack, closing, contextmanager
from dataclasses import dataclass, replace
from pathlib import Path

if __package__:
    from .archon_files import WorkspaceError, workspace_files
    from .engine_gate import REFUSED
    from .secrets import (
        ACCESS,
        TOKEN_ENV,
        OAuth,
        PilotError,
        codex_oauth,
        open_codex_auth,
        redact,
    )
    from .token_guard import ReceiptError, TokenGuard
    from .treatment import (
        CODEX_AUTH_MOUNT,
        EFFORT,  # noqa: F401
        HAIKU,
        MODELS,
        TREATMENTS,
        Treatment,
    )
else:
    from archon_files import WorkspaceError, workspace_files
    from engine_gate import REFUSED
    from tb_secrets import (
        ACCESS,
        TOKEN_ENV,
        OAuth,
        PilotError,
        codex_oauth,
        open_codex_auth,
        redact,
    )
    from token_guard import ReceiptError, TokenGuard
    from treatment import (
        CODEX_AUTH_MOUNT,
        HAIKU,
        MODELS,
        TREATMENTS,
        Treatment,
    )

BIN = Path("/opt/tb/bin")
LOG_DIR = Path("/tmp/tb-logs")
STATE_DIR = Path("/var/tmp")
CODEX_STATE_DIR = Path("/dev/shm")
TOKEN_LIMIT = 10_000_000
# Graded as a harness error: the run's output never reached the task directory.
APPLY_BACK = "Harness could not apply the Archon run to the task directory"
INFRA_ERROR = re.compile(
    r"authentication failed|authentication_error|invalid (?:oauth|bearer) token|"
    r"not logged in|please run /login|oauth token (?:has )?expired|"
    r"rate_limit_error|rate limit exceeded|overloaded_error|"
    r"(?:api error[: ]+|http )(?:(?:401|403|429|50[0234])\b)|"
    r"connection refused|network (?:is unreachable|error)|certificate verify failed|"
    r"below limits\.min_free_gb",
    re.IGNORECASE,
)


class TrialError(Exception):
    def __init__(self, category, detail):
        assert category in {"agent", "harness", "infra"}
        assert detail
        super().__init__(detail)
        self.category = category


class TreatmentMismatch(TrialError):
    def __init__(self, detail):
        super().__init__("harness", detail)


@dataclass
class Trial:
    workspace: Path
    instruction: Path
    deadline: float
    state: Path
    logs: Path
    env: dict
    auth: OAuth | None
    treatment: Treatment = HAIKU
    tokens: int | None = None
    cost: float | None = None
    timed_out: bool = False
    token_breakdown: dict | None = None
    token_guard: TokenGuard | None = None
    token_cap_hit: bool = False

    def check_token_limit(self):
        guard = self.token_guard
        if guard is None:
            return
        try:
            hit = guard.poll()
        except ReceiptError as error:
            raise TrialError("harness", str(error)) from error
        if hit:
            self.token_cap_hit = True
            raise TrialError(
                "agent", f"Trial hit the {guard.limit:,}-token cap at {guard.total:,}"
            )

    def remaining(self):
        assert math.isfinite(self.deadline) and self.deadline > 0
        return max(0.0, self.deadline - time.monotonic())

    def check_deadline(self):
        remaining = self.remaining()
        if not remaining:
            self.timed_out = True
            raise TrialError("agent", "Agent deadline expired")
        return remaining

    def redact(self, text):
        return self.auth.redact(text) if self.auth else redact(text)

    def log(self, text, name="cli.log"):
        assert name in {"cli.log", "trajectory.jsonl"}
        assert self.logs.is_dir()
        with (self.logs / name).open("a", encoding="utf-8") as stream:
            stream.write(self.redact(text))

    def command(self, args, timeout=30, allowed=(0,)):
        assert args and all(
            isinstance(arg, str) and self.redact(arg) == arg for arg in args
        )
        assert timeout > 0 and allowed
        label = " ".join([Path(args[0]).name, *args[1:3]])
        try:
            done = subprocess.run(
                args,
                env=self.env,
                cwd=self.workspace,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                errors="replace",
                timeout=timeout,
                check=False,
            )
        except subprocess.TimeoutExpired as error:
            self.log(f"{label} timed out\n")
            for output in (error.stdout, error.stderr):
                if output:
                    self.log(output.decode("utf-8", errors="replace"))
            raise TrialError("harness", f"{label} timed out") from error
        self.log(f"{label} exited {done.returncode}\n{done.stdout}{done.stderr}")
        if done.returncode not in allowed:
            category = (
                "infra" if INFRA_ERROR.search(done.stderr or done.stdout) else "harness"
            )
            raise TrialError(category, f"{label} exited {done.returncode}; see cli.log")
        return done

    def object_from(self, text, source):
        try:
            value = json.loads(text)
        except ValueError as error:
            raise TrialError("harness", f"{source} returned malformed JSON") from error
        if not isinstance(value, dict):
            raise TrialError("harness", f"{source} returned an unexpected JSON shape")
        return value


def read_trial_auth(treatment, stdin):
    if treatment.cli == "codex":
        try:
            with open_codex_auth(CODEX_AUTH_MOUNT) as stream:
                oauth = codex_oauth(stream, CODEX_AUTH_MOUNT)
        except PilotError as error:
            raise TrialError("infra", str(error)) from error
        if stdin is None or stdin.readline(66).rstrip(
            b"\n"
        ) != oauth.codex_sha256.encode("ascii"):
            raise TrialError(
                "harness",
                "Codex login changed before mount validation; retry with a fresh run ID",
            )
        return oauth
    assert treatment.cli == "claude"
    raw = stdin.readline(4097)
    token = raw.removesuffix(b"\n").removesuffix(b"\r")
    text = token.decode("ascii", errors="replace")
    if len(raw) > 4096 or not ACCESS.fullmatch(text):
        raise TrialError("infra", "Expected a Claude Code OAuth access token on stdin")
    return OAuth(text, (text,))


def child_environment(state, inherited, *, create=True):
    assert state.is_absolute()
    assert state.is_dir()
    paths = {
        "HOME": "home",
        "XDG_CONFIG_HOME": "config",
        "XDG_DATA_HOME": "data",
        "XDG_STATE_HOME": "state",
        "XDG_CACHE_HOME": "cache",
        "XDG_RUNTIME_DIR": "run",
        "TMPDIR": "tmp",
    }
    env = {
        key: inherited[key]
        for key in ("LANG", "LC_ALL", "LC_CTYPE", "TZ", "TERM")
        if key in inherited
    }
    for key, name in paths.items():
        directory = state / name
        if create:
            directory.mkdir(mode=0o700)
        env[key] = str(directory)
    env.update(
        PATH=os.pathsep.join([str(BIN), inherited.get("PATH") or os.defpath]),
        AETHER_ENGINE_SCOPE="0",
        IS_SANDBOX="1",
        GIT_CONFIG_NOSYSTEM="1",
        GIT_TERMINAL_PROMPT="0",
        GIT_EDITOR="true",
    )
    return env


def engine_environment(trial):
    assert TOKEN_ENV not in trial.env and trial.auth is not None
    if trial.treatment.cli == "codex":
        assert trial.auth.access is None and "CODEX_HOME" in trial.env
        return trial.env
    assert trial.treatment.cli == "claude" and trial.auth.access is not None
    return {**trial.env, TOKEN_ENV: trial.auth.access}


def bundled_codex_model(trial):
    assert trial.treatment.cli == "codex" and "CODEX_HOME" not in trial.env
    trial.check_deadline()
    args = [str(BIN / "codex"), "debug", "models", "--bundled"]
    try:
        done = subprocess.run(
            args,
            cwd=trial.state,
            env=trial.env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=min(10, trial.remaining()),
            check=True,
        )
        models = trial.object_from(done.stdout, "Codex bundled catalog")["models"]
        if not isinstance(models, list):
            raise TypeError("Expected an array of models")
        matches = [
            model for model in models if model.get("slug") == trial.treatment.model
        ]
    except (
        ValueError,
        TypeError,
        KeyError,
        AttributeError,
        subprocess.SubprocessError,
    ) as error:
        raise TrialError(
            "harness", "Could not inspect the pinned Codex model catalog"
        ) from error
    if len(matches) != 1:
        raise TreatmentMismatch(f"Codex CLI must advertise {trial.treatment.model}")
    assert matches[0]["slug"] == trial.treatment.model
    return matches[0]


def configure_codex(trial, home, *, native_frontier=False):
    assert trial.auth is not None and trial.auth.codex_source == CODEX_AUTH_MOUNT
    assert home.is_absolute() and home.is_dir()
    model = bundled_codex_model(trial)
    catalog = home / "models.json"
    catalog.write_text(json.dumps({"models": [model]}), encoding="utf-8")
    (home / "config.toml").write_text(
        f'model = "{trial.treatment.model}"\nmodel_reasoning_effort = "{trial.treatment.effort}"\n'
        f"model_catalog_json = {json.dumps(str(catalog))}\n"
        'cli_auth_credentials_store = "file"\nforced_login_method = "chatgpt"\n'
        'approvals_reviewer = "user"\ncheck_for_update_on_startup = false\n'
        + (
            "[rollout_trace]\nmax_bytes = 8388608\n"
            if "CODEX_ROLLOUT_TRACE_ROOT" in trial.env
            else ""
        )
        + (
            ""
            if native_frontier
            else "[features]\nmulti_agent = false\nhooks = false\napps = false\nplugins = false\n"
            "[agents]\nenabled = false\n"
        ),
        encoding="utf-8",
    )
    (home / "auth.json").symlink_to(trial.auth.codex_source)
    trial.env["CODEX_HOME"] = str(home)


def stream_log(trial, source, name, written):
    assert source is not None
    assert name in {"cli.log", "trajectory.jsonl"}
    try:
        with source, (trial.logs / name).open("a", encoding="utf-8") as out:
            for line in source:
                out.write(trial.redact(line))
                out.flush()
    except Exception as error:  # noqa: BLE001 - forward to the supervising thread
        written.set_exception(error)
    else:
        written.set_result(None)


def kill_group(process):
    assert process.pid > 0 and process.pid != os.getpgrp()
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    process.wait(timeout=5)


@contextmanager
def streamed_process(trial, args, output, *, authenticated, stdin=None):
    assert trial.auth is not None and all(trial.redact(arg) == arg for arg in args)
    assert output in {"cli.log", "trajectory.jsonl"}
    process = subprocess.Popen(
        args,
        env=engine_environment(trial) if authenticated else trial.env,
        cwd=trial.workspace,
        start_new_session=True,
        stdin=stdin if stdin is not None else subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT if output == "cli.log" else subprocess.PIPE,
        text=True,
        errors="replace",
    )
    streams = [(process.stdout, output)]
    if process.stderr is not None:
        streams.append((process.stderr, "cli.log"))
    readers = []
    for source, name in streams:
        written = Future()
        readers.append(written)
        threading.Thread(
            target=stream_log, args=(trial, source, name, written), daemon=True
        ).start()
    try:
        yield process
    finally:
        primary = sys.exception()
        try:
            kill_group(process)
            for reader in readers:
                reader.result(timeout=5)
        except (TimeoutError, subprocess.TimeoutExpired) as error:
            if primary is None:
                raise TrialError(
                    "harness", "Child process or log pipe did not close"
                ) from error
            trial.log("Child process or log pipe did not close\n")


def wait_for_socket(process, address):
    assert address.is_absolute()
    assert len(os.fsencode(address)) < 108
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline and process.poll() is None:
        with socket.socket(socket.AF_UNIX) as probe:
            probe.settimeout(0.2)
            try:
                probe.connect(str(address))
            except (FileNotFoundError, ConnectionRefusedError, TimeoutError):
                time.sleep(0.05)
            else:
                return
    raise TrialError("harness", "Private daemon did not start; see cli.log")


@contextmanager
def daemon(trial, tool, address):
    assert tool in {"aether", "archon"}
    assert not address.exists()
    binary = str(BIN / tool)
    start = ["daemon", "--foreground"] if tool == "aether" else ["daemon", "run"]
    stop = (
        ["stop", "--json"]
        if tool == "aether"
        else ["daemon", "stop", "--force", "--keep-aether", "--json"]
    )
    with streamed_process(
        trial, [binary, *start], "cli.log", authenticated=(tool == "aether")
    ) as process:
        wait_for_socket(process, address)
        try:
            yield
        finally:
            primary = sys.exception()
            try:
                trial.command([binary, *stop], timeout=15)
                process.wait(timeout=5)
            except (OSError, TrialError, subprocess.TimeoutExpired) as error:
                if primary is None:
                    raise TrialError(
                        "harness", f"{tool} daemon did not shut down; see cli.log"
                    ) from error
                trial.log(f"{tool} daemon shutdown failed ({type(error).__name__})\n")


def usage_tokens(usage, fields):
    counts = [usage[key] for key in fields if usage.get(key) is not None]
    if any(type(count) is not int or count < 0 for count in counts):
        raise TrialError("harness", "Invalid reported token count")
    return sum(counts) if counts else None


def usage_cost(*amounts):
    known = [amount for amount in amounts if amount is not None]
    if any(
        type(amount) not in {int, float} or not math.isfinite(amount) or amount < 0
        for amount in known
    ):
        raise TrialError("harness", "Invalid reported cost")
    return sum(known) if known else None


def token_breakdown(records, fields, *, inclusive=False):
    assert len(fields) == 4 and len(set(fields)) == 4
    assert all(isinstance(record, dict) for record in records)
    if not records or any(
        any(field not in record for field in fields) for record in records
    ):
        return None
    values = [usage_tokens(record, (field,)) for record in records for field in fields]
    totals = [sum(values[index::4]) for index in range(4)]
    if inclusive:
        totals[0] -= totals[1] + totals[2]
        if totals[0] < 0:
            raise TrialError("harness", "Cached tokens exceed input tokens")
    assert all(value >= 0 for value in totals)
    return dict(
        zip(("input", "cache_read", "cache_write", "output"), totals, strict=True)
    )


def store_usage(trial, database):
    if not database.exists():
        return
    totals, sessions = {}, {}
    uri = database.as_uri() + "?mode=ro"
    with (
        closing(sqlite3.connect(uri, uri=True, timeout=2)) as db,
        (trial.logs / "trajectory.jsonl").open("w", encoding="utf-8") as trajectory,
    ):
        for agent, kind, body in db.execute(
            "SELECT agent_id, type, body FROM events ORDER BY seq"
        ):
            trajectory.write(trial.redact(body) + "\n")
            if kind == "custom":
                event = trial.object_from(body, "Aether custom event").get("kind", {})
                if event.get("name") == "engine.session":
                    resolved = event.get("payload", {}).get("model")
                    if resolved is not None:
                        sessions.setdefault(agent, set()).add(resolved)
            if kind == "agent.usage_updated":
                event = trial.object_from(body, "Aether usage event")
                payload = event.get("kind")
                total = payload.get("total") if isinstance(payload, dict) else None
                if not agent or not isinstance(total, dict):
                    raise TrialError(
                        "harness", "Aether usage event has no agent or counters"
                    )
                totals[agent] = total
        audit_agent_treatments(trial, db, totals.keys() | sessions.keys(), sessions)
    counts = [
        usage_tokens(total, ("input_tokens", "output_tokens"))
        for total in totals.values()
    ]
    trial.tokens = (
        sum(count for count in counts if count is not None)
        if any(count is not None for count in counts)
        else None
    )
    trial.cost = usage_cost(
        *(
            usage_cost(total.get("cost_usd"), total.get("estimated_cost_usd"))
            for total in totals.values()
        )
    )
    trial.token_breakdown = token_breakdown(
        list(totals.values()),
        ("input_tokens", "cache_read_tokens", "cache_write_tokens", "output_tokens"),
    )


def audit_agent_treatments(trial, db, active_agents, sessions):
    for (body,) in db.execute("SELECT body FROM agents ORDER BY created_at"):
        agent = trial.object_from(body, "Aether agent")
        agent_id = agent["id"]
        role = agent["role"]
        if role.startswith("archon-run:") and agent_id not in active_agents:
            continue
        model = agent["model"]
        effort = agent["config"].get("effort")
        resolved = sorted(sessions.get(agent_id, ()))
        trial.log(
            json.dumps(
                {"role": role, "model": model, "effort": effort, "resolved": resolved}
            )
            + "\n"
        )
        if model != trial.treatment.model_ref() or effort != trial.treatment.effort:
            raise TreatmentMismatch(
                f"Aether or Archon agent must use {trial.treatment.ref} at {trial.treatment.effort} effort"
            )
        if not all(treated_model(name, trial.treatment) for name in resolved):
            raise TreatmentMismatch(
                "Aether engine resolved a model outside the pilot treatment"
            )


@contextmanager
def capture_store(trial, database):
    assert database.is_absolute()
    assert database.name == "aether.db"
    try:
        yield
    finally:
        primary = sys.exception()
        try:
            store_usage(trial, database)
        except TreatmentMismatch:
            raise
        except (OSError, sqlite3.Error, TrialError) as error:
            if primary is None:
                raise
            trial.log(f"Aether usage export failed ({type(error).__name__})\n")


def engine_failure(trial, detail, category="agent"):
    path = trial.logs / "cli.log"
    if path.exists():
        with path.open(encoding="utf-8") as stream:
            for line in stream:
                if REFUSED in line:
                    return TreatmentMismatch(
                        f"{REFUSED}; expected {trial.treatment.ref}"
                    )
                if INFRA_ERROR.search(line):
                    category = "infra"
    return TrialError(category, detail)


def run_native_cli(trial, args):
    assert args[0] == str(BIN / trial.treatment.cli)
    assert trial.instruction.is_file()
    trial.check_deadline()
    with (
        trial.instruction.open("rb") as prompt,
        streamed_process(
            trial, args, "trajectory.jsonl", authenticated=True, stdin=prompt
        ) as process,
    ):
        wait_native_process(trial, process)
    assert process.returncode is not None
    return process.returncode


def wait_native_process(trial, process):
    assert process.pid > 0
    while True:
        trial.check_token_limit()
        remaining = trial.remaining()
        if remaining <= 0:
            trial.timed_out = True
            return
        timeout = remaining if trial.token_guard is None else min(remaining, 1)
        try:
            process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            if trial.token_guard is None:
                trial.timed_out = True
                return
        else:
            return


def native(trial):
    if trial.treatment.cli == "codex":
        native_codex(trial)
        return
    assert trial.treatment.cli == "claude"
    native_agent_flags = (
        [] if trial.treatment.effort == "high" else ["--disallowedTools", "Agent,Task"]
    )
    args = [
        str(BIN / "claude"),
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--dangerously-skip-permissions",
        "--strict-mcp-config",
        *native_agent_flags,
        "--model",
        trial.treatment.model,
        "--effort",
        trial.treatment.effort,
    ]
    code = run_native_cli(trial, args)
    receipt = native_receipt(trial)
    if receipt:
        trial.tokens = native_tokens(receipt, trial.treatment)
        models = receipt.get("modelUsage")
        if isinstance(models, dict) and models:
            trial.token_breakdown = token_breakdown(
                list(models.values()),
                (
                    "inputTokens",
                    "cacheReadInputTokens",
                    "cacheCreationInputTokens",
                    "outputTokens",
                ),
            )
        elif isinstance(receipt.get("usage"), dict):
            trial.token_breakdown = token_breakdown(
                [receipt["usage"]],
                (
                    "input_tokens",
                    "cache_read_input_tokens",
                    "cache_creation_input_tokens",
                    "output_tokens",
                ),
            )
    trial.cost = usage_cost(receipt.get("total_cost_usd"))
    if trial.timed_out:
        raise engine_failure(trial, "Claude timed out")
    if not receipt:
        raise engine_failure(trial, "Claude returned no result; see cli.log", "harness")
    if code or receipt.get("is_error") or receipt.get("subtype") != "success":
        category = "infra" if INFRA_ERROR.search(str(receipt)) else "agent"
        raise engine_failure(
            trial, "Claude did not complete; see cli.log and trajectory.jsonl", category
        )


def treated_model(model, treatment=HAIKU):
    if model == treatment.model:
        return True
    return (
        treatment.cli == "claude"
        and isinstance(model, str)
        and bool(re.fullmatch(rf"{re.escape(treatment.model)}-[0-9]{{8}}", model))
    )


def native_tokens(receipt, treatment=HAIKU):
    models = receipt.get("modelUsage")
    if models:
        if not isinstance(models, dict) or any(
            not isinstance(total, dict) for total in models.values()
        ):
            raise TrialError("harness", "Claude returned malformed model usage")
        if not all(treated_model(model, treatment) for model in models):
            raise TrialError(
                "harness", "Claude reported a model outside the pilot treatment"
            )
        counts = [
            usage_tokens(
                total,
                (
                    "inputTokens",
                    "outputTokens",
                    "cacheReadInputTokens",
                    "cacheCreationInputTokens",
                ),
            )
            for total in models.values()
        ]
        return sum(counts) if all(count is not None for count in counts) else None
    usage = receipt.get("usage", {})
    if not isinstance(usage, dict):
        raise TrialError("harness", "Claude returned malformed usage")
    return usage_tokens(
        usage,
        (
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ),
    )


def native_receipt(trial):
    receipt = {}
    assert trial.treatment.cli == "claude" and trial.logs.is_absolute()
    partial = {}
    for event in native_events(trial):
        resolved = None
        if event.get("type") == "system" and event.get("subtype") == "init":
            resolved = event.get("model")
        elif event.get("type") == "assistant" and isinstance(
            event.get("message"), dict
        ):
            msg = event["message"]
            resolved = msg.get("model")
            if isinstance(msg.get("id"), str) and isinstance(msg.get("usage"), dict):
                partial[msg["id"]] = msg["usage"]
        if resolved is not None and not treated_model(resolved, trial.treatment):
            raise TreatmentMismatch(
                "Claude reported a model outside the pilot treatment"
            )
        if event.get("type") == "result":
            receipt = event
    if not receipt:
        counts = [native_tokens({"usage": usage}) for usage in partial.values()]
        trial.tokens = (
            sum(count for count in counts if count is not None)
            if any(count is not None for count in counts)
            else None
        )
    return receipt


def native_events(trial):
    file = trial.logs / "trajectory.jsonl"
    assert file.is_absolute() and trial.treatment in TREATMENTS.values()
    with file.open(encoding="utf-8") as trajectory:
        for line in trajectory:
            try:
                event = json.loads(line)
            except json.JSONDecodeError:
                trial.log("Excluded malformed native stream record from usage\n")
                continue
            if isinstance(event, dict):
                yield event


def codex_receipt(trial):
    assert trial.treatment.cli == "codex"
    counts = []
    complete = False
    failed = False
    usage_records = []
    for event in native_events(trial):
        if "model" in event and not treated_model(event["model"], trial.treatment):
            raise TreatmentMismatch(
                "Codex reported a model outside the pilot treatment"
            )
        if event.get("type") == "turn.failed":
            failed = True
            trial.log(json.dumps(event) + "\n")
        if event.get("type") == "turn.completed":
            complete = True
            usage = event.get("usage")
            if not isinstance(usage, dict):
                raise TrialError("harness", "Codex returned malformed turn usage")
            count = usage_tokens(usage, ("input_tokens", "output_tokens"))
            if count is not None:
                counts.append(count)
            if "cache_write_input_tokens" not in usage:
                usage = dict(usage, cache_write_input_tokens=0)
            usage_records.append(usage)
    assert complete or not counts
    trial.tokens = sum(counts) if counts else None
    trial.token_breakdown = token_breakdown(
        usage_records,
        (
            "input_tokens",
            "cached_input_tokens",
            "cache_write_input_tokens",
            "output_tokens",
        ),
        inclusive=True,
    )
    return complete, failed


def native_codex(trial):
    assert trial.treatment.cli == "codex" and "CODEX_HOME" in trial.env
    args = [
        str(BIN / "codex"),
        "exec",
        "--json",
        "--skip-git-repo-check",
        "--dangerously-bypass-approvals-and-sandbox",
        "--model",
        trial.treatment.model,
        "-c",
        f'model_reasoning_effort="{trial.treatment.effort}"',
        "-",
    ]
    if trial.treatment.effort != "high":
        args.insert(3, "--ephemeral")
    code = run_native_cli(trial, args)
    complete, failed = codex_receipt(trial)
    if trial.timed_out:
        raise engine_failure(trial, "Codex timed out")
    if code or failed:
        raise engine_failure(
            trial, "Codex did not complete; see cli.log and trajectory.jsonl"
        )
    if not complete:
        raise engine_failure(
            trial, "Codex returned no completed turn; see cli.log", "harness"
        )


def aether(trial):
    data, config, address = (
        trial.state / name for name in ("aether-data", "aether-config", "aether.sock")
    )
    config.mkdir()
    write_aether_model_config(config, trial.treatment)
    trial.env.update(
        AETHER_DATA_DIR=str(data),
        AETHER_CONFIG_DIR=str(config),
        AETHER_SOCKET=str(address),
    )
    with capture_store(trial, data / "aether.db"), daemon(trial, "aether", address):
        run_single_agent(trial, address)


def single_agent_config(treatment=HAIKU):
    return {
        "long_lived": False,
        "leaf": True,
        "effort": treatment.effort,
        "approval": {"require_for": []},
    }


def write_aether_model_config(config, treatment):
    assert config.is_dir() and config.is_absolute()
    assert treatment in TREATMENTS.values()
    (config / "config.toml").write_text(
        f'[model]\ndefault = "{treatment.ref}"\n'
        f'compactor = "{treatment.ref}"\ncompactor_effort = "{treatment.effort}"\n',
        encoding="utf-8",
    )


def run_single_agent(trial, address):
    from aether_client import AetherClient, AetherError, protocol
    from harness_bench_wait import wait_for_run_terminal

    assert address.is_socket() and trial.instruction.is_file()
    try:
        with closing(AetherClient(str(address))) as client:
            client.subscribe()
            trial.check_deadline()
            agent = client.request(
                protocol.create_agent(
                    role="assistant",
                    start=True,
                    objective=trial.instruction.read_bytes().decode("utf-8"),
                    model=trial.treatment.model_ref(),
                    config=single_agent_config(trial.treatment),
                )
            )["data"]
            remaining = trial.check_deadline()
            options = (
                {"check_running": trial.check_token_limit}
                if trial.token_guard is not None
                else {}
            )
            status, detail, _ = wait_for_run_terminal(
                client, agent["id"], remaining, **options
            )
    except AetherError as error:
        trial.log(f"Aether request failed: {error}\n")
        raise engine_failure(
            trial, "Aether could not start or track the agent", "harness"
        ) from error
    if status != "completed":
        trial.timed_out = status == "timeout"
        trial.log(f"Aether agent {status}: {detail}\n")
        raise engine_failure(trial, f"Aether agent {status}; see cli.log")


def git(trial, *args, allowed=(0,)):
    return trial.command(["git", *args], allowed=allowed)


def prepare_repo(trial):
    # The synthetic identity is scoped to the isolated container HOME.
    git(trial, "config", "--global", "user.name", "Terminal-Bench")
    git(trial, "config", "--global", "user.email", "terminal-bench@example.invalid")
    root = git(trial, "rev-parse", "--show-toplevel", allowed=(0, 128))
    if root.returncode:
        git(trial, "init", "-b", "tb-base")
    elif Path(root.stdout.strip()).resolve() != trial.workspace:
        raise TrialError("harness", "Task WORKDIR must be the Git repository root")
    branch = git(trial, "symbolic-ref", "--short", "HEAD", allowed=(0, 1))
    if branch.returncode:
        git(trial, "switch", "-c", "tb-base")
    head = git(trial, "rev-parse", "--verify", "HEAD", allowed=(0, 128))
    if head.returncode or dirty_repo(trial):
        git(trial, "add", "-A")
        git(trial, "commit", "-m", "Terminal-Bench baseline", "--allow-empty")
    return git(trial, "symbolic-ref", "--short", "HEAD").stdout.strip()


def dirty_repo(trial):
    return bool(git(trial, "status", "--porcelain", "--untracked-files=all").stdout)


def materialize_run(trial, detail, baseline, files=None):
    runs = detail.get("runs", [])
    if not isinstance(runs, list) or any(not isinstance(run, dict) for run in runs):
        raise TrialError("harness", "Archon returned malformed runs")
    for run in sorted(runs, key=lambda run: str(run.get("started_at")), reverse=True):
        branch = run.get("branch")
        if not isinstance(branch, str) or not branch:
            continue
        ref = git(
            trial,
            "rev-parse",
            "--verify",
            "--quiet",
            f"refs/heads/{branch}",
            allowed=(0, 1),
        )
        target = ref.stdout.strip() if ref.returncode == 0 else baseline

        def apply_commit(commit=target):
            if commit != baseline:
                apply_run(trial, commit, baseline)

        if files is not None:
            try:
                applied = files.apply(branch, apply_commit)
            except WorkspaceError as error:
                raise TrialError("harness", f"{APPLY_BACK}: {error}") from error
            if applied or target != baseline:
                return
        elif target != baseline:
            apply_commit()
            return


def apply_run(trial, ref, baseline):
    """Merge the run ref; any failure here is the harness's, whatever Git printed."""
    assert ref != baseline
    assert all(
        re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", oid) for oid in (ref, baseline)
    )
    try:
        merge_run(trial, ref, baseline)
    except TrialError as error:
        raise TrialError("harness", f"{APPLY_BACK}: {error}") from error


def merge_run(trial, ref, baseline):
    assert ref != baseline and trial.workspace.is_absolute()
    head = git(trial, "rev-parse", "HEAD").stdout.strip()
    if head == baseline and not dirty_repo(trial):
        git(trial, "merge", "--ff-only", "--no-overwrite-ignore", ref)
    else:
        # Absolute-path edits land in the original checkout, outside the run worktree.
        if dirty_repo(trial):
            git(trial, "add", "-A")
            git(
                trial,
                "commit",
                "-m",
                "Preserve Terminal-Bench workspace edits",
                "--allow-empty",
            )
        merge = git(
            trial,
            "merge",
            "--no-edit",
            "--no-overwrite-ignore",
            ref,
            allowed=(0, 1, 2, 128),
        )
        if merge.returncode:
            if git(trial, "ls-files", "--unmerged").stdout:
                git(trial, "merge", "--abort")
                raise TrialError(
                    "harness",
                    "Archon run ref conflicts with edits in the original workspace",
                )
            raise TrialError("harness", "Git merge failed; see cli.log")


def configure_archon(trial):
    config, operator, data, address = (
        trial.state / name
        for name in ("archon-config", "operator-aether", "archon-data", "archond.sock")
    )
    config.mkdir()
    operator.mkdir()
    model_ref = trial.treatment.ref
    trial.env.update(
        ARCHON_CONFIG_DIR=str(config),
        ARCHON_DATA_DIR=str(data),
        ARCHON_SOCKET=str(address),
        AETHER_CONFIG_DIR=str(operator),
    )
    (config / "config.toml").write_text(
        f'[aether]\nmode = "dedicated"\n'
        f'[orchestrator]\nmodel = "{model_ref}"\neffort = "{trial.treatment.effort}"\nwake_on_success = false\n'
        f'[models]\nallow = ["{model_ref}"]\nmax_effort = "{trial.treatment.effort}"\n'
        '[lavish]\nenabled = "off"\n[worktrees]\nkeep_on_success = true\n',
        encoding="utf-8",
    )
    write_aether_model_config(operator, trial.treatment)
    plan = trial.state / "model-plan.json"
    choice = [{"model": model_ref, "effort": trial.treatment.effort}]
    plan.write_text(
        json.dumps({key: choice for key in ("build", "build.workers", "build.review")}),
        encoding="utf-8",
    )
    return data, address, plan


@contextmanager
def archon_daemons(trial, data, address):
    config = Path(trial.env["ARCHON_CONFIG_DIR"]) / "aether"
    settings = tomllib.loads((config / "config.toml").read_text()).get("model", {})
    if (
        settings.get("default") != trial.treatment.ref
        or settings.get("compactor") != trial.treatment.ref
    ):
        raise TreatmentMismatch(
            f"Dedicated Aether config must pin {trial.treatment.ref}"
        )
    assert "AETHER_SOCKET" not in trial.env
    # Archon 1.7.1 launches its own Aether via systemd-run on Linux. Attach it
    # to the same dedicated Aether started here in the foreground without systemd.
    aether_socket = address.with_name("aetherd.sock")
    aether_env = dict(
        trial.env,
        AETHER_SOCKET=str(aether_socket),
        AETHER_CONFIG_DIR=str(config),
        AETHER_DATA_DIR=str(data / "aether"),
        AETHER_MANAGED_BY="archon",
    )
    with (
        daemon(replace(trial, env=aether_env), "aether", aether_socket),
        daemon(trial, "archon", address),
    ):
        yield


def queue_archon(trial, branch, plan):
    trial.check_deadline()
    binary = str(BIN / "archon")
    trial.command(
        [
            binary,
            "repo",
            "add",
            str(trial.workspace),
            "--name",
            "task",
            "--ship",
            "local",
            "--base",
            branch,
            "--json",
        ]
    )
    done = trial.command(
        [
            binary,
            "queue",
            "add",
            "--json",
            "--title",
            "Terminal-Bench task",
            "--repo",
            "task",
            "--pipeline",
            "adaptive",
            "--brief-file",
            str(trial.instruction),
            "--model-plan-file",
            str(plan),
            "--review",
            "standard",
            "--report",
            "off",
            "--proposal",
            "off",
            "--merge",
            "manual",
        ]
    )
    added = trial.object_from(done.stdout, "Archon queue add")
    nested = added.get("item")
    item = added.get("id") or (nested.get("id") if isinstance(nested, dict) else None)
    if not isinstance(item, str) or not re.fullmatch(r"qi_[a-zA-Z0-9]+", item):
        raise TrialError("harness", "Archon queue add returned no item ID")
    return item


def wait_archon(trial, item):
    assert item.startswith("qi_")
    binary = str(BIN / "archon")
    remaining = trial.remaining()
    assert remaining >= 0
    try:
        done = trial.command(
            [
                binary,
                "queue",
                "wait",
                item,
                "--timeout",
                f"{max(1, math.ceil(remaining))}s",
                "--json",
            ],
            timeout=remaining + 2,
            allowed=(0, 3, 4),
        )
        status = done.returncode
    except TrialError as error:
        if not isinstance(error.__cause__, subprocess.TimeoutExpired):
            raise
        status = 4
    if status == 4:
        trial.timed_out = True
        try:
            trial.command([binary, "queue", "cancel", item, "--json"], timeout=10)
        except TrialError as error:
            trial.log(f"Archon cancellation failed: {error}\n")
    detail = trial.command([binary, "queue", "show", item, "--json"])
    return status, trial.object_from(detail.stdout, "Archon queue show")


def archon(trial):
    branch = prepare_repo(trial)
    baseline = git(trial, "rev-parse", "HEAD").stdout.strip()
    data, address, plan = configure_archon(trial)
    trial.command([str(BIN / "archon"), "setup", "--json"])
    try:
        with (
            capture_store(trial, data / "aether" / "aether.db"),
            workspace_files(trial.workspace, trial.state, trial.env) as files,
        ):
            write_control(trial.state / "archon-workspace.json", files.checkpoint())
            with archon_daemons(trial, data, address):
                item = queue_archon(trial, branch, plan)
                status, detail = wait_archon(trial, item)
            pending = trial.state / "copying-archon-workspace"
            pending.touch()
            materialize_run(trial, detail, baseline, files)
            pending.replace(trial.state / "archon-workspace-materialized")
            if status != 0:
                reason = (
                    "Archon item timed out"
                    if status == 4
                    else "Archon item did not complete"
                )
                raise engine_failure(trial, reason)
    except WorkspaceError as error:
        raise TrialError("harness", str(error)) from error


ARMS = {
    "native": native,
    "native-claude": native,
    "claude": native,
    "aether": aether,
    "aether-noprompt": aether,
    "aether-noprompt-bash": aether,
    "archon": archon,
}


def parse_input(args):
    if len(args) != 4 or args[0] not in ARMS or args[3] not in MODELS:
        raise TrialError(
            "harness",
            "Expected ARM INSTRUCTION_PATH MONOTONIC_AGENT_DEADLINE PINNED_MODEL",
        )
    arm, instruction, seconds, model = args
    try:
        deadline = float(seconds)
    except ValueError as error:
        raise TrialError(
            "harness", "Expected a positive monotonic agent deadline"
        ) from error
    if not math.isfinite(deadline) or deadline <= 0:
        raise TrialError("harness", "Expected a positive monotonic agent deadline")
    path = Path(instruction).absolute()
    if not path.is_file():
        raise TrialError("harness", "Instruction path is not a regular file")
    return ARMS[arm], path, deadline, MODELS[model]


def control_dir():
    return LOG_DIR.with_name(LOG_DIR.name + "-control")


def write_control(path, value):
    assert path.parent.is_dir() and path.is_absolute()
    staging = path.with_name(path.name + ".next")
    staging.write_text(json.dumps(value, allow_nan=False), encoding="utf-8")
    staging.replace(path)


def outcome(trial=None, *, category=None, detail=None, treatment=None, timed_out=False):
    selected = trial.treatment if trial else treatment
    usage = outcome_usage(trial)
    return {
        "model": selected.model if selected else None,
        "timed_out": trial.timed_out if trial else timed_out,
        "tokens": sum(usage.values())
        if usage is not None
        else trial.tokens
        if trial
        else None,
        **(
            {
                "token_breakdown": usage,
                "token_cap_hit": trial.token_cap_hit if trial else False,
            }
            if selected and selected.effort == "high"
            else {}
        ),
        "cost": trial.cost if trial else None,
        "error_class": category,
        "detail": detail,
    }


def outcome_usage(trial):
    if trial is None or trial.treatment.effort != "high":
        return None
    if (
        trial.token_guard is not None
        and (usage := trial.token_guard.breakdown()) is not None
    ):
        return usage
    return trial.token_breakdown


def evaluate(arm, trial, codex_home):
    try:
        trial.check_deadline()
        if codex_home is not None:
            configure_codex(
                trial,
                codex_home,
                native_frontier=arm is native and trial.treatment.effort == "high",
            )
        if trial.treatment.effort == "high":
            trial.token_guard = TokenGuard(trial.treatment.cli, trial.env, TOKEN_LIMIT)
        arm(trial)
        trial.check_token_limit()
        return outcome(trial)
    except TrialError as error:
        return outcome(trial, category=error.category, detail=str(error))
    except OSError as error:
        return outcome(
            trial,
            category="harness",
            detail=f"Container I/O failed ({type(error).__name__})",
        )
    except sqlite3.Error as error:
        return outcome(
            trial,
            category="harness",
            detail=f"Could not read Aether usage ({type(error).__name__})",
        )


def main(args, stdin):
    treatment = None
    try:
        arm, instruction, deadline, treatment = parse_input(args)
        result = launch_trial(args[0], arm, instruction, deadline, treatment, stdin)
    except TrialError as error:
        result = outcome(
            category=error.category, detail=redact(str(error)), treatment=treatment
        )
    except (OSError, ValueError) as error:
        result = outcome(
            category="harness",
            detail=f"Container setup failed ({type(error).__name__})",
            treatment=treatment,
        )
    print(json.dumps(result, allow_nan=False), flush=True)


def configure_ablation(trial, name):
    assert name in ARMS and trial.auth is not None
    assert "AETHER_PARITY_ABLATE" not in trial.env
    if name in ("aether-noprompt", "aether-noprompt-bash"):
        trial.env["AETHER_PARITY_ABLATE"] = (
            "vendor_prompt,bash_only" if name.endswith("-bash") else "vendor_prompt"
        )
    if name == "aether-noprompt-bash":
        trial.env["AETHER_PARITY_BASH_TIMEOUT_MS"] = str(agent_cap_ms())


def agent_cap_ms():
    value = os.environ.get("TB_AGENT_TIMEOUT_MS", "")
    if not value.isascii() or not value.isdecimal() or int(value) <= 0:
        raise TrialError("harness", "Invalid task agent timeout")
    return int(value)


def frontier_instruction(instruction, state):
    assert instruction.is_file() and instruction.is_absolute()
    assert state.is_dir() and state.is_absolute()
    content = instruction.read_text(encoding="utf-8")
    capped = state / "instruction.md"
    capped.write_text(
        f"{content.rstrip()}\n\nThe agent cap for this trial is {agent_cap_ms() / 1000:g} "
        "seconds, including setup and shutdown. This cap supersedes the original task time limit.\n",
        encoding="utf-8",
    )
    return capped


def evaluate_with_wire(arm, trial, codex_home):
    assert trial.auth is not None and trial.logs.is_dir()
    if os.environ.get("TB_CAPTURE_WIRE") != "1":
        return evaluate(arm, trial, codex_home)
    import wire

    wire.configure(trial)
    result = evaluate(arm, trial, codex_home)
    if result["error_class"] in (None, "agent"):
        try:
            wire.capture(trial)
        except Exception as error:  # noqa: BLE001
            if result["error_class"] == "agent":
                trial.log(f"Wire capture failed ({type(error).__name__})\n")
                return result
            return outcome(
                trial,
                category="harness",
                detail=f"Wire capture failed ({type(error).__name__})",
            )
    return result


def launch_trial(name, arm, instruction, deadline, treatment, stdin):
    assert ARMS[name] is arm and treatment in TREATMENTS.values()
    assert instruction.is_absolute() and math.isfinite(deadline)
    auth = read_trial_auth(treatment, stdin)
    with ExitStack() as cleanup:
        state = Path(
            cleanup.enter_context(
                tempfile.TemporaryDirectory(prefix="tb-", dir=STATE_DIR)
            )
        )
        LOG_DIR.mkdir(mode=0o700, exist_ok=False)
        control_dir().mkdir(mode=0o700, exist_ok=False)
        trial = Trial(
            Path.cwd(),
            instruction,
            deadline,
            state,
            LOG_DIR,
            child_environment(state, os.environ),
            auth,
            treatment,
        )
        if treatment.effort == "high":
            trial.env.update(TB_MODEL=treatment.model, TB_TRIAL_STATE=str(state))
            trial.instruction = frontier_instruction(instruction, state)
        configure_ablation(trial, name)
        write_control(
            control_dir() / "active.json",
            {
                "arm": name,
                "model": treatment.model,
                "state": str(state.resolve()),
                "workspace": str(trial.workspace),
            },
        )
        codex_home = None
        if treatment.cli == "codex":
            codex_home = Path(
                cleanup.enter_context(
                    tempfile.TemporaryDirectory(prefix="tb-codex-", dir=CODEX_STATE_DIR)
                )
            )
        result = evaluate_with_wire(arm, trial, codex_home)
        if result["detail"] is not None:
            result["detail"] = trial.redact(result["detail"])
        write_control(control_dir() / "complete.json", result)
    return result


if __name__ == "__main__":
    main(sys.argv[1:], sys.stdin.buffer)
