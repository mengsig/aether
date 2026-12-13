#!/usr/bin/env python3
"""Check that a delegated native worker answers its parent's correction before completing.

Run with an Aether binary and optionally one of the receipt cases below.
"""
import json
from pathlib import Path
import re
import shlex
import sys
import tempfile
import time
import uuid

from upgrade_compat_engine import VERSION, emit, option, start
from upgrade_compat_fixture import Daemon, Fixture, write_executable

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "clients" / "python"))
from aether import AetherClient

PARENT = "Coordinate the compiler report"
OLD = "The debug build passes."
CORRECTION = "Check the release build instead."
NEW = "The release build passes."
IN_FLIGHT = "Only the debug artifact passed."
TIMEOUT = 8
EXPECTED_TURNS = {"stale": 2, "stale-after-reply": 2, "in-flight": 2,
                  "split": 2, "late-id": 2, "replayed-block": 2, "start-only": 2, "fresh": 1}


def call(bridge, tool, **arguments):
    reply = bridge.request("tools/call", {"name": tool, "arguments": arguments})
    result = reply["result"]
    assert not result.get("isError"), (tool, result)
    return result["content"][0]["text"]


def observe_child(bridge, socket, child, state):
    with AetherClient.connect_unix(str(socket)) as client:
        events = client.subscribe(after=0, query={"agent": child}).events(timeout=TIMEOUT)
        turns = 0
        sent = consumed = False
        delivery = None
        for event in events:
            kind = event["kind"]
            if kind["type"] == "agent.started":
                turns += 1
            elif kind["type"] == "agent.message" and kind["role"] == "assistant":
                if any(block.get("text") == OLD for block in kind["content"]):
                    assert not sent, "the child repeated its stale answer"
                    call(bridge, "send_message", to=child, content=CORRECTION)
                    sent = True
            elif kind["type"] == "inbox.delivered":
                item = kind["item"]
                message = item["kind"]
                if message["kind"] == "message" and CORRECTION in str(message["content"]):
                    assert sent and message["from"]["actor"] == "agent", message
                    delivery = item["id"]
            elif kind["type"] == "inbox.consumed" and delivery in kind["items"]:
                consumed = True
                (state / "consumed").touch()
            elif kind["type"] == "task.completed":
                assert sent and consumed, "the child completed before accepting the correction"
                assert kind["result"]["ended_without_completion"], kind
                return turns, kind["result"]["summary"]
            elif kind["type"] in ("agent.failed", "agent.cancelled"):
                raise AssertionError(kind)


def parent(args, state):
    config = json.loads(option(args, "--mcp-config"))["mcpServers"]["aether"]
    bridge, names = start(config["command"], config["args"])
    try:
        assert {"delegate", "send_message", "complete_task"} <= set(names)
        delegated = call(bridge, "delegate", role="worker", objective="Inspect the build",
                         model="claude-code/default", effort="low", leaf=True, wait=False)
        child = re.search(r"Delegated to agent (agt_[A-Z0-9]+)", delegated)
        assert child, delegated
        observed = observe_child(bridge, state.parent / "aetherd.sock", child[1], state)
        (state / "observed.json").write_text(json.dumps(observed))
        call(bridge, "complete_task", summary="Collected the compiler report.")
    finally:
        bridge.close()


def assistant_block(block, message_id):
    emit({"type": "assistant", "message": {"id": message_id, "role": "assistant", "model": "mock",
                                          "content": [block]}})


def assistant(text, message_id=None):
    assistant_block({"type": "text", "text": text}, message_id or uuid.uuid4().hex)


def delta(index, kind, value):
    emit({"type": "stream_event", "event": {"type": "content_block_delta", "index": index,
          "delta": {"type": f"{kind}_delta", kind: value}}})


def child_receipt(state, case):
    assistant(OLD)
    request_id = uuid.uuid4().hex
    split = case in ("split", "late-id", "replayed-block")
    if case == "in-flight":
        delta(0, "text", IN_FLIGHT)
    elif split:
        delta(0, "thinking", "Inspect the debug output")
        assistant_block({"type": "thinking", "thinking": "Inspect the debug output"},
                        None if case == "late-id" else request_id)
    elif case == "start-only":
        emit({"type": "stream_event", "event": {"type": "message_start",
              "message": {"id": request_id, "model": "mock"}}})
    steer = json.loads(input())
    assert steer["type"] == "user" and CORRECTION in str(steer["message"]), steer
    emit(dict(steer, isReplay=True))
    deadline = time.monotonic() + TIMEOUT
    while not (state / "consumed").is_file():
        assert time.monotonic() < deadline, "the daemon never recorded the acknowledgement"
        time.sleep(0.02)
    if case == "replayed-block":
        assistant(NEW)
    if split or case in ("in-flight", "start-only"):
        if split:
            delta(1, "text", IN_FLIGHT)
        assistant(IN_FLIGHT, request_id)
        return IN_FLIGHT
    if case != "stale":
        assistant(NEW)
    return NEW if case == "fresh" else OLD


def mock_claude(args, state, case):
    if "--version" in args:
        return print(VERSION)
    if args[:2] == ["auth", "status"]:
        return emit({"loggedIn": True})
    if "-p" not in args:
        raise ValueError(f"unexpected mock invocation: {args}")
    prompt = json.loads(input())
    session = option(args, "--resume") or option(args, "--session-id")
    emit({"type": "system", "subtype": "init", "session_id": session, "model": "mock", "tools": []})
    emit(dict(prompt, isReplay=True))
    if PARENT in str(prompt["message"]):
        parent(args, state)
        answer = "Collected the compiler report."
    elif "--resume" in args:
        assert (state / "consumed").is_file()
        answer = NEW
        assistant(answer)
    else:
        answer = child_receipt(state, case)
    emit({"type": "result", "subtype": "success", "session_id": session, "result": answer,
          "is_error": False, "usage": {"input_tokens": 3, "output_tokens": 1}})


def check(binary, directory, case):
    expected = EXPECTED_TURNS[case], NEW
    fixture = Fixture(directory / "t")
    command = shlex.join([sys.executable, str(Path(__file__).resolve()), "--mock",
                          str(fixture.engine_state), case])
    write_executable(fixture.fake_bin / "claude", f'#!/bin/sh\nexec {command} "$@"\n')
    daemon = Daemon(fixture, binary, "daemon")
    try:
        deadline = time.monotonic() + TIMEOUT
        while not fixture.socket.exists() or fixture.run([binary, "status"], check=False,
                                                         timeout=TIMEOUT).returncode:
            assert daemon.process.poll() is None and time.monotonic() < deadline, daemon.log_tail()
            time.sleep(0.02)
        fixture.run([binary, "run", "--yes", "--model", "claude-code/default", PARENT], timeout=20)
        turns, answer = json.loads((fixture.engine_state / "observed.json").read_text())
        print(f"{case} receipt: {turns} child turn(s), result = {answer!r}", flush=True)
        daemon.stop(binary)
        assert (turns, answer) == expected, (turns, answer)
    finally:
        fixture.kill_daemons()


if __name__ == "__main__":
    if sys.argv[1] == "--mock":
        mock_claude(sys.argv[4:], Path(sys.argv[2]), sys.argv[3])
    else:
        for case in sys.argv[2:] or EXPECTED_TURNS:
            with tempfile.TemporaryDirectory(prefix="steer-") as directory:
                check(Path(sys.argv[1]).resolve(), Path(directory), case)
