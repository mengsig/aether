#!/usr/bin/env python3
"""Drive a real command/exec with the sandbox policy Aether sends on turn/start."""

import json
import os
from pathlib import Path
import subprocess
import sys


def run_shell(cwd, policy, state):
    with subprocess.Popen(
        ["timeout", "--kill-after=2s", "7s", "codex", "app-server"],
        cwd=cwd,
        env={**os.environ, "CODEX_HOME": str(state)},
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    ) as server:
        try:
            requests = [
                {"id": 1, "method": "initialize", "params": {
                    "clientInfo": {"name": "aether-shell-probe", "version": "1"},
                }},
                {"method": "initialized"},
                {"id": 2, "method": "command/exec", "params": {
                    "cwd": cwd,
                    "sandboxPolicy": policy,
                    "command": ["sh", "-c", "git log -1 --format=%s && git diff --no-ext-diff -- tracked.txt"],
                    "timeoutMs": 3000,
                }},
            ]
            for request in requests:
                print(json.dumps(request), file=server.stdin, flush=True)
            for line in server.stdout:
                reply = json.loads(line)
                if "error" in reply and reply.get("id") in (1, 2):
                    raise RuntimeError(reply["error"])
                if reply.get("id") == 2:
                    return reply["result"]
            raise RuntimeError("Codex exited before command/exec returned")
        finally:
            server.terminate()


def reply(request, result):
    assert "id" in request and "method" in request
    print(json.dumps({"id": request["id"], "result": result}), flush=True)


def notify(method, params):
    print(json.dumps({"method": method, "params": params}), flush=True)


def serve():
    fixture = Path(__file__).resolve().parent
    state = fixture / "codex-state"
    state.mkdir()
    cwd = None
    for line in sys.stdin:
        request = json.loads(line)
        match request["method"]:
            case "initialize":
                reply(request, {})
            case "initialized":
                continue
            case "thread/start":
                cwd = request["params"]["cwd"]
                reply(request, {"thread": {"id": "review-thread"}})
            case "mcpServerStatus/list":
                reply(request, {"data": [{"name": "aether", "tools": {"complete_task": {}}}]})
            case "turn/start":
                assert cwd == os.getcwd()
                policy = request["params"]["sandboxPolicy"]
                assert policy["type"] == "workspaceWrite" and policy["networkAccess"] is False
                report = run_shell(cwd, policy, state)
                (fixture / "shell-result.json").write_text(json.dumps(report), encoding="utf-8")
                turn = {"id": "review-turn", "status": "completed", "items": []}
                reply(request, {"turn": turn})
                notify("item/completed", {"item": {
                    "type": "agentMessage", "id": "answer", "text": "Shell probe finished.",
                }})
                notify("turn/completed", {"turn": turn})
                return
            case method:
                raise RuntimeError(f"unexpected app-server method {method}")


if __name__ == "__main__":
    serve()
