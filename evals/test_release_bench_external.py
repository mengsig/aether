"""Offline checks for release suite selection and generator loading."""
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import release_bench
from bench_suite import SuiteError
from release_bench_generate import load_families
from release_bench_tasks import load_set, write_set
import test_release_bench_run


class ExternalReleaseSetTests(unittest.TestCase):
    def test_default_and_named_sets_resolve_against_the_external_root(self):
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, AETHER_BENCH_SUITE_DIR=tmp):
            directory = Path(tmp, "bench", "release-set", "v2")
            spec = test_release_bench_run.ArchonLauncherTests.SPEC
            write_set(directory, [spec], {})
            args = release_bench.parse_args(["run", "--old", "unused", "--new", "unused"])
            self.assertEqual(release_bench._set_path(args.set), directory.resolve())
            self.assertEqual(load_set(release_bench._set_path("v2"))[1], [spec])
            with self.assertRaisesRegex(SuiteError, "Benchmark input is missing"):
                release_bench._set_path("absent")
            with self.assertRaisesRegex(SuiteError, "outside"):
                release_bench._set_path("../../../escape", must_exist=False)

    def test_release_run_refuses_to_start_without_a_suite(self):
        with patch.dict(os.environ, AETHER_BENCH_SUITE_DIR=""):
            with self.assertRaisesRegex(SystemExit, "Set AETHER_BENCH_SUITE_DIR"):
                release_bench.main(["run", "--old", "unused", "--new", "unused"])

    def test_generator_loads_from_the_external_root(self):
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, AETHER_BENCH_SUITE_DIR=tmp):
            package = Path(tmp, "evals", "release_bench_families")
            package.mkdir(parents=True)
            entry = package / "__init__.py"
            entry.write_text("from .example import candidates\n")
            (package / "example.py").write_text("def candidates(count, seed, templates):\n    return [seed] * count\n")
            with patch.dict("sys.modules"):
                module = load_families()
                self.assertEqual(Path(module.__file__), entry.resolve())
                self.assertEqual(module.candidates(2, 3, None), [3, 3])
