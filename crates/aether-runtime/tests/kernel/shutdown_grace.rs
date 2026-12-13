//! A daemon stop gives its agents' processes a short grace, then kills them:
//! one that ignores SIGTERM costs the grace, not the stop's whole limit.
#![cfg(target_os = "linux")]
use super::background_tools::{process_alive, wait_gone};
use super::*;

/// A detached process that ignores SIGTERM, as a hung server would, with
/// its pid recorded once it runs. `setsid -w` returns once the pid is written.
fn detach_hung_sleep(marker_name: &str) -> String {
    format!(
        "setsid -w sh -c 'trap \"\" TERM; sleep 300 & echo $! > {marker_name}.tmp && mv {marker_name}.tmp {marker_name}' \
         </dev/null >/dev/null 2>&1"
    )
}

/// A foreground command that ignores SIGTERM and never ends, so the stop
/// finds the agent's turn still running.
fn hung_command(marker_name: &str) -> String {
    format!(
        "trap '' TERM; echo $$ > {marker_name}.tmp && mv {marker_name}.tmp {marker_name}; while :; do sleep 1; done"
    )
}

fn waiting_agent(h: &Harness, objective: &str) -> AgentId {
    let mut s = spec(objective);
    s.config = Some(AgentConfig {
        approval: ApprovalPolicy::none(),
        long_lived: true,
        ..Default::default()
    });
    let (agent, _) = h.runtime.create_agent(s, Actor::user()).expect("create");
    agent.id
}

/// The stop SIGTERMs the hung server, waits out the shutdown grace, then
/// kills it, well within `aether stop`'s default ten seconds.
#[tokio::test]
async fn a_stop_kills_a_process_that_ignores_sigterm_after_the_grace() {
    let marker_name = "hung-server.pid";
    let h = harness(vec![
        ScriptedClient::tool_call("bash", json!({ "command": detach_hung_sleep(marker_name) })),
        ScriptedClient::tool_call("wait_for", json!({})),
    ])
    .await;
    let agent = waiting_agent(&h, "start a server, then wait");
    h.wait_until(agent, |s| s.kind() == AgentStatusKind::Waiting)
        .await;
    let pid = wait_for_marker(&h.workspace_root, marker_name).await;
    assert!(process_alive(pid), "the hung server outlives its turn");

    let started = std::time::Instant::now();
    h.runtime.shutdown().await;
    let took = started.elapsed();

    assert!(!process_alive(pid), "the stop killed the hung server");
    assert!(
        took >= Duration::from_millis(2_500),
        "SIGKILL waited for the grace: {took:?}"
    );
    assert!(
        took < Duration::from_secs(8),
        "the grace is short, not reap_grace_secs: {took:?}"
    );
}

/// A turn hung in a command that ignores SIGTERM is cut short by the stop,
/// and the command is killed rather than left behind.
#[tokio::test]
async fn a_stop_kills_a_hung_turn_s_command() {
    let marker_name = "hung-turn.pid";
    let h = harness(vec![
        ScriptedClient::tool_call("bash", json!({ "command": hung_command(marker_name) })),
        ScriptedClient::text("never reached"),
    ])
    .await;
    let agent = waiting_agent(&h, "run a command that hangs");
    let pid = wait_for_marker(&h.workspace_root, marker_name).await;
    assert!(process_alive(pid), "the hung command runs");
    let row = h.store.agent(agent).expect("read").expect("exists");
    assert!(!row.status.is_terminal(), "{:?}", row.status);

    let started = std::time::Instant::now();
    h.runtime.shutdown().await;
    let took = started.elapsed();

    wait_gone(&h, pid, "the hung command").await;
    assert!(
        took < Duration::from_secs(10),
        "the stop of a hung turn is bounded: {took:?}"
    );
}
