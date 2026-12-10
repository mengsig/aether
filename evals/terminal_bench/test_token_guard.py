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
    event = {"type": "assistant", "message": {"id": "one", "usage": usage}}
    first = json.dumps(event)
    session.write_text(first)
    assert not guard.poll()
    assert guard.total == 0
    with session.open("a") as stream:
        stream.write("\n" + first + "\n")
    assert not guard.poll()
    assert guard.total == 13
    event["message"]["id"] = "two"
    with session.open("a") as stream:
        stream.write(json.dumps(event) + "\n")
    assert guard.poll()
    assert guard.total == 26


def test_codex_guard_uses_cumulative_receipts_without_double_counting_cache(tmp_path):
    guard = TokenGuard("codex", {"CODEX_HOME": str(tmp_path)}, 18)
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
    usage.update(input_tokens=12, cached_input_tokens=10, output_tokens=6)
    with session.open("a") as stream:
        stream.write(json.dumps(event) + "\n")
    assert guard.poll()
    assert guard.total == 18
    usage["input_tokens"] = -1
    with session.open("a") as stream:
        stream.write(json.dumps(event) + "\n")
    with pytest.raises(ReceiptError, match="Invalid input_tokens"):
        guard.poll()
