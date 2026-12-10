"""Pinned, curated CPU-only Terminal-Bench 4.1 selection."""

import random

from .common import PilotError

DATASET = "terminal-bench/terminal-bench-cpu-only"
REVISION = "sha256:ff571d9450cd190a7c4b3b5e0d53cb287943c3de493a3c443efceeaf2c7a7a73"
DATASET_SIZE = 63
SEED = 20261201
SMOKE = "music-harmony"
POOLS = {
    "Hardware": ("cad-model", "freecad-spring-clip", "freecad-platform-drawing"),
    "ML": ("batched-eval-parity", "embedding-drift-monitor", "risk-scorer-replay"),
    "Media": ("music-harmony", "layout-config-recreation", "layout-config-recreation2"),
    "Operations": ("production-planning", "ctr-optimization", "heat-pump-warranty"),
    "Science": ("lake-temp-glm", "sound-change-cascade", "roy-polymorph-cn"),
    "Software": ("react-lead-form", "wal-recovery-ordering", "nextjs-performance"),
}


def subset_tasks():
    rng = random.Random(SEED)
    selected = [task for pool in POOLS.values() for task in rng.sample(pool, 2)]
    rng.shuffle(selected)
    assert len(selected) == len(set(selected)) == 12
    assert SMOKE in selected
    return selected


def choose_tasks(requested=None, *, smoke=False, subset=None):
    if sum(bool(value) for value in (requested, smoke, subset)) > 1:
        raise PilotError("Use only one of --task, --smoke or --subset")
    selected = subset_tasks()
    if smoke:
        return [SMOKE]
    if requested:
        if len(set(requested)) != len(requested) or not set(requested) <= set(selected):
            raise PilotError("TB4 --task must select unique IDs from freehand-12")
        return [task for task in selected if task in requested]
    if subset not in (None, "freehand-12"):
        raise PilotError(f"Unknown subset: {subset}")
    return selected
