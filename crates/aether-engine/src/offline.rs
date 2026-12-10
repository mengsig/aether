//! Host programs the Linux network-denied sandboxes need. Claude's native
//! sandbox and Codex's loopback sandbox share them.

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

pub(crate) fn executable_on_path(program: &str, path: Option<&OsStr>) -> bool {
    find_executable(program, path).is_some()
}

fn find_executable(program: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    assert!(!program.is_empty());
    assert!(!program.contains('/'), "expected a program name: {program}");
    std::env::split_paths(path?).find_map(|directory| {
        let candidate = std::path::absolute(directory.join(program)).ok()?;
        let metadata = candidate.metadata().ok()?;
        (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0).then_some(candidate)
    })
}

#[derive(Debug)]
pub(crate) struct SandboxHelpers {
    pub(crate) bwrap: PathBuf,
    pub(crate) socat: PathBuf,
}

impl SandboxHelpers {
    pub(crate) fn resolve(engine: &str, path: Option<&OsStr>) -> Result<Self, String> {
        let missing = match (
            find_executable("bwrap", path),
            find_executable("socat", path),
        ) {
            (Some(bwrap), Some(socat)) => {
                debug_assert!(bwrap.is_absolute());
                debug_assert!(socat.is_absolute());
                return Ok(Self { bwrap, socat });
            }
            (None, Some(_)) => "bwrap",
            (Some(_), None) => "socat",
            (None, None) => "bwrap, socat",
        };
        let searched = path.map_or_else(|| "<unset>".into(), |path| format!("{path:?}"));
        Err(format!(
            "Network-denied {engine} turns require offline sandbox dependencies on PATH; missing: {missing}. Searched daemon PATH: {searched}. Install the missing dependencies if you have host authority; otherwise delegate without network=false when offline execution is not required by the task. If offline execution is required and you cannot install them, call fail_task with this reason rather than waiting."
        ))
    }
}
