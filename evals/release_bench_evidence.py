"""The bounded evidence bundle each release-bench trial keeps for diagnosis.

`<trial>/evidence/` holds, for every arm: the agent transcript (the native CLI's
event stream, or every agent's events from the Aether store, per agent), each
hidden check's name, verdict and truncated failure output, the final diff
(truncated), the workflow's status and error untruncated, and for Archon its
stage, agent and review records. Everything is scrubbed of credentials and the
whole bundle stays under `BUNDLE_CAP_BYTES` on disk: transcripts are gzipped and,
when over their share, keep their head and tail.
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
_SECRET_NAME = r"[A-Za-z0-9_.-]*(?:KEY|TOKEN|SECRET|PASSWORD|PASSWD|CREDENTIAL|AUTH)[A-Za-z0-9_.-]*"
SECRET_PATTERNS = (
    (re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----.*?(?:-----END [A-Z ]*PRIVATE KEY-----|$)", re.S), REDACTED),
    (re.compile(r"\b(?:sk-[A-Za-z0-9_-]{16,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}"
                r"|xox[abprs]-[A-Za-z0-9-]{10,}|AKIA[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{30,})"), REDACTED),
    (re.compile(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]*"), REDACTED),
    (re.compile(r"(?i)\b(Bearer|Basic)(\s+)[A-Za-z0-9._~+/=-]{12,}"), r"\1\2" + REDACTED),
    # NAME=value, "name": "value" and name: value (also inside JSON-escaped strings), for credential-looking names.
    (re.compile(rf"(?i)(\b{_SECRET_NAME}(?:\\*[\"'])?\s*[:=]\s*\\+[\"'])(?!\[REDACTED\])(?:(?!\\+[\"']).){{4,}}"),
     r"\1" + REDACTED),
    (re.compile(rf"(?i)(\b{_SECRET_NAME}(?:\\*[\"'])?\s*[:=]\s*(?P<q>[\"']))(?!\[REDACTED\])"
                r"(?:\\.|(?!(?P=q))[^\\]){4,}"), r"\1" + REDACTED),
    (re.compile(rf"(?i)(\b{_SECRET_NAME}(?:\\*[\"'])?\s*[:=]\s*)(?![\"'\\]|\[REDACTED\])[^\s\"',}}\\]{{4,}}"),
     r"\1" + REDACTED),
)
MIN_SECRET_VALUE = 8


class EvidenceError(RuntimeError):
    """The bundle could not be written; the trial's own verdict is unaffected."""


def secret_values(environ=None):
    """Values of this process's credential-named variables, so an exact copy is scrubbed wherever it appears."""
    name = re.compile(_SECRET_NAME, re.I)
    values = {value for key, value in (environ if environ is not None else os.environ).items()
              if name.fullmatch(key) and len(value) >= MIN_SECRET_VALUE}
    return sorted(values, key=len, reverse=True)


def scrub(text, known=()):
    """`text` without credentials: known values, token shapes and the value of any secret-named setting."""
    assert isinstance(text, str), "only text is scrubbed"
    for value in known:
        text = text.replace(value, REDACTED).replace(json.dumps(value)[1:-1], REDACTED)
    for pattern, replacement in SECRET_PATTERNS:
        text = pattern.sub(replacement, text)
    return text


def scrub_value(value, known=()):
    """`value` (parsed JSON) with every string scrubbed, JSON nested in strings included, and the value of
    any credential-named key replaced. Scrubbing parsed strings avoids guessing at escaped quotes."""
    if isinstance(value, str):
        return _scrub_string(value, known)
    if isinstance(value, list):
        return [scrub_value(item, known) for item in value]
    if isinstance(value, dict):
        return {key: REDACTED if _is_secret_name(key) and isinstance(item, str) and len(item) >= 4
                else scrub_value(item, known) for key, item in value.items()}
    return value


def _is_secret_name(key):
    return isinstance(key, str) and re.fullmatch(_SECRET_NAME, key, re.I) is not None


def _scrub_string(text, known):
    if text[:1] in ("{", "["):
        try:
            return json.dumps(scrub_value(json.loads(text), known))
        except ValueError:
            pass  # Not JSON after all: scrubbed as text below.
    return scrub(text, known)


def scrub_line(line, known=()):
    """One transcript line scrubbed: as JSON when it parses (staying valid JSON), else as text."""
    try:
        value = json.loads(line)
    except ValueError:
        return scrub(line, known)
    return json.dumps(scrub_value(value, known)) if isinstance(value, (dict, list)) else scrub(line, known)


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
    """(gzip bytes of `lines` at most `limit` long, lines dropped): the head and the tail are kept."""
    assert limit > 0, "a transcript has room"
    lines = [fit_line(line) for line in lines]
    keep = len(lines)
    while True:
        shown = lines if keep == len(lines) else [*lines[:keep - keep // 2],
                                                 json.dumps({"dropped_lines": len(lines) - keep}),
                                                 *lines[len(lines) - keep // 2:]]
        data = gzip.compress(("\n".join(shown) + "\n").encode("utf-8", errors="replace"), 6, mtime=0)
        if len(data) <= limit or keep == 0:
            return data, len(lines) - keep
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
    """Every hidden check as {name, passed, output}; a grade that could not run names its error instead."""
    details = grade_result.get("details") or {}
    return {"passed": grade_result["passed"], "total": grade_result["total"], "error": grade_result["error"],
            "passed_names": grade_result.get("passed_names") or [],
            "failed": [{"name": name, "output": truncate(details.get(name, ""), CHECK_OUTPUT_BYTES, "tail")}
                       for name in grade_result["failed"]]}


def _shrink(value, limit=LINE_BYTES):
    """`value` with every string cut to `limit` bytes, so one record cannot swamp the bundle."""
    if isinstance(value, str):
        return truncate(value, limit)
    if isinstance(value, list):
        return [_shrink(item, limit) for item in value]
    if isinstance(value, dict):
        return {key: _shrink(item, limit) for key, item in value.items()}
    return value


def status_record(row, last_message):
    """The workflow's final status and error, untruncated, with the trial's own failure flags."""
    keys = ("workflow_status", "workflow_error", "exit_code", "timed_out", "bench_error", "bench_traceback",
            "spend_stop", "telemetry_error", "usage_error", "price_error", "price_note", "blocked",
            "daemon_cleanup_error", "cleanup_error", "tmpdir_cleanup_error", "leftover_pids", "solve_seconds")
    record = {key: row[key] for key in keys if row.get(key) not in (None, "", [])}
    record["last_message"] = last_message
    return record


class _Sink:
    """Writes the bundle's files, scrubbed, and refuses any write that would pass the cap."""

    def __init__(self, directory, known, cap):
        self.directory, self.known, self.cap, self.used = directory, known, cap, 0

    def remaining(self):
        return self.cap - self.used

    def data(self, relative, data):
        if len(data) > self.remaining():
            raise EvidenceError(f"{relative} ({len(data)} bytes) would pass the {self.cap}-byte bundle cap")
        path = self.directory / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        self.used += len(data)

    def text(self, relative, text):
        self.data(relative, scrub(text, self.known).encode("utf-8"))

    def json(self, relative, value):
        self.data(relative, json.dumps(scrub_value(value, self.known), indent=1, default=str).encode("utf-8"))


def _share_budget(sizes, budget):
    """{name: bytes allowed}: small transcripts keep their size, the rest split what remains evenly."""
    allowed, left = {}, budget
    for index, (name, size) in enumerate(sorted(sizes.items(), key=lambda item: item[1])):
        allowed[name] = min(size, max(left // (len(sizes) - index), 1))
        left -= allowed[name]
    assert sum(allowed.values()) <= max(budget, len(sizes)), "the shares fit the budget"
    return allowed


def _write_transcripts(sink, transcripts, budget):
    """Gzip each transcript (name -> lines, scrubbed) within `budget` bytes in all; returns {file: dropped lines}."""
    scrubbed = {name: [scrub_line(line, sink.known) for line in lines] for name, lines in transcripts.items() if lines}
    full = {name: len(gzip_lines(lines, 1 << 40)[0]) for name, lines in scrubbed.items()}
    allowed = _share_budget(full, budget)
    dropped = {}
    for name, lines in scrubbed.items():
        data, missing = gzip_lines(lines, allowed[name])
        sink.data(f"transcripts/{name}.jsonl.gz", data)
        dropped[f"{name}.jsonl.gz"] = missing
    return dropped


def _transcripts_of(trial_dir, harness, row):
    """(transcripts, store, last message) for the trial's harness: the native stream or the Aether stores."""
    if harness == "native":
        stdout = _text(Path(trial_dir, "native-stdout.jsonl"))
        stderr = _text(Path(trial_dir, "native-stderr.log"))
        return ({"stdout": stdout.splitlines(), "stderr": stderr.splitlines()[-200:]}, None,
                last_native_message(stdout))
    data = Path(trial_dir, "archon", "data", "aether") if harness.startswith("archon") else Path(trial_dir, "data")
    store = read_store(data)
    per_agent = {}
    for agent_id, _, body in store["events"]:
        per_agent.setdefault(agent_id or "daemon", []).append(body)
    return per_agent, store, last_store_message(store, row.get("root_agent_id"))


def write_bundle(trial_dir, harness, row, grade_result, workspace, environ=None):
    """Write `<trial_dir>/evidence/` and return its on-disk size; raises EvidenceError past the cap."""
    assert harness and "/" not in harness, "a harness name, not an arm key"
    directory = Path(trial_dir, "evidence")
    directory.mkdir(parents=True, exist_ok=False)
    try:
        size = _write_files(directory, trial_dir, harness, row, grade_result, workspace, secret_values(environ))
    except BaseException:
        shutil.rmtree(directory, ignore_errors=True)  # A partial bundle would pass for a whole one.
        raise
    assert size <= BUNDLE_CAP_BYTES, "a kept bundle is within its cap"
    return size


def _write_files(directory, trial_dir, harness, row, grade_result, workspace, known):
    sink = _Sink(directory, known, BUNDLE_CAP_BYTES)
    transcripts, store, last = _transcripts_of(trial_dir, harness, row)
    sink.json("checks.json", check_records(grade_result))
    sink.json("status.json", _shrink(status_record(row, last), STATUS_STRING_BYTES))
    sink.text("diff.patch", truncate(diff_text(workspace), DIFF_BYTES))
    if store is not None:
        sink.json("agents.json", _shrink(agent_summaries(store)))
    if harness.startswith("archon"):
        record = archon_record(archon_tables(Path(trial_dir, "archon", "data")))
        sink.json("archon.json", _shrink(record, 4096))
    dropped = _write_transcripts(sink, transcripts, max(sink.remaining() - MANIFEST_RESERVE_BYTES, 0))
    sink.json("manifest.json", {"dropped_lines": dropped, "cap_bytes": BUNDLE_CAP_BYTES})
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
    failed = [item for item in records if not item["passed"] and not item.get("infra_error")]
    for item in sorted(failed, key=lambda item: (item["arm"], item["task"], item["repeat"])):
        lines += _failure_block(item)
    if not failed:
        lines.append("No counted trial failed.")
    return scrub("\n".join(lines) + "\n", secret_values())


def _failure_block(item):
    checks = _load(item["trial_dir"], "checks.json") or {}
    status = _load(item["trial_dir"], "status.json") or {}
    names = [entry["name"] for entry in checks.get("failed", [])] or ["(no evidence bundle)"]
    message = " ".join(str(status.get("last_message") or status.get("workflow_error") or "none").split())
    block = [f"## {item['arm']} · {item['task']} · r{item['repeat']}", "",
             f"- Checks: {item['checks_passed']}/{item['checks_total']}; failing: {', '.join(names)}",
             f"- Workflow: {item.get('workflow')}; error: {item.get('workflow_error') or 'none'}"]
    if checks.get("error"):
        block.append(f"- Grade error: {checks['error']}")
    block += [f"- Last status message: {truncate(message, 600, 'tail')}", f"- Evidence: `{item['trial_dir']}/evidence`", ""]
    return block
