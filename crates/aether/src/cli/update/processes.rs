//! Read candidate daemon arguments and environment from the local process table.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use anyhow::ensure;
use clap::{CommandFactory as _, FromArgMatches as _, parser::ValueSource};

use crate::args::{Args, Cmd};

pub(super) const MANAGED_BY: &str = "AETHER_MANAGED_BY";

pub(super) struct Process {
    pub pid: u32,
    pub socket: Option<PathBuf>,
    pub manager: Option<OsString>,
    pub environment_read: bool,
    pub launch: Option<Launch>,
}

pub(super) struct Launch {
    cwd: PathBuf,
    env: HashMap<OsString, OsString>,
    workspace: Option<PathBuf>,
    max_concurrent: Option<usize>,
    yolo: bool,
    allow_remote: bool,
}

impl Launch {
    pub fn command(&self, binary: &Path, socket: &Path) -> anyhow::Result<std::process::Command> {
        assert!(self.cwd.is_absolute() && socket.is_absolute());
        assert!(
            self.env
                .get(OsStr::new(MANAGED_BY))
                .is_none_or(|v| v.is_empty())
        );
        ensure!(
            self.cwd.is_dir(),
            "the daemon working directory {} is gone",
            self.cwd.display()
        );
        if let Some(workspace) = &self.workspace {
            ensure!(
                workspace.is_dir(),
                "the daemon workspace {} is gone",
                workspace.display()
            );
        }
        let mut command = super::super::daemon_command_at(
            binary,
            socket,
            self.workspace.as_deref(),
            self.yolo,
            self.max_concurrent,
            self.allow_remote,
        );
        command.env_clear().envs(&self.env).current_dir(&self.cwd);
        Ok(command)
    }
}

#[cfg(target_os = "linux")]
pub(super) fn scan() -> anyhow::Result<Vec<Process>> {
    use anyhow::Context as _;
    use std::fs;

    let this_pid = std::process::id();
    let proc = Path::new("/proc");
    anyhow::ensure!(
        proc.join(this_pid.to_string()).is_dir(),
        "the local process table is unavailable"
    );
    let mut found = Vec::new();
    for entry in fs::read_dir(proc).context("reading /proc")? {
        let entry = entry.context("reading a /proc entry")?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == this_pid {
            continue;
        }
        if let Some(process) = read_process(pid, &entry.path()) {
            found.push(process);
        }
    }
    Ok(found)
}

#[cfg(target_os = "linux")]
pub(super) fn find(pid: u32) -> Option<Process> {
    read_process(pid, &Path::new("/proc").join(pid.to_string()))
}

#[cfg(target_os = "linux")]
fn read_process(pid: u32, proc_dir: &Path) -> Option<Process> {
    use std::os::unix::ffi::OsStringExt as _;
    use std::os::unix::fs::MetadataExt as _;

    let metadata = std::fs::metadata(proc_dir).ok()?;
    if metadata.uid() != nix::unistd::geteuid().as_raw() {
        return None;
    }
    let read = |name| {
        let mut bytes = std::fs::read(proc_dir.join(name)).ok()?;
        if bytes.pop()? != 0 {
            return None;
        }
        Some(
            bytes
                .split(|&byte| byte == 0)
                .map(|part| OsString::from_vec(part.to_vec()))
                .collect::<Vec<_>>(),
        )
    };
    let args = read("cmdline")?;
    if !candidate_args(&args) {
        return None;
    }
    let environment = read("environ");
    let cwd = std::fs::read_link(proc_dir.join("cwd")).ok();
    from_args(
        pid,
        &args,
        cwd.as_deref(),
        environment.as_deref().unwrap_or_default(),
    )
}

#[cfg(target_os = "macos")]
pub(super) fn scan() -> anyhow::Result<Vec<Process>> {
    use sysinfo::{Pid, ProcessesToUpdate, System, UpdateKind};

    let mut system = System::new();
    let basic = macos_details()
        .with_cwd(UpdateKind::Never)
        .with_environ(UpdateKind::Never);
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, basic);
    anyhow::ensure!(
        system.process(Pid::from_u32(std::process::id())).is_some(),
        "the local process table is unavailable"
    );
    let uid = nix::unistd::geteuid().as_raw();
    let ids: Vec<_> = system
        .processes()
        .values()
        .filter(|process| is_candidate(process, uid))
        .map(sysinfo::Process::pid)
        .collect();
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&ids), true, macos_details());
    Ok(ids
        .into_iter()
        .filter_map(|pid| system.process(pid))
        .filter_map(|process| macos_process(process, uid))
        .collect())
}

#[cfg(target_os = "macos")]
pub(super) fn find(pid: u32) -> Option<Process> {
    use sysinfo::{Pid, ProcessesToUpdate, System};
    let mut system = System::new();
    let pid = Pid::from_u32(pid);
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, macos_details());
    macos_process(system.process(pid)?, nix::unistd::geteuid().as_raw())
}

#[cfg(target_os = "macos")]
fn macos_details() -> sysinfo::ProcessRefreshKind {
    use sysinfo::{ProcessRefreshKind, UpdateKind};
    ProcessRefreshKind::nothing()
        .without_tasks()
        .with_cmd(UpdateKind::Always)
        .with_user(UpdateKind::Always)
        .with_environ(UpdateKind::Always)
        .with_cwd(UpdateKind::Always)
}

#[cfg(target_os = "macos")]
fn macos_process(process: &sysinfo::Process, uid: u32) -> Option<Process> {
    if !is_candidate(process, uid) {
        return None;
    }
    from_args(
        process.pid().as_u32(),
        process.cmd(),
        process.cwd(),
        process.environ(),
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn scan() -> anyhow::Result<Vec<Process>> {
    anyhow::bail!("process discovery is unavailable on this platform")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn find(_pid: u32) -> Option<Process> {
    None
}

#[cfg(target_os = "macos")]
fn is_candidate(process: &sysinfo::Process, uid: u32) -> bool {
    process.effective_user_id().is_some_and(|id| **id == uid)
        && candidate_args(process.cmd())
        && process.pid().as_u32() != std::process::id()
}

fn candidate_args(args: &[OsString]) -> bool {
    args.iter().skip(1).any(|arg| arg == "daemon")
        && args.iter().skip(1).any(|arg| arg == "--foreground")
}

fn from_args(
    pid: u32,
    args: &[OsString],
    cwd: Option<&Path>,
    environ: &[OsString],
) -> Option<Process> {
    let matches = Args::command().try_get_matches_from(args).ok()?;
    let socket_on_cli = matches.value_source("socket") == Some(ValueSource::CommandLine);
    let args = Args::from_arg_matches(&matches).ok()?;
    let Some(Cmd::Daemon {
        action: None,
        foreground: true,
        workspace,
        max_concurrent,
        yolo,
        allow_remote,
        ..
    }) = args.command
    else {
        return None;
    };
    let env = read_env(environ);
    let socket = if socket_on_cli {
        args.socket
    } else {
        env.as_ref().and_then(socket_from_env)
    };
    let socket = socket.and_then(|path| absolute_path(cwd, &path));
    let manager = environ
        .iter()
        .filter_map(|entry| env_entry(entry))
        .find_map(|(key, value)| {
            (key == MANAGED_BY && !value.is_empty()).then(|| value.to_owned())
        });
    let environment_read = env.is_some();
    let launch = env
        .zip(cwd)
        .filter(|(_, cwd)| cwd.is_absolute() && manager.is_none())
        .map(|(env, cwd)| Launch {
            cwd: cwd.to_owned(),
            env,
            workspace: workspace.map(|path| cwd.join(path)),
            max_concurrent,
            yolo,
            allow_remote,
        });
    assert!(pid > 0);
    assert!(socket.as_ref().is_none_or(|path| path.is_absolute()));
    Some(Process {
        pid,
        socket,
        manager,
        environment_read,
        launch,
    })
}

fn absolute_path(cwd: Option<&Path>, path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() || path.file_name().is_none() {
        return None;
    }
    if path.is_absolute() {
        return Some(path.to_owned());
    }
    cwd.filter(|cwd| cwd.is_absolute())
        .map(|cwd| cwd.join(path))
}

fn read_env(entries: &[OsString]) -> Option<HashMap<OsString, OsString>> {
    if entries.is_empty() {
        return None;
    }
    let mut env = HashMap::with_capacity(entries.len());
    for entry in entries {
        let (key, value) = env_entry(entry)?;
        if env.insert(key.to_owned(), value.to_owned()).is_some() {
            return None;
        }
    }
    debug_assert_eq!(env.len(), entries.len());
    Some(env)
}

fn env_entry(entry: &OsStr) -> Option<(&OsStr, &OsStr)> {
    let bytes = entry.as_bytes();
    let split = bytes.iter().position(|&byte| byte == b'=')?;
    (split > 0).then(|| {
        (
            OsStr::from_bytes(&bytes[..split]),
            OsStr::from_bytes(&bytes[split + 1..]),
        )
    })
}

fn socket_from_env(env: &HashMap<OsString, OsString>) -> Option<PathBuf> {
    let get = |key| env.get(OsStr::new(key)).map(PathBuf::from);
    if let Some(socket) = get("AETHER_SOCKET") {
        return Some(socket);
    }
    if cfg!(target_os = "linux")
        && let Some(runtime) = get("XDG_RUNTIME_DIR").filter(|dir| dir.is_absolute())
    {
        return Some(runtime.join("aether/aetherd.sock"));
    }
    if let Some(data) = get("AETHER_DATA_DIR") {
        return Some(data.join("aetherd.sock"));
    }
    let home = || {
        get("HOME")
            .filter(|path| !path.as_os_str().is_empty())
            .or_else(|| {
                nix::unistd::User::from_uid(nix::unistd::geteuid())
                    .ok()
                    .flatten()
                    .map(|user| user.dir)
            })
    };
    let data = if cfg!(target_os = "macos") {
        home().map(|home| home.join("Library/Application Support"))
    } else {
        get("XDG_DATA_HOME")
            .filter(|path| path.is_absolute())
            .or_else(|| home().map(|home| home.join(".local/share")))
    };
    Some(
        data.unwrap_or_else(|| PathBuf::from("."))
            .join("aether/aetherd.sock"),
    )
}

#[cfg(test)]
#[path = "processes_tests.rs"]
mod tests;
