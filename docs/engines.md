# Engines

An **engine** is an official CLI that runs inference under the person's own
subscription login. Aether ships two, Claude Code and Codex, and the `Engine`
trait is the contract any other CLI implements — Gemini CLI, OpenCode, your
own. This page is that contract, with a worked third-party example.

An engine owns the model loop and its own built-in tools. Aether stays the
authority on tasks, delegation, waits, events, approvals and cost: it hands
the engine one prompt per turn, exposes its harness tools over MCP, records
everything the engine streams back, and resumes the engine's session next
turn. An engine keeps its conversation session, while Aether supplies the shared
dynamic state on every turn without supplying a default coding policy. Native
engines own automatic compaction. Explicit checkpoints and cross-provider
handoffs still validate a checkpoint before replacing a session.

The optional `[model].profiles` coding guidance applies only to API models.
Native Claude and Codex agents retain their own guidance even when profiles
are enabled globally; task instructions and Aether orchestration tools remain
available.

The task assignment tells its owner to finish with `complete_task` or
`fail_task`. A one-shot agent with no live children can also complete its
task by ending the turn with a nonblank prose answer. With live children,
Aether sends one completion reminder first if another turn is available.
An implicit completion records the final answer with
`"ended_without_completion": true` (1.5.1 and 1.5.2 wrote it as
`"implicit": true`, which is still read) and labels the completion as
implicit in the creator's inbox prompt. The worker then reaches its terminal
`Completed` state. Its parent or task creator can send a follow-up to resume
the same conversation; no new task is opened. The completed task keeps its
result.
The worker takes its next turn in a new process generation and reports
follow-up results with `send_message`. Processes it already handed to an
ancestor stay with the ancestor.

Both native and API agents follow this rule. Aether uses the task's state
without interpreting the prose. An outstanding wait takes precedence.
Long-lived agents get one reminder after a prose reply and then return to
waiting for input with their task open. They wait on their inbox when their
reply came while native jobs were running. Blank or unanswered worker turns
retain bounded recovery.

`aether wake AGENT_ID [MESSAGE]`, or the protocol `wake`, reopens a completed or failed agent in the same
conversation on a new task; a message is the new task's objective. The old
task keeps its result, or stays failed, and the new task's result goes to
the old task's creator, who can `wait_for` it; a live parent other than the
creator is told too. A bare wake of a failed agent resumes it without a new
task, as in 1.5.3. Past the resume window (`[retention] resume_window_days`,
30 days by default) the wake starts a new session rebuilt from the agent's
checkpoint and history, and tells the agent so: as on a model change, its
first turn folds the dropped native session's transcript into a new
checkpoint. A completed worker takes its next turn in a new process
generation. The reopened worker counts toward its parent's `max_parallel`,
ended or not. A worker whose parent already ended can still be woken by a
person, within the scope of each ended ancestor and of its nearest live one.
A subtree pause or resume also stamps or clears the completed and failed
agents beneath its root, without moving them, so a reopened worker keeps the
pause its row holds: the one that holds its live siblings, whichever
ancestors ended in between; a message that revives a completed worker keeps
that pause too. A plain pause of the worker itself lapses when it is
reopened.

Older daemons moved only live agents, so the stamp of an agent one ended,
or whose subtree one paused or resumed, may be stale. This daemon marks each
stamp it keeps with the store's writer epoch: as the agent ends, and
whenever a subtree pause or resume covers it, even one that leaves the
stamp as it was. Every commit records the event sequence it reached; an
older release advances the sequence without that record, so the next open
starts a new epoch, and every earlier mark stops counting. Nothing is
migrated, and no start reads the event history for pauses. A wake reads the
pause over an agent without a mark of the current epoch from current state
alone, and fails safe, since an older daemon may have left any finished
agent's stamp stale either way. Its nearest live ancestor's stamp is
current, so a subtree pause that ancestor carries settles every pause rooted
at it or above. Otherwise, and for the roots below that ancestor, the agent
comes back paused under the nearest of itself and its ancestors whose
subtree pause a row of its tree still records: the stamp of a live agent,
or of a completed or failed one, its own included. A pause rooted at the
agent itself counts only from its own stamp, since a plain resume lifts it
there alone. A cancelled or imported descendant's stamp never counts: it
cannot be woken, so subtree pauses and resumes pass it by. If none holds
it but the read of its tree left out a row that does not decode, that row
may be the one that records the pause, so the agent comes back held under
its parent, and the daemon logs the unreadable rows. Otherwise it runs. So
it never runs while a live agent of its tree is held by a subtree pause
rooted at one of its ancestors. A subtree pause or resume run after the
update marks the agents it covers, so it decides for them as for any other.
Running an older release again ends every mark the same way; a subtree
pause or resume after returning marks the agents it covers again.

Failing safe has a cost. An older daemon's subtree resume passed finished
agents by: one that ended while paused still records the pause the resume
lifted, and a resume of an inner agent left the outer pause recorded on the
rest of the tree. An agent beneath that pause's root then comes back held by
it, even where its live siblings run. The wake's reply, `aether wake` and
the `agent.resumed` event name the root; `aether resume ROOT --subtree`
lifts it and marks every completed or failed agent beneath, or `aether
resume AGENT_ID` lifts it for the woken agent alone. Where traces of more
than one pause remain below the live ancestor, the nearest names the hold,
which may be an inner pause an outer one has since replaced; resuming it
lifts the woken agent all the same. One case goes the other way: if an older
daemon's subtree pause passed the agent by and a plain resume then lifted
the pause's root, and no other row of the tree still records that pause, the
agent runs, as an agent created there now would.

A final answer given while native background jobs still ran (a `make ci`
started in the background, then "I'll report when it finishes") does not
complete the task. The task stays open and the agent is woken with a note
naming the task: at once when the jobs finished after the answer without the
engine answering again, and 2 minutes after the turn
(`RuntimeConfig::native_job_wake_after`) when they were still running as it
ended, since the ended turn no longer tracks them. A task gets at most 2 such
wakes, after which the usual prose completion rules apply. Long-lived agents
and answers given once every job had finished get no job wakes.

## Which tools Aether owns

Keep each engine's native web search, fetch, file, shell, and other useful
capabilities. Different native tool catalogs are expected; Aether does not
need replacement tools merely to make those catalogs identical. Web access
must follow the agent's configured network scope and the engine's permissions.
Online Codex turns inherit the native search mode, including an operator's
disabled setting. Aether disables search for offline or isolated summary turns.

Use Aether tools for operations whose state must be shared and visible across
providers: delegation, tasks, steering, waits, scheduling, and durable memory.
Native delegation, agent messaging, workflows, and scheduling are disabled
because they create state outside Aether’s tree, task lifecycle, limits, and
event accounting. Claude’s native background-shell controls (`TaskOutput` and
`TaskStop`) and code-review rendering (`ReportFindings`) remain available.
Aether supports one-shot durable wakes and recurring schedules, including an
agent's own schedule that delegates a child per occurrence; a fresh root run
per occurrence is scheduled from the CLI. Compaction is a
separate restricted invocation; its tool restrictions do not define what an
ordinary agent should be able to use.

A detected native delegation bypass stops the engine and interrupts the Aether
turn. The agent and task remain available for resumption; a durable
`engine.interrupted` event records the reason. An adapter reports this with
`EngineOutcome.interrupted`, alongside its error detail. Ordinary engine
failures retain their existing failure behavior.

For an explicitly network-denied scope on Linux, Codex runs commands in a
`codex exec-server` inside `bwrap --unshare-net`: loopback works; egress and
DNS have no route, and seccomp allows only IP, netlink and connected unix-pair
sockets (host unix or vsock listeners could proxy). Each such turn's input tells
the model only loopback is reachable; a later network-allowed turn on that thread
retracts it. Playwright's default `chrome-headless-shell` works; full Chrome's
unix-socket process singleton aborts, exactly as in Claude's sandbox.
These turns need Codex 0.159.0 or newer (its experimental `environment/add`
and per-turn `environments`) plus `bwrap` and `socat` on the daemon's `PATH`.
Aether launches both helpers by their resolved absolute paths. A missing
helper is reported with the daemon's search path. Other platforms keep Codex's
network-disabled workspace sandbox. Legacy `codex exec` cannot enforce that
scope and refuses the turn.

For a Linux Codex workspace-write sandbox, an `allowed_paths` entry adds a
writable root only when it names an existing directory. Codex can already
read regular files, including a linked worktree's Git metadata. Passing a file
as a writable root makes Codex try to mount protected children beneath it.
Aether preserves the delegated scope for its own tools, including paths that
will be created later. Delegation refuses invalid sandbox paths before it
creates the child.

Claude uses its native sandbox with a strict empty network allowlist,
no unsandboxed retries, and isolated settings/MCP configuration so inherited
exclusions cannot bypass the restriction. These Claude turns require version
2.1.219 or newer and the native sandbox dependencies; unavailable sandboxing is
a visible startup failure. Ordinary network-enabled turns retain native settings.
See [Claude's sandbox documentation](https://code.claude.com/docs/en/sandboxing)
for the Linux `bubblewrap`/`socat` dependencies and supported platforms.

Codex's Aether MCP server uses `default_tools_approval_mode="approve"` so
calls reach the authenticated bridge without a second native approval gate.
The daemon still enforces the agent's tool visibility, scope, and approval
policy before executing a bridge call. This server-specific setting does not
change native tool permissions or approval settings for other MCP servers.
See the [Codex configuration reference](https://learn.chatgpt.com/docs/config-file/config-reference)
for the native MCP approval setting.

When the bridge cannot reach a daemon it can speak with (none listens on the
socket, or the daemon is from a build with no protocol version in common),
it keeps serving rather than exiting. `initialize` succeeds, `tools/list`
offers the permission handler and an `aether_unavailable` tool whose
description says why, and every tool call returns that explanation as a tool
error: the socket, both protocol windows and the fix (`aether stop`, then
start Aether again).

A bridge that loses its daemon connection reconnects on the next call. Each
connect, the handshake included, may take 5 seconds; a refused or stalled one
is tried again after a 200 ms and then an 800 ms backoff. A call that never
reached the daemon ends, once those run out, in a `tool_transport_failed` tool
error with `retryable: true`. A call whose connection drops after it was sent
is never sent again, since the bridge cannot see the tool's side-effect class:
it ends in `tool_transport_failed` with `retryable: false`. The error names the
tool and the `cause`, never a bare "Connection closed". The daemon applies its
own class-based retries to the MCP servers behind it (see
[MCP servers](mcp-servers.md#dropped-connections)).

Claude Code can write a `result` and then keep streaming the same turn: on
2026-11-21 a tool call followed one 2 seconds later. So after a successful
Claude Code result that owes nothing, Aether keeps the engine's stdin open
for 5 seconds. If the model streams output or calls a tool in that time, the
result was not final and the turn goes on until the next result. Otherwise
stdin closes and the turn ends as before.

## Claude context windows

A context window is how much a model can work with in one request:
instructions, conversation history, tool results and its reply. Aether keeps
one figure per model in its registry and uses it to show how full an agent's
context is.

| Provider kind | Context window Aether assumes |
| --- | --- |
| Claude Code (`claude-code`) | 200,000 for every built-in model, including `default`. |
| Codex (`codex`) | 272,000 for every built-in model. |
| Hosted and local APIs | The per-model limit in the registry; `aether models` prints it. |

For Claude Code models, 200,000 is the figure Aether divides by when it shows
a context percentage. It is not a cap on the CLI session: Claude Code chooses
its own window, and its
[model documentation](https://code.claude.com/docs/en/model-config#extended-context)
says recent models can already run with a 1M window without a suffix.

Aether records the context token count Claude Code reports and divides it by
the agent's compaction threshold (256K for Claude unless `[models.compaction_tokens]`
sets another, never above the registry window). It does not read the window the
CLI reports, so the percentage in the TUI and in `inspect_state` is relative to
Aether's figures both before and after a turn. Aether does not set
`CLAUDE_CODE_DISABLE_1M_CONTEXT`, and it passes a `[1m]` model id to
`claude --model` unchanged.

### Use the 1M window

No built-in Claude Code model has a 1M window, there is no alias for one, and
Aether never turns it on by itself. To get one, add this to `providers.toml`:

```toml
[[providers.claude-code.add_models]]
id = "claude-opus-5-5[1m]"
name = "Claude Opus 5.5 (1M context)"
capabilities_from = "claude-opus-5-5"
capabilities = { context_window = 1000000 }
```

- **Where the file is.** `providers.toml` is in Aether's
  [configuration directory](configuration.md). `aether doctor` prints that
  directory on its `config` line, and reports a `providers.toml` it refuses.
  A new installation's template `providers.toml` carries this entry commented
  out; an existing file is never rewritten.
- **What the entry means.** It adds the model `claude-code/claude-opus-5-5[1m]`.
  `capabilities_from` copies the capabilities of a model the provider already
  lists (here the list price used for cost figures, the 128,000 output limit,
  and effort, thinking, vision and tool support), and `capabilities` states
  only what differs. A field stated there replaces the copied value whole, and
  an unknown field is refused. The built-in `claude-opus-5-5` and its `opus`
  alias stay at 200,000.
- **Restart the daemon.** It reads `providers.toml` when it starts: run
  `aether stop`, then `aether`.
- **Select the model.** `aether models` now lists it. Use
  `aether run "Your task" --model 'claude-code/claude-opus-5-5[1m]'`, or
  `/model claude-code/claude-opus-5-5[1m]` in the TUI, or name it as
  `model.default` in `config.toml`. Quote the id in a shell: the brackets are
  pattern characters there.

You can also ask an agent to make this edit for you; it is never applied
without an explicit request.

With the entry selected, Aether passes `claude-opus-5-5[1m]` to
`claude --model` and measures context against 1,000,000, so 75% means 750,000
tokens instead of 150,000. Nothing else changes: compaction of a native
session stays with the CLI (see below).

Whether the CLI grants the larger window, and how its use is charged, depends
on your account and plan; keeping more history also spends more of a plan's
allowance on every turn. Only `claude-opus-5-5[1m]` was observed working on a
real account. An entry for `claude-sonnet-5-5[1m]` or `claude-fable-5-2[1m]`
would be written the same way, but those ids were not tried on an account:
they rest on Claude Code's documentation of the `[1m]` suffix. That
documentation lists no `[1m]` variant of Haiku 5.5.

### Who compacts

Compaction replaces older conversation history with a summary. Who does it
depends on who runs the model loop.

| Path | Who compacts | When | What you can configure |
| --- | --- | --- | --- |
| Native Claude Code | Claude Code, inside its own session. | At Aether's threshold for the model (256K by default): Aether sets `CLAUDE_CODE_AUTO_COMPACT_WINDOW` so Claude Code's auto-compact fires there. | `[models.compaction_tokens]` in `config.toml`. |
| Native Codex | Codex, inside its own session. | At Aether's threshold for the model (272K by default), passed as `model_auto_compact_token_limit`. | `[models.compaction_tokens]` in `config.toml`. |
| Direct Anthropic API, on models with server compaction | The API itself, with its server-side compaction: it returns a signed summary block that replaces the older history and is sent back on later turns. | At Aether's threshold for the model (256K by default). | `[models.compaction_tokens]` in `config.toml`. |
| Aether's direct API loop, other models | Aether asks a compactor model for a structured checkpoint, checks it, and folds the history itself. | At the model's threshold: `[models.compaction_tokens]`, else 75% of the window (or when history had to be trimmed), and after a completed task on a long-lived agent with at least six new transcript entries. | `model.compactor` and `model.compactor_effort` in `config.toml`. The 75% threshold is fixed. |
| `/compact` and `aether compact` on a Claude Code agent with a session on the host | Claude Code's own `/compact`, run in the agent's session. The session is kept and the fold is recorded as `compaction.native` with its token counts and time. | Now, or as soon as a running turn ends. | Nothing; it uses the agent's model. |
| `/compact` and `aether compact` on a direct Anthropic agent | The API's summarize compaction, asked for once on request. Its signed summary replaces the history and the fold is recorded as `compaction.native`. If the API cannot compact, Aether's own checkpoint runs instead. | Now, or as soon as a running turn ends. | Nothing; it uses the agent's model. |
| `/compact` and `aether compact` on other agents, and an agent's `request_checkpoint` | The same Aether checkpoint, on any agent. The compactor model writes the summary: `model.compactor` when it is set, otherwise a model of the agent's own provider, which for a native agent is a model of the same CLI. A Claude Code or Codex compactor writes it in a fresh, isolated CLI session; this is not the CLI's own `/compact`. An API compactor writes it with an API request, for a native agent too. A native compactor cannot run for an agent in a container backend, which needs an API compactor. | Only on request, before the agent's next turn. | The compactor model and effort. |

Aether checkpoints carry up to 48 older tool results in a 16 KiB JSON budget.
Each record can include the tool, a preview of its arguments, the recorded
exit code, excerpts from the result, and a pointer to an artifact or output
log. Results marked as errors get priority, then newer results within each
group. The checkpoint counts omitted results when the budget fills. Pressure
folds keep recent tool calls and results verbatim. Each prompt uses the space
left after the recent transcript for this evidence.

An agent created with `config.compaction_tokens` (at least 100,000) compacts
at that size on every automatic path above, in place of its model's
threshold. A value at or above the model's context window is capped at the
window and still passed to the engine; its siblings on the same model keep the
model's threshold (see [protocol](protocol.md), feature `compaction_tokens`).
One provider limit remains: Claude Code takes an auto-compact window of at
most 1,000,000 and folds 13,000 below it, so on Claude Code a threshold above
987,000 compacts at about 987,000, though `inspect_state` reports the
requested value.

On a native session Aether still records context usage, but usage never
requests an Aether summary or a task-boundary checkpoint, and automatic
requests stored by an older version are ignored. Explicit checkpoints and
handoffs to another provider still run. After a successful checkpoint a native
agent continues in a new CLI session started from Aether's recorded history,
so state that only the old CLI session held is not carried over. A Claude Code
agent compacted on request keeps its session instead.

`aether compact AGENT` waits for the outcome and prints it, and exits 1 when
the compaction failed; `--no-wait` returns once the request is accepted. A
failed compaction loses nothing: the agent keeps its full context. A request
made during a turn runs when that turn ends; a fold the engine makes on its
own in the meantime does not settle it. Each `compaction.completed`,
`compaction.native` or `compaction.failed` that answers a request names that
`compaction.requested` event as its `causation`, which is how the command
tells its own outcome from another request's.

The native rows describe the CLIs' own behaviour and are not tested by Aether:
see Claude Code's
[context window guide](https://code.claude.com/docs/en/context-window) and
[environment variables](https://code.claude.com/docs/en/env-vars), and the
[Codex configuration reference](https://learn.chatgpt.com/docs/config-file/config-reference).

## Lean host context

Claude Code loads the operator's skill listing and every user, plugin and
claude.ai MCP server into each session. An agent created with
`config.host_context: "lean"` leaves those out: its Claude Code launch adds
`--disable-slash-commands` and `--strict-mcp-config`. The default, `"full"`,
launches exactly as before. Codex and API models ignore the setting.

A lean session keeps CLAUDE.md files, hooks, settings, permissions, plugins,
every built-in tool and Aether's own MCP server. Measured with one operator's
setup on Haiku, an agent's first prompt fell from about 26.6k to 16.6k tokens
(38%). A delegated child inherits
its parent's value unless `delegate` sets `host_context`; set `"full"` for a
task that needs a native skill or another MCP server.

Hooks and settings stay on ordinary online turns. Network-denied turns already
drop operator settings and hooks with `--setting-sources ""` and pass
`--strict-mcp-config`, so lean only adds `--disable-slash-commands` there.
Summary and compaction turns already pass both flags and are unchanged.

## Native hooks and isolation

Ordinary network-enabled turns inherit native hook configuration. Aether disables
hooks for isolated summary invocations and explicitly network-denied turns:
hooks can perform I/O outside the sandbox. Scope and approval enforcement remain
Aether responsibilities; other native setting overrides are still being audited.

## Agent temp dirs

Each engine run gets the agent's own temp directory (see
[configuration](configuration.md#agent-temp-dirs)) as `TMPDIR`, `TMP` and
`TEMP`. This covers fresh, resumed and compaction runs.

- **Claude Code** gets the variables in its own environment, and its tools
  inherit them. In sandbox mode Claude Code sets `TMPDIR` to its own
  `claude-<uid>` subdirectory inside that directory. Network-denied runs are
  sandboxed, and their sandbox may also write to the agent's temp directory.
  When the workspace is a linked Git worktree, that sandbox may also write the
  repository's shared Git directory (`git rev-parse --git-common-dir`), where
  a commit writes the worktree's index, refs and objects. Nothing wider is
  added: a plain checkout's `.git` is already inside the workspace. Claude Code
  2.1.312 also allows that directory by itself; the explicit entry keeps
  commits working on versions that do not.
- **Codex** gets the variables in the app-server's environment, the loopback
  sandbox's environment, and `shell_environment_policy.set`. Codex applies
  `include_only` after `set`, so if your `shell_environment_policy` allowlists
  variables, add `TMPDIR`, `TMP` and `TEMP` to it or its commands will not get
  them. Aether does not add include filters itself. The directory is also added
  to the workspace-write sandbox's writable roots, as are the workspace's own
  Git directory (`git rev-parse --absolute-git-dir`) and its shared one
  (`--git-common-dir`): Codex keeps a Git directory read-only unless it is
  named, even inside the workspace, so a commit fails without them. A Git
  directory that holds the workspace is never added.
- **Container backends** keep the container's own `/tmp`.

## Antigravity (agy)

Engine id `antigravity`. It needs `agy` 1.5.18 or newer, signed in: run `agy`
once to sign in. Detection runs `agy --version` and `agy models`; a listing
that fails is the signed-out state. Aether never reads agy's credentials or
keyring. agy is probed once Claude Code and Codex are detected, so a slow
`agy models` never holds up the daemon's start; a turn on an Antigravity
model waits for that probe.

Models are `antigravity/gemini-4-hydrogen`, `gemini-4-neon`,
`gemini-4-carbon`, `gemini-4-argon` and `gemini-3.8-flash`. Aether's effort
picks agy's `-low`, `-medium`, `-high` or `-xhigh` variant of the model: the
highest one `agy models` lists at or below the requested effort, else the
lowest one listed. The models report no dollar cost and carry no tier, so
they are never a default or a fallback; an agent runs on one only when it
names it.

### Transport: ACP, not print mode

The adapter runs `agy acp` (Agent Client Protocol) for each turn. Print mode
(`agy -p --input-format stream-json --output-format stream-json`) streams the
same turn but cannot carry Aether's harness tools:

- `--settings` rejects `mcpServers`, and agy reads MCP servers only from its
  global config, which Aether does not edit.
- A private `HOME` holding a generated MCP config loses the sign-in.
- Headless print mode auto-denies permission requests instead of asking.

ACP takes the Aether MCP bridge in `session/new`, so harness tools such as
`complete_task` work (agy names them `mcp_aether_<tool>`; Aether records them
as `mcp__aether__<tool>`). `session/request_permission` becomes an Aether
approval, `session/set_model` selects the variant, `session/load` resumes,
`session/cancel` interrupts, and the `session/prompt` result reports the
turn's tokens (`usage_update` gives the context size). An agent without an
approval policy runs with `--dangerously-skip-permissions`.

Antigravity turns do not take messages mid-turn (they wait for the next
turn) and have no native compaction. Scopes that deny network access are
refused, because agy has no network sandbox.

### Secondary routes

agy also serves other vendors' models, exposed as
`antigravity/claude-opus-5-5`, `antigravity/claude-sonnet-5-5` and
`antigravity/gpt-oss-120b`. When an agent is created on one of them, or names
one as a fallback, Aether uses the vendor's own provider instead whenever it
is usable: first its engine (`claude-code` for Claude models, `codex` for GPT
models that Codex lists), then its API provider (`anthropic` or `openai`)
when that is signed in. A fallback stays on agy when the API route would put
an agent that runs on a subscription onto a separate bill. The Antigravity
route is kept only when no original is usable, for example on a machine
signed in to Antigravity alone.

The choice is made at creation and again before each turn, so an agent
created before an original was usable moves to it before its first agy
session. Before such a turn the daemon reads the API sign-ins again when its
last read is more than 2 seconds old, because `aether login` and
`aether logout` run outside the daemon. An agent that already holds an agy
session keeps its primary model, so its conversation is not handed off
mid-flight; its fallbacks still move.

A delegated child's chain is routed once, when it is delegated, and the
parent's delegation policy admits the route the child will run. If the policy
admits only the requested agy model, the child stays on agy. The child is not
routed again later, so nothing moves it outside what the policy admitted.
An agent's spawn schedule routes its child the same way: when the schedule is
created, and again for each occurrence when it fires, after reading the API
sign-ins again when the last read is more than 2 seconds old. The engine
checks at creation and at firing are for that route, not for the model the
template names.

The opt-in live test runs one tiny `gemini-3.8-flash` low turn:
`cargo test -p aether-engine antigravity_live -- --ignored`.

## Codex credentials and trust boundary

The Codex model process retains its provider credentials for authentication.
On Codex 0.162.0 or newer, the app-server adapter excludes provider environment
names matching `[A-Za-z0-9_-]+` from native commands after inspecting the raw
config layers. Legacy `shell_environment_policy.exclude` or `include_only`
arrays, failed config inspection, and older or unknown versions retain native
policy and emit a visible notice. Combining legacy arrays with new filters can
discard operator exclusions.

The `codex exec` fallback has no safe config-layer inspection, so it keeps native
policy without adding provider filters. It emits a visible notice once per
session during the engine's lifetime when provider environment names remain
and native commands are enabled. Summary invocations disable commands and hooks.
Its commands can therefore inherit provider credentials; this gap remains open
([known limitations](known-limitations.md)).

Environment filtering is not a credential isolation boundary. `danger-full-access`
turns can read same-UID process environments and files, including native auth
and Aether configuration. Operator hooks on network-allowed turns retain the
model process environment, and operator `shell_environment_policy.set` can
reintroduce values after filtering.

## Codex prompt rules are answered by Aether, not refused natively

Codex reads the operator's `~/.codex/rules/*.rules` on every turn. A rule
with `decision="forbidden"` is a native refusal under any approval policy
and never reaches Aether. A rule with `decision="prompt"` (the shipped
default marks `gh pr merge` and `gh auth login|logout|refresh` that way) is
where the native policy and Aether's meet:

- Under `approvalPolicy never` Codex refuses the command itself, before any
  request: `approval required by policy, but AskForApproval is set to
  Never`, even with `danger-full-access` (verified against codex-cli
  0.154.0). Aether never sees it; the model reads it as a rejection. This is
  what the offline bypass turn, the summary-only turn, and the legacy
  `codex exec` adapter (`--dangerously-bypass-approvals-and-sandbox`) still
  do.
- Under `approvalPolicy on-request` the same rule raises
  `item/commandExecution/requestApproval` (reason "`cmd` requires approval
  by policy"). The adapter turns it into a permission event on tool `bash`
  and the runtime decides it exactly like a call to an Aether-owned tool:
  a gated agent's remembered rule or a person; a bypass agent's policy gates
  nothing, so the prompt is granted. `accept` runs the command inside the
  same sandbox the turn already had; `decline` completes the item as
  `declined` and the model reads "Rejected by user".

The bypass-with-network turn uses `on-request` rather than `never`, so an
ungated agent can run a prompt-covered command such as
`gh pr merge` under Aether's policy instead of a blind native refusal. That
is a deliberate broadening the operator accepted: *every* native prompt rule,
not only merge, is answered by the agent's Aether policy on such turns, and
an empty `approval.require_for` grants all of them. Nothing in Aether policy
encodes a "merge only when green" condition; that stays a workflow concern.
To keep a prompt-covered command refused for bypass agents, change the
native rule to `decision="forbidden"`, or gate the agent (`approval.require_for`
non-empty) and write an Aether deny rule for the command.

The offline bypass turn deliberately keeps `never`: under `on-request` a
model may ask to escalate a command (`with_escalated_permissions`), and an
accepted escalation runs the command outside the sandbox - with network and
writes beyond the writable roots (verified). An ungated agent would grant
that to itself, so offline bypass turns forgo prompt-rule commands instead.
Related limitation, pre-existing and unchanged: on a *gated* offline turn the
person answering an escalation or a `permissions` request can lift the
sandbox for that command; the approval card carries the engine's reason.

## Long-running commands and `wait_for`

A command can outlive the tool call that started it: Codex's exec tool
yields after a while and leaves the process running (a lock waiter, a
build, a CI watch), and Claude Code runs a shell in the background. Both are
native background jobs. Both Codex adapters (`codex exec` and
`codex app-server`) report a started command as `BackgroundTask { running:
true }` and its exit as `running: false`, as the Claude Code adapter does
for its background tasks.

While such a job runs, `wait_for` does not end the turn. It keeps the
engine session, and the jobs in it, attached and returns when its condition
is met, a message arrives, its deadline passes, or a job finishes ("native
background task `<id>` finished"). The agent then collects the output with
its native tool: Codex's `write_stdin` on the session, or Claude Code's
`TaskOutput`. The supported pattern is to start the command, let it yield,
then call `wait_for`. Aether gives Codex's MCP bridge a call timeout of one
year (`mcp_servers.aether.tool_timeout_sec`), the longest `wait_for`, so
Codex's 300 s default does not fail a held wait.

`ask_user` and `delegate` with `wait=true` behave the same way while a job
runs. The call's reply waits, with the session attached, for the operator's
answer or the child's result. It then starts with "Wait ended:", lists the
jobs that finished meanwhile, carries the answer or result under "Delivered
with this reply:", and ends with the action's usual reply. While a message
steered into the session is still unacknowledged, nothing is consumed past
it: the reply says what arrived follows as the next input. If the last job
finishes first, the reply says so and the turn parks as it would have
without jobs. During such a wait a second wait and `complete_task` or
`fail_task` are refused, so the task is settled only after the reply.

A parallel tool batch can run `wait_for` before Codex reports the command
it started as running. A Codex `wait_for`, `ask_user` or waiting `delegate`
that sees no running job therefore waits up to 500 ms for one to be
reported. It goes ahead as soon as a job starts or the window passes, so
a turn with no command pays at most 500 ms per such call and never hangs.

With no job running, a `wait_for`, an `ask_user` or a waiting `delegate`
parks the turn, which ends the engine's session. So one sent while another
call of the same turn has had no result yet (a foreground shell command in
the same parallel batch, or a harness call still queued behind it) is
refused with an error that names those calls, and nothing parks. The agent
collects their results and makes the call again. Refusing rather than
waiting for them keeps the bridge's one call at a time free for the very
calls the wait would otherwise block.

A call is open from the first the engine says of it: Claude's streamed tool
start, ahead of the message that carries the call, and Codex's start of an
MCP tool call, ahead of its completion. Only its own result closes it.
Everything the engine reported before it asked is taken into account first,
and a call spent past the token grant still ends the turn on the grant. A
call the engine has not reported yet is not known to Aether. A question or
waiting `delegate` held beside background jobs parks when the last job
finishes only once every such call has returned as well.

The agent's final answer still ends the turn and stops the session's jobs
with it; for a one-shot agent, an answer given while jobs ran keeps its
task open and wakes the agent instead of completing it
([above](#engines)). Every process an agent's engine started is reaped
when the agent ends ([agent processes](configuration.md#agent-processes));
a job never outlives its agent.

## Native reasoning effort

Claude and Codex choose their own effort when the agent has no explicit setting
and the model declares no `default_effort`. Codex adapters omit both the
command-line effort override and the app-server turn effort field in that case.
Explicit agent effort still passes through, independently of registry
capability flags, and always beats a model default. GPT-6.1 Terra and Sol declare
`default_effort = "high"` (Codex's own default is low), so `codex/terra` launches
at high unless asked otherwise; the default is applied per turn, never written
to the agent's config.

Invocation snapshot parameters report `effort_requested` and `effort_effective`.
The effective value describes the effort override Aether sent. When a native
engine selects its own effort, that value is unknown. On Codex, an explicit
`max` sends the native `max` override. The OpenAI Chat and Responses adapters
send `high` for `x_high` and `max` on models with effort support. Older
snapshots can lack both fields.

## Claude prompt-cache tier

Claude Code keeps its native cache settings unless `[model] prompt_cache_ttl`
explicitly selects `"5m"` or `"1h"`. An explicit setting passes through as
`CLAUDE_CODE_PROMPT_CACHE_TTL`; omission adds no environment override.

Anthropic bills a 1-hour cache write at twice the input price, against 1.25x
for a 5-minute one. Claude Code reports the split per request, and Aether prices
each tier at its own rate wherever it prices tokens itself: list-price costs,
API-equivalent estimates, and tokens a closing receipt left out.

To keep concurrent Claude children from racing on login refresh-token rotation,
set `[model] claude_oauth_token_file` to a `0600` file holding a
`claude setup-token` token. Each child launch reads it into
`CLAUDE_CODE_OAUTH_TOKEN`. See
[Claude long-lived token](configuration.md#claude-long-lived-token).

## How many engine turns run at once

`[scheduler] max_concurrent_engine_turns = N` caps simultaneous engine turns
across the daemon. An engine turn is a whole CLI session and burns at a normal
single-agent rate, so N of them cost N times that; the cap is the direct lever
on burn rate. A turn on an API model does not count. Only a turn
actually running on an engine holds a slot - an agent asleep waiting on its
children holds none - so a subtree cannot deadlock itself against the cap. A
held-back agent stays ready and is admitted in the scheduler's usual order,
oldest first among equals - and among engine candidates that order is wait
time, not which engine is the emptier, since they all queue for the one pool.
A turn that parks on a resource lease gives its slot away and queues for
another when the key frees, so the cap bounds concurrency rather than only
admission. A turn whose native jobs keep it attached through `wait_for`,
`ask_user` or a waiting `delegate` gives its slot away too, and queues for
one under every cap before it continues. Unset means no engine cap.

`aether status`, the TUI's `/usage` view and `inspect_state` all report the count
against the cap, and a `delegate` that will queue behind it says so.

The cap (and `run_budget_usd`, the sibling spend cap) is daemon-wide, applied
identically to every run; per-run overrides are a follow-up, not shipped. The run budget is cumulative and never
resets, so a long-lived run that crosses it can never delegate again for the
life of the daemon. A person-addressed turn bypasses the engine cap,
consistent with limits 2-4: messaging an agent directly overrides the
burn-rate bound.

The trade-off that buys: with a cap set, engine turns fill in wait order
rather than spreading across engine providers, so two engines fill oldest-first
instead of alternating - concentrating load, and rate-limit risk, on whichever
engine the oldest candidates happen to sit on.

The cap's liveness cost: a wedged engine session holds its slot until the
agent is cancelled, since there is no per-call timeout on an engine stream.

## The trait

```rust
#[async_trait::async_trait]
pub trait Engine: Send + Sync {
    fn kind(&self) -> EngineKind;
    fn adapter(&self) -> String;
    async fn run(&self, turn: EngineTurn, cancel: CancellationToken)
        -> Result<EngineRun, EngineError>;
    fn gates_permissions(&self) -> bool { true }
}
```

- **`kind`** names the engine. `EngineKind` is an opaque static string
  (`EngineKind::new("gemini-cli")`), so an engine in another crate names
  itself without editing Aether. It keys the runtime's engine table and lands
  in events and snapshots.
- **`adapter`** is the label a snapshot records, `name/version`. Version it:
  it is how a past turn is explained after the CLI changes.
- **`gates_permissions`** says whether the engine asks before acting. Return
  `false` if it cannot, and the runtime refuses to pretend otherwise — agents
  on that engine run without an approval policy rather than with a fake one.

`run` takes an `EngineTurn` — the user prompt and [the images sent with it](#images-on-a-message), `system_prompt` replacing the engine's
built-in base instructions, the session to resume (or a fresh id), model and effort,
the working directory and extra readable directories, the scope's network-access
setting, whether to bypass permissions, the environment variables to strip, and the MCP bridge to
Aether's harness tools. It returns an `EngineRun`: a receiver of
`EngineEvent`, an optional sender for messages steered into the running turn,
and an optional sender for permission and question answers.

### The event contract

Emit `EngineEvent`s as they happen, and end with exactly one `Done`:

| Event | When |
|---|---|
| `Session { id, model, tools }` | first, as soon as the CLI says what it loaded |
| `Delta(StreamEvent)` | live text and thinking, the same shape the API adapters produce |
| `Assistant { content, usage, model }` | one complete assistant message |
| `ToolResult { tool_use_id, content, is_error }` | a tool the engine ran itself |
| `UsageDelta { usage }` | tokens consumed since the last report, as soon as the CLI reports them |
| `RateLimit { payload }` | subscription window, verbatim; Aether normalizes it into provider health |
| `BackgroundTask { id, running }` | the turn is not over while one is running |
| `Permission { request_id, tool, input, side_effect }` | answered on `EngineRun::decisions` with the same id |
| `Question { request_id, prompt }` | answered the same way, with the person's reply |
| `InputAccepted` / `InputRejected` | acknowledge steering, in order |
| `Note(String)` | anything worth logging that is not a turn event |
| `Done(EngineOutcome)` | always last: usage, cost, stop reason, session, final text |

Usage is not reported per message. Claude Code repeats a message's usage on
every content block and Codex reports it once per turn, so adapters emit the
new tokens as `UsageDelta` and leave `Assistant.usage` empty; `Done` carries the
turn's totals, which reconcile what streamed. An engine turn's
`invocation.completed` events therefore carry no usage (zero tokens, unpriced),
and its spend arrives as `agent.usage_updated` with the agent's and the turn's
totals. Each such record also says what paid for the use it adds, `billing`:
`subscription` on an engine, `api` on a provider billed per request. Records
written before Aether kept it have none.

Claude Code's [`result` fields have different scopes](https://code.claude.com/docs/en/agent-sdk/cost-tracking#track-costs-in-streaming-input-mode):
`usage` covers one user turn, while `total_cost_usd` and `modelUsage` include
earlier turns and the spend restored by `--resume`. Aether subtracts the
persisted session baseline once per process. When `usage` is below the stream,
it checks the invocation's increase in `modelUsage` for each streamed model
before adding any price for missing tokens. Unstreamed helper-model usage
cannot cover missing tokens from another model. Tokens absent from both
receipts still retain their stream-derived charge; the agent total can then
exceed the latest dollar receipt. A parked or interrupted run without proven
closing coverage keeps its cost gap even when every observed token has a price.
An unusable receipt (missing or invalid dollars, all-zero counters and
cost, or a missing or reset baseline) opens an `Unreported` cost gap only
when the invocation streamed usage or a receipt so far in the same process
had nonzero per-turn usage. The turn keeps a floor: the stream's dollars
plus base-rate prices for closing tokens that never streamed.

One case without that evidence is proven to cost a complete $0. The API
refuses requests with HTTP 400, 401, 403, 404 or 413 before inference and does
not bill them. The receipt counts as $0 when all of these hold:

- It is the process's first receipt, and no usage streamed before it. A
  result that closed queued work without running the model counts as a
  receipt.
- No model output came before it, counted or not: no stream events, and no
  assistant record except Claude Code's own message for the API error
  (`is_api_error_message`, model `<synthetic>`).
- It failed with one of those statuses as `api_error_status`.
- It has zero dollars, an empty `modelUsage`, and every `usage` counter
  present as zero.
- Every `api_retry` record before it carried one of those statuses.

Claude Code reports a retry after a dropped connection, a timeout, 429, 5xx
or 529 as an `api_retry` record. The attempt before such a retry may have been
billed, so the receipt stays unknown. Claude Code also resends a refused 400
in a reshaped form without an `api_retry` record, but only after the API
refused it.

Any `api_retry`, `requesting` status or model output later in the same
process, for example while background work keeps it open, withdraws the $0,
whatever the retry's status. Each starts a request the receipt cannot cover,
so the adapter reports an `Unreported` gap.
Unless a later receipt closes the turn, the runtime no longer counts the held
receipt as covering it, and the turn ends with an `Interrupted` gap. The gap
reads `mixed` when the run also ends without a dollar receipt, for example
when the runtime stops the process.

For the other unusable receipts without spend evidence, the runtime decides any
gap from its own evidence of work. A later usable cumulative receipt can
cover the gap when the invocation's starting baseline is known.

An all-zero receipt keeps the previous baseline without persisting a new
one. A missing baseline stays unknown throughout the run, but a nonzero
reading is persisted for the next resume. After a fresh-session overload
with an all-zero receipt, retrying the same session still has no baseline;
its first nonzero receipt leaves an incomplete floor and establishes the
baseline for the next resume. A nonzero receipt with lower dollars, lower
model counters, or a missing model has unknown cost, as do later receipts
in the same run, and becomes the baseline the next run bills its increase
from.
After upgrading, a record without per-model counters gets no coverage on its
first resume, so the streamed shortfall may be priced once more per session.
A receipt without `modelUsage` keeps the dollars but drops the per-model
baseline, so the next resume loses coverage.

Three rules the runtime depends on:

1. **`Done` is always last, and always arrives.** A CLI that dies mid-stream
   still gets a `Done` with `is_error` set, or the turn waits forever.
2. **Cancellation ends the stream.** When the `CancellationToken` fires, kill
   the child and finish; never strand the process.
3. **Never invent.** An unknown line is a `Note`, not a guess. A cost you were
   not told is `None` — Codex reports none, and a fabricated number would
   silently corrupt budgets. Codex turns are estimated at OpenAI API list
   prices by the model registry and reported as API-equivalent estimates, never
   as billed dollars; Claude Code turns are priced at Anthropic's. `default`
   is estimated as the model its session reports; a model with no published
   API price stays unpriced.

A harness tool can end the turn under you. When a bridge call parks the agent
(`wait_for`, `delegate` with a wait, `complete_task`, `fail_task`, `ask_user`)
Aether asks you to stop and every later reply says so; stop and emit `Done`.

The ask is stdin close plus, if you offer one, `EngineRun::stop` - a channel
Aether sends the remaining grace on when the turn ends under you. Offer it if
a closed stdin does not stop your CLI: Claude Code exits on the close and sets
it to `None`, Codex ignores the close and turns the signal into
`turn/interrupt`. If your adapter has a wind-down timer of its own, set it from
that `Duration`, never longer. What follows the ask:

- Read-only calls are still served. A call that would decide the end again,
  or start work or deliver an effect (`delegate` without a wait,
  `send_message`, `remember`, schedule create or update,
  `integrate_workspace`), is refused with the turn-over message.
- Permission prompts are not put to a person. A rule the operator wrote in
  advance still decides; without one the prompt is denied. For an agent whose
  approval policy gates the call's class, that means a parked-batch sibling is
  refused unless a rule allows it.
- A `complete_task` or `fail_task` park stops the process immediately; a wait
  gives you `engine_park_grace` (`[scheduler] engine_park_grace_secs`, 20s by
  default) before it is stopped, so honour the ask rather than leaning on it.
  Tools you report as backgrounded do not extend it past that knob.

The session is preserved either way and resumes on the next wake.

The stop is a signal, not a sandbox. Your own tools - shell, writes, network -
never traverse the bridge, so nothing about the park interrupts them: they run
until the process does not. Under `bypassPermissions` (an agent with no
approval requirements, or the daemon's `yolo` flag) Claude Code is launched
without `--permission-prompt-tool`, so no prompt is raised at all and the
signal is the whole of the containment. Aether sends `SIGTERM` to your process
group, then `SIGKILL` two seconds later, so the real bound on work after a park
is the grace plus those two seconds plus the reap - and a grandchild you
`setsid` into its own process group is not reached by either signal. It lives
until your agent ends or the daemon stops, when Aether sweeps its processes.
A start after a crash leaves it to a live agent unless it belongs to the
interrupted engine (see [agent processes](configuration.md#agent-processes)).

Strip `turn.hidden_env` from the child's environment. The engine drives its
own shell, so a credential left there is one `printenv` away.

### Invocation timing

Each `Assistant` message becomes one `InvocationCompleted` event with a
`duration_ms`. The trait gives no boundary for "the provider started working
on this response" - your adapter is one process wrapped in a channel, not a
provider client, so there is no request/response pair here to time the way
the direct-API path (`turn.rs`) times its own `client.stream(...)` call.
What the runtime measures instead, honestly:

- **The interval since the previous message finished, per attempt.** The
  mark is `StreamState::new`, taken in `drive` right after `engine.run` and
  the initial `steer` call - the start of the current attempt at the turn,
  not of whatever setup ran before `drive`, and not necessarily the outer
  turn's own start if a retry re-entered `drive`. The first `Assistant` of
  an attempt is timed from that mark; every one after is timed from the
  previous message's completion. This is an observed wall-clock span, not a
  model-only figure.
- **It necessarily includes any tool round-trip in between.** If the engine
  called a tool between two assistant messages, that tool's own execution
  time (bridge call, harness work, the engine relaying the result back) is
  inside the next message's `duration_ms`. There is no separate "tool-phase"
  figure to subtract, because the trait does not expose when the engine
  resumed its own model call after the tool answered - subtracting a number
  never observed would be a fabrication, not a correction. Native tool
  duration itself is unaffected and unrelated: it is still measured
  independently, from `ToolStarted` to the engine's own `ToolResult`.
- **It resets per message, never accumulates, and cannot be summed into a
  total-turn elapsed.** A turn with three assistant messages reports three
  independent intervals, not a running total - so reading `duration_ms`
  across a turn's events answers "how long did each step take", not "how
  long has this turn run so far". Summing every `InvocationCompleted` this
  turn is not that total either: each interval already includes its own
  tool time (above), so adding tool time again double-counts it; the sum
  also excludes whatever ran before the first attempt's `StreamState::new`
  mark, any tail still in flight when the turn ended without a closing
  `InvocationCompleted`, and the gap a retry spends outside `drive` between
  attempts. There is no field here that reports complete total-turn elapsed
  time, and none should be inferred from these intervals.
- **Retries, errors and interruption:** a turn that fails outright before any
  `Assistant` arrived records an `InvocationFailed` instead, whose `EventKind`
  carries no `duration_ms` field at all - there is no completed span to
  report. The persisted `Invocation` for that failure still needs a
  `started_at`/`finished_at` pair (both fields are required), so it uses the
  moment the failure was found for both, deliberately the same instant
  rather than a measured span; this is unchanged by this fix and out of its
  scope, since there is no `duration_ms` here to be wrong. A background task
  or a parked wait that stops the process before the next `Assistant`
  behaves the same way: no invocation duration is fabricated for work that
  never produced one.

Implementation note for `turn_engine.rs`: the boundary is tracked with
`tokio::time::Instant`, a monotonic clock, rather than by diffing two
wall-clock (`chrono`) reads - a system clock adjustment between two `now()`
calls must never turn into a negative or wildly wrong duration. The
persisted `Invocation`'s own `started_at` is then derived by subtracting that
same measured span from `finished_at`, so the event's `duration_ms` and the
invocation's own `duration_ms()` never disagree.

## A third-party engine, end to end

`crates/aether-engine/examples/line_engine.rs` is a complete engine in ~200
lines, for a CLI that speaks newline-delimited JSON on stdout and reads
answers on stdin. It spawns the process, maps each line to normalized events,
routes permission prompts through `EngineRun::decisions`, kills the child on
cancellation, and always ends with `Done`. Nothing about it is special-cased
inside Aether.

Run the demo against the scripted CLI beside it:

```sh
cargo run -p aether-engine --example line_engine -- \
    crates/aether-engine/examples/fake_line_cli.sh
```

`crates/aether-engine/tests/third_party_engine.rs` drives that same engine
through the trait and holds it to the contract above: the session first, live
deltas, a permission prompt answered both ways, the tool result the engine
reports, usage on the outcome, and `Done` last even when the turn is
cancelled. `cargo test -p aether-engine` runs it.

## Registering one

Implementing the trait is the whole extension point for the engine itself.
Making Aether *route* to it is still two in-tree edits, and deliberately so —
the model registry is the single source of truth for what a `provider/model`
means:

1. Add a `Protocol` variant in `crates/aether-model/src/registry.rs` (and to
   `Protocol::ALL`), then a `ProviderDef` in `crates/aether-model/src/builtin.rs`
   with its models, its `AuthMethods::cli(...)` login and its `family`.
2. Map that protocol to your `EngineKind` in
   `crates/aether-runtime/src/turn_engine.rs`, and detect the CLI in
   `crates/aether-runtime/src/lib.rs`.

Once registered, an agent on `your-cli/your-model` gets Aether's tasks,
delegation, approvals, events and cost with no further work.

## Version and capability preflight

Before an adapter is registered, its `detect_verbose()` (`crates/aether-engine/src/detect.rs`)
runs the CLI and reports *why* it is unusable rather than collapsing every
failure to absent. `EngineVersion` parses `major.minor.patch` out of
`--version` output by scanning for a dotted-numeric token instead of assuming
a fixed position, since the two CLIs disagree on where it sits (`claude
--version` prints it first, `codex --version` last); a trailing
`-prerelease`/`+build` tag on that token is stripped first, so a dev build
between numbered releases parses to its base version rather than looking
unparsable. `DetectError`'s variants - `NotInstalled`, `ExitFailure`,
`UnparsableVersion`, `TooOld`, `MissingCapability`, `TimedOut` - each name the program
and the remedy; `aether doctor`'s engines check and the daemon's startup log
(`tracing::warn!`) both print the value's `Display` verbatim.

Each version or capability probe has a 60-second deadline and no terminal input,
so a CLI that is slow to start on a loaded machine is not taken for a broken one.
A timeout reports which probe failed; timeout or caller cancellation kills the
direct child instead of leaving the probe running. A CLI the OS cannot start is
`NotInstalled` with the OS error, from the capability probe too, so a launch
refused for now (`EAGAIN`, `ETXTBSY`, `ENOMEM`) is never taken for a missing
`app-server`. These are local CLI checks,
not model calls. The bound is per probe, not a deadline for total daemon startup.

The probes leave the user's home as they found it. Codex creates files
under its state directory on any start, `--version` included (for example
`~/.codex/tmp`). Its probes therefore run with `CODEX_HOME` pointing at a fresh
private directory under the system temp dir, removed when the probe ends.
When that directory cannot be created, Codex is not run, and the reason
names `TMPDIR` rather than advising an install.
`claude --version` writes nothing and runs as is. `aether doctor` runs only
these probes, so in an empty `HOME` it creates nothing outside Aether's own
directories.

An engine that fails preflight is not ruled out for the daemon's life. When
a turn, a compaction, a delegation or the creation of a started agent needs an engine that
detection found unusable, or one whose CLI has since left `PATH`, the
daemon probes that CLI again first. A CLI installed, upgraded or fixed
since startup is then used without a restart, and one never found is
refused with an install hint; one usable earlier and removed since is suspect
(below), as a CLI mid-reinstall is. Probes of one engine run at most once every two seconds, and
callers arriving meanwhile share the latest outcome. A started agent
(`aether run`) whose engine is still unusable is refused before it exists,
with the probe's reason, unless that probe was inconclusive (below). A parked agent (`aether new`) is still created: its
CLI may be installed before it runs. Spawn schedules and their runs are not
refused either: each run's first turn probes the CLI again. An agent's own
spawn schedule is refused while the engine is suspect (below). An occurrence
whose engine is launchable runs without a new probe. One whose engine is
unavailable or suspect stays due while the daemon probes that CLI again in
the background, then runs if the probe passed and is skipped if it did not.
The schedule ends if the engine cannot run under the child's network policy
or enforce its required approvals. A gated creator cannot schedule children
on legacy Codex exec.

A usable engine is not given up on one failed probe. A probe that times out,
or whose CLI the OS could not start for now, keeps the last good detection, and a Codex app-server probe that times out is
never downgraded to the exec fallback. A probe that fails outright marks the
engine suspect: no turn launches it until a probe passes again, but agents are
still created on it. Only three failed probes in a row, at least 30 seconds
apart from first to last, demote it to unusable.

A turn whose engine is not launchable does not fail an agent that has run on
it before (or on an engine that was usable earlier in the daemon's life). It
probes the CLI again under the transient retry backoff below, emitting an
`engine.transient_retry` event with class `detection` and `waiting_for`
`engine CLI` for each wait, and fails when the retry window ends, even
mid-probe; cancelling the agent also ends a probe still running. A probe that
finds the engine back just as the window ends still launches it: the window
bounds the wait, not the use of an engine that works. A new agent
on an engine that was never found still fails at once, unless its latest probe
was inconclusive: one that timed out, or whose CLI the OS refused to start for
now (`EAGAIN`, `ETXTBSY`, `ENOMEM`), proves nothing, so creation is not refused
on it and the turn waits as above.

A launch the OS refused for now - `EAGAIN` (fork or process limits),
`ETXTBSY` (the binary being replaced by an update) or `ENOMEM` - is a
transient timeout and is retried the same way. A missing CLI or a denied
launch is not.

A version floor is only ever a registration gate (`DetectError::TooOld`) once
it is independently verified for everything that adapter's `args()` sends on
every turn - not just one turn kind. Claude Code's 2.1.219 floor is verified
for its offline-sandbox network gate alone (`validate_offline_support`), so it
does not gate registration: a `claude` below it still registers and runs
ordinary, network-enabled turns exactly as before this preflight existed;
only a turn that explicitly denies network access fails, with the existing
"Claude Code 2.1.219 or newer" error. `ClaudeCodeEngine::limitation()` carries
that gap as data rather than a refusal, naming the detected version and the
floor; `aether doctor`'s engines check renders it as "usable, with limits",
distinct from an engine that failed to register, and the daemon log warns
with the same wording rather than the "engine CLI unusable" line an actual
refusal gets.

| Adapter | Minimum version | Capability probe | Why |
|---|---|---|---|
| Claude Code (`claude_code.rs`) | 2.1.219 (offline turns only; not a registration gate) | none | `validate_offline_support` is the one path this floor is actually verified for - Claude's native sandbox network gate. `args()`'s other flags (`--replay-user-messages`, `--include-partial-messages`, `--effort`) are not independently verified against an older CLI, so an unverified floor cannot refuse registration for them; a below-floor `claude` still registers, with the gap reported as a limitation rather than `DetectError::TooOld`. |
| Codex app-server (`codex_app.rs`) | none | `codex app-server --help` must exit zero | No numeric floor is defensible for Codex: its `-c key=value` overrides are TOML overlays that silently no-op on an unrecognized key rather than failing, so a version number would not actually catch a lost capability. The structural probe does: a CLI that renamed or dropped the `app-server` subcommand fails this immediately, which is exactly the capability-loss case preflight exists to catch. |
| Codex exec fallback (`codex.rs`) | none | none | Only reached when `codex_app`'s probe fails (older CLI, no app-server). Same reasoning as above for why no version floor is enforced; this adapter's own `args()` uses no flag known to be version-gated. |

`aether-runtime`'s `detect_engines` tries `CodexAppEngine` first and falls
back to `CodexEngine` only on its failure, logging both reasons together when
neither works (collapsed to one when they are identical, the common
CLI-simply-absent case). `aether doctor`'s engines check reports the same
per-adapter reason instead of a bare "not found", including the
legacy-fallback reason for Codex; a turn dispatched onto an engine still
unusable after its fresh probe fails with that probe's reason rather than a
generic "not installed" message. Detection never makes the daemon refuse to start: a
CLI that fails preflight is omitted from the engine table, exactly as an
absent one always was, and the API providers remain unaffected. Nor does it
delay the socket: the daemon answers first and detects the engines, Claude
Code and Codex at once, in the background. Until detection finishes,
`aether status` shows its engines as `starting` and requests that would use
an engine wait for it ([startup order](../ARCHITECTURE.md)). `DetectError`
keeps `TooOld` for a future adapter whose floor genuinely is verified across
everything its `args()` depends on; Claude Code's own floor does not use it.

## Context and native prompts

Default context assembly has no shared coding or delegation policy. Authored
model-family guidance is opt-in. The engine context
is the snapshot's concatenated textual layers, including role, task, model,
checkpoint and retrieved memory. On CLI engines, changing runtime status is
summarized in the new user input: counts and at most eight child IDs,
prioritizing failed or blocked children. Scope, task instructions, checkpoints,
and operator-authored task guidance travel in the user input. Snapshots
record that placement and the exact input. Tool schemas are
supplied by the provider/MCP protocol, not duplicated in another prompt.

Retrieved memory is ranked on the task objective, not on each message, so the
set stays stable across a session. Host feedback on a memory can move its rank
within bounds; see [memory feedback](protocol.md#memory-feedback). Both engines receive it in the user turn,
digest-gated like the task and checkpoint, so an unchanged set is not re-sent.

Ordinary runtime turns leave the native base instructions untouched. Explicit
extra adapter instructions use Claude's `--append-system-prompt` or Codex's
developer instructions. Isolated summary invocations can still replace the base
instructions. Old sessions may retain previously injected instructions; native
settings only take effect when the relevant session/configuration is refreshed.
See [current limitations](known-limitations.md); the retired migration checklist
is retained in the historical archive.

When an engine cannot reopen the agent's session (Codex refuses
`thread/resume`, Claude Code reports "No conversation found"), the turn runs
once more on a fresh session. An `engine.session_lost` event records the
engine, the lost session, the engine's redacted error and how many transcript
messages the fresh session is sent. That session gets every hoisted layer,
then the transcript since the checkpoint, then the message. Each replayed
block carries its role, type and the turn's nonce. Codex holds
the turn outcome while its app-server's process group exits and releases the
thread's writer lock. If the teardown deadline expires, Aether keeps the
outcome and replays the transcript into a fresh session on the next wake.
Both engines pair parallel tool calls and results by ID before fitting the
newest replay records. The replay reserves room for the new input, adapter
additions and output. Codex records that replay is pending when it clears the lost
session. Opening a Codex replacement thread leaves the obligation pending.
An unsent replay goes to whichever native link the chain selects, together
with the new input. The inbox stays unread until the engine acknowledges the
input, so a replacement that fails before submission leaves the request and
its attachments available. An API link builds its ordinary request from the durable
transcript and clears the native replay with `engine.replay_abandoned` when it
records a response, including text kept after an operator interrupt. An API
attempt rejected before delivery leaves the replay and inbox for the fallback.
The app-server checks the thread's saved input before continuing after a daemon
restart or a live disconnect with staged input. A provider refusal before model
activity leaves the staged request available to the configured fallback.
Other native links record possible submission of a transferred replay before
launch and clear it on a successful receipt. When delivery
cannot be confirmed, the agent waits for inspection with later messages queued.
A per-agent operator resume clears the replay and starts a fresh session.

Aether exposes `inspect_state`, `list_models`, and `wait_for(wake_at=...)` to
engines as well as API models. Absolute wake times include a timezone, must be
within one year, and use the existing durable wait scheduler. Inbox messages
can wake an agent earlier. Recurring interval/cron jobs use `create_schedule`,
`list_schedules` and `update_schedule`. See [the coordination tool inventory](harness-tools.md)
for the current surface and remaining state-retrieval gap.

## Images on a message

A person can attach images to a message (see [the TUI guide](tui.md#images)
and `aether send --image`). The daemon stores each one as a file and the
message carries a reference; the bytes are read back only to hand a model or
an engine the picture.

One rule holds for every engine and model: **the text of the user turn always
names the stored file**, one line per image after the message's own text:

```text
[image: shot.png, 47.1 KB, stored at /home/user/.local/share/aether/aether.attachments/<sha256>.png]
```

So an image is never lost silently. Where the model can see images it gets
the picture as well; where it cannot, the agent still has a path it can open
with its own tools, and the turn does not fail.

| Runs on | What it receives besides the text |
| --- | --- |
| Claude Code | `image` content blocks (base64) after the text block of the stream-json user line, on the first message and on a message steered into a running turn |
| Codex app server | a `localImage` input item per image, naming the stored file, on turn start and on a steer |
| Codex exec | `--image <file>` per image, on a fresh run and on `resume` |
| API model with `vision = true` | `ContentBlock::Image`, which each adapter writes in its provider's shape |
| API model without vision | a text line in place of the image: `[image: shot.png, 47.1 KB] (this model takes no images; open the stored file named above)` |

A message without images is byte for byte what it was before: the same
stream-json line, the same arguments, the same request body.

Messages that wait in an agent's inbox together are folded into one user turn
only while their images stay within one message's limits (10 images, 10 MiB).
The rest stay unconsumed: a running engine is steered with them as soon as it
takes input, and otherwise they open the next turn. An input line therefore
never carries more than one message may, which keeps Claude Code's echo of it
under the 16 MiB line the reader accepts.

An API model is sent its whole history with every request, so the images of
earlier messages are bounded across the request, not only per message: the
newest 20 images and 15 MiB of them go as images, and every older one becomes
a text line, `[image: shot.png, 47.1 KB] (an earlier image, left out to keep
this request in its limits; open the stored file named above)`. The newest
message always fits whole, and the transcript keeps every reference, so
nothing is forgotten: the request stays inside the 32 MB a provider accepts,
however many screenshots a long conversation collects. Images a tool returned
count against the same budget. Claude Code and Codex keep their own history
and are handed only the new message's images.

The attachment directory is always an absolute path, also when
`AETHER_DATA_DIR` is relative: an engine opens the file from its agent's
workspace, not from the daemon's working directory.

If a stored file has been removed, the engine or model gets the text only and
the daemon logs a warning; a resumed or compacted agent never fails on an old
message. Stored references survive a daemon restart, and a turn retried after
one reads the same files again.

A third-party engine reads `EngineTurn::images` for the turn's message and
`EngineInput::images` for a steered one. Each `EngineImage` is a `path` and a
`media_type`. An engine that ignores them loses nothing: the prompt already
names every file.

Images go from a person to an agent. Agent-to-agent `send_message`, agent
replies and tool results stay text.

## Provider exhaustion

When an engine or model reports its quota or usage window exhausted on every
fallback, Aether suspends the agent instead of failing it: the fleet, TUI and
`aether status`/`agents` show it as blocked and exhausted, and the scheduler
re-dispatches the interrupted turn on a backoff schedule once the window is
expected to have cleared. `aether resume <agent>` forces an immediate probe
without waiting for the schedule.

A native engine whose sign-in the provider refused is suspended the same way,
with class `credentials`, instead of failing the agent. Claude Code's
`authentication_error`, "Failed to authenticate", "Invalid API key", "Please
run /login", "OAuth token has expired", "OAuth session expired", an OAuth
token that "could not be refreshed" and a result with `api_error_status` 401,
and Codex's "401 Unauthorized" and "access token could not be refreshed"
count. The operator is told once per episode, not once per probe, and the
suspension names the fix (`claude auth login`, `codex login`).

Before suspending, a Claude Code turn relaunches a fresh CLI up to four times
after jittered waits of about 10, 30, 60 and 80 seconds (±30%, about three
minutes in all), each announced by an `engine.auth_retry` event: CLIs that
share one login can read a refresh token another just rotated, and a new
launch reads the current one. Once one turn on the provider has given up,
others refused on it suspend at once, a turn waiting to relaunch on it
suspends without relaunching, and the canary probe alone tests the sign-in. A
probe is never relaunched, and after a daemon restart an agent still suspended
on the provider counts as a turn that gave up. A [long-lived token](configuration.md#claude-long-lived-token)
avoids the shared refresh altogether.

Clients match a refused sign-in on the stable kind `provider_auth`:

- the `exhaustion.suspended` event and the `ChildSuspended` inbox detail
  carry `"kind": "provider_auth"` and `"provider"` (for example
  `"claude-code"`), beside `"class": "credentials"`;
- the agent's block reason reads `provider_auth: <provider> refused the
  sign-in; next probe HH:MM`, with `class: credentials` in its row;
- `provider_usage` gives the provider an `auth` entry, `{"status":
  "auth_failed", "kind": "provider_auth", "since": …}`, and `inspect_state`
  the same as `provider_auth` for the agent's own provider, until a turn on
  that provider is answered;
- a task that fails on a refused sign-in where it cannot suspend carries
  `structured: {"kind": "provider_auth", "provider": …, "model": …,
  "class": "auth"}` in its `failed` status, `task.failed` event and
  `TaskFailed` inbox item, naming the link whose typed failure ended the turn.

Once the CLI is signed in again, the next probe - or any other turn on that
provider - answers, the provider's credentials bench is lifted, and every
agent suspended on it is released. That answer is recorded as a
`provider.auth_answered.<provider>` event that belongs to no run, so expiring
the answering run's history keeps it, and after a restart a row suspended
before it no longer reports the provider refused. A refusal that comes after
the answer was read keeps the provider marked refused. A configured fallback link takes the turn first, as for an exhausted
quota, and the engine it leaves is benched for a minute (as an HTTP provider
is), so other turns go straight to their fallback instead of relaunching it. A stalled engine that names a refused sign-in or a spent plan as it is
stopped is suspended on that, not retried as a stall. Models reached over HTTP
keep failing on an auth error: their key is configuration, not a session that
expires.

## Transient provider and network failures

A native turn that fails with a network error (`EAI_AGAIN`, `ECONNREFUSED`,
"Can't reach the API server", Codex's "workspace routing discovery failed"
and similar), a timeout, provider capacity, or a 5xx-style server error does
not fail the agent. The turn records the failure, waits, and tries again:
15s, 30s, 1m, 2m, 4m, then every 5 minutes. After a network failure it first
checks that the provider host resolves and accepts a TCP connection, so no
engine launch is spent while the host is offline. Behind an `HTTPS_PROXY` or
`ALL_PROXY` that check is skipped, because a direct connect proves nothing.

How the next attempt resumes depends on how far the failed one got:

- **Nothing reached the model**, proven by the adapter (Codex failed before
  writing `turn/start`, or could not reopen its thread) or by the provider
  refusing the prompt for capacity: the same prompt is sent again on the same
  session. This includes an agent's first turn, when the engine could not
  start at all, and a Codex thread that could not be reopened for a transient
  reason: that thread keeps its context and is resumed, never replaced by a
  fresh one.
- **The model had already answered or run tools**: the engine resumes the
  same session (`--resume`, or the Codex thread) with a short note that the
  turn was interrupted and should continue where it left off. The prompt is
  never sent again, and never into a fresh session. If the engine reported no
  session to resume, the agent fails, as it did before.
- **The prompt may have been submitted but nothing came back** (a network
  or server error, or a start timeout, with no output, tool call or usage,
  after the engine opened its session or Codex wrote `turn/start`): the
  session may or may not hold it, so it is resumed with the prompt and a note
  to check the conversation first and continue rather than repeat work
  already started. Without a known session the agent fails.

A retry starts only once the failed process has exited. Its late receipts
still count: a usage or quota limit reported while it shuts down takes the
suspension path instead, and its closing usage is billed before the wait. A
grant that receipt crossed stops the agent as a budget stop, with no further
launch, even when the retry window ran out at the same time. If the process does not exit within the cleanup grace, its session is
not resumed and the agent fails, saying so.

Each wait emits an `engine.transient_retry` event with the engine, error
class, `attempt`, `delay_ms`, `next_at`, `waiting_for` (`network` or
`provider`) and `resume` (`replay`, `continue` or `recheck`). The TUI shows it
as a notice in the agent's transcript. Cancelling the agent interrupts the wait at
once. Budget, deadline, quota and usage-limit handling is unchanged:
exhaustion and context limits outrank every transient signal and take the
fallback or suspension path above.

Retries stop after a wall-clock window,
`[scheduler] engine_transient_retry_minutes` (two hours by default; `0` fails
on the first error). The window is a hard bound per turn: it starts at the
turn's first transient failure and no attempt starts after it ends. Real
progress resets it - a model message or a tool result, not a partial stream
delta or Claude Code's synthetic error message - so a long turn that recovers
gives its next outage a fresh window and backoff from the 15s floor. Progress
ends at most eight outages of one turn this way; after that the window runs
on, so an engine that answers a little and then fails every attempt still
gives up. The agent then fails, the error names the class
and how long it retried, and every responsible ancestor is told. The turn
keeps its scheduler and engine-cap slot while it waits.

### Stalled turns

A request can go out and never be answered: no reply, no error, no exit. The
engine's own timeouts do not end that, so Aether watches each native turn.
When an engine has produced nothing (no stream, message, tool result or
bridge request) for `[scheduler] engine_stall_minutes` (15 by default; `0`
turns the watchdog off) and no tool call is running, no background task is
owed and no harness action is winding the turn down, the turn is stalled. A
running tool is not silence here: it has its own bound, below.

A stall emits an `agent.stalled` event with `agent`, `engine`, `model`,
`silent_secs` and `attempt` (1 for the first stall of the turn), so clients can
subscribe to it. Aether then stops the engine process and resumes the same
session, like a transient failure, waiting with the same backoff. After two
consecutive retries (the third stall in a row) the turn ends with a recorded
error saying the engine stalled. Progress after a stall - a model message or a
tool result - restarts that count, even after the eight outages whose window
progress resets, so a long turn is not ended by stalls hours apart; the agent goes idle and a message resumes its session. While
an agent is stalled, `aether status` lists it under "Needs attention", and the
TUI and `aether run` print a notice for each stall.

### Tool calls that never return

A tool call the engine runs should end within the engine's own tool timeout.
Aether pins Claude Code's shell cap, `BASH_MAX_TIMEOUT_MS`, at 600000 (10
minutes, the longest foreground command a turn may run), so a model cannot ask
for more. Aether's own `bash` stops sooner. When an engine leaves a call
outstanding anyway, its turn would hold the agent's inbox for good, so Aether
bounds it. Once a call has gone the longest foreground command plus a 5-minute
grace (15 minutes in all) without a result, and the engine has shown no sign
of life over that time, Aether stops the engine and ends the turn interrupted.
A sign of life is anything that restarts the stall watchdog above, such as a
model message, a tool result, a bridge request or a background task report.
The turn ends once the engine process has exited, within the same 5-second
reap a harness stop allows, so the next turn never resumes a session still
being killed. Bridge calls made in that window are refused.

The stop records an `agent.tool_call_overdue` event. Its fields are `agent`,
`engine`, `tool`, `call`, `outstanding_secs`, `silent_secs`, `bound_secs` and
`resumed`. The usual `engine.interrupted` notice and the closed call follow,
each giving the reason. Aether then wakes the agent with a message: the
call's result is lost, it may still have had effects, and it must not be
repeated unchanged. The inbox, with any message sent during the stuck turn, is
delivered in that fresh turn. A message the stuck engine was handed but never
acknowledged stays unread until then. If the turn the wake started is stopped
the same way with nothing new in the inbox, `resumed` is `false` and no
further wake is sent. The agent waits for a message, and the next one resumes
it.

Some long calls are not bounded:

- A background job, whose call returns as soon as it starts.
- A command the engine reports live as a background task under its call's id,
  as Codex reports its commands.
- A call Aether holds open itself: a `wait_for`, a question, an approval, or a
  harness action winding the turn down.
- A tool Aether serves itself through the bridge, which keeps that tool's own
  timeout.

### Running agents with no turn

A turn that cannot record its own end must not leave its agent marked running
with nothing driving it. When the database stays locked (SQLITE_BUSY or
SQLITE_LOCKED), ending the turn is retried up to 8 times with backoff capped
at 5 seconds; a full disk is still waited out however long it takes. If a
failure still cannot be recorded, the agent is recovered as a daemon restart
would recover it.

As a backstop, the daemon sweeps every `[scheduler] orphan_sweep_seconds` (60
by default; `0` turns the sweep off) for agents marked running that have no
turn in flight and no event or update for `[scheduler] orphan_idle_minutes`
(10 by default). Each is recovered the same way and gets an `agent.recovered`
event whose `reason` says why. Agent replies (`get_agent`, `list_agents`)
carry `engine_alive`, whether a turn of the agent runs in the daemon now, and
`last_event_at`, the time of the agent's own last event (null before its
first).

### Launch identity and child telemetry

The runtime calls `Engine::run_with_context(turn, context, cancel)` for normal,
resumed and checkpoint launches. `EngineLaunchContext` contains typed `run_id`,
`agent_id` and optional `task_id` values. Its default implementation calls `run`
and ignores the context, so existing engines and `EngineTurn` struct literals
continue to work unchanged. Override the hook to consume runtime identity.

For Claude Code, when `CLAUDE_CODE_ENABLE_TELEMETRY` is present in the daemon's
inherited environment, Aether appends `aether.run_id`, `aether.agent_id` and,
when a task is assigned, `aether.task_id` to `OTEL_RESOURCE_ATTRIBUTES`.
Existing attributes are preserved verbatim, including existing Aether keys;
the current launch's attributes are appended last. Taskless chat launches omit
the task attribute rather than inventing an id. Aether does not enable telemetry
or configure exporters itself; see [Claude Code monitoring](https://code.claude.com/docs/en/monitoring-usage).

Aether replaces the child's `TRACEPARENT` with a version-00 sampled parent for
that run: the trace id is the run ULID as 32 lowercase hex digits; the parent
span id is the XOR of its high and low 64-bit halves as 16 lowercase hex digits.
Zero values are replaced with one to satisfy W3C Trace Context. This stable,
synthetic parent correlates siblings and resumed/checkpoint launches; Aether
does not yet export the corresponding span. Direct `run` calls without launch
context, and launches without the telemetry variable, retain their environment.
Hidden environment variables remain hidden and the daemon environment is never
modified. Settings that enable telemetry only inside Claude Code are not detected.
