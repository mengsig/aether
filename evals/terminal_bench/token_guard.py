"""Count completed inference receipts as the vendor CLIs append them."""

import json
from pathlib import Path

CLAUDE_FIELDS = (
    "input_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
    "output_tokens",
)
CLAUDE_MODEL_FIELDS = (
    "inputTokens",
    "cacheReadInputTokens",
    "cacheCreationInputTokens",
    "outputTokens",
)
CODEX_FIELDS = (
    "input_tokens",
    "cached_input_tokens",
    "cache_write_input_tokens",
    "output_tokens",
)
AETHER_FIELDS = (
    "input_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "output_tokens",
)
TOKEN_FIELDS = ("input", "cache_read", "cache_write", "output")
CODEX_TOOL_TYPES = {
    "custom_tool_call",
    "function_call",
    "image_generation_call",
    "local_shell_call",
    "tool_search_call",
    "web_search_call",
}


class ReceiptError(ValueError):
    """A native session log did not contain valid token evidence."""


def receipt_counts(usage, fields):
    if not isinstance(usage, dict):
        raise ReceiptError("Expected a token usage object")
    assert len(fields) == len(TOKEN_FIELDS)
    counts = []
    assert len(set(fields)) == len(fields)
    for field, key in zip(fields, TOKEN_FIELDS, strict=True):
        amount = (
            usage.get(field, 0)
            if key in {"cache_read", "cache_write"}
            else usage.get(field)
        )
        if type(amount) is not int or amount < 0:
            raise ReceiptError(f"Invalid {field} in token receipt")
        counts.append(amount)
    if fields == CODEX_FIELDS:
        counts[0] -= counts[1]
        if counts[0] < 0:
            raise ReceiptError("Cached tokens exceed input tokens")
    return tuple(counts)


class TokenGuard:
    def __init__(self, cli, env, limit):
        assert cli in {"claude", "codex"}
        assert type(limit) is int and limit > 0
        self.cli = cli
        self.limit = limit
        if cli == "claude":
            home = Path(env.get("CLAUDE_CONFIG_DIR", Path(env["HOME"]) / ".claude"))
            self.sessions = home / "projects"
            self.pattern = "*.jsonl"
        else:
            self.sessions = Path(env["CODEX_HOME"]) / "sessions"
            self.pattern = "rollout-*.jsonl"
        assert self.sessions.is_absolute()
        self.offsets = {}
        self.counts = {}
        self.total = 0
        self.buckets = dict.fromkeys(TOKEN_FIELDS, 0)
        self.calls = set()
        self.unidentified_call = False
        self.turns = 0

    def breakdown(self):
        return self.buckets.copy() if self.counts else None

    def activity(self):
        calls = None
        if not self.unidentified_call and (self.counts or self.calls):
            calls = len(self.calls)
        return {
            "model_turns": self.turns if self.counts else None,
            "tool_calls": calls,
        }

    def poll(self):
        for path in self.sessions.rglob(self.pattern):
            self.read(path)
        return self.total >= self.limit

    def read(self, path):
        assert path.is_relative_to(self.sessions)
        if path.is_symlink() or not path.is_file():
            raise ReceiptError("Native token receipt must be a regular file")
        with path.open("rb") as stream:
            offset = self.offsets.get(path, 0)
            if offset > path.stat().st_size:
                raise ReceiptError("Native session log was truncated")
            stream.seek(offset)
            while line := stream.readline():
                if not line.endswith(b"\n"):
                    break
                try:
                    event = json.loads(line)
                except ValueError as error:
                    raise ReceiptError("Invalid native session event") from error
                if not isinstance(event, dict):
                    raise ReceiptError("Expected a native session event object")
                if self.cli == "claude":
                    self.claude_event(event)
                else:
                    self.codex_event(path, event)
                end = stream.tell()
                assert end > offset
                self.offsets[path] = offset = end

    def claude_event(self, event):
        if event.get("type") != "assistant":
            return
        message = event.get("message")
        if not isinstance(message, dict):
            raise ReceiptError("Invalid Claude assistant event")
        if message.get("model") == "<synthetic>":
            return
        for block in message.get("content", []):
            if isinstance(block, dict) and block.get("type") in {
                "tool_use",
                "server_tool_use",
            }:
                self.record_call(block.get("id"))
        usage = message.get("usage")
        if usage is None:
            return
        message_id = message.get("id")
        if not isinstance(message_id, str) or not message_id:
            raise ReceiptError("Claude token receipt has no message ID")
        self.record(message_id, receipt_counts(usage, CLAUDE_FIELDS))
        self.turns = len(self.counts)

    def record_call(self, call_id):
        if not isinstance(call_id, str) or not call_id:
            self.unidentified_call = True
        else:
            self.calls.add(call_id)

    def codex_event(self, path, event):
        payload = event.get("payload")
        if not isinstance(payload, dict):
            return
        if (
            event.get("type") == "response_item"
            and payload.get("type") in CODEX_TOOL_TYPES
        ):
            self.record_call(payload.get("call_id") or payload.get("id"))
            return
        if event.get("type") != "event_msg":
            return
        if payload.get("type") != "token_count":
            return
        info = payload.get("info")
        if info is None:
            return
        if not isinstance(info, dict):
            raise ReceiptError("Invalid Codex token count")
        counts = receipt_counts(info.get("total_token_usage"), CODEX_FIELDS)
        before = self.total
        self.record(path, counts)
        if self.total > before:
            self.turns += 1

    def record(self, key, counts):
        assert key
        assert len(counts) == len(TOKEN_FIELDS) and all(value >= 0 for value in counts)
        before = self.counts.get(key, (0, 0, 0, 0))
        delta = sum(counts) - sum(before)
        if delta < 0:
            return
        self.counts[key] = counts
        self.total += delta
        for field, new, old in zip(TOKEN_FIELDS, counts, before, strict=True):
            self.buckets[field] += new - old
