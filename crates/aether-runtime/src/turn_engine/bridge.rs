//! Native engine bridge.
use aether_core::shell_network::gated_class;

use super::{
    ApprovalDecision, ApprovalId, ApprovalRequest, ApprovalStatus, Arc, BusMessage,
    CancellationToken, Commit, EngineRequest, EventKind, Gate, Mutation, Next, ResourceKey, Result,
    Runtime, SideEffectClass, TURN_IS_OVER, ToolCallId, ToolContext, ToolEffects, ToolExecution,
    TurnCtx, Value, apply_action, approval, json, now, side_effect_of, tool_context,
};

/// What the turn did with a bridge call, once its end was already decided.
pub(super) enum Served {
    /// A completed reply, except permission prompts and interrupted executions.
    Ran(Option<(String, bool)>),
    /// The call would have decided the turn's end a second time, or asked a
    /// person to authorize work in a turn that is over.
    Refused,
    NativeWait(Box<super::native_wait::NativeWait>),
}

/// What native work the session holds while a bridge call runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Native {
    /// No background job: a parking call ends the turn.
    Idle,
    /// Background jobs run, so a parking call's reply waits instead.
    Jobs,
    /// A native wait is already pending; it stays the session's one wait.
    Waiting,
}

/// A bridge call this slow is logged with where its time went.
const SLOW_BRIDGE_CALL: std::time::Duration = std::time::Duration::from_secs(2);

/// Logs a slow bridge call, split into its wait for the turn, which serves
/// its bridge calls one at a time, and its own run.
pub(super) fn log_slow_call(
    agent: aether_core::id::AgentId,
    tool: &str,
    arrived: std::time::Instant,
    serving: std::time::Instant,
) {
    assert!(arrived <= serving, "a call is served after it arrived");
    let queued = serving.duration_since(arrived);
    let served = serving.elapsed();
    if queued + served < SLOW_BRIDGE_CALL {
        return;
    }
    tracing::info!(
        %agent,
        tool,
        queued_ms = queued.as_millis() as u64,
        served_ms = served.as_millis() as u64,
        waits_on_a_person = tool == "permission",
        "slow bridge call: queued_ms waited for the turn's earlier bridge calls, served_ms \
         ran this one, a permission prompt's wait for a person included"
    );
}

/// Run one harness call for the engine.
///
/// `parked` means a harness action already decided how the turn ends. The
/// call still runs - engines emit a parallel batch as separate bridge calls,
/// so refusing every sibling of the parking one loses real work - but it may
/// not decide the end again or cancel descendants, and nothing in it may wait
/// on a person.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_request(
    runtime: &Arc<Runtime>,
    ctx: &mut TurnCtx,
    tool_ctx: &Arc<ToolContext>,
    mut req: EngineRequest,
    effects: &mut ToolEffects,
    cancel: &CancellationToken,
    parked: bool,
    native: Native,
    engine_left: impl std::future::Future<Output = ()>,
) -> Result<Served> {
    let native_jobs = native == Native::Jobs;
    let mut completed = req.name != "permission";
    if parked && req.name == "permission" {
        // Nothing more may run in the turn, so the engine's own prompt is
        // denied without an approval and without blocking the wind-down.
        let _ = req.reply.send(denied_prompt(TURN_IS_OVER));
        return Ok(Served::Refused);
    }
    if parked && effects.terminal() && req.name != "ask_user" {
        // Terminal wind-down only collects the native result/usage receipt;
        // a question still keeps its asker alive for the answer.
        let _ = req.reply.send((TURN_IS_OVER.to_owned(), true));
        return Ok(Served::Refused);
    }
    let reply = if req.name == "permission" {
        decide_permission(
            runtime,
            ctx,
            &req.input,
            cancel,
            asker_gone(&mut req.reply, engine_left),
        )
        .await?
    } else {
        // Resolve through exactly the list the bridge advertised, so a tool
        // the bridge never offered cannot be reached by naming it.
        match runtime
            .engine_tool_specs(&ctx.agent)
            .iter()
            .any(|s| s.name == req.name)
            .then(|| runtime.tools.get(&req.name))
            .flatten()
        {
            None => (unavailable_to_engine(runtime, ctx, &req.name), true),
            Some(tool) => {
                // A tool Aether runs on the engine's behalf is gated like any
                // other: an MCP server's mutation needs the same answer a
                // built-in one would, matched against the same resources and
                // argument a remembered rule would see on the API path.
                let declared = tool.descriptor().side_effect;
                let class =
                    runtime.tool_call_class(ctx.agent.id, &req.name, &req.input, declared)?;
                let gate = GateSubject {
                    native_call: None,
                    provider_call_id: None,
                    tool: &req.name,
                    input: &req.input,
                    declared,
                    class,
                    argument: tool.rule_argument(&req.input),
                    resources: tool.resources(&req.input, tool_ctx),
                    resources_known: tool.resources_known(&req.input),
                };
                let verdict = permission_verdict(
                    runtime,
                    ctx,
                    gate,
                    cancel,
                    !parked,
                    asker_gone(&mut req.reply, engine_left),
                )
                .await?;
                if !verdict.allow {
                    let message = verdict
                        .message
                        .unwrap_or_else(|| "denied by the operator".to_owned());
                    let reply = masked_reply(runtime, (message, true));
                    let _ = req.reply.send(reply.clone());
                    return Ok(if parked {
                        Served::Refused
                    } else {
                        Served::Ran(Some(reply))
                    });
                }
                match tool
                    .execute(req.input.clone(), tool_ctx, cancel.child_token())
                    .await
                {
                    Ok(ToolExecution::Outcome(o)) => (o.content, o.is_error),
                    Ok(ToolExecution::Action(action)) => {
                        if native_jobs
                            && !parked
                            && let aether_tools::HarnessAction::WaitFor { condition } = action
                        {
                            if let Some(error) =
                                crate::turn::validate_wait(runtime, ctx, &condition, true)?
                            {
                                let reply = masked_reply(runtime, (error.content, true));
                                let _ = req.reply.send(reply.clone());
                                return Ok(Served::Ran(Some(reply)));
                            }
                            // Registered before the event, so the waker it notifies
                            // already sees whom this wait is listening for.
                            let payload = json!({"condition": condition});
                            let wait = super::native_wait::NativeWait::new(
                                runtime,
                                condition,
                                ctx,
                                (req.reply, req.input),
                                native_jobs,
                            );
                            runtime.apply(Commit::new().event(ctx.draft(EventKind::Custom {
                                name: "engine.native_wait_started".into(),
                                payload,
                            })))?;
                            return Ok(Served::NativeWait(Box::new(wait)));
                        }
                        if parked
                            && !effects.admits_after_park(&action, ctx.agent.config.long_lived)
                        {
                            // The refusal can quote the question it is waiting on.
                            let refusal = effects
                                .refusal_for_asked(&action)
                                .unwrap_or_else(|| TURN_IS_OVER.to_owned());
                            let _ = req.reply.send(masked_reply(runtime, (refusal, true)));
                            return Ok(Served::Refused);
                        }
                        let asks = matches!(action, aether_tools::HarnessAction::AskUser { .. });
                        if native == Native::Waiting && asks {
                            let reply = ask_beside_wait(runtime, ctx, action, effects).await?;
                            let reply = masked_reply(runtime, reply);
                            let _ = req.reply.send(reply.clone());
                            return Ok(Served::Ran(Some(reply)));
                        }
                        // Ending the turn would stop the session's running jobs, so
                        // the reply waits for the answer or the child instead.
                        let holds =
                            native_jobs && !parked && effects.next.is_none() && held(&action);
                        let mutation_approved =
                            class == SideEffectClass::Mutation && verdict.approved;
                        let outcome =
                            apply_action(runtime, ctx, action, effects, mutation_approved).await?;
                        if holds
                            && let Some(Next::Waiting(condition)) = effects
                                .next
                                .take_if(|next| matches!(next, Next::Waiting(_)))
                        {
                            // The check-in a parked wait would get still applies.
                            let condition = match runtime.config.wait_timeout {
                                Some(timeout) => condition.with_deadline(
                                    now() + chrono::Duration::from_std(timeout).unwrap_or_default(),
                                ),
                                None => condition,
                            };
                            let payload = json!({"condition": condition, "tool": req.name});
                            let question = effects.asked_seqs().last().copied().filter(|_| asks);
                            debug_assert_eq!(
                                asks,
                                question.is_some(),
                                "a held ask has its question"
                            );
                            let wait = super::native_wait::NativeWait::held(
                                runtime,
                                condition,
                                ctx,
                                req.reply,
                                req.input,
                                question,
                                outcome.content,
                            )?;
                            runtime.apply(Commit::new().event(ctx.draft(EventKind::Custom {
                                name: "engine.native_wait_started".into(),
                                payload,
                            })))?;
                            return Ok(Served::NativeWait(Box::new(wait)));
                        }
                        (outcome.content, outcome.is_error)
                    }
                    Err(e) => {
                        completed = !matches!(e, aether_tools::ToolError::Cancelled);
                        (e.to_string(), true)
                    }
                }
            }
        }
    };
    // A permission answer carries the input the engine runs, kept exact;
    // `decide_permission` masks only its note.
    let reply = if req.name == "permission" {
        reply
    } else {
        masked_reply(runtime, reply)
    };
    // Served during the wind-down: the result stands, and the stop leads it
    // so the engine does not read it as an invitation to continue. Prepended,
    // because a tool's structured payload is the reply's last line.
    let reply = if parked {
        (format!("{TURN_IS_OVER}\n\n{}", reply.0), reply.1)
    } else {
        reply
    };
    // A dropped receiver means the bridge went away; nothing to do.
    let _ = req.reply.send(reply.clone());
    Ok(Served::Ran(completed.then_some(reply)))
}

/// A question asked while the session's one native wait is pending: it is
/// recorded under its own seq, and the pending wait stays the turn's wait.
async fn ask_beside_wait(
    runtime: &Arc<Runtime>,
    ctx: &mut TurnCtx,
    action: aether_tools::HarnessAction,
    effects: &mut ToolEffects,
) -> Result<(String, bool)> {
    // Only a question gets past the pending wait's refusal.
    assert!(
        matches!(action, aether_tools::HarnessAction::AskUser { .. }),
        "only ask_user runs beside a pending native wait"
    );
    debug_assert!(
        effects.next.is_none(),
        "a pending native wait has not ended the turn"
    );
    let asked = effects.asked_seqs().len();
    let outcome = apply_action(runtime, ctx, action, effects, false).await?;
    // The question's own park would end the turn and stop the jobs.
    effects.next = None;
    let Some(&seq) = effects.asked_seqs().get(asked) else {
        return Ok((outcome.content, outcome.is_error));
    };
    Ok((
        format!(
            "Question {seq} recorded for the operator to see, on its own. The wait already \
             pending in this session is kept, and the native session and its background \
             jobs stay alive; when it ends its reply lists the questions still unanswered."
        ),
        false,
    ))
}

/// Completes once no answer can reach the asker: the bridge dropped the
/// request, or the engine itself left the turn while its bridge still waits.
async fn asker_gone(
    reply: &mut tokio::sync::oneshot::Sender<(String, bool)>,
    engine_left: impl std::future::Future<Output = ()>,
) {
    tokio::select! {
        () = reply.closed() => {}
        () = engine_left => {}
    }
}

/// An action whose park only waits on an answer or a child, so its reply can
/// wait instead while native jobs keep the session attached.
fn held(action: &aether_tools::HarnessAction) -> bool {
    use aether_tools::HarnessAction as A;
    matches!(action, A::AskUser { .. } | A::Delegate { wait: true, .. })
}

/// The engine forwards a reply to its provider, so a tool's output, error or
/// a denial note is masked before it leaves.
fn masked_reply(runtime: &Runtime, reply: (String, bool)) -> (String, bool) {
    match runtime.tool_runtime.redactor().redact(&reply.0) {
        std::borrow::Cow::Borrowed(_) => reply,
        std::borrow::Cow::Owned(clean) => (clean, reply.1),
    }
}

/// A permission prompt answered "no", in the shape the engine's
/// `--permission-prompt-tool` expects.
fn denied_prompt(message: &str) -> (String, bool) {
    (
        json!({ "behavior": "deny", "message": message }).to_string(),
        false,
    )
}

/// Why a tool the engine named is not there for it: the exposure or scope
/// reason when the registry has one, else that the bridge never offered it.
fn unavailable_to_engine(runtime: &Arc<Runtime>, ctx: &TurnCtx, name: &str) -> String {
    if ctx.agent.config.leaf && name == "delegate" {
        return "Leaf agents cannot delegate children: do the work yourself, or ask your parent to staff it".into();
    }
    if let Some(reason) = crate::withheld_by_position(&ctx.agent, name) {
        return format!("`{name}` is withheld from {reason}");
    }
    let withheld = runtime
        .tools
        .withheld_reason(name, &ctx.agent.config.tools, &ctx.agent.scope);
    match (withheld, runtime.tools.get(name)) {
        (Some(reason), _) => format!("`{name}` is not available to this agent: {reason}"),
        (None, Some(_)) => format!("`{name}` is not offered through the engine bridge"),
        (None, None) => format!("unknown tool `{name}`"),
    }
}

/// Answer a Claude Code permission prompt (through the MCP bridge) in the
/// shape its `--permission-prompt-tool` expects.
async fn decide_permission(
    runtime: &Arc<Runtime>,
    ctx: &TurnCtx,
    input: &Value,
    cancel: &CancellationToken,
    asker_gone: impl std::future::Future<Output = ()>,
) -> Result<(String, bool)> {
    // Only reached while the turn is live; a parked turn denies before here.
    let tool_name = input
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_owned();
    let tool_input = input.get("input").cloned().unwrap_or(json!({}));
    let verdict = permission_verdict(
        runtime,
        ctx,
        GateSubject::from_prompt(
            runtime,
            ctx,
            &tool_name,
            &tool_input,
            side_effect_of(&tool_name),
            input["tool_use_id"].as_str(),
        )?,
        cancel,
        true,
        asker_gone,
    )
    .await?;
    if !verdict.allow {
        let message = verdict
            .message
            .as_deref()
            .unwrap_or("denied by the operator");
        return Ok(denied_prompt(
            &runtime.tool_runtime.redactor().redact(message),
        ));
    }
    Ok((
        json!({ "behavior": "allow", "updatedInput": tool_input }).to_string(),
        false,
    ))
}

/// What the runtime decided about an engine's permission prompt.
pub(super) struct Verdict {
    pub(super) allow: bool,
    /// A person or remembered rule granted approval for this call.
    pub(super) approved: bool,
    pub(super) message: Option<String>,
}

/// One call put to the gate. A tool Aether owns fills in its own argument and
/// resources so a remembered rule matches the same way it does on the API
/// path; a call the engine ran itself can only offer what the prompt carried.
pub(super) struct GateSubject<'a> {
    pub(super) native_call: Option<ToolCallId>,
    provider_call_id: Option<&'a str>,
    pub(super) tool: &'a str,
    pub(super) input: &'a Value,
    /// The tool's own class; `class` is it raised by what the input does.
    pub(super) declared: SideEffectClass,
    pub(super) class: SideEffectClass,
    pub(super) argument: Option<String>,
    pub(super) resources: Vec<ResourceKey>,
    /// Whether `resources` is the whole truth; false fails the gate closed.
    pub(super) resources_known: bool,
}

impl<'a> GateSubject<'a> {
    /// What is known about a call Aether did not run: what the prompt's
    /// payload names, and nothing more.
    pub(super) fn from_prompt(
        runtime: &Arc<Runtime>,
        ctx: &TurnCtx,
        tool: &'a str,
        input: &'a Value,
        declared: SideEffectClass,
        provider_call_id: Option<&'a str>,
    ) -> Result<Self> {
        // Derived through the very functions the built-in tools use, so a
        // rule matches the same call on either path. `None` means nothing
        // path-shaped and not a shell: unknown, so the gate fails closed.
        let resources = permission_resources(&tool_context(runtime, ctx), tool, input);
        Ok(Self {
            native_call: crate::tool_interruption::native_call_id(
                runtime,
                ctx.agent.id,
                provider_call_id,
            )?,
            provider_call_id,
            tool,
            input,
            declared,
            class: gated_class(declared, input),
            argument: permission_argument(input),
            resources_known: resources.is_some(),
            resources: resources.unwrap_or_default(),
        })
    }
}

/// The class to record for a call the engine ran itself. Aether's own tools
/// reach the engine through the bridge under an `mcp__aether__` prefix, so
/// the log records the class Aether gated, falling back to inference from
/// the name for tools Aether does not know.
pub(super) fn engine_call_class(
    runtime: &Runtime,
    agent: aether_core::id::AgentId,
    name: &str,
    input: &Value,
) -> Result<SideEffectClass> {
    // The contract tells the model both forms (`aether-engine`'s
    // `contract.rs`), so the dotted one has to be stripped too or the class
    // the gate used and the class the log records disagree.
    let bare = bridge_tool_name(name);
    let declared = match runtime.tools.get(bare) {
        Some(tool) => tool.descriptor().side_effect,
        None => return Ok(gated_class(side_effect_of(name), input)),
    };
    runtime.tool_call_class(agent, bare, input, declared)
}

pub(super) fn bridge_tool_name(name: &str) -> &str {
    name.strip_prefix("mcp__aether__")
        .or_else(|| name.strip_prefix("mcp__aether."))
        .or_else(|| name.strip_prefix("aether__"))
        .or_else(|| name.strip_prefix("aether."))
        .unwrap_or(name)
}

/// Allow silently when the agent's policy does not require approval for the
/// class; otherwise raise an approval and wait for a person. `asker_gone`
/// completes when the engine can no longer take the answer.
pub(super) async fn permission_verdict(
    runtime: &Arc<Runtime>,
    ctx: &TurnCtx,
    gate: GateSubject<'_>,
    cancel: &CancellationToken,
    may_ask: bool,
    asker_gone: impl std::future::Future<Output = ()>,
) -> Result<Verdict> {
    let GateSubject {
        native_call,
        provider_call_id,
        tool: tool_name,
        input: tool_input,
        declared,
        class,
        argument,
        resources,
        resources_known,
    } = gate;
    let allow = |approved| Verdict {
        allow: true,
        approved,
        message: None,
    };
    let refuse = |msg: &str| Verdict {
        allow: false,
        approved: false,
        message: Some(msg.to_owned()),
    };
    let deny = |msg: &str| -> Result<Verdict> {
        if let Some(call) = native_call {
            runtime.apply(Commit::new().event(ctx.draft(EventKind::ToolDenied {
                call,
                reason: msg.to_owned(),
            })))?;
        } else if let Some(provider_call_id) = provider_call_id {
            // Claude's bridge can beat its stdout tool announcement. Keep the
            // exact identity until that announcement can close the denied call.
            runtime.apply(Commit::new().event(ctx.draft(EventKind::Custom {
                name: crate::tool_interruption::NATIVE_DENIED.into(),
                payload: json!({"provider_call_id": provider_call_id, "reason": msg}),
            })))?;
        }
        Ok(refuse(msg))
    };
    if !runtime.tool_needs_approval(&ctx.agent, tool_name, declared, class)? {
        return Ok(allow(false));
    }
    let approval = ApprovalRequest {
        id: ApprovalId::new(),
        agent_id: ctx.agent.id,
        task_id: ctx.task.as_ref().map(|t| t.id),
        call_id: native_call.unwrap_or_else(ToolCallId::new),
        tool: tool_name.to_owned(),
        description: describe_permission(tool_name, tool_input),
        argument: argument.clone(),
        resources: resources.clone(),
        side_effect: class,
        requested_at: now(),
        status: ApprovalStatus::Pending,
    };
    let subject = approval::subject_of(tool_name, argument, &resources, resources_known);
    let rule_ctx = runtime.rule_context(ctx.agent.id)?;
    if let Gate::Remembered {
        rule,
        decision,
        note,
    } = runtime.gate_call(true, &subject, &rule_ctx)?
    {
        let mut commit = Commit::new();
        approval::remembered_commit(
            &mut commit,
            |kind| ctx.draft(kind),
            &approval,
            rule,
            decision,
            note.clone(),
        );
        runtime.apply(commit)?;
        return match decision {
            ApprovalDecision::Approved => Ok(allow(true)),
            ApprovalDecision::Denied => deny(&approval::describe_denial(rule, note.as_deref())),
        };
    }
    // A turn whose end is already recorded may not authorize new work in
    // itself, and an approval wait is unbounded - awaiting one here would
    // suspend the wind-down for as long as nobody answers.
    if !may_ask {
        return Ok(refuse(TURN_IS_OVER));
    }
    // Subscribe before committing so the resolution cannot slip past us.
    let mut rx = runtime.subscribe();
    runtime.apply(
        Commit::new()
            .event(ctx.draft(EventKind::ApprovalRequested {
                approval: approval.id,
                call: approval.call_id,
                tool: tool_name.to_owned(),
                description: approval.description.clone(),
                argument: approval.argument.clone(),
                side_effect: class,
            }))
            .mutate(Mutation::PutApproval(approval.clone())),
    )?;
    // From here the wait owns the approval: however it ends, it is answered
    // or expired, never left pending for a later turn to grant.
    let mut open = OpenApproval {
        runtime,
        id: approval.id,
        open: true,
    };
    tokio::pin!(asker_gone);
    let answer = loop {
        tokio::select! {
            msg = rx.recv() => match msg {
                Ok(BusMessage::Event(e)) => {
                    if let EventKind::ApprovalResolved { approval: id, decision, note, .. } = &e.kind
                        && *id == approval.id
                    {
                        break (*decision, note.clone());
                    }
                }
                Ok(BusMessage::Delta { .. }) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if let Some(a) = runtime.store.approval(approval.id)?
                        && let ApprovalStatus::Resolved { decision, note, .. } = a.status
                    {
                        break (decision, note);
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(refuse("runtime shutting down")),
            },
            _ = cancel.cancelled() => {
                open.open = false;
                return match runtime.expire_approval(approval.id, "interrupted or cancelled")? {
                    Some(ApprovalStatus::Resolved { decision: ApprovalDecision::Denied, note, .. }) => {
                        deny(note.as_deref().unwrap_or("denied by the operator"))
                    }
                    _ => Ok(refuse("cancelled")),
                };
            },
            () = &mut asker_gone => {
                // Nobody is left to act on an answer, so none may be given.
                open.open = false;
                runtime.expire_approval(approval.id, "the engine stopped waiting for an answer")?;
                return Ok(refuse("the engine exited while the approval was pending"));
            },
        }
    };
    open.open = false;
    match answer {
        (ApprovalDecision::Approved, _) => Ok(allow(true)),
        (ApprovalDecision::Denied, note) => {
            deny(note.as_deref().unwrap_or("denied by the operator"))
        }
    }
}

/// An approval a wait raised and has not seen answered. Dropping it open -
/// the turn failed or was dropped mid-wait - expires the approval.
struct OpenApproval<'a> {
    runtime: &'a Arc<Runtime>,
    id: ApprovalId,
    open: bool,
}

impl Drop for OpenApproval<'_> {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        // Drop cannot return the error; the agent's end or restart recovery
        // expires what this could not.
        if let Err(error) = self
            .runtime
            .expire_approval(self.id, "its wait was abandoned")
        {
            tracing::error!(approval = %self.id, %error, "could not expire an abandoned approval");
        }
    }
}

/// What the person sees on the approval card: the command itself when
/// there is one, and the engine's reason for asking.
/// The argument a person would write a rule about: a shell's command, the
/// path a file tool names, else what the call is keyed on (url, pattern,
/// query). `None` leaves any argument-scoped deny unevaluable, so the gate
/// asks rather than letting a broad allow decide.
pub(super) fn permission_argument(input: &Value) -> Option<String> {
    [
        "command",
        "file_path",
        "path",
        "notebook_path",
        "url",
        "pattern",
        "query",
    ]
    .iter()
    .find_map(|field| input.get(*field).and_then(Value::as_str))
    .map(str::to_owned)
}

/// What an engine's call touches, derived through the very functions the
/// built-in tools use so a rule matches the same call on either path.
/// `None` means unknown - the payload said nothing we could key on - and a
/// subject built from it fails closed.
pub(super) fn permission_resources(
    tools: &ToolContext,
    tool_name: &str,
    input: &Value,
) -> Option<Vec<ResourceKey>> {
    let paths: Vec<ResourceKey> = ["file_path", "path", "notebook_path"]
        .iter()
        .filter_map(|field| input.get(*field).and_then(Value::as_str))
        .flat_map(|p| aether_tools::fs::resource_paths(tools, p))
        .map(ResourceKey::file)
        .collect();
    if !paths.is_empty() {
        return Some(paths);
    }
    if side_effect_of(tool_name) == SideEffectClass::Mutation
        && input.get("command").and_then(Value::as_str).is_some()
    {
        let keys = aether_tools::shell_resources(tools);
        // Never a known-empty set: nothing derived means unknown, not "touches nothing".
        return (!keys.is_empty()).then_some(keys);
    }
    None
}

fn describe_permission(tool: &str, input: &Value) -> String {
    let mut text = match input.get("command").and_then(Value::as_str) {
        Some(command) => format!("{tool}: {}", truncate(command, 200)),
        None => format!("{tool} {}", truncate(&input.to_string(), 300)),
    };
    if let Some(reason) = input
        .get("reason")
        .and_then(Value::as_str)
        .filter(|r| !r.trim().is_empty())
    {
        text.push_str(&format!(" · {}", truncate(reason, 160)));
    }
    text
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        format!("{}…", text.chars().take(max).collect::<String>())
    }
}
