//! background tools scenarios and fixtures.
use super::*;

#[tokio::test]
async fn a_background_process_is_polled_and_dies_with_its_agent() {
    let marker_name = "bg.pid";
    let h = harness(vec![
        // Start something long-lived that announces its pid.
        ScriptedClient::tool_call(
            "bash",
            json!({
                "command": format!("echo $$ > {marker_name}.tmp && mv {marker_name}.tmp {marker_name} && echo up && sleep 120"),
                "background": true
            }),
        ),
        ScriptedClient::tool_call("shell_processes", json!({})),
        ScriptedClient::tool_call("wait_for", json!({})),
    ])
    .await;
    let mut s = spec("start a server");
    s.config = Some(AgentConfig {
        approval: ApprovalPolicy::none(),
        long_lived: true,
        ..Default::default()
    });
    let (agent, _) = h.runtime.create_agent(s, Actor::user()).expect("create");
    h.wait_until(agent.id, |s| s.kind() == AgentStatusKind::Waiting)
        .await;

    let outcomes: Vec<String> = h
        .store
        .events(0, 10_000, &EventFilter::for_agent(agent.id))
        .expect("events")
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ToolSucceeded { outcome, .. } => Some(outcome.content),
            _ => None,
        })
        .collect();
    assert!(
        outcomes.iter().any(|o| o.contains("in the background")),
        "bash must return a handle: {outcomes:?}"
    );
    assert!(
        outcomes.iter().any(|o| o.contains("running")),
        "shell_processes must list it running: {outcomes:?}"
    );

    // It outlives the turn that started it.
    let pid = wait_for_marker(&h.workspace_root, marker_name).await;
    // Only Linux can prove the positive half; elsewhere the negative
    // assertion below still holds the important guarantee.
    #[cfg(target_os = "linux")]
    assert!(process_alive(pid), "the process must survive its own turn");

    // Cancelling the agent takes its processes with it.
    h.runtime
        .cancel_agent(agent.id, Some("done with it".into()), Actor::user())
        .expect("cancel");
    h.wait_until(agent.id, |s| s.is_terminal()).await;
    // A liveness flip has no partial-progress signal to watch, so this is a
    // ceiling-only wait (stall window == ceiling): tolerant of a slow reap
    // under contention, but still bounded.
    wait_for_with_budget(
        h.wait_ceiling,
        h.wait_ceiling,
        || (!process_alive(pid)).then_some(()),
        || (),
        || format!("background process {pid} did not exit after its agent was cancelled"),
    )
    .await;
}

/// A process an engine of the agent detached (`setsid`) outlives every turn
/// and the engine's group, but not the agent: its end reaps it and says so.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_engine_descendant_that_left_its_group_dies_with_its_agent() {
    let h = harness(vec![ScriptedClient::tool_call("wait_for", json!({}))]).await;
    let mut s = spec("wait");
    s.config = Some(AgentConfig {
        long_lived: true,
        ..Default::default()
    });
    let (agent, _) = h.runtime.create_agent(s, Actor::user()).expect("create");
    h.wait_until(agent.id, |s| s.kind() == AgentStatusKind::Waiting)
        .await;
    // What an engine's descendants inherit: the engine's agent tag.
    let output = std::process::Command::new("sh")
        .args(["-c", "setsid sleep 43 </dev/null >/dev/null 2>&1 & echo $!"])
        .env("AETHER_ENGINE_AGENT", agent.id.to_string())
        .output()
        .expect("start the detached process");
    let pid: i32 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("its pid");
    assert!(process_alive(pid), "the detached process runs");

    h.runtime
        .cancel_agent(agent.id, Some("done".into()), Actor::user())
        .expect("cancel");
    h.wait_until(agent.id, |s| s.is_terminal()).await;
    let payload = wait_custom_event(&h, agent.id, "agent.processes_reaped").await;

    assert!(!process_alive(pid), "the detached process is gone");
    assert!(
        payload["pids"]
            .as_array()
            .is_some_and(|pids| pids.contains(&json!(pid))),
        "{payload}"
    );
    assert_eq!(
        payload["killed"],
        json!(0),
        "sleep honours SIGTERM: {payload}"
    );
}

/// A shell command that detaches `sleep` the way a browser or dev server
/// does - a new session, then a fork whose parent exits - and records its
/// pid. It returns once the pid is recorded, as `setsid -w` waits for `sh`.
#[cfg(target_os = "linux")]
pub(super) fn detach_sleep(marker_name: &str) -> String {
    format!(
        "setsid -w sh -c 'sleep 300 & echo $! > {marker_name}.tmp && mv {marker_name}.tmp {marker_name}' \
         </dev/null >/dev/null 2>&1"
    )
}

/// A detached process of an agent this daemon never ran, as another
/// daemon's would be: no reap here may touch it. Killed when dropped.
#[cfg(target_os = "linux")]
pub(super) struct Sibling(std::process::Child);

#[cfg(target_os = "linux")]
impl Sibling {
    pub(super) fn start() -> Self {
        Self::tagged(AgentId::new())
    }

    /// A detached process carrying `agent`'s tag, as one its engine left would.
    pub(super) fn tagged(agent: AgentId) -> Self {
        Self::tagged_with_keep(agent, false)
    }

    fn tagged_with_keep(agent: AgentId, keep: bool) -> Self {
        use aether_core::agent::{PROCESS_AGENT_ENV, PROCESS_GENERATION_ENV, PROCESS_KEEP_ENV};

        let child = std::process::Command::new("setsid")
            .args(["sleep", "300"])
            .env(PROCESS_AGENT_ENV, agent.to_string())
            .env_remove(PROCESS_GENERATION_ENV)
            .env(PROCESS_KEEP_ENV, if keep { "1" } else { "0" })
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start the sibling");
        Self(child)
    }

    pub(super) fn alive(&self) -> bool {
        process_alive(self.pid())
    }

    pub(super) fn pid(&self) -> i32 {
        i32::try_from(self.0.id()).expect("a pid fits an i32")
    }
}

#[cfg(target_os = "linux")]
impl Drop for Sibling {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(target_os = "linux")]
pub(super) async fn wait_gone(h: &Harness, pid: i32, what: &str) {
    // A liveness flip has no partial-progress signal: a ceiling-only wait.
    wait_for_with_budget(
        h.wait_ceiling,
        h.wait_ceiling,
        || (!process_alive(pid)).then_some(()),
        || (),
        || format!("{what} {pid} is still running"),
    )
    .await;
}

/// What an agent's own shell detaches leaves its turn's process group and
/// session, but the agent's end still finds it by its tag, and only it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_process_detached_from_an_agent_shell_dies_with_the_agent_alone() {
    let marker_name = "detached.pid";
    let h = harness(vec![
        ScriptedClient::tool_call("bash", json!({ "command": detach_sleep(marker_name) })),
        ScriptedClient::tool_call("complete_task", json!({ "summary": "started it" })),
    ])
    .await;
    let sibling = Sibling::start();
    let mut s = spec("start a detached server");
    s.config = Some(AgentConfig {
        approval: ApprovalPolicy::none(),
        ..Default::default()
    });
    let (agent, _) = h.runtime.create_agent(s, Actor::user()).expect("create");

    let pid = wait_for_marker(&h.workspace_root, marker_name).await;
    let status = h.wait_until(agent.id, |s| s.is_terminal()).await;
    assert!(
        matches!(status, AgentStatus::Completed { .. }),
        "{status:?}"
    );
    let payload = wait_custom_event(&h, agent.id, "agent.processes_reaped").await;
    wait_gone(&h, pid, "the detached process").await;

    assert!(
        sibling.alive(),
        "a process outside the agent survives its end"
    );
    assert!(
        payload["pids"]
            .as_array()
            .is_some_and(|pids| pids.contains(&json!(pid))),
        "the reap stopped it: {payload}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_kept_service_outlives_task_completion_and_daemon_shutdown() {
    let h = harness(vec![ScriptedClient::tool_call(
        "complete_task",
        json!({ "summary": "the service is running" }),
    )])
    .await;
    let release = h.client.hold_next_response().drop_guard();
    let mut headless = spec("start the service and leave it running");
    headless.config.as_mut().unwrap().interactive = Some(false);
    let (agent, task) = h
        .runtime
        .create_agent(headless, Actor::user())
        .expect("create a headless agent");
    let task = task.expect("task assigned to the one-shot agent");
    let service = Sibling::tagged_with_keep(agent.id, true);
    let stray = Sibling::tagged(agent.id);
    assert!(service.alive() && stray.alive(), "both processes started");
    drop(release);

    let timeout = Duration::from_secs(10);
    let reaped = tokio::time::timeout(
        timeout,
        wait_custom_event(&h, agent.id, "agent.processes_reaped"),
    )
    .await
    .expect("task settlement finished");
    assert_eq!(reaped["pids"], json!([stray.pid()]));
    assert_eq!(
        h.store.task(task.id).unwrap().unwrap().status.kind(),
        TaskStatusKind::Completed
    );
    assert!(!stray.alive(), "the task sweep stopped the stray");
    assert!(service.alive(), "the service survived task settlement");

    let shutdown_stray = Sibling::tagged(agent.id);
    assert!(
        shutdown_stray.alive(),
        "another stray is present for shutdown"
    );
    let outcome = tokio::time::timeout(timeout, h.runtime.shutdown())
        .await
        .expect("daemon shutdown finished");
    assert!(outcome.surviving_agent_processes.is_empty());
    assert!(!shutdown_stray.alive(), "shutdown stopped the stray");
    assert!(service.alive(), "the service survived daemon shutdown");
}

/// The payload of `agent`'s first custom event `name`, if recorded yet.
#[cfg(target_os = "linux")]
pub(super) fn custom_event(h: &Harness, agent: AgentId, name: &str) -> Option<serde_json::Value> {
    h.store
        .events(0, 10_000, &EventFilter::for_agent(agent))
        .expect("events")
        .into_iter()
        .find_map(|e| match e.kind {
            EventKind::Custom {
                name: found,
                payload,
            } if found == name => Some(payload),
            _ => None,
        })
}

/// Wait for [`custom_event`], failing at the harness ceiling.
#[cfg(target_os = "linux")]
pub(super) async fn wait_custom_event(
    h: &Harness,
    agent: AgentId,
    name: &str,
) -> serde_json::Value {
    wait_for_with_budget(
        h.wait_ceiling,
        h.wait_ceiling,
        || custom_event(h, agent, name),
        || (),
        || format!("no {name} for {agent}"),
    )
    .await
}

/// A daemon stop ends no agent, but stops its detached processes and those
/// left by ended agents; a process outside them runs on.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_daemon_stop_reaps_what_its_waiting_agents_detached() {
    let marker_name = "detached-at-stop.pid";
    let h = harness(vec![
        ScriptedClient::tool_call("bash", json!({ "command": detach_sleep(marker_name) })),
        ScriptedClient::tool_call("wait_for", json!({})),
    ])
    .await;
    let sibling = Sibling::start();
    let mut s = spec("start a detached server, then wait");
    s.config = Some(AgentConfig {
        approval: ApprovalPolicy::none(),
        long_lived: true,
        ..Default::default()
    });
    let (agent, _) = h.runtime.create_agent(s, Actor::user()).expect("create");
    h.wait_until(agent.id, |s| s.kind() == AgentStatusKind::Waiting)
        .await;
    let pid = wait_for_marker(&h.workspace_root, marker_name).await;
    assert!(process_alive(pid), "the detached process outlives its turn");
    let (ended, _) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "worker".into(),
                start: false,
                ..Default::default()
            },
            Actor::user(),
        )
        .expect("create");
    let mut row = h.store.agent(ended.id).expect("read").expect("exists");
    row.transition(AgentStatus::Failed { error: "x".into() }, now())
        .expect("fail it");
    // Written past the runtime, so its own reap never ran.
    h.store
        .commit(Commit::new().mutate(Mutation::UpsertAgent(row)))
        .expect("write the end");
    let leftover = Sibling::tagged(ended.id);

    h.runtime.shutdown().await;

    wait_gone(&h, leftover.pid(), "the ended agent's leftover").await;
    wait_gone(&h, pid, "the waiting agent's server").await;
    assert!(
        sibling.alive(),
        "a process outside the agents survives the stop"
    );
    let row = h.store.agent(agent.id).expect("read").expect("exists");
    assert!(
        !row.status.is_terminal(),
        "the stop ends no agent: {:?}",
        row.status
    );
}

/// Whether `pid` is a live (non-zombie) process. `/proc` only exists on
/// Linux, so elsewhere this reports "not alive" and only the negative
/// assertions below mean anything.
pub(super) fn process_alive(pid: i32) -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    std::path::Path::new(&format!("/proc/{pid}")).exists()
        && std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|s| !s.contains(") Z "))
            .unwrap_or(false)
}

/// Fails with a retryable error a fixed number of times, then succeeds.
struct Flaky {
    remaining_failures: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl aether_tools::Tool for Flaky {
    fn descriptor(&self) -> aether_core::tool::ToolDescriptor {
        aether_core::tool::ToolDescriptor {
            spec: aether_core::model::ToolSpec {
                name: "flaky_read".into(),
                description: "fails a few times, then works".into(),
                input_schema: json!({"type": "object", "properties": {}}),
                strict: false,
            },
            side_effect: SideEffectClass::ReadOnly,
            needs_network: false,
        }
    }

    fn resources(
        &self,
        _input: &serde_json::Value,
        _ctx: &aether_tools::ToolContext,
    ) -> Vec<aether_core::tool::ResourceKey> {
        Vec::new()
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _ctx: &aether_tools::ToolContext,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<aether_tools::ToolExecution, aether_tools::ToolError> {
        use std::sync::atomic::Ordering;
        if self
            .remaining_failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(aether_tools::ToolError::Io(std::io::Error::other(
                "transient",
            )));
        }
        Ok(aether_tools::ToolExecution::Outcome(
            aether_core::tool::ToolOutcome::ok("settled"),
        ))
    }
}

#[tokio::test]
async fn a_retryable_failure_is_recorded_as_tool_retried() {
    // ARCHITECTURE 12 says the turn records retries as `tool.retried`, and
    // nothing produced that event anywhere.
    let h = harness_with_tools(
        vec![
            ScriptedClient::tool_call("flaky_read", json!({})),
            ScriptedClient::tool_call("complete_task", json!({"summary": "read it"})),
        ],
        |_| {},
        |_| {},
        |tools| {
            tools.register(Arc::new(Flaky {
                remaining_failures: std::sync::atomic::AtomicUsize::new(2),
            }));
        },
    )
    .await;
    let (agent, _) = h
        .runtime
        .create_agent(spec("read something flaky"), Actor::user())
        .expect("create");
    let status = h.wait_until(agent.id, |s| s.is_terminal()).await;
    assert_eq!(
        status.kind(),
        AgentStatusKind::Completed,
        "{:?}",
        types(h.store.as_ref(), agent.id)
    );
    let retried: Vec<_> = h
        .store
        .events(0, 10_000, &EventFilter::for_agent(agent.id))
        .expect("events")
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ToolRetried { attempt, of, .. } => Some((attempt, of)),
            _ => None,
        })
        .collect();
    assert_eq!(
        retried,
        vec![(1, 3), (2, 3)],
        "two retries, each naming the attempt and what the class allows"
    );
}

/// Where phase 1's budget stop meets phase 2's background processes: the
/// scheduler ends the agent itself, outside the turn, and that path must
/// reap what the agent started or a detached command outlives its owner.
#[tokio::test]
async fn a_budget_stop_takes_the_agent_s_background_processes_with_it() {
    let marker_name = "budget-bg.pid";
    let h = harness(vec![
        ScriptedClient::tool_call(
            "bash",
            json!({
                "command": format!("echo $$ > {marker_name}.tmp && mv {marker_name}.tmp {marker_name} && sleep 120"),
                "background": true
            }),
        ),
        ScriptedClient::tool_call("wait_for", json!({})),
    ])
    .await;
    let mut s = spec("start a server, then idle");
    s.config = Some(AgentConfig {
        approval: ApprovalPolicy::none(),
        long_lived: true,
        cost_budget: Some(0.01),
        ..Default::default()
    });
    let (agent, _) = h.runtime.create_agent(s, Actor::user()).expect("create");
    h.wait_until(agent.id, |s| s.kind() == AgentStatusKind::Waiting)
        .await;

    let pid = wait_for_marker(&h.workspace_root, marker_name).await;
    #[cfg(target_os = "linux")]
    assert!(process_alive(pid), "the process must survive its own turn");

    // Spend past the budget by hand: the scripted model reports no cost.
    let mut over = h.store.agent(agent.id).expect("a").expect("e");
    over.stats.usage.cost_usd = 0.02;
    h.store
        .commit(Commit::new().mutate(Mutation::UpsertAgent(over)))
        .expect("commit");

    let status = h.wait_until(agent.id, |s| s.is_terminal()).await;
    let AgentStatus::Failed { error } = &status else {
        panic!("expected Failed, got {status:?}");
    };
    assert!(error.contains("cost budget"), "{error}");
    // A liveness flip has no partial-progress signal to watch, so this is a
    // ceiling-only wait (stall window == ceiling): tolerant of a slow reap
    // under contention, but still bounded.
    wait_for_with_budget(
        h.wait_ceiling,
        h.wait_ceiling,
        || (!process_alive(pid)).then_some(()),
        || (),
        || format!("background process {pid} did not exit after its budget stop"),
    )
    .await;
}
