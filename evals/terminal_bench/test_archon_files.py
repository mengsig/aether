import itertools
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

from evals.terminal_bench.archon_files import WorkspaceConflict, workspace_files


class ArchonFilesTests(unittest.TestCase):
    def setUp(self):
        fixture = self.enterContext(tempfile.TemporaryDirectory(prefix="tb-files-"))
        self.root = Path(fixture)
        self.original = self.root / "original"
        self.state = self.root / "state"
        self.worktree = self.root / "run with spaces"
        self.original.mkdir()
        self.state.mkdir()
        self.env = {
            "PATH": os.environ["PATH"],
            "HOME": fixture,
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": "Fixture",
            "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
            "GIT_COMMITTER_NAME": "Fixture",
            "GIT_COMMITTER_EMAIL": "fixture@example.invalid",
        }
        self.git("init", "-b", "baseline")
        (self.original / ".gitignore").write_text("ignored*\n")
        (self.original / "tracked").write_text("before\n")
        self.commit("baseline")

    def git(self, *args, root=None):
        return subprocess.run(
            ["git", *args],
            cwd=root or self.original,
            env=self.env,
            capture_output=True,
            check=True,
            text=True,
        ).stdout.strip()

    def commit(self, message, root=None):
        self.git("add", "-A", root=root)
        self.git("commit", "-m", message, root=root)

    def start(self):
        self.git("worktree", "add", "-b", "archon/run", str(self.worktree))

    def session(self):
        return workspace_files(self.original, self.state, self.env)

    def test_checkout_hydrates_ignored_empty_and_nested_inputs(self):
        ignored = self.original / "ignored input"
        ignored.write_text("local input")
        ignored.chmod(0o640)
        (self.original / "empty").mkdir(mode=0o750)
        (self.original / "ignored broken symlink").symlink_to("missing target")
        nested = self.original / "nested"
        nested.mkdir()
        self.git("init", root=nested)
        (nested / "inner").write_text("nested content")
        self.commit("nested baseline", root=nested)
        self.commit("add gitlink")
        nested_ref = self.git("rev-parse", "HEAD", root=nested)

        with self.session():
            ignored.write_text("original changed after snapshot")
            self.start()
            hydrated = self.worktree / ignored.name
            self.assertEqual(hydrated.read_text(), "local input")
            self.assertEqual(hydrated.stat().st_mode & 0o777, 0o640)
            self.assertEqual((self.worktree / "empty").stat().st_mode & 0o777, 0o750)
            self.assertEqual(
                (self.worktree / "ignored broken symlink").readlink(),
                Path("missing target"),
            )
            self.assertEqual(
                self.git("rev-parse", "HEAD", root=self.worktree / "nested"), nested_ref
            )

    def test_same_ref_applies_uncommitted_outputs_and_preserves_absolute_edits(self):
        (self.original / "ignored old").write_text("remove from run")
        (self.original / "ignored absolute").write_text("baseline")
        with self.session() as files:
            self.start()
            (self.original / "ignored absolute").write_text("absolute edit")
            (self.original / "absolute new").write_text("original only")
            (self.worktree / "tracked").write_text("uncommitted tracked edit")
            (self.worktree / "ignored old").unlink()
            (self.worktree / "ignored output").write_text("from run")
            (self.worktree / "untracked").write_text("untracked file")
            (self.worktree / "untracked directory").mkdir()
            (self.worktree / "link").symlink_to("untracked")
            self.assertTrue(files.apply("archon/run", lambda: None))
        self.assertEqual(
            (self.original / "tracked").read_text(), "uncommitted tracked edit"
        )
        self.assertEqual(
            (self.original / "ignored absolute").read_text(), "absolute edit"
        )
        self.assertEqual((self.original / "ignored output").read_text(), "from run")
        self.assertFalse((self.original / "ignored old").exists())
        self.assertEqual((self.original / "absolute new").read_text(), "original only")
        self.assertEqual((self.original / "link").readlink(), Path("untracked"))
        self.assertEqual((self.original / "link").read_text(), "untracked file")
        self.assertTrue((self.original / "untracked directory").is_dir())
        self.assertIn("?? untracked", self.git("status", "--short"))

    def test_read_tree_hydrates_no_checkout_worktree_once(self):
        name = "ignored input"
        (self.original / name).write_text("baseline")
        path = self.env["PATH"]
        with self.session() as files:
            config = ("-c", "core.hooksPath=/dev/null", "-c", "core.autocrlf=false")
            self.git(
                *config,
                "worktree",
                "add",
                "--no-checkout",
                "-b",
                "archon/run",
                str(self.worktree),
            )
            output = self.worktree / name
            self.assertFalse(output.exists())
            self.git(*config, "-C", str(self.worktree), "read-tree", "-m", "-u", "HEAD")
            self.assertEqual(output.read_text(), "baseline")
            output.unlink()
            self.git("read-tree", "-m", "-u", "HEAD", root=self.worktree)
            self.assertFalse(output.exists())
            self.assertTrue(files.apply("archon/run", lambda: None))
        self.assertEqual(self.env["PATH"], path)
        self.assertFalse((self.original / name).exists())

    def test_ignored_absolute_edit_conflicts_with_force_added_run_file(self):
        source = self.original / "ignored collision"
        source.write_text("baseline")
        with self.session() as files:
            self.start()
            source.write_text("absolute")
            (self.worktree / source.name).write_text("run")
            self.git("add", "-f", source.name, root=self.worktree)
            self.git("commit", "-m", "Force add", root=self.worktree)
            with self.assertRaisesRegex(WorkspaceConflict, source.name):
                files.apply(
                    "archon/run", lambda: self.fail("Git called before preflight")
                )
        self.assertEqual(source.read_text(), "absolute")

    def test_read_tree_hydrates_hardened_daemon_git_namespace(self):
        name = "ignored input"
        (self.original / name).write_text("baseline")
        namespace = self.state / "daemon-git" / "sha1"
        self.git("clone", "--bare", "--shared", str(self.original), str(namespace))
        baseline = self.git("rev-parse", "HEAD")
        with self.session() as files:
            self.git(
                "worktree",
                "add",
                "--no-checkout",
                "-b",
                "archon/run",
                str(self.worktree),
            )
            self.git(
                "-c",
                "core.hooksPath=/dev/null",
                "--git-dir",
                str(namespace),
                "--work-tree",
                str(self.worktree),
                "read-tree",
                "-m",
                "-u",
                baseline,
                root=self.worktree,
            )
            self.assertEqual((self.worktree / name).read_text(), "baseline")
            (self.worktree / "ignored result").write_text("graded")
            self.assertTrue(files.apply("archon/run", lambda: None))
        self.assertEqual((self.original / "ignored result").read_text(), "graded")

    def test_git_merge_still_resolves_independent_tracked_hunks(self):
        tracked = self.original / "tracked"
        tracked.write_text("one\n" + "other\n" * 10 + "two\n")
        self.commit("more baseline lines")
        with self.session() as files:
            self.start()
            (self.worktree / "tracked").write_text("run\n" + "other\n" * 10 + "two\n")
            self.commit("run commit", self.worktree)
            (self.worktree / "ignored output").write_text("uncommitted output")
            tracked.write_text("one\n" + "other\n" * 10 + "absolute\n")
            self.commit("absolute commit")
            self.assertTrue(
                files.apply(
                    "archon/run", lambda: self.git("merge", "--no-edit", "archon/run")
                )
            )
        self.assertEqual(tracked.read_text(), "run\n" + "other\n" * 10 + "absolute\n")
        self.assertEqual(
            (self.original / "ignored output").read_text(), "uncommitted output"
        )

    def test_detects_filesystem_conflicts_before_applying_git(self):
        for structural in (False, True):
            with self.subTest(structural=structural), self.session() as files:
                self.start()
                name = "ignored path"
                absolute, relative = (
                    root / name for root in (self.original, self.worktree)
                )
                if structural:
                    absolute.mkdir()
                    (absolute / "new child").write_text("absolute")
                else:
                    absolute.write_text("absolute")
                relative.write_text("relative")
                with self.assertRaisesRegex(WorkspaceConflict, name):
                    files.apply(
                        "archon/run", lambda: self.fail("Git called before preflight")
                    )
                if structural:
                    self.assertEqual((absolute / "new child").read_text(), "absolute")
                    (absolute / "new child").unlink()
                    absolute.rmdir()
                else:
                    self.assertEqual(absolute.read_text(), "absolute")
                    absolute.unlink()
                self.git("worktree", "remove", "--force", str(self.worktree))
                self.git("branch", "-D", "archon/run")

    def test_missing_ref_falls_back_and_restores_config(self):
        hooks = self.root / "original hooks"
        hooks.mkdir()
        self.git("config", "--local", "core.hooksPath", str(hooks))
        applied = []
        with self.session() as files:
            self.assertFalse(files.apply("absent", lambda: applied.append(True)))
        self.assertEqual(applied, [True])
        self.assertEqual(self.git("config", "--local", "core.hooksPath"), str(hooks))

    def test_applies_git_ref_when_run_worktree_was_removed(self):
        with self.session() as files:
            self.start()
            (self.worktree / "committed").write_text("retained by branch")
            self.commit("run commit", self.worktree)
            self.git("worktree", "remove", str(self.worktree))
            self.assertFalse(
                files.apply(
                    "archon/run", lambda: self.git("merge", "--ff-only", "archon/run")
                )
            )
        self.assertEqual(
            (self.original / "committed").read_text(), "retained by branch"
        )

    def test_ref_only_fallback_protects_absolute_ignored_changes(self):
        source = self.original / "ignored fallback"
        source.write_text("baseline")
        with self.session() as files:
            self.start()
            (self.worktree / source.name).write_text("run")
            self.git("add", "-f", source.name, root=self.worktree)
            self.git("commit", "-m", "Force add", root=self.worktree)
            self.git("worktree", "remove", str(self.worktree))
            source.write_text("absolute")
            with self.assertRaisesRegex(WorkspaceConflict, source.name):
                files.apply(
                    "archon/run", lambda: self.fail("Git called before preflight")
                )
        self.assertEqual(source.read_text(), "absolute")

    def nested_repo(self, layout="v2"):
        nested = self.original / "repo"
        nested.mkdir()
        self.git("init", "-b", "main", root=nested)
        settings = {
            "v2": {},
            "v4": {"index.version": "4"},
            "split": {"core.splitIndex": "true"},
            "skip-hash": {"index.skipHash": "true"},
        }[layout]
        for key, value in settings.items():
            self.git("config", key, value, root=nested)
        (nested / "notes").write_text("keep\n")
        self.commit("nested baseline", root=nested)
        self.git("update-index", "--force-write-index", root=nested)
        # A stale stat cache, as in an extracted image layer, makes `git status` rewrite it.
        os.utime(nested / "notes", (0, 0))
        self.commit("add gitlink")
        return nested

    def refresh_index(self, nested):
        index = nested / ".git" / "index"
        before = index.read_bytes()
        self.git("status", "--porcelain", root=nested.parent)
        self.assertNotEqual(index.read_bytes(), before, "status kept the stat cache")

    def test_nested_repo_round_trips_with_refreshed_indexes(self):
        layouts = ("v2", "v4", "split", "skip-hash")
        for edited, layout in itertools.product(("run", "original"), layouts):
            with self.subTest(edited=edited, layout=layout):
                self.setUp()
                nested = self.nested_repo(layout)
                with self.session() as files:
                    self.start()
                    copy = self.worktree / "repo"
                    self.refresh_index(nested)
                    self.refresh_index(copy)
                    cache = Path("tools") / "__pycache__" / "run.cpython-313.pyc"
                    for root in (self.original, self.worktree):
                        (root / cache.parent).mkdir(parents=True)
                        (root / cache).write_bytes(root.name.encode())
                    target = copy if edited == "run" else nested
                    (target / "notes").write_text("rewritten\n")
                    self.git("commit", "-am", "Rewrite notes", root=target)
                    expected = self.git("rev-parse", "HEAD", root=target)
                    self.assertTrue(files.apply("archon/run", lambda: None))
                self.assertEqual(self.git("rev-parse", "HEAD", root=nested), expected)
                self.assertEqual((nested / "notes").read_text(), "rewritten\n")
                self.assertEqual(self.git("status", "--porcelain", root=nested), "")
                self.assertEqual(
                    (self.original / cache).read_bytes(), self.worktree.name.encode()
                )
                self.git("fsck", "--strict", root=nested)
                self.assertEqual(
                    self.git("log", "--format=%s", root=nested),
                    "Rewrite notes\nnested baseline",
                )

    def test_nested_repo_staged_on_both_sides_still_conflicts(self):
        nested = self.nested_repo()
        with self.session() as files:
            self.start()
            self.git("update-index", "--chmod=+x", "notes", root=nested)
            self.git("rm", "--cached", "--quiet", "notes", root=self.worktree / "repo")
            with self.assertRaisesRegex(WorkspaceConflict, "repo/.git/index"):
                files.apply("archon/run", lambda: self.fail("Git called"))
        self.assertIn("100755", self.git("ls-files", "--stage", root=nested))

    def test_nested_intent_to_add_staged_by_run_round_trips(self):
        nested = self.nested_repo()
        (nested / "empty").touch()
        self.git("add", "--intent-to-add", "empty", root=nested)
        with self.session() as files:
            self.start()
            self.git("add", "empty", root=self.worktree / "repo")
            self.assertTrue(files.apply("archon/run", lambda: None))
        self.assertEqual(
            self.git("status", "--porcelain", "--", "empty", root=nested), "A  empty"
        )

    def test_empty_nested_index_gaining_untracked_cache_takes_run_staging(self):
        nested = self.nested_repo()
        index = nested / ".git" / "index"
        index.unlink()
        self.git("update-index", "--force-write-index", root=nested)
        self.git("config", "core.untrackedCache", "true", root=nested)
        self.assertEqual(len(index.read_bytes()), 32, "expected a header-only index")
        with self.session() as files:
            self.start()
            before = index.read_bytes()
            self.git("status", "--porcelain", root=nested)
            self.assertIn(b"UNTR", index.read_bytes())
            self.assertNotIn(b"UNTR", before)
            self.git("add", "notes", root=self.worktree / "repo")
            self.assertTrue(files.apply("archon/run", lambda: None))
        self.assertEqual(
            self.git("ls-files", "--stage", root=nested).split()[-1], "notes"
        )

    def test_cache_written_on_both_sides_takes_run_copy(self):
        cache = Path("pkg") / "__pycache__" / "mod.cpython-313.pyc"
        for tracked in (False, True):
            with self.subTest(tracked=tracked):
                self.setUp()
                (self.original / cache.parent).mkdir(parents=True)
                if tracked:
                    (self.original / cache).write_bytes(b"baseline")
                    self.commit("track cache")
                with self.session() as files:
                    self.start()
                    (self.original / cache).write_bytes(b"absolute")
                    (self.worktree / cache).write_bytes(b"run")
                    self.commit("run commit", self.worktree)
                    self.assertTrue(
                        files.apply(
                            "archon/run",
                            lambda: self.git("merge", "--ff-only", "archon/run"),
                        )
                    )
                self.assertEqual((self.original / cache).read_bytes(), b"run")
                self.assertEqual(self.git("status", "--porcelain"), "")


if __name__ == "__main__":
    unittest.main()
