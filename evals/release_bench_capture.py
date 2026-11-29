"""What a native CLI is launched with, recorded for the native-parity input diff.

With RELEASE_BENCH_CAPTURE_TASK set to a task id, that task's first-repeat
trials run `claude` and `codex` through a shim that execs the real CLI with
its arguments, stdin and stdout unchanged, and writes one JSON file per
launch: the argv, cwd, the environment's variable names (never values), the
first stdin lines and Claude's `system/init` event. Bridge tokens and any
credential-named JSON field are redacted before anything is written.
"""
import os
import shutil
import stat
from pathlib import Path

CAPTURE_TASK_ENV = "RELEASE_BENCH_CAPTURE_TASK"

_SHIM = r'''#!/usr/bin/env python3
import json, os, re, subprocess, sys, threading, time
real, out_dir = {real!r}, {out_dir!r}
SECRET_FIELD = re.compile(r'("(?:[A-Za-z_]*token|api_?key|authorization|password|secret)"\s*:\s*)"[^"]*"', re.I)
BRIDGE_TOKEN = re.compile(r'(--token\\*"?\s*,\s*\\*")[^"\\]+')

def redact(text):
    return BRIDGE_TOKEN.sub(r"\1<redacted>", SECRET_FIELD.sub(r'\1"<redacted>"', text))

argv = sys.argv[1:]
shown = ["<redacted>" if index and argv[index - 1] == "--token" else redact(arg) for index, arg in enumerate(argv)]
record = {{"program": os.path.basename(real), "argv": shown, "argv_bytes": [len(arg.encode()) for arg in argv],
          "cwd": os.getcwd(), "env_names": sorted(os.environ), "stdin_head": [], "init_event": None}}
path = os.path.join(out_dir, f"{{os.path.basename(real)}}-{{os.getpid()}}-{{time.monotonic_ns()}}.json")

def save():
    temporary = path + ".tmp"
    with open(temporary, "w") as stream:
        json.dump(record, stream, indent=1)
    os.replace(temporary, path)

save()
child = subprocess.Popen([real, *argv], stdin=subprocess.PIPE, stdout=subprocess.PIPE)

def pump_stdin():
    try:
        for line in sys.stdin.buffer:
            if len(record["stdin_head"]) < 12:
                record["stdin_head"].append(redact(line.decode("utf-8", "replace"))[:200000])
                save()
            child.stdin.write(line)
            child.stdin.flush()
    except (BrokenPipeError, ValueError, OSError):
        pass
    finally:
        try:
            child.stdin.close()
        except OSError:
            pass

threading.Thread(target=pump_stdin, daemon=True).start()
for line in child.stdout:
    if record["init_event"] is None and b'"init"' in line:
        try:
            event = json.loads(line)
        except ValueError:
            event = None
        if isinstance(event, dict) and event.get("type") == "system" and event.get("subtype") == "init":
            record["init_event"] = json.loads(redact(json.dumps(event)))
            save()
    sys.stdout.buffer.write(line)
    sys.stdout.buffer.flush()
sys.exit(child.wait())
'''


def wants_capture(trial_dir):
    """Whether this trial (named `<task>--<arm>--r<repeat>`) is the chosen task's first repeat."""
    task = os.environ.get(CAPTURE_TASK_ENV)
    if not task:
        return False
    name = Path(trial_dir).name
    assert "--" in name, f"{name!r} is not a trial directory name"
    return name.startswith(f"{task}--") and name.endswith("--r0")


def capture_env(env, trial_dir, real_claude):
    """(env with the shims first on PATH, the `claude` an Aether trial's receipt proxy should run)."""
    shims, out_dir = Path(trial_dir, "capture-bin"), Path(trial_dir, "capture")
    shims.mkdir()
    out_dir.mkdir()
    for program in ("claude", "codex"):
        real = real_claude if program == "claude" else shutil.which("codex")
        assert real and os.path.isabs(real), f"the real {program} must be an absolute path"
        shim = shims / program
        shim.write_text(_SHIM.format(real=real, out_dir=str(out_dir)))
        shim.chmod(shim.stat().st_mode | stat.S_IXUSR)
    path = f"{shims}{os.pathsep}{env.get('PATH', os.environ['PATH'])}"
    return {**env, "PATH": path}, str(shims / "claude")
