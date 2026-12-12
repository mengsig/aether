# Aether coordination tools

An agent created with `leaf: true` cannot delegate children. Aether omits
delegation, fleet, task-listing, model-listing, and schedule tools from both
native and API model tool lists, and `swarm_playbook`, which is for the lead,
and `notify`, which reaches the operator on the parent's behalf. A
delegated leaf keeps `send_message`, `inspect_state` and `list_peers`, so
workers can coordinate with each other. `leaf` is set at creation and cannot be
changed on a live agent. A root agent has no peers, so it is not offered
`list_peers`.

API agents receive these tools through the model tool catalog. CLI engines
receive them through MCP server `aether`; deferred catalogs use the engine's
native tool discovery. The schemas in `aether-tools/src/builtin/harness.rs`
`inspection.rs` and `schedules.rs` define the accepted arguments.

| Workflow | Tools | Behavior |
|---|---|---|
| Discover models | `list_models` | Configured provider/model IDs, context window and compaction threshold, supported effort, availability and a `tier` (`fast`, `balanced`, `strong`, `frontier`, or null) per model. Pick by tier, not name; see the model tiers note in [configuration](configuration.md). |
| Inspect current state | `inspect_state` | Own agent/task, model, effort, context (`tokens`, `window`, `compaction_threshold_tokens`, `used_percent` of the window, `compaction_threshold_used_percent`), limits, concurrency and compaction policy (`compaction.threshold_tokens`, and `compaction.agent_threshold_tokens`: the agent's own `compaction_tokens`, or null). Limits sit beside `remaining_token_budget`: `cost_budget` (USD or null), `subtree_cost_spent_usd` and `subtree_cost_is_a_floor` (the agent plus its descendants; a floor when some invocations are unpriced), `max_turns` (or null) with `turns_taken`, and `deadline` (RFC 3339 or null) with `deadline_minutes_left` (rounded up; 0 once passed, or null). The agent is also warned in its inbox before its deadline ([deadline warnings](protocol.md#deadline-warnings)). |
| Retrieve stored output | `read_artifact` | Scoped UTF-8 text pages with byte offsets and continuation cursors; available to API agents and CLI engines. |
| Inspect delegated work | `list_agents`, `list_tasks`, `read_task` | Scoped metadata pages and bounded task/result reads, including completed descendants. |
| Delegate | `delegate` | Creates a tracked child and task; requires explicit `model` (`provider/model`) and `effort`; neither is inherited. Returned agent and task IDs are different identifiers. `workspace_mode` selects a shared workspace (the default) or an isolated Git worktree. `host_context` (`full` or `lean`) is inherited from the parent when omitted; see [lean host context](engines.md#lean-host-context). |
| Integrate a child workspace | `integrate_workspace` | Applies an isolated child's changes to its parent's workspace after the child finishes, with conflict checks. The child workspace is retained. |
| Steer | `send_message` | Messages an agent; `subtree=true` also delivers to its live descendants. A delegated agent reaches its parent's subtree and its own ancestors; a `subtree=true` message only its parent's subtree. Root agents are not limited. |
| Coordinate with peers | `list_peers` | The other agents the caller's parent delegated: id, name, role, status, task and a short objective. Offered to delegated agents only. |
| Run a swarm | `swarm_playbook` | How a lead plans disjoint tasks, delegates leaf workers in isolated workspaces, how peers coordinate, and how the lead integrates in plan order. Offered to agents that may delegate, not to leaves. |
| Stop work | `cancel_agent` | Cancels an agent and its live descendants through runtime authority checks. |
| Return a result | `complete_task`, `fail_task` | Settles the assigned task with a summary or error and optional structured data. |
| Wait or ask | `wait_for`, `ask_user` | Durable waits for tasks/messages/time, or a question for the person. |
| Notify the operator | `notify` | Posts to the [notification center](tui.md#notification-center) without waiting; the answer arrives later in the inbox. Not offered to leaves. |
| Preserve knowledge | `remember`, `request_checkpoint` | Stores reusable knowledge or requests validated context compaction. |
| Repeat work | `create_schedule`, `list_schedules`, `update_schedule` | Durable interval/cron triggers, delivery history, pause/resume/cancel. |

`complete_task` and `fail_task` do not look at the caller's own children. A
parent that settles its task while a child it delegated with `wait=false` is
still running leaves that child running: it is not cancelled and the reply
gives no warning. The child ends when its own task settles, when its turn,
token, cost or deadline limit stops it, or when someone cancels it, for example
with `aether cancel` on the parent, which still cancels its live descendants
after the parent has ended. Wait for or cancel every child before settling.

`delegate` takes an optional `idempotency_key` (1-128 bytes of printable
ASCII, no spaces) for a call that must not run twice. A caller that never saw
the reply, for example because its client timed out, repeats the call with the
same key and the same arguments: the reply names the child the first call
created, with `"replayed": true`, and creates nothing. `wait` is not part of the
comparison, and a replay waits only on a child that has not finished. The same
key with any other argument changed is refused. Keys are scoped to the calling
agent, so two agents may use the same word, and are stored in the daemon's
database with the other submission keys, across restarts, normally for seven
days. The store prunes submission keys down to 100,000 in all, so a busy
daemon can evict a key sooner; a repeat after that creates a new child. The
reply to a keyed call echoes the key.

`delegate` takes `references`, a list of `{path, kind, label}` with `kind`
`image` or `file`, and `inherit_references: true`, which passes on the
caller's own task references (never its context). A named path must lie in
the caller's workspace or allowed paths, after symlinks resolve, or be one of
its task's references. Each is checked when the child is created: readable, a
regular file, an image a PNG, JPEG, GIF or WebP of at most 3.75 MiB, a file at
most 16 MiB, and per task at most 16 references, 8 images and 6 MiB of
images. Anything else refuses the call and names the reference. The child's
assignment lists each reference with its path, size and SHA-256. A vision
model gets the images as pictures before it starts and on every later turn:
on the API path every request opens with them, and an engine is sent them
with the assignment whenever its session does not hold it, such as after a
compaction. The images are copies stored by digest, so a later edit of the
file does not change what the child sees. The reply counts the references
and warns when the child's model takes no images.

Delegation has no depth limit: a child may delegate again, as long as its
parent is not a leaf, to any number of generations. Only the `leaf` flag, a
`concurrency` cap on the descendants running at once, the daemon's global
concurrency limit and each agent's budgets bound a chain.

`complete_task` and `fail_task` bound their payloads and refuse an oversized
or malformed one with a tool error that names the field; the task stays open
and the agent may retry. `summary` and `error` are at most 256 KiB (262144
bytes). `structured`, when present, must be a JSON object (not an array, a string
or a number; `null` counts as omitted and sends none) of at most 1 MiB serialized. Put
bulk output in an artifact and reference it from the summary.

The protocol `create_agent` command also requires explicit `config.effort` whenever
`parent` is set: `low`, `medium`, `high`, `xhigh` or `max`. Missing effort is refused
before creating an agent or task. Roots may omit effort and use the model default;
restart and wake preserve the existing agent’s recorded effort.

`wait_for(wake_at=...)` schedules one timezone-qualified wake within one year;
messages may wake the agent sooner. Recurrence uses `create_schedule` with
`every_seconds` (at least 60) or a five-field `cron` expression and optional IANA `timezone`.
Use `max_deliveries` to bound recurrence. A busy target skips the occurrence
by default; `busy="queue_one"` delivers anyway but never stacks a second unread
trigger. Trigger delivery does not imply task completion; inspect results and
delivery history separately.

One-shot `delegate` is classified as read-only for approvals. Its child joins
the caller's subtree and run budget. Admission applies the caller's current
delegation policy, keeps its registered tool exposure, and checks that the
child's scope and network access stay within the caller's. The child keeps
the caller's approval gates, so an engine that cannot enforce them is refused.
The runtime rechecks inherited approvals before a stored child runs again.

`create_schedule` with `spawn` in place of `target` starts a child of the
caller on each occurrence. `spawn` takes `delegate`'s arguments for the child:
`role`, `objective`, `model` and `effort`, and optionally `name`,
`instructions`, `leaf`, `host_context: "lean"`, `workspace_root`,
`allowed_paths` and `network`. Each occurrence is that `delegate` call made
with `wait=false`, admitted by the same code:

- The child joins the caller's run as its child. It counts against the
  caller's delegation policy and `max_parallel`, starts in the caller's scope
  as it is when the occurrence fires, inherits its cost budget, deadline,
  approval policy and host context, and reports to the caller's inbox. Its
  messaging reach is a child's. The creator needs access to `delegate` at
  creation and at firing. If the creator requires approvals, the child must
  run on an engine that can enforce them.
- Creating or resuming a spawn schedule needs approval if the creator's
  policy gates mutations. The decision authorizes recurring delegation until
  the schedule is paused or ends. Each occurrence can create a child without
  a new call from the creator.
- Creating the schedule is refused when the same `delegate` call would be
  refused now, and the error carries `delegate`'s refusal. That includes a
  caller already at `max_parallel`. It is also refused while the latest probe
  of the template's engine failed; the daemon then probes that engine again
  in the background, so a later call can succeed. The check is repeated as
  the schedule is written, so a caller whose model, scope or policy changes
  meanwhile is refused and creates it again.
- A call that is refused later ends the schedule, with the refusal as its
  error: a tightened policy, a narrowed scope, a template path that has come
  to lead outside the creator's workspace through a symlink, a spent
  `[scheduler] run_budget_usd`, loss of access to `delegate`, a creator that
  is being cancelled, or an engine that cannot enforce the child's approvals
  or network policy.
- An occurrence is skipped, and the schedule stays active, while its previous
  child, a restart of it or anything beneath either is live, while the
  creator is paused, and while the creator is at `max_parallel`. Skipped
  occurrences do not count against `max_deliveries`.
- An occurrence whose engine cannot be launched, because it is unavailable in
  the daemon or its latest probe failed, is not decided on that old result.
  It stays due for the moment the daemon takes to probe the engine again in
  the background, then runs if the probe passed and is skipped if it did not.
- The schedule ends when its creator does, at its next occurrence, and cannot
  be resumed afterwards. The creator, or an operator, pauses, resumes and
  cancels it with `update_schedule` like any timer.
- The schedule is not something a bare `wait_for` can wait on: a creator with
  nothing else pending waits with `timeout_seconds` or `wake_at`, or on a
  child's task once one exists.

A template carries nothing that belongs to a single `delegate` call: no
`reason`, so it can name the caller's own frontier-tier model only where the
caller's delegation policy names that model, and no isolated workspace,
references or budgets of its own. Delegate directly for those. The provider's
credentials are checked when the schedule is created and not again per
occurrence. Timers that start a fresh root run per occurrence stay
operator-only (`aether schedule create --objective`).

`remember` takes a `scope`: `repository` (the default; the agent's own scope
when it has no repository), `global`, `role` (agents with the caller's role,
in any repository), `agent` (only the caller), or `subtree` (the caller and
every agent beneath it, up to eight generations down). A subtree memory is
always rooted at the caller. Repository notes committed under
`.aether/knowledge/<role>/` reach only agents of that role family in the
repository: the role named by the directory and every role that extends it at
a dot, so a note in `team/` reaches `team.lead`. Role directories are one
level deep. They filter relevance; they are not access control.

`notify` posts a notification without ending the turn, unlike `ask_user`. It
takes a one-line `title`, a `kind` (`question`, `blocker`, `decision`,
`outcome`, or `info`, the default), a short Markdown `body`, and optionally a
`key`, a `link`, up to 8 `actions` (`{id, label}`) and `free_text: true` when a
typed answer is welcome. Posting again under the same `key` updates that
notification instead of adding one; `resolve: true` with only the `key` resolves
it. When the operator answers, the agent receives an inbox trigger with source
`notification` and a payload holding the notification id, its `key` and
`title`, the chosen `action` and its `label`, and any `text`; a waiting agent
wakes for it. A post over a limit fails the call with the limit named.

Native file, command and web capabilities remain available through the CLI
engine. Aether owns coordination; a native subagent is not a tracked Aether
child. Tool exposure and scope settings still apply to each agent, except that
`send_message`, `wait_for` and `ask_user` are always offered: no exposure takes
away the way to ask.

### Asking your parent

A delegated agent asks its parent with `send_message` to the parent, then
`wait_for(message_from=<parent>)`. A message from a descendant that is waiting
on a reply from the recipient reaches the recipient at once, and so does any
message from the agent owning a task the recipient waits on; the interrupted
wait is restored after its turn. Any other message from a child waits until the
parent's condition is met. This holds for a parked wait and for one an engine
holds inside its turn for live background jobs; a held wait that ends before
the answer says so. Such a held wait's reply also says that the turn's end
returns the agent to it unless it settles its task or waits for something
else, so a parent that only acknowledges a child's report goes back to
waiting on the child. The same holds for an engine-held `wait_for` that an
urgent message ends, but not for one its job or its deadline ended. Any new
wait the agent starts replaces the one kept for the turn's end. Only the look
that ended the wait decides whether it is kept: a wait an urgent item cut
short stays kept even if the item stops being urgent before the reply, as a
question does once its asker stops waiting, and an urgent item arriving after
an ordinary message ended the wait keeps nothing. The turn's end parks again
only on the part still unmet, so an answer the turn took in is not awaited
again. A store read that fails while deciding is an error, never "not yet".

`wait_for` refuses at once a wait on the caller's own task or on an ancestor's
task, which cannot finish while the caller waits. A child may wait for a
message from a parent that waits on its task: the scheduler's next pass finds
the cycle, parked or held by an engine, and ends the waits on a task in it with
a notice naming who waits on whom, so the parent can answer or cancel; the
child keeps waiting. A cycle of message waits alone ends every wait in it. A
wait that would close a cycle with an agent below the caller, such as the
parent waiting on that task again before answering, is refused. A wait a cycle
ends is not restored after the turn, which would rebuild the cycle. A cycle
is judged over every wait at once: a parent waiting on any one of several
children (`any` or `at_least`) is as stuck as one waiting on all of them when
each child waits for its message, and its notice names every link of the
cycles it ends. A part of a wait already met, such as a passed deadline or a
finished task, never makes it stuck; a deadline still to come is a timeout a
cycle ends early, except inside `all`, where it only delays the wait. A
`wait_for` an engine holds while a background job of its turn runs is in no
cycle, since the job's end ends it. The cycle check for `wait_for` follows only
unmet dependencies. It skips tasks named only by branches already met by inbox
items or deadlines, and uses only tasks in the remaining condition to classify
urgent messages. An unreadable wait elsewhere never fails the check. A scheduler
pass that cannot read a wait reports the problem, leaves that wait out as if
its agent could act, and still ends every cycle that does not run through it. No
count caps questions. In a headless tree, `ask_user` returns an error asking
the agent to decide and state its assumption. In a watched tree, each
`ask_user` is its own question under its own sequence, never
refused for being a second: one asked while an engine holds a native wait for
live background jobs is recorded and the held wait is kept. A question beside
a call awaiting approval is recorded too, and its answer is read once the
approval is settled; one asked after the turn settled its task keeps the asker
alive for the answer. A wait for a
question hears only what arrived after it was asked, and an answer addressed
to one question never answers another. When a held wait ends, its reply lists
the questions still unanswered.

### Delegated models

Choose a tier that fits the work. A child can use any tier by default,
including tiers above the caller's. A policy can list allowed `workers`
or, with an empty worker list, set a ceiling with `default_tier`. Exempt
roles skip worker limits and use the models in `exempt_models` when that
list is set. An empty `exempt_models` list allows any model for those roles.
Delegating to the caller's own frontier model requires a `reason` unless
the policy names that model for the child's role.

Pass `fallbacks` to `delegate` as an ordered array of `provider/model` IDs.
The child tries its primary model first when available, then uses the
fallbacks in order when a provider cannot carry the turn. The caller's
delegation policy applies to every model at the requested effort. If any
link is refused, the reply names it and the child is never created.

A policy with `require_independent_vendor: true` requires every link,
including the primary, to have a known vendor different from the caller's
configured primary model. The check treats Codex and GPT as OpenAI models
and Claude Code and Claude as Anthropic models, using the registry's engine
and model family declarations.

A fresh quota report showing zero headroom for the primary provider adds a
warning to the successful reply. Use `inspect_state`
from the child to see its configured `model` and ordered `fallbacks`. Omitting
`fallbacks` leaves the child with just its primary model.

### Delegated workspaces

`delegate` defaults to `workspace_mode="shared"`, preserving the existing
workspace and delegation behavior. Set `workspace_mode="isolated"` to give the
child a separate Git worktree. The optional `workspace_root` names the source
Git repository; when omitted, Aether uses the parent's workspace root. The
source must be a Git top-level directory within the parent's scope. An
isolated child can delegate again, choosing a shared or isolated workspace for
each of its own children. Isolated delegation currently requires the host
execution backend; the container backend cannot access a linked worktree's Git
metadata outside its workspace mount.
An isolated child's additional path grants must resolve inside its snapshot.

An isolated child sees a snapshot of the source workspace at delegation time.
The snapshot includes tracked working-tree content (including staged,
unstaged, and deleted paths) and nonignored untracked files. Ignored files are
excluded. Sparse checkouts, unresolved merges, and submodules are refused
because a working-tree snapshot of them would be incomplete or ambiguous.
Snapshot content is written to the local repository's Git object database and
kept reachable by a managed ref, including any nonignored untracked files.
Its worktree and task result remain available when the child finishes or fails.
Completion wakes a waiting parent independently of integration: the parent
can inspect the result and changes before calling
`integrate_workspace({"child_agent_id":"agt_..."})`. Integration is an explicit
parent action and refuses conflicts with edits made in the parent since the
snapshot. It copies resulting file changes, including committed changes in the
child; it does not transplant the child's Git commits or branch history. It
copies only changes present in the child's own worktree, so the child may
leave a completed isolated grandchild's result unintegrated. That grandchild's
worktree remains available for later inspection or integration.

Integration does not reset or check out over the parent's working tree. The
worktree is retained after integration for inspection and must be removed
deliberately when no longer needed. An operator can do the same from the
command line with `aether workspace diff|integrate|discard AGENT` (see
[workspace review](protocol.md#workspace-review)); the operator's integration
runs the same conflict check as the tool. Replaced regular files keep their read and
write permissions, while Git's executable setting controls execution;
setuid, setgid, and sticky bits are cleared. New integrated files are
owner-only (`0600`, or `0700` when executable). Change permissions explicitly
if others need access. Aether serializes its own integrations and checks the
parent's paths before applying changes. Each file replacement is atomic, but
the set of changes is not. An interrupted integration can leave some files
applied, and a retry rechecks the paths using its retained journal. Concurrent
native tools or other processes do not honor Aether's integration lock, so
keep the destination workspace free of other writes while integration applies.

After preserving the result and making the child worktree clean, use
`git -C <source> worktree remove -- <child-worktree>` to remove it; Git refuses
dirty worktrees without `--force`. The matching private metadata directory and
`refs/aether/workspaces/<id>` (and `refs/aether/integrations/<id>` after an
integration) also remain until explicitly removed. Keep them while you may
need to inspect or retry integration. Storage GC removes a clean, saved child
worktree on its own once the child has stopped and its parent has ended or its
source checkout is gone, and prunes the source repository's worktree list; see
[storage](configuration.md#storage).

Worktrees prevent ordinary concurrent edits from landing in the same working
directory. They are not a filesystem sandbox: native CLI tools can access
paths outside their worktree when their permissions allow it. Keep using
approval and execution policies appropriate for the repository. Worktrees do
not isolate external resources such as ports, databases, or services.

### Waiting for native background work

When a CLI has reported live background jobs, `wait_for` keeps that session
and its jobs alive. The MCP call remains pending until a native job finishes,
an inbox message arrives, the requested task condition is satisfied, or its
deadline expires. This is event-driven: no log polling or model check-ins are
needed. A native completion can wake it before the requested task condition.
The deadline ends the wait, not the background job; use native stop tools or
explicit agent cancellation to stop work.

`ask_user` and `delegate(wait=true)` keep the jobs attached the same way. A
held `delegate` returns when the task finishes, at the
`[scheduler] wait_timeout_minutes` check-in, or when an urgent message
arrives (the user, the parent, or a child that failed); its reply says which.

While it waits, the agent hands its engine turn/concurrency slot to others,
so a delegated child can run under a one-slot limit; it takes a slot back
before it continues. The wait is not a separately parked, restart-durable
native process. Cancelling the agent or shutting down the daemon still stops
its engine and attached jobs. Do not use detached `nohup`/`setsid` processes
to evade that ownership. Without native jobs, the usual durable Aether wait
and bounded engine parking apply.

An interrupted `mcp__aether__wait_for` is safe to retry after restart. Mutating
native calls require inspection on the same host boot when a person watches the
tree (one the TUI started); a headless agent after a Linux daemon restart, and
any agent after a confirmed Linux host reboot, is instead woken to re-check partial effects before retrying,
and its quarantine keys are released. See [restart recovery](../ARCHITECTURE.md#safety-accounting-and-storage).

## Bounded state retrieval

`inspect_state` describes the current agent. Use `list_agents` and `list_tasks`
for delegated work (agent rows include model and configured effort): each defaults to ten entries and allows at most 25. Pass
`next_after` as `after` for the next page. Lists reflect current state and include
settled work; agents outside the caller's delegated subtree are excluded.

`list_peers` pages the same way. Its rows are the caller's siblings, the caller
excluded; a message from one wakes a sibling waiting on its inbox or on
`wait_for(message_from=...)` for that sender.

`read_task` returns a character page of the serialized task record, including
its result and structured data. It defaults to 2,000 characters and allows at
most 8,192. For subsequent pages pass both `next_offset` and `revision` from the
response. A changed record produces an error requiring a restart at offset zero;
this prevents concatenating pages from different task versions. Individual
pages need not be complete JSON documents. Completion/failure details also
arrive through the inbox.

The task's `own_usage` covers its own tagged work; `delegated_usage` covers
visible descendant tasks, stopping at tasks outside the caller's scope. Either
field is omitted if the required event history has expired. Usage changes also
change the revision.

This inventory does not prove ordinary-language reliability or provider
steering parity; those acceptance checks remain open
([known limitations](known-limitations.md)).

## Retrieving complete output

`read_artifact(id, offset=0, limit=8192)` reads text artifacts produced by the
caller or its delegated descendants. Offsets are zero-based **byte** offsets;
limits are 4–8192 bytes. Pages end on UTF-8 character boundaries. Pass the
returned `next_offset` until it is null. Unknown, unrelated, missing, evicted,
and non-UTF-8 content produce explicit errors. Reading a page seeks to that
range in disk storage; it does not load the entire artifact.

## API shell sessions

Direct API agents receive `bash`, `shell_output`, `shell_processes`,
`shell_stop`, and `write_stdin`. CLI engines retain their native shell and
file tools; these Aether workspace tools are not added to their MCP catalog.
A native call that never returns is bounded at 15 minutes without a sign of
life; see [Tool calls that never return](engines.md#tool-calls-that-never-return).

Every shell command writes combined stdout/stderr to a private, randomly named
`.aether-shell-*/output.log` file in the agent's temp directory, so a finished
workspace stays clean for GC. Without an agent temp directory the file is in the
working directory instead, beside a `.gitignore` that keeps the repository clean.
Tool results include `output_path`; use `read_file` line windows, `grep`,
`tail`, or `dd` through `bash` to retrieve the relevant part (container
commands reach it through `read_file`). Logs preserve raw bytes, including
terminal control sequences. A foreground log is capped at 256 MiB and ends
with a truncation marker when the command wrote more. Logs survive process
exit, stop, and handle cleanup, and remain until removed. They are files, not
subject to artifact retention.

Large foreground results also keep an immutable artifact copy for the inspector,
export, and `read_artifact`. These copies stream to disk without buffering the
whole log. Copies are hashed during streaming and deduplicated against existing
artifacts. Artifact retention applies to those copies.

`shell_output` returns at most 24,000 raw output bytes per page and reports
`pending_bytes` after that page. Keep reading while it is nonzero, even if
`running` is false. Earlier pages remain in the output log. Capture failures
stop the process and are reported explicitly; output is no longer discarded
when it crosses the former 1 MiB buffer limit.

Start an interactive session with:

```json
{"command":"bash --noprofile --norc", "tty":true}
```

`tty:true` implies background execution and returns a `process_id`. Send input
with `write_stdin({"process_id":"...", "chars":"pwd\n"})`, then read the
response with `shell_output`. Control characters can be sent the same way.
The terminal starts at 80 columns by 24 rows. Writes accept at most 8192 UTF-8
bytes and have a five-second deadline; partial writes report how many bytes
were accepted. Use `shell_stop` to end the session. Writes are mutating shell
operations, with normal approval/resource checks; only the owning agent can
write or stop the process. Both host and container backends support terminals.
The shell git guard checks the command that starts a session, not input typed
with `write_stdin`.

## API filesystem tools

`read_file`, `edit_file`, and `write_file` accept regular files only; pipes,
sockets, directories, and devices return a clear error before being opened.
`write_file` still creates missing files and parent directories. Symlinks are
resolved within the agent's permitted workspace and paths before these checks.
`grep` accepts a regular file or a directory, skipping special entries during
recursive search. Each displayed match keeps its path, line, and column.
`[...]` marks elided line text. `grep` and `glob` collect at most 30,000 bytes
of result rows and report when the preview is capped. The `grep` match count
is the number of matches shown. `glob` keeps the newest paths and counts all
matches found by the traversal.

`list_dir` requires a directory and lists entries without opening their
contents. Native engines keep their own filesystem tools.
