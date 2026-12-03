#![allow(clippy::unwrap_used)]

use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::AsyncWriteExt as _;

use aether_core::agent::ProcessOwner;
use aether_core::id::AgentId;

use super::linux::{
    carries, cgroup_members, command_line, is_live, kept, swept_tags, tagged, tagged_owners,
};
use super::{live_processes, owners_with_processes, reap_agent, reap_agents};

const UID: u32 = 4242;

/// One fake `/proc/<pid>` with a `stat` in `state` and the given environment.
fn fake_process(root: &Path, pid: u32, state: &str, environment: &[&str]) {
    let dir = root.join(pid.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("stat"),
        format!("{pid} (a (b) c) {state} 1 {pid} 0\n"),
    )
    .unwrap();
    std::fs::write(dir.join("environ"), environment.join("\0")).unwrap();
}

fn own_uid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

/// A new agent's first run.
fn first_run() -> ProcessOwner {
    ProcessOwner::first(AgentId::new())
}

fn agent_tag(agent: AgentId) -> String {
    format!("AETHER_ENGINE_AGENT={agent}")
}

fn generation_tag(generation: u32) -> String {
    format!("AETHER_ENGINE_GENERATION={generation}")
}

#[test]
fn selects_live_processes_carrying_the_exact_tag() {
    let root = tempfile::tempdir().unwrap();
    let owner = first_run();
    let tag = agent_tag(owner.agent);
    let tag = tag.as_str();
    fake_process(root.path(), 10, "S", &["HOME=/home/user", tag]);
    fake_process(root.path(), 11, "R", &[tag]);
    fake_process(root.path(), 12, "S", &[&format!("{tag}B")]);
    fake_process(root.path(), 13, "Z", &[tag]);
    fake_process(root.path(), 14, "S", &[&format!("X={tag}")]);
    fake_process(root.path(), 15, "S", &[tag]);
    fake_process(root.path(), 1, "S", &[tag]);
    std::fs::create_dir(root.path().join("self")).unwrap();
    std::fs::write(root.path().join("uptime"), "1 1").unwrap();

    assert_eq!(tagged(root.path(), &[owner], 15, own_uid()), vec![10, 11]);
}

#[test]
fn selects_the_processes_of_every_swept_agent_and_no_other() {
    let root = tempfile::tempdir().unwrap();
    let (a, b, c) = (first_run(), first_run(), first_run());
    fake_process(root.path(), 10, "S", &[&agent_tag(a.agent)]);
    fake_process(root.path(), 11, "S", &[&agent_tag(b.agent)]);
    fake_process(root.path(), 12, "S", &[&agent_tag(c.agent)]);
    fake_process(root.path(), 13, "S", &["HOME=/home/user"]);
    let swept = swept_tags(&[a, b], None);
    assert_eq!(tagged(root.path(), &swept, 0, own_uid()), vec![10, 11]);
}

/// Two runs of one agent with live processes at once: a sweep of one run
/// selects its own, and never the other run's.
#[test]
fn selects_one_run_of_an_agent_and_never_another_run() {
    let root = tempfile::tempdir().unwrap();
    let first = first_run();
    let revived = ProcessOwner::new(first.agent, 1);
    let tag = agent_tag(first.agent);
    fake_process(root.path(), 10, "S", &[&tag]);
    fake_process(root.path(), 11, "S", &[&tag, &generation_tag(1)]);
    fake_process(root.path(), 12, "S", &[&generation_tag(1), &tag]);
    fake_process(root.path(), 13, "S", &[&tag, &generation_tag(2)]);
    fake_process(
        root.path(),
        14,
        "S",
        &[&tag, "AETHER_ENGINE_GENERATION=one"],
    );
    fake_process(root.path(), 15, "S", &[&generation_tag(1)]);

    assert_eq!(tagged(root.path(), &[first], 0, own_uid()), vec![10]);
    assert_eq!(tagged(root.path(), &[revived], 0, own_uid()), vec![11, 12]);
    let both = swept_tags(&[revived, first], None);
    assert_eq!(tagged(root.path(), &both, 0, own_uid()), vec![10, 11, 12]);
    assert!(!carries(root.path(), 14, &both, own_uid()));
    assert_eq!(
        tagged_owners(root.path(), 0, own_uid()),
        vec![first, revived, ProcessOwner::new(first.agent, 2)]
    );
}

/// A daemon started from an agent's shell carries that agent's tag, and so
/// do its children: no run of that agent is swept by tag.
#[test]
fn spares_every_run_of_the_agent_the_daemon_runs_under() {
    let (own, other) = (first_run(), first_run());
    let revived = ProcessOwner::new(own.agent, 1);
    assert_eq!(
        swept_tags(&[own, revived, other], Some(own.agent)),
        vec![other]
    );
    assert_eq!(swept_tags(&[other, other], None), vec![other]);
}

#[test]
fn names_the_agents_live_processes_are_tagged_with() {
    let root = tempfile::tempdir().unwrap();
    let a = first_run();
    let b = first_run();
    let tag_a = agent_tag(a.agent);
    let tag_b = agent_tag(b.agent);
    fake_process(root.path(), 10, "S", &["HOME=/home/user", &tag_a]);
    fake_process(root.path(), 11, "S", &[&tag_a]);
    fake_process(root.path(), 12, "Z", &[&tag_b]);
    fake_process(root.path(), 13, "S", &["AETHER_ENGINE_AGENT=not-an-id"]);
    fake_process(root.path(), 14, "S", &[&tag_b]);
    assert_eq!(tagged_owners(root.path(), 14, own_uid()), vec![a]);
    let mut both = vec![a, b];
    both.sort_unstable();
    fake_process(root.path(), 15, "S", &[&tag_b]);
    assert_eq!(tagged_owners(root.path(), 14, own_uid()), both);
    assert!(tagged_owners(root.path(), 0, UID).is_empty());
}

#[test]
fn never_selects_another_users_process() {
    let root = tempfile::tempdir().unwrap();
    let owner = first_run();
    fake_process(root.path(), 10, "S", &[&agent_tag(owner.agent)]);
    assert!(carries(root.path(), 10, &[owner], own_uid()));
    assert!(!carries(root.path(), 10, &[owner], UID));
    assert!(tagged(root.path(), &[owner], 0, UID).is_empty());
}

#[test]
fn only_the_exact_keep_entry_keeps_a_process() {
    let root = tempfile::tempdir().unwrap();
    fake_process(root.path(), 10, "S", &["AETHER_KEEP_PROCESS=1"]);
    fake_process(root.path(), 11, "S", &["AETHER_KEEP_PROCESS=0"]);
    fake_process(root.path(), 12, "S", &["X=AETHER_KEEP_PROCESS=1"]);
    assert!(kept(root.path(), 10, own_uid()));
    assert!(!kept(root.path(), 11, own_uid()));
    assert!(!kept(root.path(), 12, own_uid()));
    assert!(
        !kept(root.path(), 13, own_uid()),
        "a gone process is not kept"
    );
    fake_process(root.path(), 14, "S", &[]);
    std::fs::remove_file(root.path().join("14/environ")).unwrap();
    assert!(
        kept(root.path(), 14, own_uid()),
        "an unreadable environment may hold the entry"
    );
}

#[test]
fn names_a_process_by_its_command_line_or_its_name() {
    let root = tempfile::tempdir().unwrap();
    fake_process(root.path(), 10, "S", &[]);
    std::fs::write(root.path().join("10/cmdline"), b"node\0server.js\0").unwrap();
    fake_process(root.path(), 11, "S", &[]);
    std::fs::write(root.path().join("11/cmdline"), b"").unwrap();
    std::fs::write(root.path().join("11/comm"), "chrome\n").unwrap();
    assert_eq!(
        command_line(root.path(), 10).as_deref(),
        Some("node server.js")
    );
    assert_eq!(command_line(root.path(), 11).as_deref(), Some("[chrome]"));
    assert_eq!(command_line(root.path(), 12), None);
}

#[test]
fn a_process_without_a_readable_stat_or_environment_is_not_selected() {
    let root = tempfile::tempdir().unwrap();
    let owner = first_run();
    let tag = agent_tag(owner.agent);
    let tag = tag.as_str();
    fake_process(root.path(), 10, "S", &[tag]);
    std::fs::remove_file(root.path().join("10/stat")).unwrap();
    fake_process(root.path(), 11, "S", &[tag]);
    std::fs::remove_file(root.path().join("11/environ")).unwrap();
    assert!(!is_live(root.path(), 10));
    assert!(tagged(root.path(), &[owner], 0, own_uid()).is_empty());
}

#[test]
fn cgroup_members_are_the_live_listed_pids() {
    let root = tempfile::tempdir().unwrap();
    fake_process(root.path(), 20, "S", &[]);
    fake_process(root.path(), 21, "Z", &[]);
    fake_process(root.path(), 22, "S", &[]);
    let procs = root.path().join("cgroup.procs");
    std::fs::write(&procs, "20\n21\n22\n23\n").unwrap();

    assert_eq!(cgroup_members(root.path(), &procs, 22), vec![20]);
    let nested = root.path().join("cgroup").join("helper");
    std::fs::create_dir_all(&nested).unwrap();
    fake_process(root.path(), 24, "S", &[]);
    std::fs::write(nested.join("cgroup.procs"), "24\n").unwrap();
    let mut members = cgroup_members(root.path(), &procs, 22);
    members.sort_unstable();
    assert_eq!(
        members,
        vec![20, 24],
        "a nested cgroup's members are the scope's"
    );
    let gone = root.path().join("gone/cgroup.procs");
    assert!(cgroup_members(root.path(), &gone, 0).is_empty());
}

/// Start `script` as an engine of `agent`'s run is - spawned, then moved into
/// its scope before it forks - and return the pid it prints.
async fn start_detached(agent: ProcessOwner, script: &str) -> u32 {
    let mut command = crate::scope::command("sh", Some(agent));
    command
        .args(["-c", &format!("read go; {script}")])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    command.as_std_mut().process_group(0);
    let mut child = command.spawn().unwrap();
    crate::scope::adopt(child.id(), crate::scope::Adoption::begin(Some(agent))).await;
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"go\n").await.unwrap();
    drop(stdin);
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

async fn wait_gone(pid: u32) -> bool {
    for _ in 0..100 {
        if !is_live(Path::new("/proc"), pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

fn still_tagged(owner: ProcessOwner) -> Vec<u32> {
    tagged(Path::new("/proc"), &[owner], std::process::id(), own_uid())
}

fn scopes_available() -> bool {
    std::process::Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect", "--", "true"])
        .status()
        .is_ok_and(|status| status.success())
}

#[tokio::test]
async fn reaps_a_detached_descendant_once_its_agent_ends() {
    let agent = first_run();
    let pid = start_detached(
        agent,
        "setsid sleep 37 </dev/null >/dev/null 2>&1 & echo $!",
    )
    .await;
    assert!(is_live(Path::new("/proc"), pid), "the detached child runs");

    let report = reap_agent(agent, Duration::from_secs(5), || true).await;

    assert!(report.terminated.contains(&pid), "{report:?}");
    assert!(
        report.killed.is_empty(),
        "sleep honours SIGTERM: {report:?}"
    );
    assert!(wait_gone(pid).await, "the detached child is gone");
}

#[tokio::test]
async fn kills_a_process_that_outlives_the_grace() {
    let agent = first_run();
    // An ignored signal stays ignored across exec.
    let pid = start_detached(
        agent,
        "setsid sh -c 'trap \"\" TERM; exec sleep 38' </dev/null >/dev/null 2>&1 & echo $!",
    )
    .await;
    // Let the trap take effect before the reap.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let report = reap_agent(agent, Duration::from_millis(300), || true).await;

    assert!(report.killed.contains(&pid), "{report:?}");
    assert!(report.survived.is_empty(), "{report:?}");
    assert!(wait_gone(pid).await, "the stubborn child is killed");
}

#[tokio::test]
async fn a_zero_grace_still_sends_sigterm_first() {
    let agent = first_run();
    let pid = start_detached(
        agent,
        "setsid sh -c 'trap \"\" TERM; exec sleep 45' </dev/null >/dev/null 2>&1 & echo $!",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let report = reap_agent(agent, Duration::ZERO, || true).await;

    assert!(report.terminated.contains(&pid), "{report:?}");
    assert!(report.killed.contains(&pid), "{report:?}");
    assert!(wait_gone(pid).await, "the stubborn child is killed");
}

#[tokio::test]
async fn a_child_forked_on_sigterm_is_reaped_too() {
    let agent = first_run();
    let pid = start_detached(
        agent,
        "setsid sh -c 'trap \"setsid sleep 44 </dev/null >/dev/null 2>&1 & exit 0\" TERM; \
         while :; do sleep 0.1; done' </dev/null >/dev/null 2>&1 & echo $!",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let report = reap_agent(agent, Duration::from_secs(5), || true).await;

    assert!(report.terminated.contains(&pid), "{report:?}");
    assert!(report.survived.is_empty(), "{report:?}");
    assert!(
        still_tagged(agent).is_empty(),
        "the forked child is gone too: {report:?}"
    );
}

#[tokio::test]
async fn an_agent_without_processes_reaps_nothing() {
    let report = reap_agent(first_run(), Duration::from_secs(5), || true).await;
    assert!(report.is_empty(), "{report:?}");
}

#[tokio::test]
async fn the_scope_reaps_a_descendant_that_cleared_its_environment() {
    if !scopes_available() {
        eprintln!("skipped: no systemd user scopes here");
        return;
    }
    let agent = first_run();
    let pid = start_detached(
        agent,
        "setsid env -i sleep 39 </dev/null >/dev/null 2>&1 & echo $!",
    )
    .await;
    assert_eq!(crate::scope::owner_units(&[agent]).await.len(), 1);

    let report = reap_agent(agent, Duration::from_secs(5), || true).await;

    assert!(report.terminated.contains(&pid), "{report:?}");
    assert!(wait_gone(pid).await, "the untagged child is gone");
}

#[tokio::test]
async fn a_restarted_agent_keeps_its_next_engine() {
    let agent = first_run();
    let stubborn = start_detached(
        agent,
        "setsid sh -c 'trap \"\" TERM; exec sleep 40' </dev/null >/dev/null 2>&1 & echo $!",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let ended = Arc::new(AtomicBool::new(true));
    let still_ended = ended.clone();
    let reap = tokio::spawn(reap_agent(agent, Duration::from_secs(2), move || {
        still_ended.load(Ordering::SeqCst)
    }));
    tokio::time::sleep(Duration::from_millis(500)).await;
    // The agent is restarted, and its next engine carries the same tag.
    ended.store(false, Ordering::SeqCst);
    let next = start_detached(
        agent,
        "setsid sleep 41 </dev/null >/dev/null 2>&1 & echo $!",
    )
    .await;

    let report = reap.await.unwrap();

    assert!(report.terminated.contains(&stubborn), "{report:?}");
    assert!(report.killed.is_empty(), "{report:?}");
    assert!(is_live(Path::new("/proc"), next), "the next engine runs on");
    let cleanup = reap_agent(agent, Duration::from_millis(300), || true).await;
    assert!(cleanup.terminated.contains(&next), "{cleanup:?}");
    assert!(cleanup.killed.contains(&stubborn), "{cleanup:?}");
}

#[tokio::test]
async fn a_daemon_stop_reaps_every_agent_it_names_in_one_sweep() {
    let a = first_run();
    let b = first_run();
    let spared = first_run();
    let pid_a = start_detached(a, "setsid sleep 46 </dev/null >/dev/null 2>&1 & echo $!").await;
    let pid_b = start_detached(
        b,
        "setsid sh -c 'trap \"\" TERM; exec sleep 47' </dev/null >/dev/null 2>&1 & echo $!",
    )
    .await;
    let other = start_detached(
        spared,
        "setsid sleep 48 </dev/null >/dev/null 2>&1 & echo $!",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let found = owners_with_processes().await;
    assert!(
        [a, b, spared].iter().all(|agent| found.contains(agent)),
        "{found:?}"
    );

    let report = reap_agents(&[a, b], Duration::from_millis(300), |_| true, &[]).await;

    assert!(report.terminated.contains(&pid_a), "{report:?}");
    assert!(report.killed.contains(&pid_b), "{report:?}");
    assert!(!report.terminated.contains(&other), "{report:?}");
    assert!(
        wait_gone(pid_a).await && wait_gone(pid_b).await,
        "{report:?}"
    );
    assert!(
        is_live(Path::new("/proc"), other),
        "an agent not named runs on"
    );
    let cleanup = reap_agent(spared, Duration::from_secs(5), || true).await;
    assert!(cleanup.terminated.contains(&other), "{cleanup:?}");
}

/// One agent of a sweep that restarts keeps its processes; the others named
/// in the same sweep are still stopped.
#[tokio::test]
async fn a_restarted_agent_is_dropped_from_a_sweep_without_sparing_the_rest() {
    let ended = first_run();
    let restarted = first_run();
    let stopped = start_detached(
        ended,
        "setsid sleep 51 </dev/null >/dev/null 2>&1 & echo $!",
    )
    .await;
    let spared = start_detached(
        restarted,
        "setsid sleep 52 </dev/null >/dev/null 2>&1 & echo $!",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let gates = [aether_spawn::SpawnGate::default()];
    let report = reap_agents(
        &[ended, restarted],
        Duration::from_secs(5),
        |id| id == ended,
        &gates,
    )
    .await;

    assert!(report.terminated.contains(&stopped), "{report:?}");
    assert!(!report.terminated.contains(&spared), "{report:?}");
    assert!(
        wait_gone(stopped).await,
        "the ended agent's process is gone"
    );
    assert!(
        is_live(Path::new("/proc"), spared),
        "the restarted agent's process runs on"
    );
    let cleanup = reap_agent(restarted, Duration::from_secs(5), || true).await;
    assert!(cleanup.terminated.contains(&spared), "{cleanup:?}");
}

/// A process marked to be kept is listed by no sweep and signalled by none,
/// in a scope or by its tag; one beside it without the mark is stopped.
#[tokio::test]
async fn a_process_marked_to_be_kept_outlives_its_agent() {
    let agent = first_run();
    let kept = start_detached(
        agent,
        "AETHER_KEEP_PROCESS=1 setsid sleep 49 </dev/null >/dev/null 2>&1 & echo $!",
    )
    .await;
    let swept = start_detached(
        agent,
        "setsid sleep 50 </dev/null >/dev/null 2>&1 & echo $!",
    )
    .await;
    let listed: Vec<u32> = live_processes(&[agent])
        .await
        .iter()
        .map(|p| p.pid)
        .collect();

    let report = reap_agent(agent, Duration::from_secs(5), || true).await;

    let kept_alive = is_live(Path::new("/proc"), kept);
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(kept as i32),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    assert!(
        listed.contains(&swept) && !listed.contains(&kept),
        "{listed:?}"
    );
    assert!(report.terminated.contains(&swept), "{report:?}");
    assert!(!report.terminated.contains(&kept), "{report:?}");
    assert!(kept_alive, "the kept process was signalled");
    assert!(wait_gone(swept).await, "the unmarked process is gone");
}

#[tokio::test]
async fn reaping_no_agents_signals_nothing() {
    assert!(
        reap_agents(&[], Duration::ZERO, |_| true, &[])
            .await
            .is_empty()
    );
}

/// An agent woken after it completed runs beside what its completed run left:
/// reaping either run stops its own processes, tagged or scoped, and never
/// the other run's.
#[tokio::test]
async fn two_runs_of_one_agent_are_reaped_apart() {
    let completed = first_run();
    let revived = ProcessOwner::new(completed.agent, 1);
    let handed_up = start_detached(
        completed,
        "setsid sleep 53 </dev/null >/dev/null 2>&1 & echo $!",
    )
    .await;
    let own = start_detached(
        revived,
        "setsid sleep 54 </dev/null >/dev/null 2>&1 & echo $!",
    )
    .await;
    // Untagged, so only its run's scope can tell whose it is.
    let scoped = match scopes_available() {
        true => Some(
            start_detached(
                revived,
                "setsid env -i sleep 55 </dev/null >/dev/null 2>&1 & echo $!",
            )
            .await,
        ),
        false => None,
    };
    let found = owners_with_processes().await;
    assert!(
        found.contains(&completed) && found.contains(&revived),
        "{found:?}"
    );
    let listed = |processes: Vec<super::AgentProcess>| -> Vec<u32> {
        processes.iter().map(|process| process.pid).collect()
    };
    assert_eq!(listed(live_processes(&[completed]).await), vec![handed_up]);

    let report = reap_agent(revived, Duration::from_secs(5), || true).await;

    assert!(report.terminated.contains(&own), "{report:?}");
    assert!(!report.terminated.contains(&handed_up), "{report:?}");
    assert!(wait_gone(own).await, "the revived run's process is gone");
    if let Some(scoped) = scoped {
        assert!(report.terminated.contains(&scoped), "{report:?}");
        assert!(wait_gone(scoped).await, "its untagged process is gone");
    }
    assert!(
        is_live(Path::new("/proc"), handed_up),
        "the revived run's end stopped what the completed run handed up"
    );
    assert!(still_tagged(revived).is_empty());

    let cleanup = reap_agent(completed, Duration::from_secs(5), || true).await;
    assert_eq!(cleanup.terminated, vec![handed_up], "{cleanup:?}");
    assert!(wait_gone(handed_up).await);
}
