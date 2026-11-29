"""What each Claude Code trial really sent and did, read from the CLI's own session file.

    python3 evals/release_bench_wire.py OUT_DIR RUN_DIR [RUN_DIR ...]

Claude Code records each API request it makes in the session file under
~/.claude/projects/<the trial's workspace>: the tools offered, the deferred
tools announced, the spend notes and the first message. That verifies an arm's
treatment on every trial, and gives tool calls and tokens the same way for
native and Aether arms. Writes wire.jsonl (one line per trial) and wire.md.
"""
import argparse
import json
import re
import sys
from collections import Counter
from pathlib import Path

from release_bench_stats import mean

PROJECTS = Path.home() / ".claude" / "projects"
TOKEN_FIELDS = ("input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens", "output_tokens")
# Claude Code's own agent tools, which Aether's disallow list removes.
NATIVE_AGENT_TOOLS = ("Agent", "Task", "Workflow", "SendMessage", "CronCreate")


def session_dir(workspace):
    """Claude Code names a project directory after its cwd, every other character as a dash."""
    assert str(workspace).startswith("/"), "a trial's workspace is absolute"
    return PROJECTS / re.sub(r"[^A-Za-z0-9]", "-", str(workspace))


def _events(path):
    with path.open(encoding="utf-8", errors="replace") as stream:
        return [json.loads(line) for line in stream if line.strip()]


def _blob_text(blob):
    content = blob["message"]["content"]
    if isinstance(content, str):
        return content
    return "".join(part.get("text", "") for part in content if isinstance(part, dict))


def _treatment(events):
    """What the session says was offered and told to the model."""
    shapes = [event["shape"] for event in events if event.get("type") == "api-request-shape"]
    attachments = [event["attachment"] for event in events if event.get("type") == "attachment"]
    deferred = {name for item in attachments if item.get("type") == "deferred_tools_delta"
                for name in item.get("addedNames", [])}
    eager = {tool["name"] for shape in shapes[:1] for tool in shape.get("tools", []) if "name" in tool}
    offered = eager | deferred
    user = [_blob_text(event) for event in events
            if event.get("type") == "api-request-blob" and event["message"]["role"] == "user"]
    return {"recorded_request": bool(shapes),
            "mcp_tools": sum(name.startswith("mcp__aether__") for name in offered),
            "native_agent_tools": sorted(offered & set(NATIVE_AGENT_TOOLS)),
            "web_fetch": "WebFetch" in offered,
            "eager_tools": sorted(name for name in eager if not name.startswith("mcp__aether__")),
            "deferred_tools": sorted(deferred),
            "budget_notes": sum(item.get("type") == "budget_usd" for item in attachments),
            "envelope": any("--- Aether [" in text for text in user)}


def _behaviour(events):
    """Requests, tool calls by name and token counts; a message's blocks share one id and usage."""
    calls, usage = {}, {}
    for event in events:
        if event.get("type") != "assistant" or event.get("isSidechain"):
            continue
        message = event["message"]
        usage[message["id"]] = message.get("usage") or {}
        for block in message["content"]:
            if block.get("type") in ("tool_use", "server_tool_use"):
                calls[block["id"]] = block["name"]
    tokens = {field: sum(item.get(field) or 0 for item in usage.values()) for field in TOKEN_FIELDS}
    assert all(value >= 0 for value in tokens.values()), "token counts are nonnegative"
    return {"responses": len(usage), "tool_calls": len(calls), "tools_used": dict(Counter(calls.values())),
            "tokens": tokens}


def trial_wire(record, workspace):
    """One trial's line: its record's verdict plus what its session files hold, or why they hold nothing."""
    files = sorted(session_dir(workspace).glob("*.jsonl"))
    line = {key: record[key] for key in ("task", "arm", "repeat", "passed", "seconds", "cost_usd", "workflow",
                                         "infra_error", "harness_failure", "checks_passed", "checks_total")}
    line["sessions"] = [str(path) for path in files]
    if not files:
        return line
    events = [event for path in files for event in _events(path)]
    return {**line, **_treatment(events), **_behaviour(events)}


def _workspace_of(record):
    return json.loads(Path(record["trial_dir"], "result.json").read_text())["workspace"]


def collect(run_dirs):
    lines = []
    for run_dir in run_dirs:
        records = _events(Path(run_dir, "results.jsonl"))
        lines += [trial_wire(record, _workspace_of(record)) for record in records if record["model"] == "haiku"]
    keys = [(line["task"], line["arm"], line["repeat"]) for line in lines]
    assert len(keys) == len(set(keys)), "no (task, arm, repeat) is read twice"
    return lines


def _share(lines, test):
    return f"{sum(bool(test(line)) for line in lines)}/{len(lines)}"


def treatment_table(lines, arms):
    rows = ["| Arm | Sessions read | Aether MCP tools | Native agent tools | WebFetch offered | Spend note "
            "| Aether envelope | Distinct tool lists |", "|---|---:|---:|---:|---:|---:|---:|---:|"]
    for arm in arms:
        read = [line for line in lines if line["arm"] == arm and line.get("recorded_request")]
        total = sum(line["arm"] == arm for line in lines)
        shapes = {(tuple(line["eager_tools"]), tuple(line["deferred_tools"])) for line in read}
        rows.append(f"| {arm} | {len(read)}/{total} | {_share(read, lambda x: x['mcp_tools'])} "
                    f"| {_share(read, lambda x: x['native_agent_tools'])} | {_share(read, lambda x: x['web_fetch'])} "
                    f"| {_share(read, lambda x: x['budget_notes'])} | {_share(read, lambda x: x['envelope'])} "
                    f"| {len(shapes)} |")
    return rows


def _row_of_means(arm, chosen):
    uses = Counter()
    for line in chosen:
        uses.update(line["tools_used"])
    count = len(chosen)
    total_input = mean([sum(line["tokens"][field] for field in TOKEN_FIELDS[:3]) for line in chosen])
    named = " | ".join(f"{uses[name] / count:.1f}" for name in ("Bash", "Read", "Edit", "Write"))
    other = sum(n for name, n in uses.items() if name not in ("Bash", "Read", "Edit", "Write")) / count
    cost = [line["cost_usd"] for line in chosen if line["cost_usd"] is not None]
    return (f"| {arm} | {count} | {mean([line['responses'] for line in chosen]):.1f} "
            f"| {mean([line['tool_calls'] for line in chosen]):.1f} | {named} | {other:.2f} "
            f"| {total_input / 1000:.0f}k | {mean([line['tokens']['output_tokens'] for line in chosen]) / 1000:.1f}k "
            f"| {'–' if not cost else f'${mean(cost):.4f}'} | {mean([line['seconds'] for line in chosen]):.0f} |")


def behaviour_table(lines, arms):
    rows = ["| Arm | Trials | Responses | Tool calls | Bash | Read | Edit | Write | Other | Input tokens "
            "| Output tokens | Cost | Seconds |", "|---|" + "---:|" * 12]
    for arm in arms:
        chosen = [line for line in lines if line["arm"] == arm and not line["infra_error"]
                  and line.get("recorded_request") and line["seconds"]]
        if chosen:
            rows.append(_row_of_means(arm, chosen))
    return rows


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("out_dir", type=Path)
    parser.add_argument("run_dirs", type=Path, nargs="+")
    args = parser.parse_args(argv)
    lines = collect(args.run_dirs)
    assert lines, "the runs hold no Haiku trial"
    arms = sorted({line["arm"] for line in lines})
    report = ["# What each arm sent and did (Haiku)", "", "## Sent, from the recorded API requests", "",
              *treatment_table(lines, arms), "", "## Did, means per counted trial", "",
              *behaviour_table(lines, arms), ""]
    args.out_dir.mkdir(parents=True, exist_ok=True)
    Path(args.out_dir, "wire.jsonl").write_text("".join(json.dumps(line) + "\n" for line in lines))
    Path(args.out_dir, "wire.md").write_text("\n".join(report))
    print("\n".join(report))


if __name__ == "__main__":
    main(sys.argv[1:])
