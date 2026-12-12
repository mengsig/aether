"""Validate subscription credentials and redact at output boundaries."""

import base64
import binascii
import hashlib
import json
import os
import re
import stat
from dataclasses import dataclass
from pathlib import Path

if __package__:
    from .common import PilotError
    from .treatment import CODEX_AUTH_MOUNT
else:
    from common import PilotError
    from treatment import CODEX_AUTH_MOUNT

OAUTH = re.compile(r"sk-ant-o(?:at|rt)[0-9]{2}-[A-Za-z0-9_~+/=.-]+", re.ASCII)
ACCESS = re.compile(r"sk-ant-oat[0-9]{2}-[A-Za-z0-9_~+/=.-]{20,}", re.ASCII)
JWT = re.compile(r"eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+")
CODEX_SECRET = re.compile(
    rf"{JWT.pattern}|\brt_[A-Za-z0-9_-]{{16,}}|\bsk-(?:proj-|svcacct-)?[A-Za-z0-9_-]{{20,}}"
)
ACCOUNT = re.compile(
    r'((?:chatgpt[_-])?(?:account|user)[_-]id["\']?\s*[:=]\s*["\']?)'
    r"([A-Za-z0-9_@.-]{8,})",
    re.IGNORECASE,
)
MARKER = "[redacted]"
TOKEN_ENV = "CLAUDE_CODE_OAUTH_TOKEN"
LOG_LIMIT = 32 * 1024**2
CREDENTIAL_LIMIT = 64 * 1024


class CredentialUnavailable(PilotError):
    """A validated trial credential could not be supplied at runtime."""


def redact(text, values=()):
    assert isinstance(text, str)
    assert all(values)
    for value in sorted(values, key=len, reverse=True):
        text = text.replace(value, MARKER)
    text = CODEX_SECRET.sub(MARKER, OAUTH.sub(MARKER, text))
    return ACCOUNT.sub(r"\g<1>" + MARKER, text)


@dataclass(frozen=True, repr=False)
class OAuth:
    access: str | None
    values: tuple[str, ...]
    codex_source: Path | None = None
    codex_sha256: str | None = None
    codex_mount_source: Path | None = None

    def __post_init__(self):
        assert (self.access is None) != (self.codex_source is None)
        assert (self.codex_sha256 is None) == (self.codex_source is None)
        assert self.values and all(self.values)
        if self.codex_mount_source is not None:
            assert self.codex_mount_source.is_absolute()
            assert (
                self.codex_source is not None
                and self.codex_mount_source != self.codex_source
            )
        if self.codex_source is not None:
            assert self.codex_source.is_absolute()
            return
        if not isinstance(self.access, str) or not ACCESS.fullmatch(self.access):
            raise PilotError("Claude Code subscription OAuth access token required")
        assert self.access in self.values

    def redact(self, text):
        paths = ()
        if self.codex_source is not None:
            paths = (str(self.codex_source), str(CODEX_AUTH_MOUNT), self.codex_sha256)
        if self.codex_mount_source is not None:
            paths += (str(self.codex_mount_source),)
        return redact(text, (*self.values, *paths))

    def verify(self, text):
        # Also catch partial tokens in a copied log, without printing the prefix.
        if self.redact(text) != text or any(
            value[:22] in text for value in self.values
        ):
            raise PilotError("OAuth prefix remains in retained output")

    def pipe_message(self):
        message = (
            str(self.codex_source)
            if self.codex_source is not None
            else [self.access, self.values]
        )
        return (json.dumps(message) + "\n").encode()


def read_oauth(path, env=None):
    env = os.environ if env is None else env
    supplied = env.get(TOKEN_ENV)
    values = ()
    access = None
    if path.exists():
        with path.open("rb") as f:
            info = os.fstat(f.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_size > CREDENTIAL_LIMIT:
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


def open_codex_auth(path):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError as error:
        raise PilotError("Could not open the Codex ChatGPT auth.json file") from error
    return os.fdopen(fd, "rb")


def codex_account_ids(token):
    assert JWT.fullmatch(token)
    payload = token.split(".")[1]
    claims = json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))
    if not isinstance(claims, dict):
        raise TypeError("Expected object claims")
    auth = claims.get("https://api.openai.com/auth", {})
    if not isinstance(auth, dict):
        raise TypeError("Expected object auth claims")
    return [
        value
        for key, value in auth.items()
        if key.endswith(("account_id", "user_id")) and isinstance(value, str) and value
    ]


def codex_oauth(stream, source):
    assert source.is_absolute()
    assert stream.readable() and not stream.writable()
    raw = read_codex_bytes(stream)
    error = "Expected a Codex ChatGPT OAuth login in auth.json"
    try:
        data = json.loads(raw)
        if not isinstance(data, dict) or data.get("auth_mode") != "chatgpt":
            raise ValueError(error)
        supported = {"auth_mode", "last_refresh", "tokens"}
        if any(
            value is not None for key, value in data.items() if key not in supported
        ):
            raise ValueError(error)
        tokens = data["tokens"]
        if not isinstance(tokens, dict):
            raise TypeError(error)
        access, identity, refresh = (
            tokens[key] for key in ("access_token", "id_token", "refresh_token")
        )
        ids = [
            tokens[key]
            for key in ("account_id", "login_owner_id")
            if tokens.get(key) is not None
        ]
        if not JWT.fullmatch(access) or not JWT.fullmatch(identity):
            raise ValueError(error)
        if not re.fullmatch(r"[A-Za-z0-9._~-]{16,}", refresh) or refresh.startswith(
            "sk-"
        ):
            raise ValueError(error)
        if any(not isinstance(value, str) or not value.strip() for value in ids):
            raise ValueError(error)
        values = (
            access,
            identity,
            refresh,
            *ids,
            *codex_account_ids(access),
            *codex_account_ids(identity),
        )
    except (ValueError, TypeError, KeyError, binascii.Error):
        raise PilotError(error) from None
    return OAuth(
        None, tuple(dict.fromkeys(values)), source, hashlib.sha256(raw).hexdigest()
    )


def read_codex_bytes(stream):
    info = os.fstat(stream.fileno())
    error = "Expected a small regular Codex ChatGPT auth.json file"
    if not stat.S_ISREG(info.st_mode) or info.st_size > CREDENTIAL_LIMIT:
        raise PilotError(error)
    raw = stream.read(CREDENTIAL_LIMIT + 1)
    if len(raw) > CREDENTIAL_LIMIT:
        raise PilotError(error)
    return raw


def checked_codex_bytes(oauth):
    assert oauth.codex_source is not None and oauth.codex_source.is_absolute()
    assert oauth.codex_sha256 is not None
    try:
        with open_codex_auth(oauth.codex_source) as stream:
            raw = read_codex_bytes(stream)
    except (OSError, PilotError) as error:
        raise CredentialUnavailable(
            "Could not read the validated Codex auth.json"
        ) from error
    if hashlib.sha256(raw).hexdigest() != oauth.codex_sha256:
        raise CredentialUnavailable(
            "Codex login changed before mount validation; retry with a fresh run ID"
        )
    return raw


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
