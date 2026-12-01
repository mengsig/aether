"""Contain benchmark solver and grader services in transient Linux cgroups."""
import json
import os
import subprocess
import sys
import threading
import time
import uuid
from contextlib import contextmanager
from pathlib import Path

GIB = 1024 ** 3
TRIAL_MEMORY_BYTES = 10 * GIB
SERVICE_SLACK_SECONDS = 1800
_ACTIVE_LOCK = threading.Lock()
_ACTIVE = {}
_SHUTTING_DOWN = False


@contextmanager
def run_memory_slice(memory_max):
    """Keep a verified, trial-only parent cgroup alive until the pool exits."""
    assert type(memory_max) is int and memory_max > 0, "the run needs a finite ceiling"
    # A dash would create an implicit ancestor slice in systemd.
    unit = f"releasebench{uuid.uuid4().hex}.slice"
    assert "-" not in unit and len(unit) < 256, "a valid top-level user slice name"
    try:
        _systemd(["busctl", "--user", "--timeout=10s", "call", "org.freedesktop.systemd1",
                  "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "StartTransientUnit",
                  "ssa(sv)a(sa(sv))", unit, "fail", "2", "MemoryMax", "t", str(memory_max),
                  "MemorySwapMax", "t", "0", "0"], "create run memory slice")
        _systemd(["systemctl", "--user", "start", unit], "start run memory slice")
        path = _systemd(["systemctl", "--user", "show", unit, "--property=ControlGroup", "--value"],
                        "locate run memory slice")
        cgroup = Path(path)
        if not cgroup.is_absolute() or cgroup.name != unit or ".." in cgroup.parts:
            raise RuntimeError(f"invalid control group for run memory slice {unit}: {path!r}")
        caller = _current_cgroup()
        if cgroup == caller or cgroup in caller.parents:
            raise RuntimeError("benchmark runner is inside the run memory slice")
        _verify_memory(cgroup, memory_max, oom_group="0")
        yield unit
    finally:
        _systemd(["systemctl", "--user", "stop", unit], "stop run memory slice", allow_missing=True)


def _systemd(command, action, *, allow_missing=False):
    completed = subprocess.run(command, text=True, capture_output=True, timeout=15, check=False)
    assert completed.args == command, "the result belongs to the requested systemd command"
    assert isinstance(completed.stdout, str), "systemd output is decoded text"
    if completed.returncode and not (allow_missing and "not loaded" in completed.stderr):
        raise RuntimeError(f"could not {action}: {completed.stderr.strip()}")
    return completed.stdout.strip()


def stop_contained_trials():
    """Stop services owned by this runner, including any still starting."""
    global _SHUTTING_DOWN
    with _ACTIVE_LOCK:
        _SHUTTING_DOWN = True
        active = list(_ACTIVE.items())
    deadline = time.monotonic() + 15
    while active and time.monotonic() < deadline:
        for unit, finished in active:
            stopped = subprocess.run(["systemctl", "--user", "stop", f"{unit}.service"],
                                     text=True, capture_output=True, timeout=8, check=False)
            if stopped.returncode and "not loaded" not in stopped.stderr:
                raise RuntimeError(f"could not stop trial cgroup: {stopped.stderr.strip()}")
        active = [(unit, finished) for unit, finished in active if not finished.wait(0.05)]
    if active:
        raise RuntimeError(f"trial cgroups did not stop: {', '.join(unit for unit, _ in active)}")


def run_contained(payload, trial_dir, timeout, memory_max=TRIAL_MEMORY_BYTES, *, slice_unit=None):
    """Return the solver's row, or a distinct OOM result; fail closed without systemd."""
    assert memory_max > 0 and timeout > 0, "containment limits must be positive"
    assert slice_unit is None or slice_unit.endswith(".slice"), "the parent is a systemd slice"
    isolation = _caller_isolation()
    payload = {**payload, "caller_isolation": isolation}
    unit = f"release-bench-{uuid.uuid4().hex}"
    finished = threading.Event()
    with _ACTIVE_LOCK:
        if _SHUTTING_DOWN:
            raise RuntimeError("benchmark runner is shutting down; no trial cgroup was started")
        _ACTIVE[unit] = finished
    result_path = Path(trial_dir, "contained-result.json").absolute()
    command = ["systemd-run", "--user", "--wait", "--pipe", "--quiet", f"--unit={unit}"]
    if slice_unit:
        command.append(f"--slice={slice_unit}")
    command += ["--property=Type=exec", f"--property=MemoryMax={memory_max}",
               "--property=MemorySwapMax=0", "--property=OOMPolicy=kill",
               "--property=KillMode=control-group", "--property=TimeoutStopSec=5",
               f"--property=RuntimeMaxSec={timeout + SERVICE_SLACK_SECONDS}", sys.executable, str(Path(__file__).resolve()),
               str(result_path), str(memory_max), slice_unit or ""]
    try:
        completed = subprocess.run(command, input=json.dumps(payload), text=True, capture_output=True,
                                   timeout=timeout + SERVICE_SLACK_SECONDS + 30, check=False)
        status = subprocess.run(["systemctl", "--user", "show", f"{unit}.service", "--property=Result", "--value"],
                                text=True, capture_output=True, timeout=10, check=False)
        if status.returncode != 0:
            raise RuntimeError(f"cannot read trial cgroup status: {status.stderr.strip()}")
        if status.stdout.strip() == "oom-kill":
            return {"memory_stop": "trial service was killed at a memory limit"}
        if status.stdout.strip() == "timeout":
            return {"service_timeout": f"trial service ran past {timeout + SERVICE_SLACK_SECONDS}s and was stopped"}
        if completed.returncode != 0 or not result_path.is_file():
            raise RuntimeError(f"memory containment failed (exit {completed.returncode}): {completed.stderr.strip()}")
        result = json.loads(result_path.read_text())
        result_path.unlink()
        assert isinstance(result, dict), "solver returned a result object"
        return result
    finally:
        try:
            _cleanup_unit(unit)
        finally:
            with _ACTIVE_LOCK:
                del _ACTIVE[unit]
                finished.set()


def _cleanup_unit(unit):
    stopped = subprocess.run(["systemctl", "--user", "stop", f"{unit}.service"],
                             text=True, capture_output=True, timeout=15, check=False)
    if stopped.returncode != 0 and "not loaded" not in stopped.stderr:
        raise RuntimeError(f"could not stop trial cgroup: {stopped.stderr.strip()}")
    reset = subprocess.run(["systemctl", "--user", "reset-failed", f"{unit}.service"],
                           text=True, capture_output=True, timeout=10, check=False)
    if reset.returncode != 0 and "not loaded" not in reset.stderr:
        raise RuntimeError(f"could not reset trial cgroup: {reset.stderr.strip()}")


def _caller_isolation():
    status = dict(line.split(":", 1) for line in Path("/proc/self/status").read_text().splitlines() if ":" in line)
    if status["Seccomp"].strip() != "0" or status["NoNewPrivs"].strip() != "0":
        raise RuntimeError("cannot preserve the caller's seccomp or no-new-privileges sandbox in a user service")
    namespaces = {name: os.readlink(f"/proc/self/ns/{name}") for name in ("mnt", "net", "pid", "user")}
    return {"namespaces": namespaces, "caps": status["CapEff"].strip(), "uid": os.geteuid(),
            "gid": os.getegid(), "groups": sorted(os.getgroups())}


def _current_cgroup():
    for line in Path("/proc/self/cgroup").read_text().splitlines():
        if line.startswith("0::/"):
            return Path(line[3:])
    raise RuntimeError("release bench memory containment requires cgroup v2")


def _verify_memory(cgroup, memory_max, *, oom_group):
    assert cgroup.is_absolute(), "cgroup paths are relative to the cgroup mount, starting at /"
    assert memory_max > 0 and oom_group in ("0", "1"), "expected a hard limit and an OOM group setting"
    directory = Path("/sys/fs/cgroup") / cgroup.relative_to("/")
    for name, expected in {"memory.max": str(memory_max), "memory.swap.max": "0",
                           "memory.oom.group": oom_group}.items():
        actual = (directory / name).read_text().strip()
        if actual != expected:
            raise RuntimeError(f"memory containment was not applied in {cgroup}: {name}={actual}, expected {expected}")


def _worker(result_path, memory_max, slice_unit):
    assert Path(result_path).is_absolute(), "the runner supplies an absolute result path"
    cgroup = _current_cgroup()
    if slice_unit and cgroup.parent.name != slice_unit:
        raise RuntimeError(f"trial cgroup {cgroup} is outside run memory slice {slice_unit}")
    _verify_memory(cgroup, memory_max, oom_group="1")
    payload = json.load(sys.stdin)
    if payload.pop("caller_isolation") != _caller_isolation():
        raise RuntimeError("the trial service did not preserve the caller isolation")
    os.environ.clear()
    os.environ.update(payload.pop("environment"))
    operation = payload.pop("operation")
    if operation == "solve":
        from release_bench_trial import _solve_in
        result = {}
        _solve_in(result=result, **payload)
    elif operation == "grade":
        from release_bench_grade import grade
        result = grade(**payload)
    else:
        raise ValueError(f"unknown contained operation: {operation}")
    Path(result_path).write_text(json.dumps(result))


if __name__ == "__main__":
    _worker(sys.argv[1], int(sys.argv[2]), sys.argv[3])
