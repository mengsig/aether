"""Refuse out-of-treatment CLI and Codex RPC requests before inference."""

import json
import os
import subprocess
import sys
from contextlib import suppress
from pathlib import Path
from threading import Thread

if __package__:
    from .treatment import HAIKU, LUNA, MODELS
else:
    from treatment import HAIKU, LUNA, MODELS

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
VENDOR_SETTINGS = {
    'developer_instructions=""',
    "project_doc_max_bytes=0",
    "include_apps_instructions=false",
    "include_collaboration_mode_instructions=false",
    "include_permissions_instructions=false",
}
BASH_SETTINGS = {
    "tools.experimental_request_user_input.enabled=false",
    "tools.update_plan.enabled=false",
}
MAX_MODEL_CATALOG_BYTES = 8 * 1024 * 1024


class ModelRefused(ValueError):
    """An engine request would bypass the treatment pin."""


def check_cli_model(args, treatment):
    assert treatment in MODELS.values()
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


def private_file(value):
    raw = json.loads(value)
    if not isinstance(raw, str) or not Path(raw).is_absolute():
        raise ModelRefused(f"{REFUSED}; expected a private config path")
    state = Path(os.environ["TB_TRIAL_STATE"]).resolve(strict=True)
    path = Path(raw).resolve(strict=True)
    if not path.is_relative_to(state) or not path.is_file():
        raise ModelRefused(f"{REFUSED}; config path escaped trial state")
    return path


def catalog_model(path, slug):
    if path.stat().st_size > MAX_MODEL_CATALOG_BYTES:
        raise ModelRefused(f"{REFUSED}; oversized model catalog")
    catalog = json.loads(path.read_text(encoding="utf-8"))
    models = catalog.get("models") if isinstance(catalog, dict) else None
    if not isinstance(models, list) or not all(
        isinstance(model, dict) for model in models
    ):
        raise ModelRefused(f"{REFUSED}; invalid model catalog")
    matches = [model for model in models if model.get("slug") == slug]
    if len(matches) != 1:
        raise ModelRefused(f"{REFUSED}; model catalog must pin {slug}")
    return matches[0]


def permits_ablation_override(override, treatment):
    if treatment.effort != "high":
        return False
    switches = os.environ.get("AETHER_PARITY_ABLATE", "").split(",")
    key, _, value = override.partition("=")
    if "vendor_prompt" in switches:
        if override in VENDOR_SETTINGS:
            return True
        if key == "model_instructions_file":
            return private_file(value).is_file()
    if "bash_only" not in switches:
        return False
    if override in BASH_SETTINGS:
        return True
    if key == "background_terminal_max_timeout":
        return value.isdecimal() and value == os.environ.get(
            "AETHER_PARITY_BASH_TIMEOUT_MS"
        )
    if key != "model_catalog_json":
        return False
    original = Path(os.environ["CODEX_HOME"]) / "models.json"
    expected = catalog_model(original, treatment.model)
    expected.update(
        tool_mode="direct",
        apply_patch_tool_type=None,
        experimental_supported_tools=[],
        supports_search_tool=False,
    )
    return catalog_model(private_file(value), treatment.model) == expected


def check_codex_config_args(args, treatment=LUNA):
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
            } and not permits_ablation_override(
                override[0] if override else "", treatment
            ):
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


def check_request(line, treatment=LUNA):
    msg = rpc_message(line)
    method = msg.get("method")
    if method in MODEL_REQUESTS:
        params = msg.get("params")
        if not isinstance(params, dict) or params.get("model") != treatment.model:
            raise ModelRefused(f"{REFUSED}; expected {treatment.ref}")
        if params.get("modelProvider") is not None or not exclusion_filters_only(
            params.get("config")
        ):
            raise ModelRefused(f"{REFUSED}; unexpected Codex thread configuration")
    elif method not in CONTROL_REQUESTS and (method is not None or "id" not in msg):
        raise ModelRefused(f"{REFUSED}; unexpected Codex RPC method")


def check_reply(line, treatment=LUNA):
    result = rpc_message(line).get("result")
    if (
        isinstance(result, dict)
        and "model" in result
        and result["model"] != treatment.model
    ):
        raise ModelRefused(f"{REFUSED}; Codex did not resolve {treatment.ref}")


def forward_requests(server, treatment):
    assert server.stdin is not None and server.pid > 0
    try:
        with os.fdopen(os.dup(sys.stdin.fileno()), "rb") as stdin:
            for line in stdin:
                check_request(line, treatment)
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


def relay_codex(binary, args, treatment):
    assert args[0] == "app-server" and binary.is_absolute()
    with subprocess.Popen(
        [str(binary), *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE
    ) as server:
        assert server.stdout is not None and server.stdin is not None
        Thread(target=forward_requests, args=(server, treatment), daemon=True).start()
        try:
            for line in server.stdout:
                check_reply(line, treatment)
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
    binary = ENGINES / cli
    try:
        if args in (
            ["--version"],
            ["--help"],
            ["app-server", "--help"],
            ["debug", "models", "--bundled"],
        ):
            os.execv(binary, [str(binary), *args])
        default = {"claude": HAIKU, "codex": LUNA}[cli]
        treatment = MODELS.get(os.environ.get("TB_MODEL", default.model))
        if treatment is None or treatment.cli != cli:
            raise ModelRefused(f"{REFUSED}; invalid engine treatment")
        # Archon's Claude readiness check; it runs no model.
        if treatment.cli == "claude" and args == ["auth", "status"]:
            os.execv(binary, [str(binary), *args])
        if treatment.cli == "codex":
            check_codex_config_args(args, treatment)
            if args and args[0] == "app-server":
                return relay_codex(binary, args, treatment)
            if not args or args[0] != "exec":
                raise ModelRefused(f"{REFUSED}; expected Codex exec or app-server")
        check_cli_model(args, treatment)
        os.execv(binary, [str(binary), *args])
    except (ValueError, TypeError, KeyError, OSError) as error:
        report_refusal(error)
        return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
