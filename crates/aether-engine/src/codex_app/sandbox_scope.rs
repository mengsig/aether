use std::path::{Path, PathBuf};

use crate::EngineError;

pub(super) fn uses_linux_writable_roots(network_access: bool, bypass_permissions: bool) -> bool {
    cfg!(target_os = "linux") && !(network_access && bypass_permissions)
}

pub(super) fn validate_workspace(cwd: &Path) -> Result<(), EngineError> {
    check_path("workspace", cwd)?;
    let metadata = cwd
        .metadata()
        .map_err(|error| invalid_path("workspace", cwd, error))?;
    if !metadata.is_dir() {
        return Err(invalid_path("workspace", cwd, "expected a directory"));
    }
    Ok(())
}

pub(super) fn writable_directories(allowed_paths: &[PathBuf]) -> Result<Vec<PathBuf>, EngineError> {
    let mut directories = Vec::new();
    for path in allowed_paths {
        check_path("allowed path", path)?;
        match path.metadata() {
            Ok(metadata) if metadata.is_dir() => directories.push(path.clone()),
            // Codex can already read these files. A writable root makes it mount
            // protected children such as `.git` under the file, which bwrap rejects.
            Ok(metadata) if metadata.is_file() => (),
            // A delegation can own paths it intends to create.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Ok(_) => {
                return Err(invalid_path(
                    "allowed path",
                    path,
                    "expected a file or directory",
                ));
            }
            Err(error) => return Err(invalid_path("allowed path", path, error)),
        }
    }
    debug_assert!(directories.len() <= allowed_paths.len());
    debug_assert!(directories.iter().all(|dir| dir.is_absolute()));
    Ok(directories)
}

fn check_path(kind: &str, path: &Path) -> Result<(), EngineError> {
    if !path.is_absolute() {
        return Err(invalid_path(kind, path, "expected an absolute path"));
    }
    if path.to_str().is_none() {
        return Err(invalid_path(kind, path, "path is not valid UTF-8"));
    }
    Ok(())
}

fn invalid_path(kind: &str, path: &Path, reason: impl std::fmt::Display) -> EngineError {
    EngineError::Unsupported(format!(
        "Codex cannot sandbox {kind} `{}`: {reason}",
        path.display()
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn files_and_future_paths_never_grant_writes_to_their_parent() {
        let fixture = tempfile::tempdir().unwrap();
        let file = fixture.path().join("only-this-file");
        std::fs::write(&file, "").unwrap();
        let link = fixture.path().join("link-to-file");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let directory = fixture.path().join("writable-directory");
        std::fs::create_dir(&directory).unwrap();

        let allowed = [
            file,
            fixture.path().join("future-path"),
            link,
            directory.clone(),
        ];
        assert_eq!(writable_directories(&allowed).unwrap(), [directory]);
    }
}
