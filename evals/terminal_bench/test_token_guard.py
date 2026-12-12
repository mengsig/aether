import json

import pytest

from .token_guard import ReceiptError, TokenGuard


def test_claude_guard_counts_each_response_once_across_partial_writes(tmp_path):
    guard = TokenGuard("claude", {"HOME": str(tmp_path)}, 26)
    guard.sessions.mkdir(parents=True)
    session = guard.sessions / "trial.jsonl"
    usage = {
        "input_tokens": 3,
        "cache_read_input_tokens": 4,
        "cache_creation_input_tokens": 5,
        "output_tokens": 1,
    }
    event = {
        "type": "assistant",
        "message": {
            "id": "one",
            "usage": usage,
            "content": [{"type": "tool_use", "id": "call"}],
        },
    }
    first = json.dumps(event)
    session.write_text(first)
    assert not guard.poll()
    assert guard.total == 0
    with session.open("a") as stream:
        stream.write("\n" + first + "\n")
    assert not guard.poll()
    assert guard.total == 13
    tool_only = {
        "type": "assistant",
        "message": {"content": [{"type": "tool_use", "id": "second"}]},
    }
    event["message"]["id"] = "two"
    with session.open("a") as stream:
        stream.write(json.dumps(event) + "\n")
        stream.write(json.dumps(tool_only) + "\n")
    assert guard.poll()
    assert guard.total == 26
    assert guard.activity() == {"model_turns": 2, "tool_calls": 2}


def test_codex_guard_uses_cumulative_receipts_without_double_counting_cache(tmp_path):
    guard = TokenGuard("codex", {"CODEX_HOME": str(tmp_path)}, 20)
    guard.sessions.mkdir()
    session = guard.sessions / "rollout-root.jsonl"
    usage = {"input_tokens": 7, "cached_input_tokens": 5, "output_tokens": 3}
    event = {
        "type": "event_msg",
        "payload": {"type": "token_count", "info": {"total_token_usage": usage}},
    }
    session.write_text(json.dumps(event) + "\n")
    assert not guard.poll()
    assert guard.total == 10
    usage.update(
        input_tokens=12,
        cached_input_tokens=10,
        output_tokens=6,
        cache_write_input_tokens=2,
    )
    tool_call = {
        "type": "response_item",
        "payload": {"type": "custom_tool_call", "call_id": "one"},
    }
    with session.open("a") as stream:
        for record in (event, event, tool_call, tool_call):
            stream.write(json.dumps(record) + "\n")
    assert guard.poll()
    assert guard.total == 20
    assert guard.breakdown() == {
        "input": 2,
        "cache_read": 10,
        "cache_write": 2,
        "output": 6,
    }
    assert guard.activity() == {"model_turns": 2, "tool_calls": 1}
    with session.open("a") as stream:
        anonymous = {"type": "response_item", "payload": {"type": "web_search_call"}}
        stream.write(json.dumps(anonymous) + "\n")
    assert guard.poll()
    assert guard.activity() == {"model_turns": 2, "tool_calls": None}
    usage["input_tokens"] = -1
    with session.open("a") as stream:
        stream.write(json.dumps(event) + "\n")
    with pytest.raises(ReceiptError, match="Invalid input_tokens"):
        guard.poll()
