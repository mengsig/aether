use std::fs::{File, OpenOptions};
use std::io::{self, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::Mode;

use crate::{EngineError, EngineTurn};

const MAX_FILE_BYTES: usize = 16 * 1024;
const TRUNCATED: &str = "[Instructions truncated]";

#[derive(Clone, Copy)]
pub(crate) enum Profile {
    Claude,
    Codex,
}

pub(crate) async fn append_codex(turn: &mut EngineTurn) -> Result<(), EngineError> {
    // Codex can still load global guidance natively with its project document budget set to zero.
    let files = read(turn, Profile::Codex, &turn.build_env).await?;
    turn.prompt.push_str(&files);
    Ok(())
}

pub(crate) async fn read(
    turn: &EngineTurn,
    profile: Profile,
    build_env: &[(String, PathBuf)],
) -> Result<String, EngineError> {
    let (override_name, home_subdir, filename) = match profile {
        Profile::Claude => ("CLAUDE_CONFIG_DIR", ".claude", "CLAUDE.md"),
        Profile::Codex => (crate::detect::CODEX_STATE_ENV, ".codex", "AGENTS.md"),
    };
    let config = child_env(turn, build_env, override_name);
    let home = child_env(turn, build_env, "HOME");
    let cwd = turn.cwd.clone();
    tokio::task::spawn_blocking(move || {
        let mut blocks = String::new();
        if let Some(dir) = config.or_else(|| {
            home.or_else(account_home)
                .map(|home| home.join(home_subdir))
        }) {
            let path = cwd.join(dir).join(filename);
            let file = open_user_file(&path);
            append_file(&mut blocks, "User", filename, &path, file)?;
        }
        append_repository(&mut blocks, &cwd, profile)?;
        Ok(blocks)
    })
    .await
    .map_err(|error| instruction_error(turn.cwd.clone(), io::Error::other(error)))?
}

fn child_env(turn: &EngineTurn, build_env: &[(String, PathBuf)], name: &str) -> Option<PathBuf> {
    if let Some((_, path)) = build_env.iter().rev().find(|(key, _)| key == name) {
        debug_assert!(
            path.is_absolute(),
            "build environment paths must be absolute"
        );
        return Some(path.clone());
    }
    if turn.hidden_env.iter().any(|key| key == name) {
        return None;
    }
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn account_home() -> Option<PathBuf> {
    let uid = nix::unistd::getuid();
    match nix::unistd::User::from_uid(uid) {
        Ok(user) => user.map(|user| user.dir),
        Err(error) => {
            tracing::warn!(%uid, %error, "could not resolve the native engine user's home");
            None
        }
    }
}

fn append_repository(blocks: &mut String, cwd: &Path, profile: Profile) -> Result<(), EngineError> {
    crate::ensure_workspace(cwd)?;
    let root_path = cwd
        .canonicalize()
        .map_err(|error| instruction_error(cwd.to_path_buf(), error))?;
    let root = open(&root_path, directory_flags(), Mode::empty())
        .map(File::from)
        .map_err(|error| instruction_error(cwd.to_path_buf(), error.into()))?;
    let files: &[&str] = match profile {
        // Native Claude loads all three at the workspace root in this order.
        Profile::Claude => &["CLAUDE.md", ".claude/CLAUDE.md", "CLAUDE.local.md"],
        Profile::Codex => &["AGENTS.md"],
    };
    for name in files {
        let path = root_path.join(name);
        let file = open_repository_file(&root, &root_path, &path);
        append_file(blocks, "Repository", name, &path, file)?;
    }
    Ok(())
}

fn directory_flags() -> OFlag {
    #[cfg(target_os = "linux")]
    let access = OFlag::O_PATH;
    #[cfg(target_os = "macos")]
    let access = OFlag::O_SEARCH;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let access = OFlag::O_RDONLY;
    access | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW
}

fn open_repository_file(root: &File, root_path: &Path, path: &Path) -> io::Result<File> {
    debug_assert!(path.starts_with(root_path));
    let target = keep_existing_file_error(path, path.canonicalize())?;
    let relative = target.strip_prefix(root_path).map_err(|_| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "instruction file points outside the workspace",
        )
    })?;
    debug_assert!(relative.is_relative());
    let Some(name) = relative.file_name() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    };
    // Pin path components so a concurrent link replacement cannot redirect the read.
    let mut parent = root.try_clone()?;
    if let Some(dirs) = relative.parent() {
        for dir in dirs.components() {
            parent = openat(&parent, dir.as_os_str(), directory_flags(), Mode::empty())?.into();
        }
    }
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOFOLLOW;
    openat(&parent, name, flags, Mode::empty())
        .map(File::from)
        .map_err(io::Error::from)
}

fn append_file(
    blocks: &mut String,
    source: &str,
    name: &str,
    path: &Path,
    file: io::Result<File>,
) -> Result<(), EngineError> {
    let file = match file {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(instruction_error(path.to_path_buf(), error)),
    };
    let mut bytes =
        read_bounded(file).map_err(|error| instruction_error(path.to_path_buf(), error))?;
    debug_assert!(bytes.len() <= MAX_FILE_BYTES + 1);
    let truncated = bytes.len() > MAX_FILE_BYTES;
    bytes.truncate(MAX_FILE_BYTES);
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error) if truncated && error.error_len().is_none() => {
            std::str::from_utf8(&bytes[..error.valid_up_to()])
                .map_err(|error| instruction_error(path.to_path_buf(), io::Error::other(error)))?
        }
        Err(error) => {
            return Err(instruction_error(
                path.to_path_buf(),
                io::Error::other(error),
            ));
        }
    };
    debug_assert!(text.len() <= MAX_FILE_BYTES);
    if truncated || !text.trim().is_empty() {
        blocks.push_str(&format!("\n\n## {source} instructions ({name})\n\n{text}"));
        if truncated {
            blocks.push_str("\n\n");
            blocks.push_str(TRUNCATED);
        }
    }
    Ok(())
}

fn read_bounded(file: File) -> io::Result<Vec<u8>> {
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn open_user_file(path: &Path) -> io::Result<File> {
    keep_existing_file_error(
        path,
        OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(path),
    )
}

fn keep_existing_file_error<T>(path: &Path, result: io::Result<T>) -> io::Result<T> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => match path.symlink_metadata() {
            // A dangling link is an existing, unreadable file.
            Ok(_) => Err(io::Error::other(error)),
            Err(stat_error) => Err(stat_error),
        },
        result => result,
    }
}

fn instruction_error(path: PathBuf, source: io::Error) -> EngineError {
    EngineError::Instructions { path, source }
}

#[cfg(test)]
mod tests;
