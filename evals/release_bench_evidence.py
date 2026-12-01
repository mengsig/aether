"""The bounded evidence bundle each release-bench trial keeps for diagnosis.

`<trial>/evidence/` holds, for every arm: the agent transcript (the native CLI's
event stream, or every agent's events from the Aether store, per agent), each
hidden check's name, verdict and truncated failure output, the final diff
(truncated), the workflow's status and error untruncated, and for Archon its
stage, agent and review records. Every value of the harness's credential-named
environment variables is redacted (known values only: no pattern guessing), and
the whole bundle stays under `BUNDLE_CAP_BYTES` on disk while it is written:
transcripts are gzipped and, when over their share, keep their head and tail.
"""
import gzip
import json
import os
import re
import shutil
import sqlite3
import subprocess
from contextlib import closing
from pathlib import Path

from release_bench_arms import is_native

BUNDLE_CAP_BYTES = 2 * 1024 * 1024
CHECK_OUTPUT_BYTES = 4096
DIFF_BYTES = 64 * 1024
LINE_BYTES = 8 * 1024
STATUS_STRING_BYTES = 256 * 1024
MANIFEST_RESERVE_BYTES = 4096
TABLE_ROWS = 500
REDACTED = "[REDACTED]"
# Archon's store tables that explain a trial: runs, stages, agents, gates (review records) and transitions.
ARCHON_TABLES = ("items", "runs", "stage_runs", "delegated_agents", "agent_runs", "gates", "stage_spend",
                 "item_transitions")
# An environment variable is a credential when one `_`-separated word of its name is one of these.
SECRET_NAME_WORDS = frozenset({"TOKEN", "TOKENS", "KEY", "KEYS", "APIKEY", "SECRET", "SECRETS", "PASSWORD",
                               "PASSWD", "CREDENTIAL", "CREDENTIALS", "AUTH", "OAUTH"})
MIN_SECRET_VALUE = 8


class EvidenceError(RuntimeError):
    """The bundle could not be written; the trial's own verdict is unaffected."""


def is_secret_name(name):
    """True for an environment variable name such as OPENAI_API_KEY or CLAUDE_CODE_OAUTH_TOKEN."""
    return any(word in SECRET_NAME_WORDS for word in re.split(r"[_.-]", name.upper()))


def secret_values(environ=None):
    """The secret values this harness knows, longest first: those of its credential-named environment
    variables. The harness hands engines no credential file of its own. Never print or log the result."""
    environ = os.environ if environ is None else environ
    values = {value for name, value in environ.items() if is_secret_name(name) and len(value) >= MIN_SECRET_VALUE}
    known = sorted(values, key=len, reverse=True)
    assert all(isinstance(value, str) for value in known), "environment values are text"
    return known


def _forms(value):
    """`value` as raw text and as it appears inside a JSON string, ASCII-escaped or not."""
    return {value, json.dumps(value)[1:-1], json.dumps(value, ensure_ascii=False)[1:-1]}


def redact(text, known):
    """`text` with every occurrence of each known secret value, raw or JSON-escaped, replaced."""
    assert isinstance(text, str), "only text is redacted"
    for value in known:
        for form in _forms(value):
            text = text.replace(form, REDACTED)
    return text


def redact_value(value, known):
    """Parsed JSON with every string and key redacted, and any number holding a known value replaced."""
    if isinstance(value, str):
        return redact(value, known)
    if isinstance(value, list):
        return [redact_value(item, known) for item in value]
    if isinstance(value, dict):
        return {redact(str(key), known): redact_value(item, known) for key, item in value.items()}
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        return REDACTED if redact(json.dumps(value), known) != json.dumps(value) else value
    return value


def redact_line(line, known):
    """One transcript line redacted; a JSON line stays valid JSON even when a number held a secret."""
    if not known:
        return line
    try:
        value = json.loads(line)
    except ValueError:
        return redact(line, known)
    redacted = redact_value(value, known)
    # A value spanning JSON syntax survives the structural pass, so the text is redacted once more.
    return redact(line if redacted == value else json.dumps(redacted), known)


def truncate(text, limit, keep="head"):
    """`text` cut to `limit` bytes of UTF-8, with a marker naming what was dropped."""
    assert limit > 0 and keep in ("head", "tail"), "a positive limit and a known side"
    raw = text.encode("utf-8", errors="replace")
    if len(raw) <= limit:
        return text
    dropped = len(raw) - limit
    kept = raw[:limit] if keep == "head" else raw[-limit:]
    body = kept.decode("utf-8", errors="ignore")
    return f"{body}\n[... {dropped} bytes truncated]" if keep == "head" else f"[{dropped} bytes truncated ...]\n{body}"


def fit_line(line):
    """One transcript line, valid JSON when it was and at most LINE_BYTES long."""
    if len(line.encode("utf-8", errors="replace")) <= LINE_BYTES:
        return line
    return json.dumps({"truncated_line": True, "bytes": len(line.encode("utf-8", errors="replace")),
                       "head": truncate(line, LINE_BYTES // 2)})


def gzip_lines(lines, limit):
    """(gzip bytes of `lines` at most `limit` long, lines dropped): the head and the tail are kept.
    The bytes are None when not even an empty transcript fits."""
    lines = [fit_line(line) for line in lines]
    keep = len(lines)
    while True:
        shown = lines if keep == len(lines) else [*lines[:keep - keep // 2],
                                                 json.dumps({"dropped_lines": len(lines) - keep}),
                                                 *lines[len(lines) - keep // 2:]]
        data = gzip.compress(("\n".join(shown) + "\n").encode("utf-8", errors="replace"), 6, mtime=0)
        if len(data) <= limit:
            return data, len(lines) - keep
        if keep == 0:
            return None, len(lines)
        keep = keep * 3 // 4 if keep > 2 else 0


def _text(path):
    try:
        return Path(path).read_text(encoding="utf-8", errors="replace")
    except FileNotFoundError:
        return ""


def last_native_message(stdout_text):
    """The final assistant text of a Claude Code or Codex stream, or None."""
    for line in reversed(stdout_text.splitlines()):
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if not isinstance(event, dict):
            continue
        if isinstance(event.get("result"), str) and event.get("type") == "result":
            return event["result"]
        item = event.get("item")
        if isinstance(item, dict) and item.get("type") == "agent_message" and isinstance(item.get("text"), str):
            return item["text"]
    return None


def _event_text(event):
    kind = event.get("kind") or {}
    if kind.get("type") == "agent.message":
        parts = [block.get("text", "") for block in kind.get("content") or [] if isinstance(block, dict)]
        return "".join(parts) or None
    if kind.get("type") in ("agent.failed", "task.failed"):
        return str(kind.get("error") or kind.get("reason") or "") or None
    return None


def read_store(data_dir):
    """{"agents": [...], "events": [(agent, seq, body)]} from an Aether data directory, read-only."""
    database = Path(data_dir) / "aether.db"
    if not database.exists():
        return {"agents": [], "events": []}
    try:
        with closing(sqlite3.connect(database.resolve().as_uri() + "?mode=ro", uri=True, timeout=5)) as db:
            agents = [json.loads(body) for (body,) in db.execute("SELECT body FROM agents ORDER BY created_at")]
            events = db.execute("SELECT agent_id, seq, body FROM events ORDER BY seq").fetchall()
    except (sqlite3.Error, ValueError) as error:
        raise EvidenceError(f"reading {database}: {error}") from error
    return {"agents": agents, "events": events}


def agent_summaries(store):
    """One record per agent: identity, role, model, times, status and its last cumulative usage."""
    totals, window = {}, {}
    for agent_id, _, body in store["events"]:
        event = json.loads(body)
        kind = event.get("kind") or {}
        if kind.get("type") == "agent.usage_updated":
            totals[agent_id] = kind.get("total")
        first, last = window.get(agent_id, (event.get("at"), None))
        window[agent_id] = (first, event.get("at"))
    summaries = []
    for agent in store["agents"]:
        started, ended = window.get(agent["id"], (None, None))
        summaries.append({"agent": agent["id"], "parent": agent.get("parent"), "role": agent.get("role"),
                          "name": agent.get("name"), "model": agent.get("model"), "status": agent.get("status"),
                          "created_at": agent.get("created_at"), "started_at": started, "ended_at": ended,
                          "usage": totals.get(agent["id"])})
    assert len({item["agent"] for item in summaries}) == len(summaries), "an agent appears once"
    return summaries


def last_store_message(store, root_agent=None):
    """The final message or failure text of the root agent (or of any agent without one), or None."""
    for agent_id, _, body in reversed(store["events"]):
        if root_agent and agent_id != root_agent:
            continue
        text = _event_text(json.loads(body))
        if text:
            return text
    return None


def archon_tables(archon_data):
    """Archon's stage, agent, gate and transition rows as JSON-ready dicts, bounded per table."""
    database = Path(archon_data) / "archon.db"
    if not database.exists():
        return {}
    tables = {}
    try:
        with closing(sqlite3.connect(database.resolve().as_uri() + "?mode=ro", uri=True, timeout=5)) as db:
            db.row_factory = sqlite3.Row
            present = {name for (name,) in db.execute("SELECT name FROM sqlite_master WHERE type = 'table'")}
            for table in (name for name in ARCHON_TABLES if name in present):
                rows = db.execute(f"SELECT * FROM {table} LIMIT {TABLE_ROWS}").fetchall()  # nosec: fixed names
                tables[table] = [{key: _parsed(row[key]) for key in row.keys()} for row in rows]
    except sqlite3.Error as error:
        raise EvidenceError(f"reading {database}: {error}") from error
    return tables


def _parsed(value):
    """A stored JSON text as its value, anything else as is."""
    if isinstance(value, str) and value[:1] in "{[":
        try:
            return json.loads(value)
        except ValueError:
            return value
    return value


def archon_record(tables):
    """Stages with role, model and times, plus review verdicts, findings and the number of review rounds."""
    stages = []
    for row in tables.get("stage_runs", []):
        data = row.get("data") if isinstance(row.get("data"), dict) else {}
        choice = data.get("choice") or {}
        stages.append({"stage": row.get("stage_id"), "kind": data.get("kind"), "attempt": row.get("attempt"),
                       "fan_index": row.get("fan_index"), "agent": row.get("aether_agent"), "state": row.get("state"),
                       "model": choice.get("model"), "effort": choice.get("effort"),
                       "started_at": row.get("started_at"), "finished_at": data.get("finished_at"),
                       "verdict": data.get("verdict"), "summary": data.get("summary"),
                       "findings": data.get("findings"), "error": (data.get("state") or {}).get("error")
                       if isinstance(data.get("state"), dict) else None})
    reviews = [stage for stage in stages if stage["kind"] == "review"]
    return {"stages": stages, "review_rounds": len(reviews), "reviews": reviews, "gates": tables.get("gates", [])}


def diff_text(workspace):
    """The workspace's change against its first commit, new files included; its own failure is its text."""
    root = Path(workspace)
    if not root.is_dir():
        return f"no workspace at {root}"
    first = _git(root, "rev-list", "--max-parents=0", "HEAD")
    if first.returncode != 0:
        return f"git rev-list failed: {first.stderr.strip()}"
    _git(root, "add", "-A", "-N")
    shown = _git(root, "diff", first.stdout.split()[0])
    return shown.stdout if shown.returncode == 0 else f"git diff failed: {shown.stderr.strip()}"


def _git(root, *args):
    return subprocess.run(["git", "-C", str(root), *args], capture_output=True, text=True, check=False,
                          timeout=60, errors="replace")


def check_records(grade_result):
    """Every hidden check as {name, passed, output}; a grade that could not run names its error instead.
    Outputs stay whole here: the sink cuts them to CHECK_OUTPUT_BYTES after redacting."""
    details = grade_result.get("details") or {}
    return {"passed": grade_result["passed"], "total": grade_result["total"], "error": grade_result["error"],
            "passed_names": grade_result.get("passed_names") or [],
            "failed": [{"name": name, "output": details.get(name, "")} for name in grade_result["failed"]]}


def _shrink(value, limit, keep="head"):
    """`value` with every string cut to `limit` bytes, so one record cannot swamp the bundle."""
    if isinstance(value, str):
        return truncate(value, limit, keep)
    if isinstance(value, list):
        return [_shrink(item, limit, keep) for item in value]
    if isinstance(value, dict):
        return {key: _shrink(item, limit, keep) for key, item in value.items()}
    return value


def status_record(row, last_message):
    """The workflow's final status and error, untruncated, with the trial's own failure flags."""
    keys = ("workflow_status", "workflow_error", "exit_code", "timed_out", "bench_error", "bench_traceback",
            "spend_stop", "hang_stop", "telemetry_error", "usage_error", "price_error", "price_note", "blocked",
            "daemon_cleanup_error", "cleanup_error", "tmpdir_cleanup_error", "leftover_pids", "solve_seconds")
    record = {key: row[key] for key in keys if row.get(key) not in (None, "", [])}
    record["last_message"] = last_message
    return record


def _fit(text, room):
    """`text` cut to at most `room` bytes of UTF-8 with its truncation marker, or None when no room."""
    if len(text.encode("utf-8")) <= room:
        return text
    if room < 128:
        return None
    cut = truncate(text, room - 64)
    assert len(cut.encode("utf-8")) <= room, "the truncation marker fits its reserve"
    return cut


class _Sink:
    """Writes the bundle's files, redacting before cutting, and shortens or omits whatever would pass the cap.
    Every file but the manifest leaves MANIFEST_RESERVE_BYTES free for it."""

    def __init__(self, directory, known, cap):
        assert cap > MANIFEST_RESERVE_BYTES, "the cap leaves room for the manifest"
        self.directory, self.known, self.cap, self.used, self.shortened = directory, known, cap, 0, {}

    def room(self, reserve=MANIFEST_RESERVE_BYTES):
        return max(self.cap - self.used - reserve, 0)

    def data(self, relative, data, reserve=MANIFEST_RESERVE_BYTES):
        if len(data) > self.room(reserve):
            self.shortened[relative] = f"omitted: {len(data)} bytes, {self.room(reserve)} left"
            return
        path = self.directory / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        self.used += len(data)
        assert self.used <= self.cap, "the sink never passes its cap"

    def text(self, relative, text, limit):
        """`text` redacted, then cut to `limit` bytes and to the room left."""
        clean = truncate(redact(text, self.known), limit)
        fitted = _fit(clean, self.room())
        if fitted is not clean:
            self.shortened[relative] = "truncated to fit the cap" if fitted is not None else "omitted"
        if fitted is not None:
            self.data(relative, fitted.encode("utf-8"))

    def json(self, relative, value, string_limit, keep="head", reserve=MANIFEST_RESERVE_BYTES):
        """`value` redacted, every string cut to `string_limit`; a dump over the room keeps its head as text."""
        clean = _shrink(redact_value(value, self.known), string_limit, keep)
        dumped = redact(json.dumps(clean, indent=1, default=str), self.known)
        room = self.room(reserve)
        if len(dumped.encode("utf-8")) > room:
            self.shortened[relative] = f"truncated: {len(dumped.encode('utf-8'))} bytes, {room} left"
            # ensure_ascii=False at most doubles the head (quotes and backslashes), so half the room fits.
            head = _fit(dumped, max(room - 256, 0) // 2)
            if head is None:
                self.shortened[relative] = "omitted"
                return
            dumped = json.dumps({"truncated": True, "head": head}, ensure_ascii=False)
        self.data(relative, dumped.encode("utf-8"), reserve)


def _share_budget(sizes, budget):
    """{name: bytes allowed}: small transcripts keep their size, the rest split what remains evenly."""
    allowed, left = {}, budget
    for index, (name, size) in enumerate(sorted(sizes.items(), key=lambda item: item[1])):
        allowed[name] = min(size, max(left // (len(sizes) - index), 1))
        left -= allowed[name]
    assert sum(allowed.values()) <= max(budget, len(sizes)), "the shares fit the budget"
    return allowed


def _write_transcripts(sink, transcripts, budget):
    """Gzip each transcript (name -> lines, redacted) within `budget` bytes in all; returns {file: dropped lines}."""
    clean = {name: [redact_line(line, sink.known) for line in lines] for name, lines in transcripts.items() if lines}
    full = {name: len(gzip_lines(lines, 1 << 40)[0]) for name, lines in clean.items()}
    allowed = _share_budget(full, budget)
    dropped = {}
    for name, lines in clean.items():
        data, missing = gzip_lines(lines, allowed[name])
        dropped[f"{name}.jsonl.gz"] = missing
        if data is None:
            sink.shortened[f"transcripts/{name}.jsonl.gz"] = "omitted: no room"
            continue
        sink.data(f"transcripts/{name}.jsonl.gz", data)
    return dropped


def _redact_spanning(text, value):
    """`text` with every line that a multi-line `value` touches replaced by one JSON marker line."""
    assert "\n" in value, "only a value spanning lines"
    while (start := text.find(value)) != -1:
        line_start = text.rfind("\n", 0, start) + 1
        end = text.find("\n", start + len(value))
        end = len(text) if end == -1 else end
        marker = json.dumps({"redacted_lines": text.count("\n", line_start, end) + 1})
        text = text[:line_start] + marker + text[end:]
    assert value not in text, "every occurrence is gone"
    return text


def _stream_lines(text, known):
    """A native stream's lines; values spanning lines go first, whole lines at a time, so every JSON
    record stays valid. The per-line pass in _write_transcripts takes the rest."""
    for value in known:
        if "\n" in value:
            text = _redact_spanning(text, value)
    return text.split("\n")[:-1] if text.endswith("\n") else text.split("\n") if text else []


def _transcripts_of(trial_dir, harness, row, known):
    """(transcripts, store, last message) for the trial's harness: the native stream or the Aether stores."""
    if is_native(harness):
        # The final message is read before redaction; status.json redacts it when written.
        stdout = _text(Path(trial_dir, "native-stdout.jsonl"))
        stderr = _text(Path(trial_dir, "native-stderr.log"))
        return ({"stdout": _stream_lines(stdout, known), "stderr": _stream_lines(stderr, known)[-200:]}, None,
                last_native_message(stdout))
    data = Path(trial_dir, "archon", "data", "aether") if harness.startswith("archon") else Path(trial_dir, "data")
    store = read_store(data)
    per_agent = {}
    for agent_id, _, body in store["events"]:
        per_agent.setdefault(agent_id or "daemon", []).append(body)
    return per_agent, store, last_store_message(store, row.get("root_agent_id"))


def write_bundle(trial_dir, harness, row, grade_result, workspace, known):
    """Write `<trial_dir>/evidence/`, every known secret value redacted, and return its size (within the cap).
    A failure removes the partial bundle and raises."""
    assert harness and "/" not in harness, "a harness name, not an arm key"
    assert all(len(value) >= MIN_SECRET_VALUE for value in known), "known values come from secret_values"
    directory = Path(trial_dir, "evidence")
    directory.mkdir(parents=True, exist_ok=False)
    try:
        size = _write_files(directory, trial_dir, harness, row, grade_result, workspace, known)
    except BaseException:
        shutil.rmtree(directory, ignore_errors=True)  # A partial bundle would pass for a whole one.
        raise
    assert size <= BUNDLE_CAP_BYTES, "a kept bundle is within its cap"
    return size


def _write_files(directory, trial_dir, harness, row, grade_result, workspace, known):
    sink = _Sink(directory, known, BUNDLE_CAP_BYTES)
    transcripts, store, last = _transcripts_of(trial_dir, harness, row, known)
    sink.json("status.json", status_record(row, last), STATUS_STRING_BYTES)
    sink.json("checks.json", check_records(grade_result), CHECK_OUTPUT_BYTES, keep="tail")
    sink.text("diff.patch", diff_text(workspace), DIFF_BYTES)
    if store is not None:
        sink.json("agents.json", agent_summaries(store), LINE_BYTES)
    if harness.startswith("archon"):
        sink.json("archon.json", archon_record(archon_tables(Path(trial_dir, "archon", "data"))), 4096)
    dropped = _write_transcripts(sink, transcripts, sink.room())
    manifest = {"dropped_lines": dropped, "shortened": sink.shortened, "cap_bytes": BUNDLE_CAP_BYTES}
    sink.json("manifest.json", manifest, LINE_BYTES, reserve=0)
    assert sink.used <= BUNDLE_CAP_BYTES, "the sink never passes its cap"
    return sink.used


def _load(trial_dir, name):
    path = Path(trial_dir, "evidence", name)
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return None
    except ValueError as error:
        return {"unreadable": f"{path}: {error}"}


def failure_details(records):
    """Markdown listing, per trial that did not pass, its failing check names and the last status message.

    Unlike failure-digest.md it names tasks and checks: it is for whoever diagnoses the run."""
    lines = ["# Release bench failure details", "",
             "Per failed trial: the failing hidden checks and the last status message. Transcripts, check output,",
             "diffs and Archon stage records are in each trial's `evidence/` directory.", ""]
    failed = [item for item in records if not item["passed"]]
    for item in sorted(failed, key=lambda item: (item["arm"], item["task"], item["repeat"])):
        lines += _failure_block(item)
    if not failed:
        lines.append("No trial failed.")
    return redact("\n".join(lines) + "\n", secret_values())


def _failure_block(item):
    """One failed trial's lines, built from its redacted bundle only, never from the raw results record."""
    checks = _load(item["trial_dir"], "checks.json") or {}
    status = _load(item["trial_dir"], "status.json")
    if status is None:
        status = {"workflow_error": "(no evidence bundle)"}
    names = [entry["name"] for entry in checks.get("failed", [])] or ["(no evidence bundle)"]
    message = " ".join(str(status.get("last_message") or status.get("workflow_error") or "none").split())
    error = " ".join(str(status.get("workflow_error") or "none").split())
    block = [f"## {item['arm']} · {item['task']} · r{item['repeat']}", "",
             f"- Checks: {item['checks_passed']}/{item['checks_total']}; failing: {', '.join(names)}",
             f"- Workflow: {item.get('workflow')}; error: {truncate(error, 600)}"]
    if item.get("infra_error"):
        bench = " ".join(str(status.get("bench_error") or "see status.json").split())
        block.append(f"- Infrastructure failure, not counted in the pass rate: {truncate(bench, 600)}")
    if checks.get("error"):
        block.append(f"- Grade error: {checks['error']}")
    block += [f"- Last status message: {truncate(message, 600, 'tail')}",
              f"- Evidence: `{item['trial_dir']}/evidence`", ""]
    return block
