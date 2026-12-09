//! The Git directories a sandboxed turn needs to write to commit.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Longer than `git rev-parse` takes on any healthy disk.
const GIT_QUERY_TIMEOUT: Duration = Duration::from_secs(10);

/// `git rev-parse`'s query for the shared Git directory.
const COMMON_DIR: [&str; 2] = ["--path-format=absolute", "--git-common-dir"];

/// The repository's shared Git directory when it lies outside `cwd`, as for a
/// linked worktree: a commit there writes the worktree's index and HEAD under
/// it, and its objects and refs. `None` when `cwd` is in no repository, or
/// the directory is inside `cwd` and so already writable.
pub(crate) async fn outside_common_dir(cwd: &Path) -> Option<PathBuf> {
    let common = query_dir(cwd, &COMMON_DIR).await?;
    let workspace = resolved(cwd).await?;
    debug_assert!(common.is_absolute() && workspace.is_absolute());
    (!common.starts_with(&workspace)).then_some(common)
}

/// Every Git directory a commit in `cwd` writes, resolved and each named once:
/// the worktree's own (index, HEAD) and the shared one (objects, refs), even
/// inside `cwd`. Empty when `cwd` is in no repository; never a directory that
/// holds `cwd` itself.
pub(crate) async fn commit_dirs(cwd: &Path) -> Vec<PathBuf> {
    let Some(git_dir) = query_dir(cwd, &["--absolute-git-dir"]).await else {
        return Vec::new();
    };
    let (Some(common), Some(workspace)) = (query_dir(cwd, &COMMON_DIR).await, resolved(cwd).await)
    else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = Vec::with_capacity(2);
    for dir in [git_dir, common] {
        // A bare repository or a Git directory above the workspace would grant
        // a working tree, not only Git metadata.
        if workspace.starts_with(&dir) {
            tracing::warn!(dir = %dir.display(), cwd = %cwd.display(), "a Git directory holds the workspace; it stays unwritable");
        } else if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    debug_assert!(
        dirs.iter()
            .all(|dir| dir.is_absolute() && !workspace.starts_with(dir))
    );
    dirs
}

/// The one directory `git rev-parse <args>` names in `cwd`, resolved.
async fn query_dir(cwd: &Path, args: &[&str]) -> Option<PathBuf> {
    resolved(&named_path(rev_parse(cwd, args).await?)?).await
}

/// `git rev-parse <args>`'s output in `cwd`, or `None`, with a warning
/// unless `cwd` is simply in no repository.
async fn rev_parse(cwd: &Path, args: &[&str]) -> Option<Vec<u8>> {
    debug_assert!(!args.is_empty(), "rev-parse needs a query");
    let query = tokio::process::Command::new("git")
        .arg("rev-parse")
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(GIT_QUERY_TIMEOUT, query).await {
        Ok(Ok(output)) if output.status.success() => Some(output.stdout),
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // Not a repository: there is nothing to commit to.
            if !stderr.contains("not a git repository") {
                tracing::warn!(cwd = %cwd.display(), stderr = %stderr.trim(), "git did not name the workspace's Git directory; a sandboxed commit may fail");
            }
            None
        }
        Ok(Err(error)) => {
            tracing::warn!(cwd = %cwd.display(), %error, "cannot ask git for the workspace's Git directory; a sandboxed commit may fail");
            None
        }
        Err(_) => {
            tracing::warn!(cwd = %cwd.display(), "git did not name the workspace's Git directory in time; a sandboxed commit may fail");
            None
        }
    }
}

/// The path git printed, exactly: only its closing `\n` is dropped, so a name
/// ending in a space or a `\r`, or holding a `\n`, names that directory.
fn named_path(stdout: Vec<u8>) -> Option<PathBuf> {
    let Ok(text) = String::from_utf8(stdout) else {
        tracing::warn!(
            "git named the workspace's Git directory in bytes that are not UTF-8; a sandboxed commit may fail"
        );
        return None;
    };
    let path = text.strip_suffix('\n')?;
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// `path` with its links resolved, as the sandbox will mount it.
async fn resolved(path: &Path) -> Option<PathBuf> {
    match tokio::fs::canonicalize(path).await {
        Ok(path) => Some(path),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "cannot resolve a path for the sandbox's writable Git directory");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?}");
    }

    #[tokio::test]
    async fn only_a_linked_worktree_names_a_git_directory_outside_it() {
        let root = tempfile::tempdir().expect("tempdir");
        let main = root.path().join("main");
        std::fs::create_dir(&main).expect("main");
        git(&main, &["init", "-q"]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let linked = root.path().join("linked");
        git(
            &main,
            &["worktree", "add", "-q", linked.to_str().expect("utf-8")],
        );

        let common = outside_common_dir(&linked).await;
        assert_eq!(
            common,
            Some(std::fs::canonicalize(main.join(".git")).expect("canonical"))
        );
        assert_eq!(
            outside_common_dir(&main).await,
            None,
            "a plain checkout's Git directory is inside it"
        );
        let plain = root.path().join("plain");
        std::fs::create_dir(&plain).expect("plain");
        assert_eq!(outside_common_dir(&plain).await, None, "no repository");
    }

    #[tokio::test]
    async fn a_commit_writes_the_worktree_and_the_shared_git_directories() {
        let root = tempfile::tempdir().expect("tempdir");
        let main = root.path().join("main");
        std::fs::create_dir(&main).expect("main");
        git(&main, &["init", "-q"]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let linked = root.path().join("linked");
        git(
            &main,
            &["worktree", "add", "-q", linked.to_str().expect("utf-8")],
        );
        let common = std::fs::canonicalize(main.join(".git")).expect("canonical");

        assert_eq!(
            commit_dirs(&linked).await,
            [common.join("worktrees/linked"), common.clone()],
            "a linked worktree's own Git directory and the shared one"
        );
        assert_eq!(
            commit_dirs(&main).await,
            [common],
            "a plain checkout's one Git directory, though inside it"
        );
        let plain = root.path().join("plain");
        std::fs::create_dir(&plain).expect("plain");
        assert!(commit_dirs(&plain).await.is_empty(), "no repository");
    }

    #[tokio::test]
    async fn a_git_directory_holding_the_workspace_is_never_granted() {
        let root = tempfile::tempdir().expect("tempdir");
        let bare = root.path().join("bare.git");
        std::fs::create_dir(&bare).expect("bare");
        git(&bare, &["init", "-q", "--bare"]);
        let inside = bare.join("hooks");
        assert!(inside.is_dir(), "git init creates hooks");

        assert!(commit_dirs(&bare).await.is_empty());
        assert!(commit_dirs(&inside).await.is_empty());
    }

    /// A checkout `name` under `root` with one commit, and its linked worktree
    /// `<name>-linked`.
    fn checkout(root: &Path, name: &str) -> (PathBuf, PathBuf) {
        let main = root.join(name);
        std::fs::create_dir(&main).expect("main");
        git(&main, &["init", "-q"]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let linked = root.join(format!("{name}-linked"));
        git(
            &main,
            &["worktree", "add", "-q", linked.to_str().expect("utf-8")],
        );
        (main, linked)
    }

    #[tokio::test]
    async fn a_line_feed_in_the_checkout_name_keeps_both_grants() {
        let root = tempfile::tempdir().expect("tempdir");
        let parent = root.path().join("valid\ncheckouts");
        std::fs::create_dir(&parent).expect("parent");
        let (main, linked) = checkout(&parent, "main");
        let common = std::fs::canonicalize(main.join(".git")).expect("canonical");
        let own = common.join("worktrees/main-linked");

        assert_eq!(commit_dirs(&main).await, std::slice::from_ref(&common));
        assert_eq!(commit_dirs(&linked).await, [own, common.clone()]);
        assert_eq!(outside_common_dir(&linked).await, Some(common));
    }

    /// The reviewer's case: a Git directory whose name ends in a space, with
    /// a decoy beside it that a trimmed name would grant instead.
    #[tokio::test]
    async fn a_git_directory_named_with_a_trailing_space_is_granted_exactly() {
        let root = tempfile::tempdir().expect("tempdir");
        let main = root.path().join("main");
        let spaced = root.path().join("gitdir ");
        std::fs::create_dir(&main).expect("main");
        std::fs::create_dir(root.path().join("gitdir")).expect("decoy");
        let separate = format!("--separate-git-dir={}", spaced.display());
        git(&main, &["init", "-q", &separate]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let linked = root.path().join("linked");
        git(
            &main,
            &["worktree", "add", "-q", linked.to_str().expect("utf-8")],
        );

        let common = outside_common_dir(&linked).await;
        assert_eq!(
            common,
            Some(std::fs::canonicalize(&spaced).expect("canonical")),
            "the spaced directory itself, never its trimmed neighbour"
        );
    }

    #[test]
    fn only_a_whole_utf8_line_names_a_path() {
        assert_eq!(
            named_path(b"/a/b \n".to_vec()),
            Some(PathBuf::from("/a/b "))
        );
        assert_eq!(
            named_path(b"/a/b\r\n".to_vec()),
            Some(PathBuf::from("/a/b\r")),
            "a carriage return is part of the name"
        );
        assert_eq!(named_path(b"/a/\xff\n".to_vec()), None, "not UTF-8");
        assert_eq!(named_path(b"/a/b".to_vec()), None, "cut short");
        assert_eq!(named_path(b"\n".to_vec()), None, "empty");
        assert_eq!(
            named_path(b"/a\nb/.git\n".to_vec()),
            Some(PathBuf::from("/a\nb/.git")),
            "a line feed inside the name is part of it"
        );
    }
}
