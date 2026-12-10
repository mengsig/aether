"""The frozen held-out set is selectable and rejects a plausible wrong fix per task."""

import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from release_bench import DEFAULT_SET, SET_ROOT, parse_args
from release_bench_generate import verify
from release_bench_grade import grade
from release_bench_tasks import apply_solution, load_set, materialize

HELD_OUT = SET_ROOT / "held-out"


class HeldOutTests(unittest.TestCase):
    def test_selection_preserves_default_and_explicit_paths(self):
        args = ["run", "--old", "old", "--new", "new"]
        self.assertEqual(parse_args(args).set, DEFAULT_SET)
        self.assertEqual(DEFAULT_SET.name, "v2")
        with patch("release_bench.Path.exists", return_value=False):
            self.assertEqual(parse_args([*args, "--set", "held-out"]).set, HELD_OUT)
            self.assertEqual(parse_args([*args, "--set", "v3"]).set, SET_ROOT / "v3")
            self.assertEqual(parse_args([*args, "--set", "v3.1"]).set, SET_ROOT / "v3.1")
            self.assertEqual(parse_args([*args, "--set", "custom/held-out"]).set, Path("custom/held-out"))
        with patch("release_bench.Path.exists", return_value=True):
            self.assertEqual(parse_args([*args, "--set", "held-out"]).set, Path("held-out"))

    def test_frozen_tasks_reject_starter_and_wrong_edit(self):
        manifest, specs = load_set(HELD_OUT)
        mutations = json.loads((HELD_OUT / "mutations.json").read_text())
        self.assertTrue(manifest["held_out"])
        self.assertEqual(len(specs), 20)
        self.assertEqual(set(mutations), {spec["id"] for spec in specs})
        self.assertGreaterEqual(len({spec["family"] for spec in specs}), 5)
        components = [part for spec in specs for part in spec["meta"].get("parts", spec["id"]).split(",")]
        self.assertEqual(len(components), len(set(components)), "no problem appears twice in the set")
        with tempfile.TemporaryDirectory() as scratch:
            for spec in specs:
                with self.subTest(task=spec["id"]):
                    verified = verify(spec, scratch)
                    self.assertTrue(verified["ok"], verified["problems"])
                    self.assertIsNone(verified["starter"]["error"])
                    self.check_wrong_edit(spec, mutations[spec["id"]], Path(scratch, spec["id"]))

    def check_wrong_edit(self, spec, mutation, root):
        path, old, new = (mutation[key] for key in ("path", "old", "new"))
        source = spec["solution"][path]
        self.assertEqual(source.count(old), 1)
        self.assertNotEqual(old, new)
        overlay = {**spec["solution"], path: source.replace(old, new, 1)}
        workspace = materialize(spec, root / "workspace")
        apply_solution({**spec, "solution": overlay}, workspace)
        first, second = [grade(workspace, spec["hidden"], spec["checks"], root) for _ in range(2)]
        self.assertIsNone(first["error"])
        self.assertIsNone(second["error"])
        self.assertGreater(first["passed"], 0, "the wrong edit must still solve some of the task")
        self.assertTrue(first["failed"], "the wrong edit must fail at least one check")
        self.assertEqual((first["passed_names"], first["failed"]), (second["passed_names"], second["failed"]))


if __name__ == "__main__":
    unittest.main()
