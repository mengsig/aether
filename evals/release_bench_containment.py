"""Run each solver in a transient Linux cgroup with a hard memory ceiling."""
import json
import os
import subprocess
import sys
import threading
import time
import uuid
from pathlib import Path

MEMORY_MAX_BYTES = 3 * 1024 ** 3
SERVICE_SLACK_SECONDS = 1800
_ACTIVE_LOCK = threading.Lock()
_ACTIVE = {}
_SHUTTING_DOWN = False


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


def run_contained(payload, trial_dir, timeout, memory_max=MEMORY_MAX_BYTES):
    """Return the solver's row, or a distinct OOM result; fail closed without systemd."""
    assert memory_max > 0 and timeout > 0, "containment limits must be positive"
    isolation = _caller_isolation()
    payload = {**payload, "caller_isolation": isolation}
    unit = f"release-bench-{uuid.uuid4().hex}"
    finished = threading.Event()
    with _ACTIVE_LOCK:
        if _SHUTTING_DOWN:
            raise RuntimeError("benchmark runner is shutting down; no trial cgroup was started")
        _ACTIVE[unit] = finished
    result_path = Path(trial_dir, "contained-result.json")
    command = ["systemd-run", "--user", "--wait", "--pipe", "--quiet", f"--unit={unit}",
               "--property=Type=exec", f"--property=MemoryMax={memory_max}",
               "--property=MemorySwapMax=0", "--property=OOMPolicy=kill",
               "--property=KillMode=control-group", "--property=TimeoutStopSec=5",
               f"--property=RuntimeMaxSec={timeout + SERVICE_SLACK_SECONDS}", sys.executable, str(Path(__file__).resolve()),
               str(result_path), str(memory_max)]
    try:
        completed = subprocess.run(command, input=json.dumps(payload), text=True, capture_output=True,
                                   timeout=timeout + SERVICE_SLACK_SECONDS + 30, check=False)
        status = subprocess.run(["systemctl", "--user", "show", f"{unit}.service", "--property=Result", "--value"],
                                text=True, capture_output=True, timeout=10, check=False)
        if status.returncode != 0:
            raise RuntimeError(f"cannot read trial cgroup status: {status.stderr.strip()}")
        if status.stdout.strip() == "oom-kill":
            return {"memory_stop": f"trial exceeded its {memory_max}-byte memory limit"}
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


def _verify_limit(expected):
    cgroup = Path("/sys/fs/cgroup", Path("/proc/self/cgroup").read_text().strip().split("::", 1)[1].lstrip("/"))
    actual = int((cgroup / "memory.max").read_text().strip())
    if actual != expected or (cgroup / "memory.oom.group").read_text().strip() != "1":
        raise RuntimeError(f"memory containment was not applied: memory.max={actual}, expected={expected}")


def _worker(result_path, memory_max):
    _verify_limit(memory_max)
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
    _worker(sys.argv[1], int(sys.argv[2]))
