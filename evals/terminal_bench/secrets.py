"""Read OAuth into memory and redact at output boundaries."""

import json
import os
import re
import stat
from dataclasses import dataclass

from .common import PilotError

OAUTH = re.compile(r"sk-ant-o(?:at|rt)[0-9]{2}-[A-Za-z0-9_~+/=.-]+", re.ASCII)
ACCESS = re.compile(r"sk-ant-oat[0-9]{2}-[A-Za-z0-9_~+/=.-]{20,}", re.ASCII)
MARKER = "[redacted]"
TOKEN_ENV = "CLAUDE_CODE_OAUTH_TOKEN"
LOG_LIMIT = 32 * 1024**2


@dataclass(frozen=True, repr=False)
class OAuth:
    access: str
    values: tuple[str, ...]

    def __post_init__(self):
        if not ACCESS.fullmatch(self.access):
            raise PilotError("Claude Code subscription OAuth access token required")
        assert self.access in self.values
        assert all(self.values)

    def redact(self, text):
        # Replace shapes first; exact substitutions then cover plain or truncated values.
        text = OAUTH.sub(MARKER, text)
        for value in sorted(self.values, key=len, reverse=True):
            text = text.replace(value, MARKER)
        return text

    def verify(self, text):
        # Also catch partial tokens in a copied log, without printing the prefix.
        if OAUTH.search(text) or any(value[:22] in text for value in self.values):
            raise PilotError("OAuth prefix remains in retained output")

    def pipe_message(self):
        return (json.dumps([self.access, self.values]) + "\n").encode()


def read_oauth(path, env=None):
    env = os.environ if env is None else env
    supplied = env.get(TOKEN_ENV)
    values = ()
    access = None
    if path.exists():
        with path.open("rb") as f:
            info = os.fstat(f.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_size > 64 * 1024:
                raise PilotError("Expected a small Claude Code credentials file")
            try:
                fields = json.load(f)["claudeAiOauth"]
                access = fields.get("accessToken")
                values = tuple(
                    v
                    for k, v in fields.items()
                    if k.endswith("Token") and isinstance(v, str) and v
                )
            except (ValueError, TypeError, KeyError, AttributeError):
                raise PilotError(
                    "Could not read Claude Code subscription credentials"
                ) from None
    chosen = supplied or access
    if not isinstance(chosen, str):
        raise PilotError("Claude Code subscription OAuth was not found")
    return OAuth(chosen, tuple(dict.fromkeys((chosen, *values))))


def safe_text(path):
    # A task may create symlinks or devices in Harbor's scratch mounts.
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as f:
        info = os.fstat(f.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_size > LOG_LIMIT:
            raise PilotError("Expected a bounded regular text output")
        data = f.read(LOG_LIMIT + 1)
    if len(data) > LOG_LIMIT:
        raise PilotError("Trial output exceeded the text limit")
    return data.decode("utf-8", errors="replace")


def scan_directory(path, oauth):
    for item in path.rglob("*"):
        oauth.verify(str(item.relative_to(path)))
        if item.is_symlink():
            raise PilotError("Unexpected symlink in retained output")
        if item.is_file():
            oauth.verify(safe_text(item))
