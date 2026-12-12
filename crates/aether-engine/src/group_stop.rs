//! Ending an engine's process group and proving it ended, for an engine whose
//! next turn needs something a member holds: Codex's thread writer lock.
//!
//! The leader stays unreaped until its owner reaps it after [`stop`], so its
//! pid pins the group id through every signal sent here: none can reach a
//! recycled group.

use std::time::Duration;

use nix::sys::signal::Signal;
use tokio::process::Child;

/// How often a stop checks whether the group has exited.
const POLL: Duration = Duration::from_millis(5);

/// How long SIGKILL gets to end the group. A member still running past it is
/// stuck in the kernel, and no further signal can help.
const KILL_GRACE: Duration = Duration::from_secs(5);

/// The process group led by an engine's launched process.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Group {
    leader: u32,
    /// The group's lifeline watchdog: a member that outlives the stop by design.
    watchdog: Option<u32>,
}

impl Group {
    pub(crate) fn new(leader: u32, watchdog: Option<u32>) -> Self {
        assert!(
            (2..=i32::MAX as u32).contains(&leader),
            "not an engine child pid: {leader}"
        );
        assert_ne!(watchdog, Some(leader), "the watchdog never leads the group");
        Self { leader, watchdog }
    }
}

/// End `group`, led by the unreaped `child`: SIGTERM and up to `term_grace`
/// for a graceful exit, or none at all, then SIGKILL. True once no member but
/// the watchdog runs; false when that could not be shown within the grace.
pub(crate) async fn stop(group: Group, child: &mut Child, term_grace: Option<Duration>) -> bool {
    debug_assert_eq!(child.id(), Some(group.leader), "the child leads the group");
    if let Some(grace) = term_grace {
        crate::signal_group(group.leader, Signal::SIGTERM);
        if exited_after_term(group, grace).await {
            return true;
        }
        tracing::debug!(
            pid = group.leader,
            "engine group outlived SIGTERM; killing it"
        );
    }
    crate::signal_group(group.leader, Signal::SIGKILL);
    // Reaches a leader spawned outside its own group too; it is not reaped.
    if let Err(error) = child.start_kill() {
        tracing::debug!(pid = group.leader, %error, "engine leader already reaped");
    }
    finish_kill(group, child).await
}

/// Whether every member but the watchdog has exited within `grace`; an exited
/// member holds no files or locks, even unreaped.
#[cfg(target_os = "linux")]
async fn exited_within(group: Group, grace: Duration) -> bool {
    tokio::time::timeout(grace, async {
        while running(group) {
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .is_ok()
}

#[cfg(target_os = "linux")]
async fn exited_after_term(group: Group, grace: Duration) -> bool {
    exited_within(group, grace).await
}

#[cfg(target_os = "linux")]
async fn finish_kill(group: Group, _child: &mut Child) -> bool {
    exited_within(group, KILL_GRACE).await
}

/// Whether a member other than the watchdog still runs. A listing that fails
/// cannot show the group gone, so it counts as running.
#[cfg(target_os = "linux")]
fn running(group: Group) -> bool {
    let (pgid, watchdog) = (group.leader.to_string(), group.watchdog);
    let mut found = false;
    let listed = aether_spawn::visit_processes(std::path::Path::new("/proc"), |member| {
        found = found || (Some(member) != watchdog && running_member(member, &pgid));
        Ok(())
    });
    if let Err(error) = listed {
        tracing::warn!(pid = group.leader, %error, "could not list the engine group");
        return true;
    }
    found
}

#[cfg(target_os = "linux")]
fn running_member(member: u32, pgid: &str) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{member}/stat")) else {
        return false;
    };
    // The command name may hold spaces and parentheses; fields follow the last ')'.
    let Some(end) = stat.rfind(')') else {
        return false;
    };
    let mut fields = stat[end + 1..].split_whitespace();
    let (Some(state), Some(_parent), Some(group)) = (fields.next(), fields.next(), fields.next())
    else {
        return false;
    };
    group == pgid && state != "Z" && state != "X"
}

/// Without `/proc`, other members' exit shows only once the leader is
/// reaped, so a graceful stop waits on the leader alone and is never proven:
/// SIGKILL then ends whatever else is left.
#[cfg(not(target_os = "linux"))]
async fn exited_after_term(group: Group, grace: Duration) -> bool {
    let waited = tokio::time::timeout(grace, async {
        while !leader_exited(group.leader) {
            tokio::time::sleep(POLL).await;
        }
    });
    if waited.await.is_err() {
        tracing::debug!(pid = group.leader, "engine leader outlived SIGTERM");
    }
    false
}

/// Reap the leader - after the last group signal, so none reaches a
/// recycled group - then wait for the group to empty.
#[cfg(not(target_os = "linux"))]
async fn finish_kill(group: Group, child: &mut Child) -> bool {
    use nix::{errno::Errno, sys::signal::killpg, unistd::Pid};
    // A member left running by design would keep the group from ever emptying.
    assert!(group.watchdog.is_none(), "only Linux runs a group watchdog");
    tokio::time::timeout(KILL_GRACE, async {
        if let Err(error) = child.wait().await {
            tracing::warn!(pid = group.leader, %error, "could not reap the engine leader");
        }
        while !matches!(
            killpg(Pid::from_raw(group.leader as i32), None),
            Err(Errno::ESRCH)
        ) {
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .is_ok()
}

/// Whether the leader has exited, without reaping it.
#[cfg(not(target_os = "linux"))]
fn leader_exited(pid: u32) -> bool {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    let Some(pid) = Pid::from_raw(pid as i32) else {
        return true;
    };
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    match waitid(WaitId::Pid(pid), options) {
        Ok(status) => status.is_some(),
        // ECHILD: already reaped, so certainly exited.
        Err(_) => true,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #![allow(clippy::expect_used)]
    use super::*;

    fn spawn_in(group: Option<u32>) -> Child {
        let mut command = tokio::process::Command::new("sleep");
        command
            .arg("30")
            .kill_on_drop(true)
            .process_group(group.unwrap_or(0) as i32);
        command.spawn().expect("spawn sleep")
    }

    /// The daemon's own children - a member it spawned, or one it adopted as
    /// a subreaper - still count; only the named watchdog does not.
    #[tokio::test]
    async fn a_running_member_counts_unless_it_is_the_watchdog() {
        let mut leader = spawn_in(None);
        let pid = leader.id().expect("leader pid");
        let mut member = spawn_in(Some(pid));
        let member_pid = member.id().expect("member pid");
        assert!(
            running(Group::new(pid, None)),
            "a sibling of ours still runs"
        );
        leader.start_kill().expect("kill the leader");
        let _ = leader.wait().await;
        assert!(
            running(Group::new(pid, None)),
            "the leader's exit does not end the group"
        );
        assert!(
            !running(Group::new(pid, Some(member_pid))),
            "the watchdog alone does not keep the group running"
        );
        member.start_kill().expect("kill the member");
        let _ = member.wait().await;
        assert!(!running(Group::new(pid, None)));
    }

    #[tokio::test]
    async fn a_stop_proves_the_group_gone_before_the_leader_is_reaped() {
        let mut leader = spawn_in(None);
        let pid = leader.id().expect("leader pid");
        let mut member = spawn_in(Some(pid));
        assert!(
            stop(
                Group::new(pid, None),
                &mut leader,
                Some(Duration::from_secs(2))
            )
            .await
        );
        assert!(!running(Group::new(pid, None)));
        let leader_state = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("unreaped");
        assert!(
            leader_state.contains(") Z "),
            "the leader stays a zombie: {leader_state}"
        );
        let _ = member.wait().await;
        let _ = leader.wait().await;
    }
}
