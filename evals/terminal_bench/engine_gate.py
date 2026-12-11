"""Refuse out-of-treatment CLI and Codex RPC requests before inference."""

import json
import os
import subprocess
import sys
from contextlib import suppress
from pathlib import Path
from threading import Thread

if __package__:
    from .treatment import HAIKU, LUNA
else:
    from treatment import HAIKU, LUNA

ENGINES = Path(__file__).resolve().parent / "engines"
MODEL_REQUESTS = {"thread/start", "thread/resume", "turn/start"}
CONTROL_REQUESTS = {
    "initialize",
    "initialized",
    "account/rateLimits/read",
    "config/read",
    "environment/add",
    "mcpServerStatus/list",
    "thread/read",
    "turn/steer",
    "turn/interrupt",
}
REFUSED = "Model gate refused a request outside the pilot treatment"


class ModelRefused(ValueError):
    """An engine request would bypass the treatment pin."""


def check_cli_model(args, treatment):
    assert treatment in (HAIKU, LUNA)
    assert all(isinstance(arg, str) for arg in args)
    values = [
        args[index + 1 : index + 2]
        for index, arg in enumerate(args)
        if arg in ("--model", "-m")
    ]
    if values != [[treatment.model]] or any(
        arg.startswith(("--fallback-model", "--model="))
        or (arg.startswith("-m") and arg != "-m")
        for arg in args
    ):
        raise ModelRefused(f"{REFUSED}; expected {treatment.ref}")


def check_codex_config_args(args):
    for index, arg in enumerate(args):
        if arg.startswith(
            (
                "-p",
                "--profile",
                "--remote",
                "--cloud",
                "--oss",
                "--local-provider",
                "--ignore-user-config",
                "--enable",
            )
        ):
            raise ModelRefused(f"{REFUSED}; alternate Codex configuration")
        if arg in ("-c", "--config"):
            # The pinned callers use separated override arguments.
            override = args[index + 1 : index + 2]
            key = override[0].partition("=")[0] if override else ""
            if key.split(".")[0] not in {
                "agents",
                "features",
                "mcp_servers",
                "model_auto_compact_token_limit",
                "model_reasoning_effort",
                "shell_environment_policy",
                "web_search",
            }:
                raise ModelRefused(
                    f"{REFUSED}; unexpected Codex configuration override"
                )
        elif arg.startswith(("-c", "--config=")):
            raise ModelRefused(f"{REFUSED}; unsupported Codex configuration override")


def rpc_message(line):
    message = json.loads(line)
    if not isinstance(message, dict):
        raise ModelRefused(f"{REFUSED}; expected a Codex RPC object")
    return message


def exclusion_filters_only(config):
    if config is None or config == {}:
        return True
    if not isinstance(config, dict) or config.keys() != {"shell_environment_policy"}:
        return False
    policy = config["shell_environment_policy"]
    if not isinstance(policy, dict) or policy.keys() != {"filters"}:
        return False
    filters = policy["filters"]
    return isinstance(filters, dict) and all(
        rule == "exclude" for rule in filters.values()
    )


def check_request(line):
    msg = rpc_message(line)
    method = msg.get("method")
    if method in MODEL_REQUESTS:
        params = msg.get("params")
        if not isinstance(params, dict) or params.get("model") != LUNA.model:
            raise ModelRefused(f"{REFUSED}; expected {LUNA.ref}")
        if params.get("modelProvider") is not None or not exclusion_filters_only(
            params.get("config")
        ):
            raise ModelRefused(f"{REFUSED}; unexpected Codex thread configuration")
    elif method not in CONTROL_REQUESTS and (method is not None or "id" not in msg):
        raise ModelRefused(f"{REFUSED}; unexpected Codex RPC method")


def check_reply(line):
    result = rpc_message(line).get("result")
    if isinstance(result, dict) and "model" in result and result["model"] != LUNA.model:
        raise ModelRefused(f"{REFUSED}; Codex did not resolve {LUNA.ref}")


def forward_requests(server):
    assert server.stdin is not None and server.pid > 0
    try:
        with os.fdopen(os.dup(sys.stdin.fileno()), "rb") as stdin:
            for line in stdin:
                check_request(line)
                server.stdin.write(line)
                server.stdin.flush()
    except (ValueError, TypeError) as error:
        report_refusal(error)
        server.kill()
    except BrokenPipeError:
        # The app server exited. The relay returns its exit status.
        return
    finally:
        with suppress(BrokenPipeError):
            server.stdin.close()


def relay_codex(binary, args):
    assert args[0] == "app-server" and binary.is_absolute()
    with subprocess.Popen(
        [str(binary), *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE
    ) as server:
        assert server.stdout is not None and server.stdin is not None
        Thread(target=forward_requests, args=(server,), daemon=True).start()
        try:
            for line in server.stdout:
                check_reply(line)
                sys.stdout.buffer.write(line)
                sys.stdout.buffer.flush()
        finally:
            try:
                server.wait(timeout=1)
            except subprocess.TimeoutExpired:
                server.kill()
    assert server.returncode is not None
    return server.returncode if server.returncode >= 0 else 128 - server.returncode


def report_refusal(error):
    message = str(error) if isinstance(error, ModelRefused) else REFUSED
    print(message, file=sys.stderr, flush=True)


def main(argv):
    cli, *args = argv
    treatment = {"claude": HAIKU, "codex": LUNA}[cli]
    binary = ENGINES / cli
    try:
        if args in (
            ["--version"],
            ["--help"],
            ["app-server", "--help"],
            ["debug", "models", "--bundled"],
        ):
            os.execv(binary, [str(binary), *args])
        # Archon's Claude readiness check; it runs no model.
        if treatment == HAIKU and args == ["auth", "status"]:
            os.execv(binary, [str(binary), *args])
        if treatment == LUNA:
            check_codex_config_args(args)
            if args and args[0] == "app-server":
                return relay_codex(binary, args)
            if not args or args[0] != "exec":
                raise ModelRefused(f"{REFUSED}; expected Codex exec or app-server")
        check_cli_model(args, treatment)
        os.execv(binary, [str(binary), *args])
    except (ValueError, TypeError) as error:
        report_refusal(error)
        return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
