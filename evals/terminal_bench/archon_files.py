"""Carry benchmark filesystem state across Archon's linked Git worktrees."""

import hashlib
import os
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path

MARKER = "terminal-bench-files-hydrated"
# Tool caches regenerate from their sources, so either copy of one is valid output.
DERIVED_DIRS = frozenset({"__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache"})


class WorkspaceError(Exception):
    """An Archon worktree could not be prepared or recovered."""


class WorkspaceConflict(WorkspaceError):
    """The run and the original workspace changed the same filesystem state."""


@dataclass(frozen=True)
class Entry:
    kind: str
    mode: int
    content: bytes | str | None = None


def git(root, env, *args, allowed=(0,)):
    assert root.is_absolute() and args
    assert allowed
    try:
        result = subprocess.run(
            ("git", *args),
            cwd=root,
            env=env,
            capture_output=True,
            check=False,
            timeout=30,
        )
    except subprocess.TimeoutExpired as error:
        raise WorkspaceError(f"Git {args[0]} timed out in {root}") from error
    if result.returncode not in allowed:
        detail = os.fsdecode(result.stderr).strip()
        raise WorkspaceError(f"Git {args[0]} failed in {root}: {detail}")
    return os.fsdecode(result.stdout)


def entry_at(path):
    try:
        mode = path.lstat().st_mode
    except (FileNotFoundError, NotADirectoryError):
        return None
    if stat.S_ISDIR(mode):
        return Entry("dir", stat.S_IMODE(mode))
    if stat.S_ISLNK(mode):
        return Entry("link", 0, os.readlink(path))
    if stat.S_ISREG(mode):
        if path.name == "index" and path.parent.name == ".git":
            digest = index_digest(path)
            if digest is not None:
                return Entry("file", stat.S_IMODE(mode), digest)
        with path.open("rb") as stream:
            return Entry(
                "file",
                stat.S_IMODE(mode),
                hashlib.file_digest(stream, "sha256").digest(),
            )
    raise WorkspaceError(f"Unsupported filesystem entry in benchmark workspace: {path}")


# Index extensions that only cache derived data, which any `git status` may rewrite.
INDEX_CACHES = frozenset({b"TREE", b"UNTR", b"FSMN", b"EOIE", b"IEOT"})


def index_digest(path):
    """Digest a nested repository's index without its stat data or caches.

    Any `git status` rewrites those, so byte equality would flag every copy as edited.
    Returns None for an index Git cannot normalize, keeping byte comparison.
    """
    assert path.is_absolute() and path.name == "index"
    assert path.parent.name == ".git"
    with tempfile.TemporaryDirectory(prefix="tb-index-") as directory:
        data = normalized_index(path, Path(directory))
    if data is None:
        return None
    for hash_size, algorithm in ((20, "sha1"), (32, "sha256")):
        if (
            len(data) >= 12 + hash_size
            and hashlib.new(algorithm, data[:-hash_size]).digest() == data[-hash_size:]
        ):
            try:
                return staged_state(data[:-hash_size], hash_size)
            except (IndexError, ValueError):
                return None
    return None


def normalized_index(path, directory):
    """Rewrite a private copy of the index unsplit and checksummed, as the parser expects."""
    assert directory.is_absolute() and directory.is_dir()
    assert not directory.is_relative_to(path.parent)
    copy = directory / "index"
    shutil.copyfile(path, copy)
    env = {
        key: value for key, value in os.environ.items() if not key.startswith("GIT_")
    }
    env.update(GIT_DIR=str(path.parent), GIT_INDEX_FILE=str(copy))
    settings = (
        "core.hooksPath=/dev/null",
        "core.fsmonitor=false",
        "core.untrackedCache=false",
        "core.splitIndex=false",
        "index.skipHash=false",
    )
    try:
        result = subprocess.run(
            (
                "git",
                *(arg for setting in settings for arg in ("-c", setting)),
                "update-index",
                "--no-split-index",
                "--force-write-index",
            ),
            cwd=directory,
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            check=False,
            timeout=30,
        )
    except subprocess.TimeoutExpired as error:
        raise WorkspaceError(
            f"Git update-index timed out on a copy of {path}"
        ) from error
    if result.returncode:
        # An index Git cannot read keeps the conservative byte comparison.
        return None
    return copy.read_bytes()


def staged_state(data, hash_size):
    """Hash every on-disk entry field and flag except stat data, plus kept extensions."""
    assert hash_size in (20, 32)
    if data[:4] != b"DIRC":
        return None
    version = int.from_bytes(data[4:8])
    if version not in (2, 3, 4):
        return None
    digest = hashlib.sha256(b"git-index\0" + data[4:12])
    offset, name = 12, b""
    for _ in range(int.from_bytes(data[8:12])):
        start = offset
        offset += 40 + hash_size + 2
        flags = int.from_bytes(data[offset - 2 : offset])
        if flags & 0x4000:
            if version < 3:
                return None
            offset += 2
        # Mode at byte 24 onward; uid, gid and size are stat data like the times.
        fields = data[start + 24 : start + 28] + data[start + 40 : offset]
        if version == 4:
            strip, offset = prefix_length(data, offset)
            if strip > len(name):
                return None
            end = data.index(b"\0", offset)
            name = name[: len(name) - strip] + data[offset:end]
            offset = end + 1
        else:
            end = data.index(b"\0", offset)
            name = data[offset:end]
            offset = start + (end - start + 8) // 8 * 8
        digest.update(fields + name + b"\0")
    return extensions_digest(data, offset, digest)


def prefix_length(data, offset):
    """Decode Git's offset varint, which prefixes each index v4 path."""
    byte = data[offset]
    value, offset = byte & 0x7F, offset + 1
    while byte & 0x80:
        byte = data[offset]
        value, offset = ((value + 1) << 7) + (byte & 0x7F), offset + 1
    assert value >= 0 and offset <= len(data)
    return value, offset


def extensions_digest(data, offset, digest):
    assert 12 <= offset
    while offset < len(data):
        if offset + 8 > len(data):
            return None
        signature = data[offset : offset + 4]
        end = offset + 8 + int.from_bytes(data[offset + 4 : offset + 8])
        if end > len(data) or signature == b"link":
            # A split index keeps entries in another file this digest cannot see.
            return None
        if signature not in INDEX_CACHES:
            digest.update(data[offset:end])
        offset = end
    assert offset == len(data)
    return digest.digest()


def scan(root):
    assert root.is_absolute() and root.is_dir()
    entries = {}
    pending = [Path(".")]
    while pending:
        parent = pending.pop()
        for child in (root / parent).iterdir():
            if child.name == ".git" and parent == Path("."):
                continue
            name = parent / child.name
            entry = entry_at(child)
            assert name not in entries and not name.is_absolute()
            if entry is None:
                raise WorkspaceError(
                    f"Filesystem entry disappeared during scan: {child}"
                )
            entries[name] = entry
            if entry.kind == "dir":
                pending.append(name)
    return entries


def tracked_leaves(root, env, ref):
    assert ref and root.is_absolute()
    entries = set()
    for record in git(root, env, "ls-tree", "-rz", ref).split("\0"):
        if record:
            meta, name = record.split("\t", 1)
            if meta.split()[1] == "blob":
                path = Path(name)
                assert not path.is_absolute() and ".." not in path.parts
                entries.add(path)
    return entries


def git_paths(root, env, *revisions):
    paths = git(
        root, env, "diff", "--name-only", "--no-renames", "-z", *revisions, "--"
    )
    return {Path(name) for name in paths.split("\0") if name}


def copy_leaf(source, target, entry):
    assert entry.kind in {"link", "file"}
    assert target.parent.is_dir() and not target.parent.is_symlink()
    if entry.kind == "link":
        assert isinstance(entry.content, str)
        target.symlink_to(entry.content)
    else:
        shutil.copy2(source, target, follow_symlinks=False)
        target.chmod(entry.mode)


def stage_baseline(workspace, payload, entries, tracked):
    assert payload.is_dir() and payload != workspace
    assert all(path in entries for path in tracked)
    modes = []
    for path, entry in sorted(entries.items(), key=lambda item: len(item[0].parts)):
        target = payload / path
        if entry.kind == "dir":
            target.mkdir()
            modes.append((entry.kind, entry.mode, path))
        elif path not in tracked:
            copy_leaf(workspace / path, target, entry)
        elif entry.kind == "file":
            modes.append((entry.kind, entry.mode, path))
    # Store modes separately so even read-only source directories stay traversable.
    manifest = payload.with_name("modes")
    manifest.write_bytes(
        b"".join(
            f"{kind} {mode} ".encode("ascii") + os.fsencode(path) + b"\0"
            for kind, mode, path in reversed(modes)
        )
    )


def hydrate(worktree, payload):
    assert worktree.is_absolute() and (worktree / ".git").is_file()
    assert payload.is_dir() and not payload.is_relative_to(worktree)
    pending = [(payload, worktree)]
    while pending:
        source, target = pending.pop()
        for child in source.iterdir():
            destination = target / child.name
            if not child.is_symlink() and child.is_dir():
                if not destination.is_symlink() and destination.is_dir():
                    pending.append((child, destination))
                elif not os.path.lexists(destination):
                    destination.mkdir()
                    pending.append((child, destination))
            elif not os.path.lexists(destination):
                shutil.copy2(child, destination, follow_symlinks=False)
    restore_modes(worktree, payload.with_name("modes"))
    git_dir = Path(git(worktree, None, "rev-parse", "--absolute-git-dir").rstrip("\n"))
    (git_dir / MARKER).touch()


def restore_modes(worktree, manifest):
    assert worktree.is_dir() and manifest.is_file()
    for record in manifest.read_bytes().split(b"\0"):
        if not record:
            continue
        kind, mode, name = record.split(b" ", 2)
        relative = Path(os.fsdecode(name))
        assert not relative.is_absolute() and ".." not in relative.parts
        path = worktree / relative
        if any((worktree / parent).is_symlink() for parent in relative.parents):
            continue
        if not path.is_symlink() and (
            (kind == b"dir" and path.is_dir()) or (kind == b"file" and path.is_file())
        ):
            path.chmod(int(mode))


def install_hook(workspace, state, payload, hooks):
    assert state.is_dir() and hooks.is_absolute()
    assert not state.is_relative_to(workspace)
    private = state / "hooks"
    private.mkdir()
    if hooks.is_dir():
        for hook in hooks.iterdir():
            if hook.name != "post-checkout":
                (private / hook.name).symlink_to(hook)
    old = shlex.quote(str(hooks / "post-checkout"))
    origin = shlex.quote(str(workspace))
    command = shlex.join((sys.executable, str(Path(__file__).resolve()), str(payload)))
    shim = private / "post-checkout"
    shim.write_text(
        "#!/bin/sh\n"
        f'if [ "$#" -eq 3 ] && [ "$PWD" != {origin} ] && [ "$3" = 1 ]; then\n'
        '  case "$1" in *[!0]*) ;; *) '
        f"{command} || exit $? ;; esac\n"
        "fi\n"
        f'if [ -x {old} ]; then exec {old} "$@"; fi\n',
        encoding="utf-8",
    )
    shim.chmod(0o755)
    return private


READ_TREE_COMMAND = """read_tree_checkout() {
    checkout_root="$PWD"
    explicit_worktree=
    while [ "$#" -gt 0 ]; do
        case "$1" in
            -c|--git-dir) [ "$#" -ge 2 ] || return 1; shift 2 ;;
            --git-dir=*) shift ;;
            --work-tree)
                [ "$#" -ge 2 ] || return 1
                explicit_worktree="$2"
                shift 2 ;;
            --work-tree=*) explicit_worktree="${1#--work-tree=}"; shift ;;
            -C)
                [ "$#" -ge 2 ] || return 1
                case "$2" in
                    /*) checkout_root="$2" ;;
                    ?*) checkout_root="$checkout_root/$2" ;;
                esac
                shift 2 ;;
            read-tree)
                [ "$2" = "-m" ] && [ "$3" = "-u" ] || return 1
                case "$explicit_worktree" in
                    /*) checkout_root="$explicit_worktree" ;;
                    ?*) checkout_root="$checkout_root/$explicit_worktree" ;;
                esac
                return 0 ;;
            *) return 1 ;;
        esac
    done
    return 1
}
"""


@contextmanager
def read_tree_shim(workspace, env, directory, payload):
    """Hydrate Archon checkouts populated by read-tree, which runs no Git hook."""
    path = env.get("PATH")
    real_git = shutil.which("git", path=path or os.defpath)
    if real_git is None:
        raise WorkspaceError("Git is unavailable in the trial PATH")
    common = git(
        workspace, env, "rev-parse", "--path-format=absolute", "--git-common-dir"
    ).rstrip("\n")
    assert Path(common).is_absolute()
    shim = directory / "git"
    real = shlex.quote(real_git)
    command = shlex.join(
        (
            sys.executable,
            str(Path(__file__).resolve()),
            "read-tree",
            common,
            str(payload),
        )
    )
    shim.write_text(
        "#!/bin/sh\n" + READ_TREE_COMMAND + 'if read_tree_checkout "$@"; then\n'
        f'  {real} "$@" || exit $?\n'
        f'  exec {command} "$checkout_root"\n'
        "fi\n"
        f'exec {real} "$@"\n',
        encoding="utf-8",
    )
    shim.chmod(0o755)
    env["PATH"] = f"{directory}{os.pathsep}{path or os.defpath}"
    try:
        yield
    finally:
        if path is None:
            del env["PATH"]
        else:
            env["PATH"] = path


def hydrate_after_read_tree(worktree, common, payload):
    assert worktree.is_absolute() and common.is_absolute()
    assert payload.is_dir()
    if not (worktree / ".git").is_file():
        return
    actual = git(
        worktree, None, "rev-parse", "--path-format=absolute", "--git-common-dir"
    ).rstrip("\n")
    if Path(actual).resolve() != common.resolve():
        return
    git_dir = Path(git(worktree, None, "rev-parse", "--absolute-git-dir").rstrip("\n"))
    if not (git_dir / MARKER).exists():
        hydrate(worktree, payload)


@contextmanager
def workspace_files(workspace, state, env):
    """Snapshot the prepared baseline and hydrate new linked worktrees."""
    assert workspace.is_absolute() and workspace.is_dir()
    assert state.is_absolute() and not state.is_relative_to(workspace)
    baseline = git(workspace, env, "rev-parse", "--verify", "HEAD").strip()
    entries = scan(workspace)
    tracked = tracked_leaves(workspace, env, baseline)
    hooks = Path(git(workspace, env, "rev-parse", "--git-path", "hooks").rstrip("\n"))
    previous = git(
        workspace,
        env,
        "config",
        "--local",
        "--null",
        "--get-all",
        "core.hooksPath",
        allowed=(0, 1),
    )
    with tempfile.TemporaryDirectory(prefix="workspace-files-", dir=state) as directory:
        directory = Path(directory)
        payload = directory / "inputs"
        payload.mkdir()
        stage_baseline(workspace, payload, entries, tracked)
        private = install_hook(workspace, directory, payload, workspace / hooks)
        git(
            workspace,
            env,
            "config",
            "--local",
            "--replace-all",
            "core.hooksPath",
            str(private),
        )
        try:
            with read_tree_shim(workspace, env, directory, payload):
                yield WorkspaceFiles(workspace, env, baseline, entries, tracked)
        finally:
            git(workspace, env, "config", "--local", "--unset-all", "core.hooksPath")
            for value in previous.split("\0")[:-1]:
                git(
                    workspace,
                    env,
                    "config",
                    "--local",
                    "--add",
                    "core.hooksPath",
                    value,
                )


def worktree_branches(workspace, env):
    assert workspace.is_absolute() and workspace.is_dir()
    records = git(workspace, env, "worktree", "list", "--porcelain", "-z")
    for record in records.split("\0\0"):
        fields = record.split("\0")
        for field in fields[1:]:
            if not field.startswith("branch refs/heads/"):
                continue
            assert fields[0].startswith("worktree ")
            path = Path(fields[0].removeprefix("worktree "))
            branch = field.removeprefix("branch refs/heads/")
            if path != workspace and path.is_dir() and not path.is_symlink():
                yield branch, path


def run_worktree(workspace, env, branch):
    assert branch and branch != "HEAD"
    return next(
        (path for ref, path in worktree_branches(workspace, env) if ref == branch), None
    )


def latest_run_branch(workspace, env, worktrees):
    assert worktrees.is_absolute() and worktrees != workspace
    choices = []
    for branch, path in worktree_branches(workspace, env):
        if not branch.startswith("archon/") or not path.resolve().is_relative_to(
            worktrees
        ):
            continue
        git_dir = Path(git(path, env, "rev-parse", "--absolute-git-dir").rstrip("\n"))
        marker = git_dir / MARKER
        if not marker.is_file():
            raise WorkspaceError(
                f"Incomplete Archon worktree before verification: {path}"
            )
        choices.append((marker.stat().st_mtime_ns, branch))
    return max(choices)[1] if choices else None


def conflict(path):
    return WorkspaceConflict(
        f"Archon run files conflict with edits in the original workspace: {path}"
    )


def check_ref_only_conflicts(base, original, committed, tracked):
    assert committed
    assert all(not path.is_absolute() for path in committed)
    touched_dirs = {parent for path in committed for parent in path.parents}
    for path in (base.keys() | original.keys()) - tracked:
        if base.get(path) == original.get(path):
            continue
        if (
            path in committed
            or path in touched_dirs
            or committed.intersection(path.parents)
        ):
            raise conflict(path)


def derived_leaf(path, *entries):
    assert not path.is_absolute()
    return bool(DERIVED_DIRS.intersection(path.parts[:-1])) and all(
        entry is None or entry.kind != "dir" for entry in entries
    )


def merge_plan(base, original, run, committed, dirty, tracked):
    desired = {}
    git_merges = set()
    derived = set()
    for path in base.keys() | original.keys() | run.keys():
        before, absolute, relative = base.get(path), original.get(path), run.get(path)
        if relative == absolute or absolute == before:
            update = relative
        elif relative == before and path not in committed:
            update = absolute
        elif derived_leaf(path, absolute, relative):
            derived.add(path)
            update = relative
        elif (
            path in committed
            and path not in dirty
            and path in tracked
            and before is not None
            and absolute is not None
            and relative is not None
            and before.kind == absolute.kind == relative.kind == "file"
        ):
            git_merges.add(path)
            update = absolute
        else:
            raise conflict(path)
        if update is not None:
            desired[path] = update
    for path in desired:
        if len(path.parts) > 1:
            parent = desired.get(path.parent)
            if parent is None or parent.kind != "dir":
                raise conflict(path)
    assert git_merges <= desired.keys() and git_merges.isdisjoint(derived)
    assert all(desired[path].kind == "file" for path in git_merges)
    return desired, git_merges, derived


def reset_derived(workspace, env, baseline, tracked, paths):
    """Return caches resolved to the run's copy to the baseline, so Git merges cleanly."""
    assert workspace.is_absolute() and baseline
    assert all(not path.is_absolute() and ".." not in path.parts for path in paths)
    for path in sorted(paths):
        target = workspace / path
        if path in tracked:
            git(workspace, env, "checkout", baseline, "--", f":(literal){path}")
        elif os.path.lexists(target):
            assert target.is_symlink() or not target.is_dir()
            target.unlink()


def apply_files(workspace, worktree, desired, git_merges, original, run, committed):
    assert workspace != worktree and workspace.is_dir() and worktree.is_dir()
    assert git_merges <= desired.keys()
    current = scan(workspace)
    planned = original.keys() | run.keys() | committed
    for path in sorted(current.keys() & planned, key=lambda path: -len(path.parts)):
        if path in git_merges:
            continue
        old, new = current[path], desired.get(path)
        if new is None or new.kind != old.kind:
            target = workspace / path
            if old.kind == "dir":
                target.rmdir()
            else:
                target.unlink()
    apply_entries(workspace, worktree, desired, current, git_merges, original, run)


def apply_entries(workspace, worktree, desired, current, git_merges, original, run):
    modes = []
    for path in sorted(desired, key=lambda path: len(path.parts)):
        entry, target = desired[path], workspace / path
        if path in git_merges or current.get(path) == entry:
            continue
        if entry.kind == "dir":
            target.mkdir(exist_ok=True)
            modes.append((target, entry.mode))
        else:
            assert entry == run.get(path) or entry == original.get(path)
            if entry != run.get(path):
                raise WorkspaceError(
                    f"Git displaced an original workspace edit: {path}"
                )
            with tempfile.TemporaryDirectory(
                prefix=".tb-file-", dir=target.parent
            ) as temp:
                staged = Path(temp) / "entry"
                copy_leaf(worktree / path, staged, entry)
                staged.replace(target)
    for target, mode in reversed(modes):
        assert target.is_dir() and not target.is_symlink()
        target.chmod(mode)


@dataclass
class WorkspaceFiles:
    workspace: Path
    env: dict
    baseline: str
    entries: dict
    tracked: set

    def checkpoint(self):
        assert self.tracked <= self.entries.keys()
        assert self.baseline
        return {
            "baseline": self.baseline,
            "entries": {
                str(path): [
                    entry.kind,
                    entry.mode,
                    entry.content.hex()
                    if isinstance(entry.content, bytes)
                    else entry.content,
                ]
                for path, entry in self.entries.items()
            },
            "tracked": sorted(str(path) for path in self.tracked),
        }

    def apply(self, branch, apply_commits):
        """Apply the selected branch's Git changes and its remaining filesystem changes."""
        assert branch and callable(apply_commits)
        assert self.workspace.is_absolute() and self.baseline
        worktree = run_worktree(self.workspace, self.env, branch)
        ref = git(
            self.workspace,
            self.env,
            "rev-parse",
            "--verify",
            "--quiet",
            f"refs/heads/{branch}",
            allowed=(0, 1),
        ).strip()
        committed = (
            git_paths(self.workspace, self.env, self.baseline, ref) if ref else set()
        )
        if worktree is None:
            if committed:
                check_ref_only_conflicts(
                    self.entries, scan(self.workspace), committed, self.tracked
                )
            apply_commits()
            return False
        git_dir = Path(
            git(worktree, self.env, "rev-parse", "--absolute-git-dir").rstrip("\n")
        )
        if not (git_dir / MARKER).is_file():
            raise WorkspaceError(
                f"Archon worktree was created without baseline filesystem inputs: {worktree}"
            )
        dirty = git_paths(worktree, self.env, ref) if ref else set()
        original, run = scan(self.workspace), scan(worktree)
        desired, git_merges, derived = merge_plan(
            self.entries, original, run, committed, dirty, self.tracked
        )
        reset_derived(self.workspace, self.env, self.baseline, self.tracked, derived)
        apply_commits()
        apply_files(
            self.workspace, worktree, desired, git_merges, original, run, committed
        )
        return True


def restore_workspace_files(workspace, env, data):
    baseline = data["baseline"]
    if not re.fullmatch(r"(?:[0-9a-f]{40}|[0-9a-f]{64})", baseline):
        raise WorkspaceError("Invalid workspace baseline commit")
    tracked = {Path(name) for name in data["tracked"]}
    entries = {}
    for name, (kind, mode, content) in data["entries"].items():
        path = Path(name)
        if (
            path.is_absolute()
            or not path.parts
            or ".." in path.parts
            or path.parts[0] == ".git"
        ):
            raise WorkspaceError("Invalid path in the baseline snapshot")
        if (
            type(mode) is not int
            or not 0 <= mode <= 0o7777
            or kind not in ("dir", "link", "file")
        ):
            raise WorkspaceError("Invalid entry in the baseline snapshot")
        entries[path] = Entry(
            kind, mode, bytes.fromhex(content) if kind == "file" else content
        )
    if not tracked <= entries.keys():
        raise WorkspaceError("Baseline snapshot omitted a tracked path")
    return WorkspaceFiles(workspace, env, baseline, entries, tracked)


if __name__ == "__main__":
    if len(sys.argv) == 2:
        hydrate(Path.cwd(), Path(sys.argv[1]))
    else:
        assert len(sys.argv) == 5 and sys.argv[1] == "read-tree"
        hydrate_after_read_tree(
            Path(sys.argv[4]).resolve(), Path(sys.argv[2]), Path(sys.argv[3])
        )
