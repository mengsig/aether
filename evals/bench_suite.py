"""Locate inputs under the explicitly configured benchmark suite."""
import os
from pathlib import Path

SUITE_ENV = "AETHER_BENCH_SUITE_DIR"


class SuiteError(ValueError):
    pass


def suite_root():
    configured = os.environ.get(SUITE_ENV)
    if not configured:
        raise SuiteError(f"Set {SUITE_ENV} to the external benchmark suite directory.")
    root = Path(configured).expanduser().resolve()
    if not root.is_dir():
        raise SuiteError(f"{root} is not a directory. Set {SUITE_ENV} to the external benchmark suite directory.")
    return root


def suite_path(*parts, must_exist=True):
    root = suite_root()
    path = root.joinpath(*parts).resolve()
    if not path.is_relative_to(root):
        raise SuiteError(f"{path} is outside the directory selected by {SUITE_ENV}.")
    if must_exist and not path.exists():
        raise SuiteError(f"Benchmark input is missing: {path}. Check {SUITE_ENV} and the suite layout.")
    return path
