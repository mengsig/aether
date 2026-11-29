"""The native-parity study: what each engine is launched with, and the ablation's pass rates.

    python3 evals/release_bench_parity.py inputs RUN_DIR TASK OUT_DIR
    python3 evals/release_bench_parity.py ablation OUT_DIR RUN_DIR [RUN_DIR ...]

`inputs` reads the launch records release_bench_capture wrote for TASK's first
repeat (and, for Codex, the session rollout whose cwd is the trial's workspace)
and writes inputs.md: argv, appended instructions, first user message, tools,
settings, env names and cwd per arm. The task's own text is never copied: it
shows as its size. `ablation` merges the runs' results and writes
ablation.md: per arm pass rate, cost and time, paired-by-task differences
against each native arm and against the shipped candidate, and the failures split into
timeouts, wrong answers and other failures with the 1-minute load at start.
"""
import argparse
import json
import statistics
import sys
from pathlib import Path

from bench_suite import SuiteError, suite_path

from release_bench_arms import NATIVE_NO_BUDGET
from release_bench_outcomes import DIGEST_CATEGORIES, PARITY_CONFIDENCE, failure_category
from release_bench_report import arm_summary
from release_bench_stats import compare, counted, mean

CODEX_HOME = Path.home() / ".codex"
LONG_ARGS = ("--append-system-prompt", "--system-prompt", "--mcp-config", "--settings")


def _captures(trial_dir):
    files = sorted(Path(trial_dir, "capture").glob("*.json"))
    records = [json.loads(path.read_text()) for path in files]
    # A version probe is not the launch that ran the task.
    return [record for record in records if "--version" not in record["argv"]]


def _task_text(trial_dir):
    result = json.loads(Path(trial_dir, "result.json").read_text())
    return result["requested_treatment"]["suffix"], result["workspace"]


def _mask(text, task_prompt):
    """`text` with the task's own words replaced by their size, so the diff never shows the task."""
    assert task_prompt, "the task's prompt is known"
    if task_prompt.strip() not in text:
        return text
    return text.replace(task_prompt.strip(), f"<the task prompt, {len(task_prompt.strip().encode())} bytes>")


def _argv_view(argv, sizes, task_prompt):
    shown = []
    for index, arg in enumerate(argv):
        if index and argv[index - 1] in LONG_ARGS[:2]:
            shown.append(f"<{sizes[index]} bytes>")
        else:
            shown.append(_mask(arg, task_prompt) if len(arg) < 4000 else f"<{sizes[index]} bytes>")
    return shown


def _value_after(argv, flag):
    return argv[argv.index(flag) + 1] if flag in argv else None


def claude_view(trial_dir, prompt_of_task):
    """The `claude -p` launch of a trial that ran the task: argv, appended prompt, first message, tools."""
    launches = [record for record in _captures(trial_dir) if record["program"] == "claude"
                and ("-p" in record["argv"] or "--print" in record["argv"])]
    assert launches, f"{trial_dir} recorded no claude launch"
    record = launches[0]
    argv = record["argv"]
    appended = _value_after(argv, "--append-system-prompt") or ""
    if "--input-format" in argv:
        first = json.loads(record["stdin_head"][0])
        content = first["message"]["content"]
        message = content if isinstance(content, str) else "".join(part.get("text", "") for part in content)
    else:
        message = argv[-1]
    init = record["init_event"] or {}
    tools = init.get("tools") or []
    return {"argv": _argv_view(argv, record["argv_bytes"], prompt_of_task), "appended": appended,
            "message": _mask(message, prompt_of_task), "tools": tools, "launches": len(launches),
            "mcp_servers": init.get("mcp_servers"), "permission_mode": init.get("permissionMode"),
            "model": init.get("model"), "cwd": record["cwd"], "env_names": record["env_names"],
            "settings": _value_after(argv, "--settings"), "mcp_config": _value_after(argv, "--mcp-config"),
            "disallowed": _value_after(argv, "--disallowedTools")}


def _rollout_for(workspace):
    """The first Codex session rollout whose session_meta cwd is `workspace`, or None."""
    for path in sorted(CODEX_HOME.glob("sessions/*/*/*/rollout-*.jsonl"), key=lambda p: p.stat().st_mtime)[-4000:]:
        with path.open(encoding="utf-8", errors="replace") as stream:
            head = stream.readline()
        if f'"cwd":"{workspace}"' in head.replace(" ", ""):
            return path
    return None


def _flat_tools(tools):
    names = []
    for tool in tools:
        if tool.get("type") == "namespace":
            names += [f"{tool['name']}.{child.get('name')}" for child in tool.get("tools", [])]
        else:
            names.append(tool.get("name") or tool.get("type"))
    return names


def _rollout_view(path, prompt_of_task):
    view = {"messages": [], "tools": [], "base_instructions_bytes": None, "turn_context": None}
    with path.open(encoding="utf-8", errors="replace") as stream:
        for line in stream:
            event = json.loads(line)
            payload = event.get("payload") or {}
            if event.get("type") == "session_meta":
                view["base_instructions_bytes"] = len(json.dumps(payload.get("base_instructions", {}).get("text", "")))
            elif payload.get("type") == "additional_tools":
                view["tools"] = _flat_tools(payload["tools"])
            elif payload.get("type") == "message" and payload.get("role") in ("developer", "user"):
                texts = [part.get("text", "") for part in payload["content"]]
                view["messages"].append((payload["role"], [len(text.encode()) for text in texts],
                                         [_mask(text, prompt_of_task) for text in texts]))
            elif event.get("type") == "turn_context":
                view["turn_context"] = {key: payload.get(key) for key in
                                        ("approval_policy", "sandbox_policy", "model", "effort", "cwd")}
            elif payload.get("type") == "message" or payload.get("type", "").endswith("call"):
                break
    return view


def codex_view(trial_dir, prompt_of_task, workspace):
    launches = [record for record in _captures(trial_dir) if record["program"] == "codex"
                and record["argv"][:1] in (["exec"], ["app-server"]) and "--help" not in record["argv"]]
    assert launches, f"{trial_dir} recorded no codex launch"
    record = launches[0]
    rollout = _rollout_for(workspace)
    requests = []
    for line in record["stdin_head"]:
        try:
            request = json.loads(line)
        except ValueError:
            continue
        if request.get("method") in ("thread/start", "turn/start"):
            requests.append(json.loads(_mask(json.dumps(request), prompt_of_task)))
    return {"argv": _argv_view(record["argv"], record["argv_bytes"], prompt_of_task), "cwd": record["cwd"],
            "env_names": record["env_names"], "requests": requests,
            "rollout": _rollout_view(rollout, prompt_of_task) if rollout else None}


def _fence(text):
    return ["```", text.rstrip(), "```"]


def _env_lines(native, aether):
    only_native = sorted(set(native) - set(aether))
    only_aether = sorted(set(aether) - set(native))
    return [f"- Variables only in the native launch ({len(only_native)}): {', '.join(only_native) or 'none'}",
            f"- Variables only in the Aether launch ({len(only_aether)}): {', '.join(only_aether) or 'none'}",
            f"- Shared: {len(set(native) & set(aether))}"]


def claude_section(native, aether):
    lines = ["## Claude Code (Haiku): native vs Aether", "",
             "| Input | native | Aether |", "|---|---|---|"]
    rows = [("launches of `claude -p`", native["launches"], aether["launches"]),
            ("argv length", len(native["argv"]), len(aether["argv"])),
            ("appended system prompt", "none", f"{len(aether['appended'].encode())} bytes"),
            ("first user message", f"{len(native['message'].encode())} bytes (masked)",
             f"{len(aether['message'].encode())} bytes (masked)"),
            ("tools (count)", len(native["tools"]), len(aether["tools"])),
            ("MCP servers", json.dumps(native["mcp_servers"]), json.dumps(aether["mcp_servers"])),
            ("permission mode", native["permission_mode"], aether["permission_mode"]),
            ("model", native["model"], aether["model"]),
            ("disallowed tools", native["disallowed"] or "none", aether["disallowed"] or "none"),
            ("settings JSON", native["settings"] or "none", f"`{aether['settings']}`"),
            ("cwd", "trial workspace" if native["cwd"].endswith("/workspace") else native["cwd"],
             "trial workspace" if aether["cwd"].endswith("/workspace") else aether["cwd"])]
    lines += [f"| {name} | {left} | {right} |" for name, left, right in rows]
    only_aether = sorted(set(aether["tools"]) - set(native["tools"]))
    only_native = sorted(set(native["tools"]) - set(aether["tools"]))
    lines += ["", f"- Tools only native: {', '.join(only_native) or 'none'}",
              f"- Tools only Aether ({len(only_aether)}): {', '.join(only_aether) or 'none'}",
              f"- Aether MCP config (token redacted): `{aether['mcp_config']}`", ""]
    lines += _env_lines(native["env_names"], aether["env_names"])
    lines += ["", "Native argv:", "", *_fence(json.dumps(native["argv"])), "", "Aether argv:", "",
              *_fence(json.dumps(aether["argv"])), "", "Aether's appended system prompt:", "",
              *_fence(aether["appended"]), "", "Aether's first user message (the task masked):", "",
              *_fence(aether["message"]), ""]
    return lines


def codex_section(native, aether):
    lines = ["## Codex (Luna): native vs Aether", ""]
    for label, view in (("native", native), ("Aether", aether)):
        lines += [f"### {label}", "", "argv:", "", *_fence(json.dumps(view["argv"])), ""]
        for request in view["requests"]:
            lines += [f"`{request['method']}` params:", "", *_fence(json.dumps(request.get("params"), indent=1)), ""]
        rollout = view["rollout"]
        if rollout is None:
            lines += ["- no session rollout found for this workspace", ""]
            continue
        lines += [f"- base instructions: {rollout['base_instructions_bytes']} bytes (JSON-escaped)",
                  f"- tools ({len(rollout['tools'])}): {', '.join(rollout['tools'])}",
                  f"- turn context: `{json.dumps(rollout['turn_context'])}`"]
        for role, sizes, _ in rollout["messages"]:
            lines.append(f"- {role} message parts (bytes): {sizes}")
        lines.append("")
    native_tools = set((native["rollout"] or {}).get("tools") or [])
    aether_tools = set((aether["rollout"] or {}).get("tools") or [])
    lines += [f"- Tools only native: {', '.join(sorted(native_tools - aether_tools)) or 'none'}",
              f"- Tools only Aether: {', '.join(sorted(aether_tools - native_tools)) or 'none'}", ""]
    lines += _env_lines(native["env_names"], aether["env_names"])
    if aether["rollout"] and native["rollout"]:
        shared = {text for _, _, texts in native["rollout"]["messages"] for text in texts}
        lines += ["", "Aether's developer and user message parts that native does not have (the task masked):", ""]
        for role, _, texts in aether["rollout"]["messages"]:
            lines += [line for text in texts if text not in shared
                      for line in (f"{role} ({len(text.encode())} bytes):", "", *_fence(text[:1500] + (" […]" if len(text) > 1500 else "")), "")]
        aether_texts = {text for _, _, texts in aether["rollout"]["messages"] for text in texts}
        lines += ["Native's message parts that Aether does not have:", ""]
        for role, _, texts in native["rollout"]["messages"]:
            lines += [line for text in texts if text not in aether_texts
                      for line in (f"{role} ({len(text.encode())} bytes):", "", *_fence(text[:1500] + (" […]" if len(text) > 1500 else "")), "")]
    return lines


def command_inputs(run_dir, task, out_dir, set_name="v3"):
    trials = Path(run_dir, "trials")
    tasks = suite_path("bench", "release-set", set_name, "tasks.jsonl")
    with tasks.open(encoding="utf-8") as stream:
        spec = next((row for row in map(json.loads, stream) if row["id"] == task), None)
    if spec is None:
        raise SuiteError(f"The selected task is absent from {tasks}.")
    suffix, _ = _task_text(trials / f"{task}--haiku-native--r0")
    prompt = spec["prompt"]
    assert suffix and prompt, "the task's prompt and suffix are known"
    lines = [f"# Input diff: what each engine is launched with ({task}, repeat 0)", "",
             "Argument values longer than 4000 bytes and the appended prompt show as sizes; the task's own "
             "text shows as its size. Environment: variable names only, never values. Tokens redacted.", ""]
    native = claude_view(trials / f"{task}--haiku-native--r0", prompt)
    aether = claude_view(trials / f"{task}--haiku-new--r0", prompt)
    lines += claude_section(native, aether)
    _, native_ws = _task_text(trials / f"{task}--luna-native--r0")
    _, aether_ws = _task_text(trials / f"{task}--luna-new--r0")
    lines += codex_section(codex_view(trials / f"{task}--luna-native--r0", prompt, native_ws),
                           codex_view(trials / f"{task}--luna-new--r0", prompt, aether_ws))
    Path(out_dir).mkdir(parents=True, exist_ok=True)
    Path(out_dir, "inputs.md").write_text("\n".join(lines) + "\n")
    print(f"wrote {Path(out_dir, 'inputs.md')}")


def _records(run_dirs):
    records = []
    for run_dir in run_dirs:
        with Path(run_dir, "results.jsonl").open() as stream:
            records += [json.loads(line) for line in stream if line.strip()]
    keys = [(item["task"], item["arm"], item["repeat"]) for item in records]
    assert len(keys) == len(set(keys)), "no (task, arm, repeat) is recorded by two runs"
    return records


def _diff_cell(records, reference, arm):
    """arm - reference: difference, 95% interval, one-sided lower bound and the discordant pairs."""
    if arm == reference:
        return "–"
    result = compare(records, reference, arm)
    if result["pass"] is None:
        return "–"
    point, low, high = result["pass"]
    bound = compare(records, reference, arm, 2 * PARITY_CONFIDENCE - 1)["pass"][1]
    assert low <= bound <= point, "a one-sided bound lies between the two-sided bound and the estimate"
    return (f"{point:+.1%} [{low:+.1%}, {high:+.1%}] · LB {bound:+.1%} · {result['old_only']}/{result['new_only']} "
            f"of {result['pairs']} · p={result['mcnemar_p']:.2f}")


def ablation_lines(records, model):
    present = {item["arm"] for item in records if item["model"] == model}
    # Runs recorded with the budget-free native arm lead with it; the native arm is now that arm.
    leading = [f"{model}/{name}" for name in (NATIVE_NO_BUDGET, "native", "new")]
    arms = [arm for arm in leading if arm in present] + sorted(present - set(leading))
    references = [arm for arm in leading if arm in present]
    lines = [f"## {model}", "", f"Cells: arm - reference, 95% interval, one-sided {PARITY_CONFIDENCE:.0%} lower bound "
             "(LB), reference-only/arm-only of paired trials, McNemar p.", "",
             "| Arm | Counted / trials | Pass rate [95% CI] | " + " | ".join(f"vs {ref}" for ref in references)
             + " | Cost / trial | Median s | Mean s |", "|---|---:|---|" + "---|" * len(references) + "---:|---:|---:|"]
    for arm in arms:
        row = arm_summary(records, arm)
        seconds = [item["seconds"] for item in counted(records) if item["arm"] == arm and item["seconds"]]
        cells = " | ".join(_diff_cell(records, ref, arm) for ref in references)
        rate = "–" if row["pass"] is None else f"{row['pass'][0]:.0%} [{row['pass'][1]:.0%}, {row['pass'][2]:.0%}]"
        median = f"{statistics.median(seconds):.0f}" if seconds else "–"
        cost = "–" if row["cost_mean"] is None else f"${row['cost_mean']:.4f}"
        average = "–" if not seconds else f"{mean(seconds):.0f}"
        lines.append(f"| {arm} | {row['trials'] - row['infra']} / {row['trials']} | {rate} | {cells} "
                     f"| {cost} | {median} | {average} |")
    return lines + [""] + failure_lines(records, arms)


def failure_lines(records, arms):
    """Per arm: timeouts apart from wrong answers, and the load the arm's trials started under."""
    timeout = DIGEST_CATEGORIES[2]
    assert timeout == "timeout", "the digest's timeout category moved"
    lines = ["| Arm | Failed | Timeouts | Wrong answers | Other failures | Load at start: median [max] |",
             "|---|---:|---:|---:|---:|---|"]
    for arm in arms:
        trials = [item for item in records if item["arm"] == arm]
        kinds = [failure_category(item) for item in trials]
        failed = [kind for kind in kinds if kind is not None and kind != DIGEST_CATEGORIES[0]]
        wrong = sum(kind.startswith("wrong result") for kind in failed)
        timeouts = failed.count(timeout)
        loads = [item["load_at_start"] for item in trials if item.get("load_at_start") is not None]
        load = f"{statistics.median(loads):.1f} [{max(loads):.1f}]" if loads else "–"
        lines.append(f"| {arm} | {len(failed)} | {timeouts} | {wrong} | {len(failed) - wrong - timeouts} | {load} |")
    return lines + [""]


def command_ablation(out_dir, run_dirs):
    records = _records(run_dirs)
    lines = ["# Ablation: pass rate per arm, paired by task", "",
             f"Runs: {', '.join(Path(run).name for run in run_dirs)}. Differences are arm minus reference, "
             "averaged per task over the repeats both arms counted, with a 95% bootstrap interval over "
             "tasks; the McNemar counts are (task, repeat) pairs.", ""]
    for model in ("haiku", "luna"):
        if any(item["model"] == model for item in records):
            lines += ablation_lines(records, model)
    Path(out_dir).mkdir(parents=True, exist_ok=True)
    Path(out_dir, "ablation.md").write_text("\n".join(lines) + "\n")
    print("\n".join(lines))


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    inputs = commands.add_parser("inputs")
    inputs.add_argument("run_dir", type=Path)
    inputs.add_argument("task")
    inputs.add_argument("out_dir", type=Path)
    inputs.add_argument("--set", default="v3", help="external release set name")
    ablation = commands.add_parser("ablation")
    ablation.add_argument("out_dir", type=Path)
    ablation.add_argument("run_dirs", type=Path, nargs="+")
    args = parser.parse_args(argv)
    if args.command == "inputs":
        try:
            command_inputs(args.run_dir, args.task, args.out_dir, args.set)
        except SuiteError as error:
            parser.error(str(error))
    else:
        command_ablation(args.out_dir, args.run_dirs)


if __name__ == "__main__":
    main(sys.argv[1:])
