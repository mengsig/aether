# Configuration

On first start Aether creates commented templates in the platform configuration
directory (`~/.config/aether/` on Linux unless `XDG_CONFIG_HOME` changes it;
`~/Library/Application Support/aether/` on macOS). `AETHER_CONFIG_DIR`
overrides that location. The [shipped templates](../crates/aether-model/src/config/templates.rs)
are the source for supported keys and defaults.

```toml
# config.toml — example choices, not a list of shipped defaults
[model]
default = "claude-code/opus"

[models.tiers]
"openrouter/openai/gpt-5" = "strong"

[scheduler]
max_concurrent_turns = 8
max_concurrent_engine_turns = 4
run_budget_usd = 25.0

[retention]
completed_run_days = 10
```

- **Model tiers:** every model carries a capability band within its provider,
  reported as `tier` by `list_models`: `fast` (Haiku, Luna), `balanced`
  (Sonnet, Terra, Sol), `strong` (Opus, Astra) or `frontier` (Fable; Codex has none
  today), or null when it cannot be ranked. A provider may lack a tier. The
  tier comes from, in order: `[models.tiers]` in `config.toml`
  (`"provider/model" = "fast" | "balanced" | "strong" | "frontier"`, aliases
  accepted; the legacy `strongest` reads as `strong`; an unknown tier is a load
  error), a `tier` on the catalog entry (also settable per model in
  `providers.toml`), then, for a priced model without one, the tier of the
  provider's tiered model nearest in output price ratio (a tie takes the lower
  tier). Subscription models use their API equivalent's price. A priced model
  with no tiered reference in its provider stays null, as do unpriced models
  such as `default`. The daemon catalog and generated clients expose the same
  tier as the agent tool. A model with `superseded_by` stays valid by explicit id
  and has no routing tier, including when an override names it. Delegation
  still checks explicit pins against the configured or former capability band. `aether models --json`
  lists these models alongside current defaults. `aether models --retired --json`
  lists the retired ids and their successors in a separate array. The MCP
  `list_models` tool spells effort choices the same way as `delegate`
  (for example, `xhigh`). The daemon protocol spells that value `x_high`.
- **Models and effort:** choose them per agent; switch with `/model` or
  `aether set`. A running turn finishes on its original model; the new choice
  applies when the agent starts its next turn. Fallback chains are explicit
  and validated against billing and execution constraints.
- **Concurrency and budgets:** control global/provider/subtree scheduling and
  per-agent limits. The run-dollar limit above blocks new delegation; it does
  not retroactively cancel running work, and unknown cost is not a hard cap.
- **Providers:** configure endpoints, credentials by reference, and provider
  concurrency in `providers.toml`.
- **Interface:** theme, motion, mouse, session defaults, pinned workspaces,
  and workspace discovery roots are stored separately in `ui.toml`; see the
  [TUI guide](tui.md) and
  [theme overrides](theme-overrides.md).
- **History and storage:** configure completed-run and artifact retention.
  Inspect eligible runs and protected reasons with `aether retention preview --json`.
  [Retention](log-retention.md) is not a total-disk quota or a backup.
- **Tools and integrations:** configure MCP servers, web search, webhook
  delivery, and optional voice. Native agents keep their native tool setup.

Daemon configuration changes generally require a restart. GitHub watcher
settings are stored in the daemon database and can be changed live.

### Codex estimate rates

`list_models` shows the rate used for each Codex model as
`api_equivalent_cost`. By default the rate comes from the matching OpenAI API
model. To override it for Codex, add a model entry in `providers.toml` and
set its rates in dollars per million tokens. For example:

```toml
[[providers.codex.add_models]]
id = "sol"
name = "GPT-6.2 Sol"
tier = "balanced"
default_effort = "high"
capabilities_from = "sol"

[providers.codex.add_models.capabilities.cost]
input_per_mtok = 3.0
cache_read_per_mtok = 1.0
output_per_mtok = 9.0
```

Usage records carry the result as `estimated_cost_usd`. Dollar budgets use
known costs and leave subscription estimates out of their calculation.

## Model aliases

`aether models` shows full model IDs. Either a full ID or an alias works in
`provider/model` settings and `--model`. Aliases follow the registry's current
family version; use a full ID to pin a version.

- `anthropic` and `claude-code`: `opus`, `opus-5-5`, `opus-5.5` →
  `claude-opus-5-5`; `sonnet`, `sonnet-5-5`, `sonnet-5.5` →
  `claude-sonnet-5-5`; `haiku`, `haiku-5-5`, `haiku-5.5` →
  `claude-haiku-5-5`; `fable`, `fable-5-2` → `claude-fable-5-2`;
  `fable-5-1` → `claude-fable-5-1`. On `anthropic`, the retired
  `claude-fable-5` still names Fable 5.1 (`claude-fable-5-1`), not 5.2, as
  the model to use instead; it stays so that stored configs naming it get a
  pointer to the closest version.
- `openai`, `openai-responses`, `openai-codex` and `codex`: `astra` →
  `gpt-6.3-astra`; `terra`, `gpt-5.6-terra` → `gpt-6.1-terra`; `sol` →
  `gpt-6.2-sol`; `luna` → `gpt-6-luna`. The superseded `gpt-6.2-astra`,
  `gpt-6-astra` and `gpt-6.1-sol` stay valid by id.

## Common settings

These settings live in `config.toml`; dotted names identify the TOML
section and key. Omitted settings use the shipped defaults.

| Setting | Default | Purpose |
| --- | --- | --- |
| `model.default` | Balanced-tier model of the first ready provider (`claude-code/claude-sonnet-5-5`, `codex/gpt-6.1-terra`) | Choose the default `provider/model`. A malformed value fails config load; an unknown model is refused when an agent is created, naming the valid choices. It is never replaced silently. |
| `model.claude_oauth_token_file` | Unset | File with a long-lived Claude Code token. See [Claude long-lived token](#claude-long-lived-token). |
| `providers.usage_stale_after` | `900` | Seconds before cached provider usage is stale; zero marks reports stale as soon as time advances. |
| `providers.usage_refresh_interval` | `600` | Minimum seconds between explicit refresh attempts for one provider; must be positive. |
| `providers.usage_refresh_timeout` | `15` | Probe deadline in seconds; must be positive. |
| `scheduler.max_concurrent_turns` | `32` | Bound simultaneous model turns. |
| `scheduler.max_concurrent_engine_turns` | Unset | Add a limit for native CLI turns. |
| `scheduler.run_budget_usd` | Unset | Refuse new delegation once recorded run spend reaches the limit. |
| `scheduler.run_hard_stop_usd` | Unset | Hard spend stop per run, in dollars. See [Run hard stop](#run-hard-stop). |
| `scheduler.run_hard_stop_tokens` | Unset | The same stop in total tokens, for engines that report no dollar cost. |
| `approval.default` | `"yolo"` | `"ask"` gates external effects; local mutations need an explicit agent policy. |
| `retention.completed_run_days` | `7` | Retain eligible completed runs this many days. |
| `retention.resume_window_days` | `30` | Wake or reopen a finished agent in its own session within this many days; run history is kept `completed_run_days` (or `storage.event_history_days`) past it; engine sessions and the workspaces of agents that can still be woken are kept at least this long. `0` always resumes from the checkpoint. |

### Claude long-lived token

Concurrent `claude -p` children that share one login file can race when the
login's refresh token rotates. A long-lived token from `claude setup-token`
never needs refreshing, so no child touches the login file.

1. Run `claude setup-token` and copy the printed token.
2. Save it to `~/.config/aether/claude-oauth-token` (the config directory
   above), on one line.
3. Run `chmod 600 ~/.config/aether/claude-oauth-token`.
4. Set it in `config.toml`:

   ```toml
   [model]
   claude_oauth_token_file = "~/.config/aether/claude-oauth-token"
   ```

5. Restart the daemon once for the setting to load.

Aether reads the file at every Claude child launch and passes the token only as
`CLAUDE_CODE_OAUTH_TOKEN` in that child's environment, never in arguments or
settings. To rotate, rewrite the file; no restart is needed. A leading `~/`
means `$HOME`; any other path must be absolute. Unset, nothing changes.

A launch is refused, naming the path and never the content, when the file is
missing, is a symlink or not a regular file, belongs to another user, is
readable by group or others (use mode `0600` or `0400`), or is empty,
multi-line, shorter than 8 characters, or holds anything but letters, digits
and `-_.~+=`. Whatever that child prints is masked: the token reads
`[REDACTED:known_secret]` in its output and errors and in the events kept of
them, also where the output escapes it as JSON `\u` sequences or streams it
split across deltas. Streamed tool input is held until its block ends, then
sent whole, decoded and masked. Listing
`CLAUDE_CODE_OAUTH_TOKEN` in the hidden environment variables keeps it out of
the child.

### Run hard stop

When a run's recorded spend (every agent in it, ended ones included) reaches
`scheduler.run_hard_stop_usd` or `scheduler.run_hard_stop_tokens`, the daemon
interrupts every running turn in that run and records one `run.hard_stop`
event with the reason, the limit and the measured spend. The agents are
interrupted, not failed. The TUI shows the event, and `aether status` lists the
configured stops and reports the held run as a problem.

Turn admission also reserves the run's average turn cost for each turn already
running and for the candidate, and refuses a turn that would cross the stop.
The refusal names the limit to raise. To resume, raise the limit in
`config.toml`, restart the daemon and message the agent. Dollar spend is a floor
when an engine reports no cost; use the token stop there. Both values must be
positive, and with neither set nothing changes.

`network.default` is `"allowed"`. Scope and native-engine restrictions still
apply; approval policy alone is not a sandbox. See the
[engine integration guide](engines.md) and [known limitations](known-limitations.md).

## Providers

`aether providers` and the TUI usage view show remaining percentages and reset
times in UTC. These are passive observations from provider turns, not balance
probes. In `config.toml`, `[providers] usage_stale_after = 900` sets the freshness
threshold in seconds (15 minutes by default). Newly configured subscriptions
appear automatically, even before they report usage.

To allow explicit refresh to spend a small native engine turn, opt in for each
provider in `providers.toml`:

```toml
[providers.codex]
usage_probe = "turn"
```

`usage_probe` defaults to `"disabled"`; set it to `"disabled"` again to revoke
opt-in. The `refresh_provider_usage` protocol command and harness/MCP tool
accept an optional provider id; omission considers all enabled providers.
They probe only stale usage. Fresh observations, a refresh already in flight,
and attempts within `usage_refresh_interval` are skipped. The interval counts
failed and unsupported attempts too. Reading usage never triggers a refresh,
and refresh never changes provider routing.

Probe turns use the provider's native engine in an isolated temporary workspace
with a minimal prompt and no MCP tools. API adapters do not perform probe turns;
opting an API provider in returns a per-provider error. Results include each
provider's cached headroom and a status, with an error message when a probe
fails, so one provider's failure does not hide the others. A timed-out probe
is cancelled, with up to five further seconds for cleanup. If cleanup cannot
finish, that provider returns `quarantined` for further refreshes until daemon
restart. This does not block the scheduler's ordinary exhaustion recovery canaries.


One signed-in native CLI **or** one configured API provider is enough.
These are all the provider IDs in the [built-in registry](../crates/aether-model/src/builtin.rs).
Native engines keep their CLI's tools and subscription sign-in; hosted APIs
use separate API access. Grok and Gemini consumer subscriptions are not
supported sign-in routes: use an xAI or Google API key.
The native CLI login commands below are only needed if you have not already signed in to that CLI.

| Provider id | Kind | Sign-in or key variable | Checked for 1.0 |
| --- | --- | --- | --- |
| `claude-code` | Native Claude Code CLI | `aether login claude-code` (Claude subscription) | Unit and scripted-CLI tests; live paired runs on 2026-10-10/11 ([measurements](benchmarks.md)) |
| `codex` | Native Codex CLI | `aether login codex` (ChatGPT subscription) | Unit and scripted-CLI tests; live paired runs on 2026-10-10/11 ([measurements](benchmarks.md)) |
| `anthropic` | Hosted Messages API | `ANTHROPIC_API_KEY`; also `ANTHROPIC_AUTH_TOKEN` or imported Anthropic profile | Messages adapter: fake-server tests |
| `openai` | Hosted Chat Completions API | `OPENAI_API_KEY` | Chat adapter: fake-server tests |
| `openai-responses` | Hosted Responses API | `OPENAI_API_KEY` | Responses adapter: fake-server tests |
| `openai-codex` | Operator-configured Codex Responses dialect; disabled by default | No built-in login or key variable; supply endpoint and auth, then enable in `providers.toml` | Codex dialect: fake-server tests; disabled-default unit test |
| `xai` | Hosted xAI (Grok), Chat Completions API | `XAI_API_KEY` | Shared Chat adapter: fake-server tests |
| `google` | Hosted Google (Gemini), OpenAI-compatible API | `GEMINI_API_KEY` or `GOOGLE_API_KEY` | Shared Chat adapter: fake-server tests |
| `groq` | Hosted Groq, Chat Completions API | `GROQ_API_KEY` | Shared Chat adapter: fake-server tests |
| `openrouter` | Hosted OpenRouter, Chat Completions API | `OPENROUTER_API_KEY` or `aether login openrouter` (browser sign-in issues an API key) | Shared Chat adapter: fake-server tests; no live browser check |
| `ollama` | Local Ollama server | None by default | Shared Chat adapter: fake-server tests |
| `lmstudio` | Local LM Studio server | None by default | Shared Chat adapter: fake-server tests |
| `vllm` | Local vLLM server | None by default | Shared Chat adapter: fake-server tests |
| `llamacpp` | Local llama.cpp server | None by default | Shared Chat adapter: fake-server tests |

The native CLI measurements cover the named trials, not every model or account.
The [API conformance suite](../crates/aether-model/tests/conformance.rs)
replays recorded response fixtures through a fake HTTP server, shared by
providers using the same protocol. It does not verify each vendor's endpoint,
account access, or an installed local server. The API checks listed above
are automated coverage; live API service and account sign-in checks are not
recorded for 1.0.

`openai-codex` ships without an endpoint or OAuth login. The built-in ChatGPT
subscription route is `codex`, the official CLI. Further native CLIs can be
added by implementing the [engine trait](engines.md#the-trait) and
[registering the engine](engines.md#registering-one); they are not enabled
by adding an HTTP provider.

Keys named above must be available in the daemon's environment. Alternatively,
`aether login xai`, for example, prompts for and stores an API key. A stored
credential takes precedence over environment keys. Anthropic also supports
importing an `ant` profile; this is distinct from Claude Code's CLI login.
Local providers need a running server with a model loaded; configure auth
explicitly if your server requires it.

`providers.toml` can also add a model to a built-in provider: Claude's 1M
context window is never on by default, and
[Use the 1M window](engines.md#use-the-1m-window) shows the entry that adds it.

### Add an OpenAI-compatible endpoint

Add this to `providers.toml` in the configuration directory. It matches the
[shipped example](../crates/aether-model/src/config/templates.rs) and assumes
a local server serving `qwen3-coder` at `http://localhost:8080/v1` without
authentication. Replace the URL, model ID and capability limits to match
your server. Aether appends `/chat/completions` to the base URL.

```toml
[providers.local-llm]
name = "Local llama-server"
protocol = "openai-chat-completions"
base_url = "http://localhost:8080/v1"
auth = { none = true }

[[providers.local-llm.add_models]]
id = "qwen3-coder"
name = "Qwen3 Coder (local)"
# A price is what tells a subscription agent's fallback guard this model is
# free; omit it and it is refused as unknown, metered cost.
capabilities = { context_window = 65536, max_output_tokens = 8192, cost = { input_per_mtok = 0.0, output_per_mtok = 0.0 } }
```

The zero prices describe a free local server; do not copy them for a paid
endpoint. For an endpoint requiring a key, replace the `auth` line with
`auth = { api_key_env = ["MY_PROVIDER_API_KEY"] }` and make that variable
available to the daemon. Restart the daemon after editing; the model is
then selectable as `local-llm/qwen3-coder`. This example's configuration is
checked locally; inference still depends on your server and model.

## State and connections

`AETHER_DATA_DIR` overrides the platform data directory, which holds
`aether.db`, logs, artifact payloads, and the images sent with messages
(`aether.attachments/`). `AETHER_SOCKET` selects a daemon
socket; `--socket` overrides it for a CLI invocation. The default is
`$XDG_RUNTIME_DIR/aether/aetherd.sock` where a runtime directory is available,
otherwise `aetherd.sock` in the data directory.

Optional `[listen]` settings expose the protocol over token-authenticated TCP.
There is no built-in TLS; use an SSH tunnel. `[serve]` settings configure the
separate webhook/event bridge. See the [protocol](protocol.md),
[MCP](mcp-servers.md), and [GitHub watcher](github-watcher.md) guides.
`[github_watcher] review_sweep_prs` (1 to 50, default 30) bounds how many pull
requests one pass of the watcher's
[review sweep](github-watcher.md#review-sweep) reads; the watcher's other
settings live in the daemon, not in this file.

### Remote control

`[remote]` holds the fixed limits of [remote control](remote.md). Whether the
listener is enabled, its public origins and push are changed live with
`aether remote`, never here. Nothing listens until `aether remote enable`.

```toml
[remote]
address = "127.0.0.1:8377"
allow_remote = false
max_connections = 32
idle_timeout_secs = 300
push_previews = false
push_subject = ""
push_hosts = []
```

| Key | Default | Meaning |
| --- | --- | --- |
| `address` | `"127.0.0.1:8377"` | `host:port` the listener binds once enabled. |
| `allow_remote` | `false` | Required to bind outside loopback; the listener speaks plaintext HTTP. |
| `max_connections` | `32` | At least 1. HTTP connections served at once, and WebSockets open at once. |
| `idle_timeout_secs` | `300` | At least 3. A WebSocket silent for this long is closed. |
| `push_previews` | `false` | Let a push notification carry a short preview of what an agent wrote. |
| `push_subject` | `""` | VAPID contact, a `mailto:` or `https://` URL; empty derives it from the first public origin. |
| `push_hosts` | `[]` | Extra push service hosts a device may subscribe with: exact names or `*.suffix`. |

Unknown keys and values that cannot mean what they say are refused when the
configuration loads.

## Storage

Filesystem maintenance runs in the background at startup and hourly. Inspect
usage and each cleanup decision with `aether storage`, or use
`aether storage gc --dry-run` before `aether storage gc`. These commands connect
to an existing daemon. `--json` includes byte counts, scan-limit flags, and the
last real sweep in this daemon process. Cleanup is host-only; paired remote
clients cannot request deletion.

```toml
[storage]
retention_days = 14
# workspaces_days = 14
# engine_sessions_days = 14
# backups_days = 14
# logs_days = 14
# artifacts_days = 30
# event_history_days = 7
workspace_grace_seconds = 3600
backups_keep = 3
migration_backups_keep = 2
gc_interval_seconds = 3600
# free_space_floor_bytes = 5368709120
# build_output_dirs = ["target", "node_modules", ".venv", "__pycache__", "dist"]

# [storage.repository_build_output_dirs]
# "/home/user/src/example" = ["target", "build"]
```

Per-kind day overrides inherit `retention_days`, except artifacts and event
history, which retain their existing `[artifacts]` and `[retention]` policies
unless explicitly overridden here. Zero disables cleanup of that kind; log
size bounds still apply. Day values must be integers from 0 through 65535;
`backups_keep`, `migration_backups_keep` and `gc_interval_seconds` must be
positive. Unknown keys and
invalid values fail configuration loading. A zero grace period is allowed.

Each daemon's copy of its own build, in `bin/` beside the database, is kept
while that daemon runs and removed once it has stopped; `aether storage`
lists these under `bridge_copies`. No setting changes this.

Eligible clean delegated workspaces are removed after the grace period, without
waiting fourteen days. A workspace whose completed or failed owner ended inside
`retention.resume_window_days` is kept, since a wake resumes the owner there. Ownership comes from an agent's workspace root at or
inside that workspace, the manifest delegator and its descendants, or an
explicit resource lease or integration. The delegator's ancestors and a broad
scope or `allowed_paths` permission alone do not establish ownership. Every
owner must be stopped: a live or paused owner, one with a turn, lease or
resource in flight, an integration journal, dirty files, or commits not saved
on another source-repository ref protect the workspace regardless of age. A
Failed or Cancelled child counts as stopped once its delegator has ended too,
since nothing can then wake, restart or integrate it. When the source checkout
the workspace was made from is gone, the delegator no longer protects it
either: GC then runs Git in the repository's common Git directory. After a
removal GC runs `git worktree prune` in the source repository, and a failed
prune is named in that workspace's report entry. Waking or restarting an agent
whose workspace was collected is refused. Read-only Git probes run before the
runtime gate; GC rechecks filesystem identity and admission under the runtime
locks.
Ignored files and paths it cannot safely inspect may also protect a workspace;
retention never overrides the work-preservation checks. Inventory and cleanup
are bounded per pass, so large directories may take several sweeps and byte
counts marked partial are lower bounds.

Build output is the exception. A directory named in `build_output_dirs`
(anywhere in the workspace) that Git reports as ignored in its entirety is
sized by its disk blocks, without the per-workspace entry limit, and does not
protect the workspace. Before GC removes such a workspace it deletes that build
output, then runs every check again with nothing excluded. A directory holding
a tracked file, a symlink, or one only covered by your global excludes file
is not build output. `repository_build_output_dirs` replaces the list for the
workspaces of one source checkout, keyed by its absolute path. Names are plain
directory names; `.git`, `..` and paths are refused.

GC keeps a workspace with other unsaved work, and its build output with it.
`aether storage gc --prune-build-output` also deletes the build output of such
workspaces when their owners are finished and the grace period has passed;
add `--dry-run` to list each path and its bytes first. Workspaces of live or
resumable agents are never touched. Each run inspects the same bounded number of
workspaces as a sweep, so repeat it while the report says `truncated`.

Migration backups are zstd-compressed and never number more than the newest
`migration_backups_keep`, whatever their age. Within that cap, GC keeps
**both** the newest `backups_keep` snapshots and every snapshot within the
retention window. Unrecognized files are preserved. See
[migration backups](migration-backups.md) for restoring one. Logs
retain their existing seven 16 MiB segment limit and gain age rotation and
pruning under the same cross-process writer lock. Legacy logs remain untouched
because old versions may still write them. Age maintenance runs when a log
writer starts or writes; inactive streams remain bounded by size. See
[log retention](log-retention.md).

`free_space_floor_bytes` overrides the scheduler's low-disk floor. Unset keeps
the existing default (the smaller of 5 GiB and 2% of the filesystem), or the
configured `scheduler.min_free_disk_mib`. Zero disables the floor. New turns
wait below the floor, and optional log writes wait in a bounded memory buffer;
required recovery/database writes are still attempted.

New native engine sessions get durable ownership records independent of
completed-run history. `engine_sessions_days` inherits `retention_days` (14 by
default), and never less than `retention.resume_window_days`; zero disables
deletion. Only exact recorded Claude Code or Codex log
files qualify. Their native session identity must match the record within the
first 64 KiB, and the file modification time, ownership creation time and latest
owner state must all be outside the retention window. Cancelled owners qualify
once their turns have ended. Completed and failed owners remain resumable,
including when archived or blocked by limits. A failed owner qualifies after
a durable restart successor prevents waking the original agent. Restart uses a fresh native
session, so it does not require the predecessor's native log. When history
expiry removes an agent, that same transaction records its terminal status and
latest state time in session ownership. This evidence permits later native-log
cleanup even with the default seven-day history and fourteen-day log windows:
an expired agent cannot be woken or restarted. A currently present agent row
always takes precedence over earlier expiry evidence. Antigravity sessions are
recorded by agy's session UUID with no log path: agy keeps them in its own
database, which engine GC never deletes.

Engine GC preserves user sessions, pre-upgrade sessions without ownership,
unknown paths, missing owner history without expiry evidence, shared or ambiguous
paths, references from
another agent, active turns, symlinks in any path component, hard links, files
owned by another user, and files writable by another user or group. Unsupported
or mismatched native headers are retained. No directory scan or filename alone
establishes ownership. Native headers identify a session, not the provenance of
every byte; see [filesystem limitations](known-limitations.md#files). Admission
is rechecked under the runtime gate and scheduler locks before unlinking; file
identity, size, permissions and modification/change times must still match the
inspection. Unexpected inspection or unlink errors fail the sweep visibly.

Engine reports include per-path actions and reasons, measured bytes, eligible
bytes and removed bytes. At most 10,000 recorded paths are inspected per sweep;
all ownership records participate in ambiguity checks. A daemon-local cursor
advances only on successful real sweeps, so retained or missing records do not
starve later paths. A dry run previews the next real sweep without advancing
that cursor. Byte totals are lower bounds when `truncated` is true. Ownership
records survive deletion; missing files are reported without rediscovery.

Protected engine logs and workspaces, legacy logs, and explicitly disabled
retention remain possible sources of growth; this policy is not a hard disk
quota. Logs whose owner history expired before final-state evidence was recorded
are retained. SQLite reuses expired history pages rather than necessarily
shrinking its file.

## Agent temp dirs

Each agent gets a private temp directory, exported as `TMPDIR`, `TMP` and
`TEMP` to the processes it starts: its engine CLI, and the commands and
background jobs it runs on the host.

```toml
[agents]
# temp_root = "/var/tmp/aether"
```

`temp_root` must be an absolute path. `~` and environment variables are not
expanded. When unset, the root is `t` in the data directory, beside
`aether.db`. Aether never falls back to the system temporary directory, but a
data directory inside `/tmp` puts the root there too, and `aether doctor` warns
only if that filesystem is in memory or the path is long. Set `temp_root` or
move the data directory.

The doctor warning about a long path, such as a sandbox home directory, is
cleared by a short path in the `[agents]` table of `config.toml`:

```toml
[agents]
temp_root = "/var/tmp/ae"
```

The daemon resolves the root to its real path once at startup, following any
symlinks in it, and uses only that path from then on: it is what agents get as
`TMPDIR` and what `aether doctor` and `aether storage` report. The daemon
creates the root with mode 0700. It refuses a root that belongs to another
user, that is writable by group or others, or that its owner cannot read, write
and search. It also refuses a root with a parent directory on its real path
that belongs to a user other than you or root, or that others can write without
the sticky bit. A `.aether-instance` file in the root records the instance that
owns it. A root claimed by another instance is refused, so give each daemon its
own `temp_root`. Before each agent process starts, the daemon checks the root
and its claim again. It checks the parent directories only at startup and when
it has to create the root again, so keep their ownership and permissions as
they are. At startup the daemon also removes staging files named
`.aether-instance.<id>` that an interrupted claim left in the root.

A configured `temp_root` that fails these checks stops the daemon from
starting. The default root does not: if it cannot be created or fails a check,
the daemon logs a warning, `aether doctor` reports it, and agents keep the
daemon's own temp directory, as they did before agent temp dirs existed.

Each agent's directory is named after the last 12 characters of its id (for
example `<root>/4K9Z2M7QX1AB`). It is created with mode 0700 just before the
agent's first process starts, and created again if it was deleted. If an
existing directory is a symlink, belongs to another user, or has any mode
other than 0700, the agent's turn or command fails until it is removed.

Startup and `aether doctor` warn when the root is on tmpfs or ramfs, and when
the root's real path plus 13 bytes exceeds 50 bytes, which leaves tools too little room
for Unix socket paths. Claude Code's sandbox sets `TMPDIR` to a `claude-<uid>`
directory inside the agent's, 12 bytes longer for a four-digit uid, so the
warning shows both lengths. On macOS the default root,
`~/Library/Application Support/aether/t`, plus an agent's directory is about
62 bytes, so this warning always appears there. Set `temp_root` to a short,
absolute directory that only you can write, such as `/Users/<you>/.aether-t`. `aether storage` reports the total bytes and the number
of agent directories under `agent_temp`. Storage GC removes directories created
with a full agent ownership marker once the agent is completed, cancelled, or
failed with a durable successor, and has no admitted turn, lease or resource.
A failed agent without a successor can still resume, so its scratch is kept.
`aether storage gc --dry-run` previews these decisions. Cleanup never follows
symlinks or crosses filesystems. It checks the leaf before deleting in batches
and can resume a recorded claim after shutdown, even if the owner's history
has expired. A receipt also permits removal of an empty leaf whose ownership
marker is gone. If that leaf still has scratch, inspect it and move the
remaining contents outside the agent temp root before retrying. Without a
matching receipt, unmarked leaves and leaves with unavailable agent history
are kept. Cleanup refuses trees deeper than 64 levels. The byte inventory is
bounded and describes the tree before cleanup.

## Agent processes

Each engine an agent runs starts as the leader of its own process group, with
`AETHER_ENGINE_AGENT` set to the agent's id in its environment, which its
descendants inherit. Aether's own shell tool sets the same variable on every
command it runs on the host, in the foreground or the background, so a browser,
dev server or other helper that a command detaches (a new session, a double
fork) still carries its agent's id after it leaves the command's process group.
Containers run by the Docker daemon do not, and are not Aether's to stop,
except that a daemon start kills the containers of Aether's own container
backend that an earlier daemon on the same store left running, before any
turn starts. If that sweep times out or a `docker ps` or `docker kill`
fails, each agent whose mutating call was in flight waits for inspection,
even a headless one, since its container may still run, after a host reboot
too. On Linux, once the engine is running, the daemon asks the
user systemd manager to move it into a transient scope named
`aether-engine-<agent>-<id>.scope`, whose cgroup then holds every descendant,
even one that cleared its environment or started its own session. A process
the engine forked before the move stays outside the scope and is found by its
tag. Without a working user systemd the engine keeps its process group and tag
alone; the engine is already running, so this never delays or fails it. Set
`AETHER_ENGINE_SCOPE=0` in the daemon's environment to skip the scopes.

Every engine scope joins `aether-agents.slice` (inside `aether.slice`), so
the builds and tests agents run yield CPU and disk to the person's own
programs. Every `aetherd` on the machine using the same systemd user manager
shares this slice and its memory limit. Use the same `[resources]` settings
across those daemons:

```toml
[resources]
agents_cpu_weight = 20    # 1-10000; app.slice has 100
agents_io_weight = 20     # 1-10000
agents_memory_high = "off" # opt in with bytes or a size such as "16G" or "50%"
```

These are the defaults. `"off"` turns one limit off; with all three off,
scopes stay where they ran before, and the first engine resets whatever an
earlier configuration left on the slices. When memory throttling is off, the
first engine sets `MemoryHigh=infinity`, clearing the old 1.5.0 default.
An explicit limit accepts bytes or a K, M, G, T or % suffix. `MemoryHigh`
throttles and reclaims memory across all agents above their shared limit.
The weights sit on `aether.slice` too, since cgroup weights only
compare siblings. The daemon sets the slice with `systemctl --user
set-property --runtime` when it starts its first engine, so a reboot forgets
it. If that fails, engines run outside the slice, as before, and the daemon
logs a warning once. `IOWeight` needs the user manager to delegate the `io`
controller, which systemd does not by default. `aether status` shows the slice
and its limits on its `slice` line. With a memory limit configured, both
`aether status` and `aether doctor` report increasing `memory.events` high
counts or elevated slice memory PSI. `aether doctor` shows the configured
limits beside what systemd holds, says which controller a limit lacks, and
says once when there is no systemd user manager.

What an agent leaves running when it ends depends on how it ends.

- A delegated child that completes normally under a live ancestor stops
  nothing. What it and the agents that handed up to it left running -
  processes carrying their tags or in their engine scopes, and their
  background shell jobs - passes to the nearest live ancestor, usually its parent. That agent
  can read and stop the background jobs as its own, and gets a message from
  the system listing each process it took over by pid and command line, past
  the first 50 by pid alone. The
  child records the same as an `agent.processes_handed_up` event with `to`,
  `generation`, `to_generation`, `pids`, `processes` and `jobs`. A child that delegated a server to run on
  thus leaves it running for its parent to use. The message arrives once the
  child's turn is over, after the result of its task. If the ancestor ended
  meanwhile, the jobs go on as its own end would have sent them, and the
  message and event name the live agent that holds them in the end; when
  none is left they are stopped and no message is sent. An owner that ends
  just after it was told hands them on, or stops them, with its own end, and
  the next owner is told in turn.
- Any other end stops them: a child that fails or is cancelled, the root of
  a task tree (an agent with no live ancestor) however it ends, and an agent
  that runs out of time or budget. The ending agent's processes are stopped
  together with what was handed up to it: the processes of each completed
  agent that handed up to it, and of those that handed up to them in turn.
  The daemon records each hand-up, so this follows who took what, not the
  agents' current ancestry: a failed agent a child handed up past does not
  take that child's processes if it is woken later. A wake after completion
  starts the agent's next process generation. It owns what it starts from
  then on, and its earlier hand-offs stay with their recorded owners.
- An agent that has ended but whose own stop has not run yet still counts as
  live for both rules: a child completing meanwhile hands up to it, and its
  stop decides what happens to that, while a sweep of the agent it handed to
  leaves it and what it holds to its own stop.

To stop them the daemon sends `SIGTERM` to every live process in the swept
agents' scopes or carrying one of their tags, including any forked meanwhile,
and sends `SIGKILL` to whatever is left after the grace. A process forked
as the grace ends, after the last `SIGTERM` round, gets `SIGKILL` alone: a
grace that waited for every newcomer would never end for one that keeps
forking. A background job's stop works the same way, in rounds 50 ms apart. It records what it
stopped on the ending agent as an
`agent.processes_reaped` event, with the pids, the ones that needed `SIGKILL`,
and in `survived` any still alive after that. Only processes of the daemon's
own user are signalled, and never the daemon itself. A turn cancelled as its
agent ended starts no host command or engine after the reap begins; one it was
already starting is in place before the reap looks, and the reap waits, up to
11 seconds, for an engine still being moved into its scope. If an agent is restarted
during the grace, or before the reap begins, the reap drops it, so its next engine
is spared, and so is what it hands up should it end again, and goes on stopping
the other agents' processes. Each round holds new engines and host
commands from starting, and a failed agent from being woken, while it checks
which agents are still ended and signals, so a restarted agent's next engine,
or what it hands up, is never among those signalled.
An ending agent's background jobs are taken from it at its end, under the
same lock a wake takes, so a job it starts once woken stays its own.

A process meant to outlive the whole task tree, and the daemon, can be kept:
start it with `AETHER_KEEP_PROCESS=1` in its environment, which what it starts
inherits. No sweep signals such a process: not at an agent's end, not when the
background shell job that started it ends or is stopped, and not at a daemon
stop. Each process is signalled on its own, scopes included, so a kept one
inside an engine's scope is spared too; there, a process whose environment
cannot be read (a non-dumpable one) is treated as kept, as the mark cannot be
ruled out. When a background job is stopped, or its shell exits on its own,
what is in its process group is signalled one process at a time, sparing a
kept one and one whose environment cannot be read; the shell is reaped only
afterwards, so the group id cannot be reused meanwhile. The job's shell, or
what it `exec`s, is the job and is stopped with it even if marked. Stopping a turn, the
end of a foreground command, and recovery after a crash still signal the
whole process group, so a kept process must also leave it, for example
`AETHER_KEEP_PROCESS=1 setsid -w sh -c './server </dev/null >server.log 2>&1 & echo $!'`.
This starts the service from a new session and prints its PID before the
launch command exits. Agents get this command in their assignment. Whoever
starts the service is responsible for stopping it when it is no longer needed.

A daemon shutdown ends no agent. It stops each running engine's process
group, as for any interrupted turn. On Linux it then stops what those engines left outside
their groups, as a start after a crash would: each process carrying an
interrupted engine's token that runs for no agent or for the agent whose
turn the stop cut short, such as the command Claude Code was running in a
session of its own, unless it is kept. A server that engine started for its
agent goes with it, since the stop cannot tell it from the command; start
one with `AETHER_KEEP_PROCESS=1` to keep it. From then on it refuses to start any host command or
engine, letting one already being started finish first, and it stops every
background shell. It then sweeps processes carrying a tag or in an engine
scope of any agent its store ran, including live agents and their completed
children. Imported agents and other daemons' agents are spared. The grace is
`reap_grace_secs` but at most 3 seconds, after a wait of at most 5 seconds
for the cancelled turns to unwind. The daemon log records what it
stopped. A process is signalled only through a pidfd opened before its tag,
or its scope, and the keep entry are checked again, so a pid reused meanwhile
is never hit. Mark a server as kept if it must outlive a clean stop.

Shutdown waits up to 30 seconds for the runtime (including the agent process
sweep), then 3 seconds for connections to drain. The store has up to 2 seconds
for readers and writers to finish, then a separate 2 seconds for the final
store shutdown step, which includes the WAL checkpoint when earlier phases
finished. Cleanup has another 2 seconds. These waits can add up to more than
the default 10 seconds that `aether stop` waits for a local daemon. If the
command times out after acceptance, the daemon continues shutting down.
The daemon logs phases that exceed their deadlines and skips the final
checkpoint if an earlier phase is unfinished. Once store readers and writers
have finished, a slow checkpoint or a reader outside the daemon can defer the
checkpoint. Committed data remains readable in the WAL and is recovered on the
next open. A timed-out phase may finish in the background while the process
remains alive and keeps the daemon locks until it does.

The `stop_record` feature in [`Welcome.features`](protocol.md#optional-features)
advertises that the daemon records its shutdown result in
`<socket>.stop.<pid>.json` beside its socket. After confirming local exit,
`aether stop` reads that record to check whether shutdown was clean. A missing
record from a daemon that advertised the feature, or a record that reports
unfinished required work, makes the command exit with code 1. A remote stop
returns on acceptance.

`aether stop --json` reports `outcome` as `stopped`, `checkpoint_deferred`,
`accepted`, or `not_running` on exit 0. A stop that reaches its deadline
reports `timed_out` and exits 124. A shutdown error reports
`infrastructure_error` with an error message and exits 1. These outcomes
describe daemon shutdown. The result of a completed agent remains in its run
and can be read separately.

The tag attributes processes; it is not a security boundary. Any process of
the same user that sets `AETHER_ENGINE_AGENT` to one of the daemon's agents
is treated as that agent's, and a descendant that removes it is found only
through an engine scope.

A daemon that dies without a clean shutdown (killed with `SIGKILL`, out of
memory, crashed) takes its engines with it on Linux. Each engine process, and
each engine version probe, starts with a parent-death signal, so the kernel
sends it `SIGKILL` when the daemon dies. Its process group also holds a small
`/bin/sh` watchdog reading a pipe that only the daemon holds open; when the
daemon dies the pipe closes and the watchdog kills the whole group. It
ignores `SIGTERM`, so a daemon killed while stopping a group still kills it,
and the engine does not start until its watchdog is in the group. That
takes the processes the engine started in its group, such as the native CLI
a wrapper like the npm `codex` launcher starts, and its shell commands. A
version probe's group is killed as soon as the probe ends. The MCP bridge
exits when its engine's pipe closes. The next daemon start kills
the engines themselves: every recorded engine process group whose leader
still has the recorded pid and kernel start time, with the tool commands in
it, and every process of the daemon's user carrying a recorded engine's random
token that runs for no agent, or for an agent whose turn the crash cut short:
that may be the tool command the engine was running in a session of its own,
as Claude Code runs each, which the resumed turn must not race. A token
carrier that carries the tag of an agent with no turn in flight (a dev server,
a database, a `docker compose` client an agent started), or the keep entry, is
left alone there. Before it runs any turn the start then stops
what no live run holds. A process keeps its original tag and any engine
scope. The generation is in `AETHER_ENGINE_GENERATION`. The daemon follows
durable hand-offs to find its current owner, including when either agent has since been woken. An
older process without a generation tag belongs to its agent's first
generation. For completions from before hand-offs were stored, recovery
infers an owner from the live ancestry. A live run's own processes and what
was handed to it are spared, with no repeat notification. Handed-up host
background jobs keep their ownership through the journal. If an ancestor
could not be read at completion, the journal retains those jobs until
recovery settles their ownership. Their live shell
handles and attached streams end with the daemon. Aether records a
foreground shell call before its command starts and until it ends. On startup
the daemon kills
the process group of each one a crash cut short, as the call's end would
have: through its leader, held stopped while the group is signalled, while
that leader still has the recorded pid and start time, or, once the leader
is gone, each process of the daemon's user left in the group while the group
is still in the session it was recorded in and a process in it carries the
call's id. A group id another session took since is left alone. A group in
that session in which no process carries the id may be the call's, its id
cleared, or a later group that took the id: it is left alone too, and the
call's agent waits for inspection, even a headless one, so it never resumes
beside what may be its command. A process in the group that runs as another user (a
`sudo` child) cannot be signalled and is skipped; the rest of the group is
still stopped, and the call's agent waits for inspection, even a headless one. A call that cannot be recorded is not started, and a start
that cannot stop a recorded call refuses to run, naming the process group to
stop by hand. Engines are recorded the same way, while held before they
start: one that cannot be recorded is not started, a start that cannot stop
a recorded engine refuses to run and names its group, and the sweep for an
engine's token carriers repeats until a pass finds none it had not
signalled, so one forked behind it is caught. An agent that recovery resumes
never races its own interrupted command, and what the call detached is
spared as above. It
never signals a process it cannot tie to an engine it started or an agent it
ran.
macOS has neither a
parent-death signal nor a readable start time. There, an engine left by a
killed daemon runs until it exits on its own, and the next start reaps
nothing. Stop the daemon with `aether stop` rather than killing it.

```toml
[agents]
# reap_grace_secs = 10
```

`reap_grace_secs` is the grace between `SIGTERM` and `SIGKILL`, 10 seconds by
default and 300 at most. Finding the processes again needs `/proc`, so on
macOS only the stop of a turn's own process group applies.

## Build cache

Agents working in a repository workspace build into a cache outside it, so
a delegated worktree does not start its own cold `target/`. Each repository
and run gets one partition, `<root>/<repository>-<digest>/<run id>`, shared by
all the agents of that run, so an isolated child builds warm on its
siblings' output. Another run is another trust domain: it gets its own
partition and never writes into this one.

```toml
[build_cache]
# root = "/var/cache/aether"
# Unset means 15% of the cache's filesystem.
# max_bytes = 53687091200
# finished_grace_seconds = 900

# A listed table replaces the default, which is the one below.
[[build_cache.env]]
name = "CARGO_TARGET_DIR"
dir = "cargo-target"

# [[build_cache.env]]
# name = "npm_config_cache"
# dir = "npm"
```

Each variable is set to `<partition>/<dir>` for the agent's engine CLI and
for the commands and background jobs it runs on the host. The directory is
created with mode 0700 just before such a process starts, and is a writable
root of Claude Code's and Codex's sandboxes. `env = []` exports nothing.
Commands in a container get no build cache, since the container does not
mount it.

`root` must be an absolute path with no `..`; `~` and environment variables
are not expanded. When unset, it is `aether.build-cache` beside `aether.db`.
Variable names must be plain shell names other than `TMPDIR`, `TMP` and
`TEMP`, and each `dir` must be one plain directory name, used once.

A client that accounts for build output itself can name the directory for
an agent with `config.build_cache` on `create_agent` (see
[the protocol](protocol.md#optional-features)); its children inherit it.

`aether storage` reports the bytes, repositories and partitions under the
root as `build_cache`, apart from workspaces, with each partition's bytes,
last use, whether its run is live and what uses it. `aether storage
build-cache` shows that section alone, with the bytes kept against the
budget and why each partition is kept or would go; `--prune` runs storage
GC now and reports what it removed. A partition is in use while an agent
of its run is running, has work in flight or has a background job, or while
a process's environment or working directory points into it (read from
`/proc`); a partition in use is never evicted.

Storage GC runs every `[storage] gc_interval_seconds` (an hour by default).
It drops a finished run's partition once `finished_grace_seconds` have
passed since its last use, whatever the cache holds; a run is finished when
none of its agents in the store is still live. Then, while the partition
directories under the root hold more than `max_bytes`, whether Aether made
them or not, it evicts
partitions nothing uses: finished runs' first, then idle ones of live runs
such as a long-lived root agent's, oldest first within each. The disk guard
does the same as soon as the disk runs low. When what is left is still over
the budget, `aether status` says so. Last use is the latest activity of the
run's agents or the newest write at the partition's top level. Aether marks
each partition it creates with a `.aether-partition` file, and evicts only
marked partitions, or an unmarked one an earlier release made while an
agent in the store still builds into it, which it marks first. Anything
else under the root, such as an operator's own target directory, is
reported and kept, though its bytes count against the budget. So is a
partition that holds, or lies inside, a directory a client named with
`config.build_cache`. Evicted
partitions are renamed into `<root>/.evicting` and then deleted; a deletion
that fails is retried at the next sweep (each partition's marker is
removed last), and nothing in `.evicting` that Aether did not move there,
or that holds a client's directory, is removed. A failed agent woken later builds
cold again. The
agents of one run share a partition and can read and overwrite each other's
output; partitions of different runs are separate directories under one
user, not an operating-system boundary.

## Signed webhook door

`aether serve` reads `[[serve.webhook]]` routes from `config.toml`. Each
route's `secret_env` must name an environment variable containing at least
32 bytes of signing secret (after trimming surrounding whitespace). Use a
strong random value, for example `openssl rand -hex 32`, and a different
secret for every inbound route and outbound subscription. Startup errors
name the route and environment variable to fix without printing the secret.

POST the exact JSON body with one each of `X-Aether-Timestamp` (Unix seconds),
`X-Aether-Nonce` (1–128 letters, digits, `_` or `-`), and
`X-Aether-Signature: sha256=<hex>`. The signature is HMAC-SHA256 over
`<timestamp>.<nonce>.<body>`. Missing, repeated, empty or malformed signature
headers return 401; timestamps outside ±300 seconds and replayed deliveries
return 409. Bodies over 1 MiB return 413, including uploads declaring a much
larger size. Rejections log the route, status and a fixed reason, without
logging credentials or request bodies. `aether serve` writes these warnings
to stderr and the managed `serve.log` stream under the data directory
(`logs/serve.log/segments-v1/events.0.log`).

An optional `X-Aether-Delivery-Id` (1–128 letters, digits, `_` or `-`) provides
the replay key. Without it, Aether hashes the signature and timestamp. The
signed nonce is also remembered, so changing or removing the optional ID
cannot bypass replay detection. Duplicate delivery-ID headers are refused.

Replay records live in `webhook-replay.db` beside `aether.db` in the data
directory (`AETHER_DATA_DIR` overrides it). The file is owner-only and
survives `aether serve` restarts. Admission is committed before dispatch;
concurrent listeners sharing that file cannot both accept a delivery.
Records expire 630 seconds after admission: two 300-second windows cover
future-dated signatures, plus 30 seconds for clock skew. Expired records are
pruned on writes. Each route can retain 100,000 deliveries; saturation or
storage failure returns 503 and never evicts a live record to admit work.

Keep this file when restarting or upgrading. It is separate from the daemon
store and requires no daemon schema migration. A first upgrade from an
in-memory-only guard cannot recover deliveries accepted by the old process.
An accepted delivery stays consumed if subsequent dispatch fails; when
retrying, use a fresh nonce, timestamp and delivery ID as appropriate.
