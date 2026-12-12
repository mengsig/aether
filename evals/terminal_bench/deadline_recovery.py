"""Recover auditable trial output after Docker has stopped all agent processes."""

import json
import os
import sqlite3
import sys
from contextlib import closing
from pathlib import Path

if __package__:
    from . import archon_files, inside
else:
    import archon_files
    import inside


INSTRUCTION = Path("/tmp/tb-instruction.md")


def recover_archon(trial):
    assert trial.auth is None or trial.auth.access is None
    assert trial.workspace.is_absolute() and trial.state.is_dir()
    snapshot = trial.state / "archon-workspace.json"
    if (
        not snapshot.exists()
        or (trial.state / "archon-workspace-materialized").exists()
    ):
        # Nothing launched before the baseline, or the original launcher copied its state.
        return
    if (trial.state / "copying-archon-workspace").exists():
        raise inside.TrialError(
            "harness", "Deadline interrupted Archon workspace transfer"
        )
    worktrees = trial.state / "archon-data" / "worktrees" / "task"
    branch = archon_files.latest_run_branch(trial.workspace, trial.env, worktrees)
    if branch is None:
        if archon_stage_started(trial) or (
            worktrees.exists() and any(worktrees.iterdir())
        ):
            raise inside.TrialError(
                "harness", "Could not identify the stopped Archon worktree"
            )
        return
    files = archon_files.restore_workspace_files(
        trial.workspace, trial.env, json.loads(snapshot.read_text())
    )
    inside.materialize_run(trial, {"runs": [{"branch": branch}]}, files.baseline, files)


def archon_stage_started(trial):
    database = trial.state / "archon-data" / "aether" / "aether.db"
    assert database.is_absolute() and (trial.auth is None or trial.auth.access is None)
    if not database.is_file():
        return False
    with closing(
        sqlite3.connect(database.as_uri() + "?mode=ro", uri=True, timeout=2)
    ) as db:
        row = db.execute(
            "SELECT 1 FROM agents WHERE role LIKE 'archon-stage:%' LIMIT 1"
        ).fetchone()
        return row is not None


def recover_engine(trial, arm):
    assert trial.auth is None or trial.auth.access is None
    assert arm in (
        "native",
        "aether",
        "aether-noprompt",
        "aether-noprompt-bash",
        "archon",
    )
    if arm == "native":
        if (trial.logs / "trajectory.jsonl").is_file():
            if trial.treatment.cli == "codex":
                inside.codex_receipt(trial)
            else:
                receipt = inside.native_receipt(trial)
                trial.cost = inside.usage_cost(receipt.get("total_cost_usd"))
    elif arm in ("aether", "aether-noprompt", "aether-noprompt-bash"):
        inside.store_usage(trial, trial.state / "aether-data" / "aether.db")
    else:
        inside.store_usage(trial, trial.state / "archon-data" / "aether" / "aether.db")
        recover_archon(trial)


def recover_receipts(trial, active):
    assert trial.treatment in inside.MODELS.values()
    assert trial.token_guard is None
    if trial.treatment.cli == "codex":
        home = active.get("codex_home")
        if home is None:
            return
        path = Path(home).resolve(strict=True)
        if (
            path.parent != inside.CODEX_STATE_DIR.resolve()
            or not path.name.startswith("tb-codex-")
            or not path.is_dir()
        ):
            raise inside.TrialError("harness", "Unexpected Codex receipt directory")
        trial.env["CODEX_HOME"] = str(path)
    trial.token_guard = inside.TokenGuard(
        trial.treatment.cli, trial.env, inside.TOKEN_LIMIT
    )
    trial.poll_receipts()


def recover(arm, treatment=inside.HAIKU, stdin=None):
    assert arm in (
        "native",
        "aether",
        "aether-noprompt",
        "aether-noprompt-bash",
        "archon",
    )
    assert treatment in inside.MODELS.values()
    auth = (
        inside.read_trial_auth(treatment, stdin) if treatment.cli == "codex" else None
    )
    control = inside.control_dir()
    finished = control / "complete.json"
    if finished.exists():
        result = json.loads(finished.read_text())
        if result.get("model") != treatment.model:
            raise inside.TreatmentMismatch(
                "Stopped launcher did not confirm the pinned model"
            )
        return result
    marker = control / "active.json"
    if not marker.exists():
        if any(
            (inside.LOG_DIR / name).exists() for name in ("cli.log", "trajectory.jsonl")
        ):
            raise inside.TrialError(
                "harness", "Deadline recovery state is missing for an active engine"
            )
        # The launcher publishes active state before it can use credentials.
        return inside.outcome(
            category="agent",
            detail="Agent deadline before launch",
            treatment=treatment,
            timed_out=True,
        )
    active = json.loads(marker.read_text())
    workspace = Path.cwd()
    state = Path(active["state"]).resolve(strict=True)
    if (
        active["arm"] != arm
        or active.get("model") != treatment.model
        or Path(active["workspace"]) != workspace
        or state.parent != inside.STATE_DIR.resolve()
        or not state.name.startswith("tb-")
    ):
        raise inside.TrialError("harness", "Unexpected deadline recovery state")
    trial = inside.Trial(
        workspace,
        INSTRUCTION,
        1,
        state,
        inside.LOG_DIR,
        inside.child_environment(state, os.environ, create=False),
        auth,
        treatment,
        timed_out=True,
    )
    recover_engine(trial, arm)
    recover_receipts(trial, active)
    return inside.outcome(trial, category="agent", detail="Agent deadline expired")


def main(arm, model):
    assert arm in (
        "native",
        "aether",
        "aether-noprompt",
        "aether-noprompt-bash",
        "archon",
    )
    assert model in inside.MODELS
    treatment = inside.MODELS[model]
    try:
        result = recover(arm, treatment, sys.stdin.buffer)
    except (
        inside.TrialError,
        archon_files.WorkspaceError,
        OSError,
        ValueError,
        KeyError,
        sqlite3.Error,
    ) as error:
        result = inside.outcome(
            category="harness",
            detail=f"Could not recover at deadline: {error}",
            treatment=treatment,
            timed_out=True,
        )
    print(json.dumps(result, allow_nan=False))


if __name__ == "__main__":
    assert len(sys.argv) == 3
    main(*sys.argv[1:])
