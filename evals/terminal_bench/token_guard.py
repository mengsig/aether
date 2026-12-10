"""Count completed inference receipts as the vendor CLIs append them."""

import json
from pathlib import Path

CLAUDE_FIELDS = (
    "input_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
    "output_tokens",
)
CODEX_FIELDS = ("input_tokens", "output_tokens")


class ReceiptError(ValueError):
    """A native session log did not contain valid token evidence."""


def token_total(usage, fields):
    if not isinstance(usage, dict):
        raise ReceiptError("Expected a token usage object")
    total = 0
    for field in fields:
        amount = usage.get(field)
        if amount is None and field.startswith("cache_"):
            continue
        if type(amount) is not int or amount < 0:
            raise ReceiptError(f"Invalid {field} in token receipt")
        total += amount
    return total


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
                except (ValueError, UnicodeError) as error:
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
        usage = message.get("usage")
        if usage is None:
            return
        message_id = message.get("id")
        if not isinstance(message_id, str) or not message_id:
            raise ReceiptError("Claude token receipt has no message ID")
        self.record(message_id, token_total(usage, CLAUDE_FIELDS))

    def codex_event(self, path, event):
        if event.get("type") != "event_msg":
            return
        payload = event.get("payload")
        if not isinstance(payload, dict) or payload.get("type") != "token_count":
            return
        info = payload.get("info")
        if info is None:
            return
        if not isinstance(info, dict):
            raise ReceiptError("Invalid Codex token count")
        self.record(path, token_total(info.get("total_token_usage"), CODEX_FIELDS))

    def record(self, key, total):
        assert key
        assert total >= 0
        before = self.counts.get(key, 0)
        if total > before:
            self.counts[key] = total
            self.total += total - before
