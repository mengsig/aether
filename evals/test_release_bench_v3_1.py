"""Set v3.1: v3's tasks with two grader fixes. Doc-faithful solutions pass, documented rules still bind."""
import random
import tempfile
import unittest
from pathlib import Path

import release_bench_families as families
from release_bench_families import hard_migrate, hard_reorder
from release_bench_generate import verify
from release_bench_grade import grade
from release_bench_tasks import apply_solution, load_set, materialize
from test_release_bench_families import grade_with

SET_ROOT = Path(__file__).resolve().parent.parent / "bench" / "release-set"
V3_SHA256 = "c7b73a1c7530a7a366d511d904b1d655ca09e515336eaa420f8f7af3d2be435e"
SOLVER_FIELDS = ("prompt", "files", "history", "tags", "meta", "checks")
REORDER_RANDOM = "HiddenOrderChecks.test_random_streams_match_the_reference"
MIGRATE_RANDOM = "HiddenMigrationChecks.test_random_files_match_the_reference"
DUPLICATES = "HiddenMigrationChecks.test_duplicate_ids_are_resolved"


def make(module, template, seed):
    return module.generate(seed, random.Random(f"{template}:{seed}"))


def seeds(module, template, key, value, count=3):
    """The first `count` seeds whose spec has meta[key] == value."""
    found = [seed for seed in range(40) if make(module, template, seed)["meta"][key] == value][:count]
    assert len(found) == count, f"{template}: too few seeds with {key}={value}"
    return found


def without_missing(spec):
    """The reference with OrderedBuffer's undocumented `missing` list renamed; GapError.missing stays."""
    path = next(path for path in spec["solution"] if path.endswith("buffer.py"))
    head, buffer = spec["solution"][path].split("class OrderedBuffer", 1)
    assert "self.missing" in buffer and "buffer.missing" in buffer, "the buffer keeps a missing list"
    buffer = buffer.replace("self.missing", "self._gaps").replace("buffer.missing", "buffer._gaps")
    return {**spec["solution"], path: f"{head}class OrderedBuffer{buffer}"}


def edited(spec, suffix, *replacements):
    """The reference solution with each (old, new) replaced, once, in the file ending in `suffix`."""
    path = next(path for path in spec["solution"] if path.endswith(suffix))
    text = spec["solution"][path]
    for old, new in replacements:
        assert text.count(old) >= 1, f"{spec['id']}: {old!r} is not in {path}"
        text = text.replace(old, new)
    return {**spec["solution"], path: text}


class GradeCase(unittest.TestCase):
    def failed(self, spec, solution):
        with tempfile.TemporaryDirectory() as root:
            result = grade_with(spec, solution, root)
        self.assertIsNone(result["error"], spec["id"])
        self.assertEqual(result["total"], spec["checks"])
        return result["failed"]


class ReorderMissingTests(GradeCase):
    def test_raise_mode_compares_no_undocumented_missing_list(self):
        for seed in seeds(hard_reorder, "reorder", "overflow", "raise"):
            hidden = make(hard_reorder, "reorder", seed)["hidden"]
            self.assertNotIn("mine.missing", hidden)
        for seed in seeds(hard_reorder, "reorder", "overflow", "skip"):
            self.assertIn("self.assertEqual(mine.missing, theirs.missing)", make(hard_reorder, "reorder", seed)["hidden"])

    def test_raise_mode_solution_without_the_missing_attribute_passes(self):
        for seed in seeds(hard_reorder, "reorder", "overflow", "raise"):
            spec = make(hard_reorder, "reorder", seed)
            self.assertEqual(self.failed(spec, without_missing(spec)), [], spec["id"])

    def test_raise_mode_window_off_by_one_still_fails_the_random_check(self):
        for seed in seeds(hard_reorder, "reorder", "overflow", "raise"):
            spec = make(hard_reorder, "reorder", seed)
            solution = edited(spec, "buffer.py", ("if seq - expected >= WINDOW:", "if seq - expected > WINDOW:"))
            self.assertIn(REORDER_RANDOM, self.failed(spec, solution), spec["id"])

    def test_skip_mode_that_records_no_missing_seq_still_fails_the_random_check(self):
        for seed in seeds(hard_reorder, "reorder", "overflow", "skip"):
            spec = make(hard_reorder, "reorder", seed)
            solution = edited(spec, "buffer.py", ("missing.append([source, number])", "pass"))
            self.assertIn(REORDER_RANDOM, self.failed(spec, solution), spec["id"])


class MigrateExtrasTests(GradeCase):
    # An independent per-key rule: each key's value from its own best (stamp, line) holder.
    INDEPENDENT = (
        '    for _, _, fields in sorted(holders, key=lambda holder: holder[:2]):\n        extra.update(fields)\n',
        '    for key in {key for _, _, fields in holders for key in fields}:\n'
        '        extra[key] = max((h for h in holders if key in h[2]), key=lambda h: h[:2])[2][key]\n')

    def test_the_reference_resolves_each_key_from_its_own_holders(self):
        for seed in seeds(hard_migrate, "migrate", "merge", True):
            spec = make(hard_migrate, "migrate", seed)
            migrate = next(text for path, text in spec["solution"].items() if path.endswith("migrate.py"))
            self.assertIn("def _with_extras(winner, holders):", migrate)
            self.assertNotIn('{**loser.get("extra", {})', migrate)
            self.assertEqual(self.failed(spec, spec["solution"]), [], spec["id"])
            self.assertEqual(self.failed(spec, edited(spec, "migrate.py", self.INDEPENDENT)), [], spec["id"])

    def test_the_pairwise_fold_fails_every_merge_task(self):
        """Every merge seed of set v3.1 (migrate-4's random files never tell the rules apart) and a few more."""
        v31_merge_seeds = {0, 2, 4, 11, 15, 19}
        for seed in sorted(v31_merge_seeds | set(seeds(hard_migrate, "migrate", "merge", True))):
            spec = make(hard_migrate, "migrate", seed)
            self.assertTrue(spec["meta"]["merge"], spec["id"])
            pkg = next(iter(spec["solution"])).split("/")[0]
            folded = hard_migrate._migrate({"merge": True}, {"pairwise"})
            self.assertIn('{**loser.get("extra", {}), **winner.get("extra", {})}', folded)
            solution = {**spec["solution"], f"{pkg}/migrate.py": folded}
            self.assertIn(DUPLICATES, self.failed(spec, solution), spec["id"])

    def test_extras_ties_that_go_to_the_earlier_line_still_fail(self):
        for seed in seeds(hard_migrate, "migrate", "merge", True):
            spec = make(hard_migrate, "migrate", seed)
            solution = edited(spec, "migrate.py", ("key=lambda holder: holder[:2]",
                                                   "key=lambda holder: (holder[0], -holder[1])"))
            failed = self.failed(spec, solution)
            self.assertTrue({MIGRATE_RANDOM, DUPLICATES} & set(failed),
                            (spec["id"], failed))

    def test_without_merge_only_the_winner_keeps_its_extras(self):
        for seed in seeds(hard_migrate, "migrate", "merge", False, count=2):
            spec = make(hard_migrate, "migrate", seed)
            migrate = next(text for path, text in spec["solution"].items() if path.endswith("migrate.py"))
            self.assertNotIn("_with_extras", migrate)
            self.assertEqual(self.failed(spec, spec["solution"]), [], spec["id"])


def affected(spec):
    """Whether a bundle holds a part whose grader v3.1 fixed."""
    parts = [families.generate(template, int(seed))
             for template, seed in (part.rsplit("-", 1) for part in spec["meta"]["parts"].split(","))]
    return any((part["template"] == "reorder" and part["meta"]["overflow"] == "raise")
               or (part["template"] == "migrate" and part["meta"]["merge"]) for part in parts)


class SetV31Tests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.v3_manifest, v3 = load_set(SET_ROOT / "v3")
        cls.manifest, v31 = load_set(SET_ROOT / "v3.1")
        cls.v3 = {spec["id"]: spec for spec in v3}
        cls.v31 = {spec["id"]: spec for spec in v31}

    def test_v3_is_unchanged_and_v3_1_holds_the_same_tasks(self):
        self.assertEqual(self.v3_manifest["set_sha256"], V3_SHA256)
        self.assertEqual(self.manifest["version"], "v3.1")
        self.assertEqual(self.manifest["derived_from"]["set_sha256"], V3_SHA256)
        self.assertEqual(sorted(self.v31), sorted(self.v3))
        for task_id, spec in self.v31.items():
            self.assertEqual({field: spec[field] for field in SOLVER_FIELDS},
                             {field: self.v3[task_id][field] for field in SOLVER_FIELDS}, task_id)

    def test_only_tasks_with_a_fixed_part_change_and_all_re_derive(self):
        changed = {task_id for task_id, spec in self.v31.items() if spec["hidden"] != self.v3[task_id]["hidden"]}
        self.assertEqual(changed, {task_id for task_id, spec in self.v3.items() if affected(spec)})
        self.assertEqual(len(changed), 13)
        for spec in self.v31.values():
            self.assertEqual(spec, families.generate(spec["template"], spec["seed"]), spec["id"])

    def test_every_fixed_part_is_fair_and_its_reference_passes(self):
        parts = {part for spec in self.v31.values() if affected(spec) for part in spec["meta"]["parts"].split(",")
                 if part.startswith(("reorder", "migrate"))}
        with tempfile.TemporaryDirectory() as scratch:
            for part in sorted(parts):
                template, seed = part.rsplit("-", 1)
                result = verify(families.generate(template, int(seed)), scratch=scratch)
                self.assertTrue(result["ok"], (part, result["problems"]))

    def test_a_dropped_raise_mode_missing_list_fails_v3_and_passes_v3_1(self):
        spec = self.v31["bundle-14"]
        self.assertIn("reorder-1", spec["meta"]["parts"])
        part = families.generate("reorder", 1)
        path = next(path for path in part["solution"] if path.endswith("buffer.py"))
        dropped = without_missing(part)[path]
        outcomes = {}
        with tempfile.TemporaryDirectory() as root:
            for version, task in (("v3", self.v3["bundle-14"]), ("v3.1", spec)):
                workspace = materialize(task, Path(root, version, "workspace"))
                apply_solution(task, workspace)
                Path(workspace, path).write_text(dropped)
                outcomes[version] = grade(workspace, task["hidden"], task["checks"], Path(root, version, "grade"))
        self.assertEqual(outcomes["v3"]["failed"], ["reorder_1_" + REORDER_RANDOM])
        self.assertEqual(outcomes["v3.1"]["failed"], [])


if __name__ == "__main__":
    unittest.main()
