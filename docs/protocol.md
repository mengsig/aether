# Daemon protocol

## Request correlation and malformed frames

Aether uses newline-delimited JSON. A client frame carries a nonzero unsigned
64-bit correlation key in `req`; a server reply echoes it in `id`. A command's
own `id` (for example, the memory to forget) is unrelated to correlation.

The daemon reads `req` before decoding the command. Typed decoding failures,
including unknown fields in strict specifications, invalid enum values, and
missing required fields, receive `invalid_argument` at that request's ID, with
the decoding diagnostic. After a successful hello, these errors leave the
connection usable. A malformed hello receives its correlated diagnostic and
closes the connection.

If the daemon cannot read an unambiguous, nonzero `req` (including invalid JSON,
a missing, duplicate, zero, negative, fractional, or out-of-range ID), it sends
an `invalid_argument` reply with `id: 0`, then closes the connection. ID zero is
reserved for connection diagnostics. Clients retain that diagnostic and fail
all pending requests when the connection ends, rather than waiting for request
timeouts. Transport framing failures, such as an overlong line or invalid UTF-8,
may close without a JSON diagnostic; clients still fail pending requests on
closure.

This policy uses the existing reply shape and reserved ID-zero/closure contract;
it does not introduce an incompatible wire change. It applies to every served
protocol version.

### Reply order

A connection may carry many requests at once, and replies can arrive in a
different order from their requests; match each reply to its request by `id`.
Reads (commands of the `observe` class in
[Authorization](remote.md#authorization), such as `status`, `get_tree` and
`get_transcript`) start as soon as they are read and run side by side, up to
16 per connection, so one slow read or write does not hold the next poll.
Further reads wait for a free slot, in order. Every other command runs one at
a time in the order it arrived, as it did before. `hello`, `subscribe` and
`unsubscribe` are answered before the daemon reads the next frame. `shutdown`
is answered once every command sent before it has run; after 30 seconds it
gives up the replies its client has not read. A client that reads no replies
at all is no longer read once its replies back up, as before, so a
`shutdown` it sends behind them is never read. A read sent before an earlier
command's reply arrived may not see that command's effects; wait for the reply
first when the order matters.

## Versions

The protocol is version 26 and the daemon serves versions 17 through 26. The window is
`MIN_PROTOCOL_VERSION` to `PROTOCOL_VERSION` in `aether-protocol`; the
`compat` module translates replies for the older versions.
A hello outside the window is refused with `incompatible`, naming both bounds.
The `Welcome` echoes the version in effect for the connection and reports the
window as `daemon_protocol_version` and `min_protocol_version`.

Only the daemon's answers are rewritten. Every field a newer version added to
a command is optional, so an older client's requests decode unchanged; the
test `no_command_requires_a_field_an_older_client_would_not_send` holds that
against the live schema.

Version 26 adds the read models a web console pages instead of loading
whole: `list_agents_page`, `get_tree`'s `root` and `role_prefix`,
`get_transcript_page` and `usage_breakdown` (see
[read models](#read-models)); the `invocation_seq` and `tool_use_id` of a
delta (see [delta order](#delta-order)); and `RemoteSettings.mounts` (see
[remote settings](remote.md#runtime-settings-remotesettings)). Each new
command and field is behind a feature below. A client on version 25 or older
receives every frame byte for byte as before: the numbering and the tool id
are withheld, and so are the mounts in a `remote` reply.

Version 25 adds the `credentials` exhaustion class: an agent suspended because
the provider refused its engine CLI's sign-in. Clients on versions 17 through 24
cannot decode it, so they receive that block reason as `usage_limit`; its
`detail` still names the refusal.

Version 24 adds a `level` to `append_note`: `info` (the default), `applied`
or `refused`. A level other than `info` needs a daemon on version 24 or later;
the Rust client refuses it to an older one before sending. The level rides in
the note event's payload, which older clients decode without it, so they show
the note as a plain one.

Within version 24, `update_agent` takes `subtree`, announced by the
`subtree_update` feature (see [raising a subtree's limits](#raising-a-subtrees-limits)).
It is left off the wire when false, so a plain update is unchanged; the Rust
client refuses `subtree` to a daemon that does not announce the feature.

Also within version 24, the `history_expired` error code reports a cursor
behind history retention, with the expired span; see
[expired history](#expired-history). Only a client that lists the
`history_expired` feature in its hello receives it.

Version 23 adds `append_note`, advertised by the `notes` feature, and the
`not_started` turn outcome: `replay` of an agent that has taken no turn
returns one turn-0 frame holding its notes. Clients on versions 17 through 22
receive that reply without the frame, as they did before notes existed.

Version 22 adds `workspace_diff`, `workspace_integrate` and
`workspace_discard`, advertised by the `workspace_review` feature. They are new
commands, so older clients never send them and see no change.

Version 21 adds the `no_model` error code: creating an agent or a schedule
with no model named, when the daemon has no default because no provider is
signed in. A model that is named but cannot be used keeps its own code.
Clients on versions 17 through 20 receive `invalid_argument` with the same
message, the code they got for it before.

Version 20 adds transient `accounting` deltas with absolute agent usage,
turn usage and the latest context token count. Live subscribers receive these
readings before coalesced accounting is committed. They replace prior figures;
they do not add spend to the later durable usage event. These deltas have no
sequence number and are not replayed. Clients on versions 17 through 19 keep
receiving durable accounting events and existing stream deltas; the daemon
withholds `accounting` deltas they cannot decode. Tree nodes also carry optional
`hidden_usage` for omitted child subtrees, so replacing visible live usage
preserves archived spend and its cost coverage.

Version 19 adds [images on a message](#images-on-a-message):
`send_message.attachments` and the `image_ref` content block. A version 17 or
18 client cannot decode that block and receives a line of text in its place.
A version 18 daemon ignores `attachments` and would deliver the text alone,
so it refuses a version 19 hello as outside its window; a client that falls
back to an older version for such a daemon must not send images to it (the
Rust client refuses with `unimplemented`).

Version 18 adds remote control, whose contract is [Remote control](remote.md);
the wire changes are:

- **Challenge frame.** `ServerFrame::Challenge` (`{"frame": "challenge",
  "nonce", "instance_id"}`) is sent first, and only, by the remote WebSocket
  carrier. The Unix socket and the token listener never send it, and a client
  never sends one. The carrier's hello answers it.
- **`Hello.device` and `Welcome.device`.** A device proves its enrolled key by
  signing the challenge in `Hello.device`. The `Welcome` names the
  authenticated device (`id`, `name`, `role`); it is absent on the Unix socket
  and the token listener. See [the handshake](remote.md#the-handshake).
- **Error codes.** `forbidden` (authenticated, but the transport or role may
  not run the command) and `unimplemented` (a protocol command this build does
  not serve). A version 17 client cannot decode them, so it receives
  `unauthorized` and `unavailable` with the same message.
- **Device provenance.** An actor caused over a device connection carries an
  origin naming the enrolled device. A version 17 client receives that actor
  as a user named `device:<name>`. See [provenance](remote.md#provenance).
- **Idempotency keys.** Eighteen commands take an optional `idempotency_key`:
  `create_agent`, `create_task`, `send_message`, `reply_to_question`,
  `trigger`, `create_schedule`, `resolve_approval`, `restart`, `cancel`,
  `interrupt`, `pause`, `resume`, `archive`, `update_agent`, `set_approvals`,
  `update_schedule`, `create_memory` and `add_approval_rule`. The same key with
  the same fields returns the first outcome; with different fields it is
  `invalid_argument`. See [idempotency keys](remote.md#idempotency-keys).
- **`resolve_submission` and `Welcome.submission_horizon`.** A read-only
  command that says what became of a keyed command whose reply was lost:
  `executed` with the original receipt, `absent_safe` when the host proves it
  never ran, or `unknown`. The proof compares the host's durable receipt
  ledger with the opaque horizon every version 18 `Welcome` carries, which a
  client keeps with each keyed command it sends. See
  [resolving a lost acknowledgement](remote.md#resolving-a-lost-acknowledgement).
- **New commands and replies.** Attention, host services (path completion,
  workspaces, git summary), remote administration, device management and push,
  each classified by the access class it needs
  ([authorization](remote.md#authorization)).

A version 17 daemon cannot decode these commands and ignores the new keys, so
it refuses a version 18 hello as outside its window rather than dropping them.

The Rust client negotiates on every transport that can open a fresh
connection: the Unix socket, the token listener and SSH. Its first hello asks
for this build's newest version. When the daemon refuses it, the client
connects again at the newest version that is in both windows, read from the
refusal ("this daemon speaks A to B"), or one older when the refusal does not
say. It stops when no version is left in common, and reports both windows.

A command a newer version added is refused by the client, before it is
written, when the connection speaks an older version: the error is
`unimplemented` and names the version it needs. A command added within a
version is announced by a `Welcome` feature instead, and refused the same way
when the daemon does not list it. `Command::introduced` in `aether-protocol`
classifies every command.

The versioning contract and negotiation are defined in `aether-protocol`'s
`PROTOCOL_VERSION` and `compat` module.

## Optional features

The `Welcome` lists optional features the daemon supports; a client ignores
names it does not know. `host_context` means `create_agent` accepts
`config.host_context` (`"full"` or `"lean"`, see
[lean host context](engines.md#lean-host-context)). It is left off the wire
when full, so an older daemon or client that never sees it behaves as before.
A client must check that the `Welcome` lists `host_context` before sending
`config.host_context`: an older daemon silently ignores the field and creates
a full agent.

`retired_models` in `Welcome.features` enables `list_retired_models` on protocol
26. Its `retired_models` reply carries an array of fully qualified `model` and
`successor` strings. For example, `codex/gpt-6-sol` points to
`codex/gpt-6.2-sol`. Archon skips the request when talking to a daemon without
this feature. The existing `list_models` command keeps its array of active
models. Read `superseded_by` (a model id on the same provider) and `efforts`
(an array of the effort levels the route sends distinctly, not a guarantee
that the model accepts each) as optional. An absent list means the daemon did
not report them.

`operator_memory_roles` means `create_memory` accepts the `role` and
`repository_role` operator scopes and the `repository` field on both repository
scopes. Check this feature before sending any of them. An older daemon rejects
unknown scopes or fields with a decode error; it cannot file the memory under
a different scope. The protocol version is unchanged.

`memory_recorded_by` means the `memories` query applies `recorded_by` (see
[memories by recorder](#memories-by-recorder)). A client must check it before
sending the field: an older daemon ignores it and returns every memory the
rest of the query matches, which would read as all of them having been filed
by the operator. The Rust client refuses such a query itself.

`repository_root` means `create_agent` accepts `repository_root` (see
[naming a checkout](#naming-a-checkout)). A client must check it before
sending the field: an older daemon ignores it and files the agent's memory
under its workspace's repository instead. The Rust client refuses such a
create itself.

`memory_proposals` means operator memories can await review before recall; see
[memory proposals](#memory-proposals). Check it before proposing, filtering or
reviewing proposals. The Rust client refuses these requests to older daemons.

`memory_feedback` means the host can record, retract and read evidence about
memories a task saw; see [memory feedback](#memory-feedback). Check it before
sending any of the three commands. The Rust client refuses them to older daemons.

`memory_v2` means memory replies carry `standing` (tier, state, support,
verification, refs, stale) and the daemon serves `memory_retrieval_explain`,
`consolidate_memories`, `memory_export`, `memory_import` and
`memory_migration_status`; see [docs/memory/MEMORY-V2.md](memory/MEMORY-V2.md).
A client lists `memory_v2` in its hello to receive `standing`; without it a
memory reply is exactly as before. The Rust client refuses the five commands
to older daemons.

`prune_build_output` means `storage_gc` applies `prune_build_output`: it also
deletes declared build output from finished workspaces that GC keeps for
another reason. An older daemon ignores the field and runs an ordinary sweep;
the Rust client refuses such a request itself.

`workspace_review` means the daemon serves `workspace_diff`,
`workspace_integrate` and `workspace_discard` (see
[workspace review](#workspace-review)). An older daemon refuses them as
unknown; the Rust client refuses to send them to one.

`repository_aliases` means the daemon serves `alias_repository` and
`list_repository_aliases` (see [repository aliases](#repository-aliases)). An
older daemon refuses both commands as unknown; the Rust client refuses to send
them to one.

The `provider_usage_refresh` handshake feature advertises the additive
`refresh_provider_usage` command; clients should check it before requesting a refresh.

`memory_context` means the daemon serves `memories_in_context` (see
[memories in context](#memories-in-context)). An older daemon refuses the
command as unknown; the Rust client refuses to send it to one.

`build_cache` means `create_agent` accepts `config.build_cache`: an absolute
directory the agent's builds use instead of Aether's per-repository
partition (see [build cache](configuration.md#build-cache)). Its children
inherit it. It must be absolute, valid UTF-8, without `..`, and not `/`; a
paired device cannot send it, and agents delegating with the `delegate` tool
cannot set it. A client must check the feature before sending the field: an
older daemon ignores it and the agent builds elsewhere. The Rust client
refuses such a create itself.

`references` means `create_agent` accepts `references` beside `objective`:
`[{"path": "/abs/mock.png", "kind": "image", "label": "approved mockup"},
{"path": "/abs/ledger.md", "kind": "file"}]`. The daemon checks each one as
`delegate` does (see [harness tools](harness-tools.md)), with no scope rule,
refuses the create naming any it cannot use, and records them on the task as
`references` (`kind`, `label`, canonical `path`, `size_bytes`, `sha256`, and
`image`, the stored copy). An image needs the daemon's attachment directory.
A keyed create digests `references` only when it has some. An older daemon
ignores the field, so check the feature first.

`notes` means the daemon serves `append_note` (see [notes](#notes)). An
older daemon refuses the command as unknown; the Rust client refuses to send
it to one.

`notifications` means the daemon serves the notification center:
`post_notification`, `list_notifications`, `get_notification`,
`mark_notification_read`, `resolve_notification` and `answer_notification`
(see [notification center](#notification-center)). An older daemon refuses
them as unknown; the Rust client refuses to send them to one, and
`Client::serves_notifications` lets a client skip the center instead.

`subtree_update` means `update_agent` applies `subtree` (see
[raising a subtree's limits](#raising-a-subtrees-limits)). An older daemon
ignores the field and updates the named agent alone, leaving its children on
the old deadline; the Rust client refuses such an update itself, and
`Client::serves_subtree_update` lets a host fall back to updating each live
descendant instead.

`history_expired` is listed by the daemon and, unlike the others, by the
client too: a client that lists it in `Hello.features` receives the
`history_expired` error code (see [expired history](#expired-history)).

`agents_paging` means the daemon serves `list_agents_page` and applies
`get_tree`'s `root` and `role_prefix`; `tree_pages` means it applies
`get_tree`'s `after` and `limit`; `transcript_paging` means it serves
`get_transcript_page`; `usage_breakdown` means it serves `usage_breakdown`
(see [read models](#read-models)). An older daemon refuses the commands as
unknown and ignores the tree filters, answering with the whole tree; the
Rust client refuses all of them to such a daemon.

`conversation` means the daemon serves `get_conversation` (see
[read models](#read-models)) and keeps `append_note`'s `important` flag (see
[notes](#notes)). An older daemon refuses the command and drops the flag; the
Rust client refuses both to such a daemon.

`compaction_tokens` means `create_agent` accepts `config.compaction_tokens`:
the context size, at least 100,000, at which that agent compacts in place of
its model's threshold (see [who compacts](engines.md#who-compacts)). Below
that, Claude Code's auto-compact window and the Anthropic server trigger
would raise it, so the create is refused. It is capped at the context window
of whichever model runs the turn, set at creation only, and never inherited
by a child; absent keeps the model's threshold. On Claude Code a value above
987,000 compacts at about 987,000, the most its auto-compact window allows. `get_agent` returns it in `config`, and the agent's
`inspect_state` reports it as `compaction.agent_threshold_tokens` beside the
effective `compaction.threshold_tokens`. An older daemon ignores the field
and the agent compacts at its model's threshold, so check the feature first;
the Rust client refuses such a create itself.

`wake_message` means `wake` accepts an optional `message`: the woken agent
gets it as an inbox message, and its new task takes it as the objective. A
`wake` without one works on every daemon; the Rust client refuses a message
to a daemon that does not announce the feature. From 1.5.4 a `wake` with a
`message`, or a bare `wake` of a completed agent that had a task, puts it on
a new task whose result goes to the old task's creator, or to the waker when
there was none. That creator and a live parent, unless one of them sent the
wake, get a `wake` inbox item naming the new task. A bare `wake` of a failed
agent opens no task and tells nobody, as before.

`wake_key` means `wake` accepts an `idempotency_key`; see
[remote.md](remote.md) for how a keyed retry converges. A completed task's `result` carries
`"ended_without_completion": true` when the agent's text became the result
without `complete_task`, and the creator's `task_completed` inbox item names
the `agent`. Older clients ignore both fields.

`child_preamble` means `create_agent` accepts `config.child_preamble`: text
every child that agent delegates is shown, verbatim, before its own
instructions, between the lines `--- Preamble set for every delegated agent in
this tree ---` and `--- End of preamble ---`. A host uses it to give every
delegated agent the same context from its first turn, such as the request a
stage serves. Children inherit the field, whether delegated or created by a
host under a parent, so grandchildren and deeper descendants get the same
preamble; an agent created with its own `child_preamble` passes that one on
instead. It is set at creation only and must not be blank or longer than
16 KiB (`MAX_CHILD_PREAMBLE_BYTES`); a longer one refuses the create.

A delegated child holds the preamble it was given in
`config.inherited_preamble`, apart from `config.instructions`, and its prompt
composes the two each turn, so an `update_agent` that replaces its
instructions keeps the preamble. `create_agent` accepts `inherited_preamble`
under the same bounds. `get_agent` returns both fields in `config`. An older
daemon ignores both and children start without the preamble, so check the
feature first; the Rust client refuses a `create_agent`, or a
`create_schedule` whose `spawn.config` names either field, to a daemon that
does not announce it, whether through a typed helper or `Client::request`.

`remote_mounts` means `configure_remote` accepts `settings.mounts` (see
[remote settings](remote.md#runtime-settings-remotesettings)). An older
daemon drops the field and saves no mounts; the Rust client refuses such a
request itself.

`delta_order` is, like `history_expired`, listed by the client as well:
only a client that lists it in `Hello.features` receives `invocation_seq`
and `tool_use_id` on its deltas (see [delta order](#delta-order)).

## View-mode catalog

`list_view_modes` is a read available to any authenticated connection, including
observer devices. Check the `view_modes` feature in `Welcome` before sending it.
It takes no arguments and returns `Reply::ViewModes`:

```json
{"cmd":"list_view_modes"}
```

```json
{"reply":"view_modes","data":{"modes":[{"name":"standard","label":"Standard","description":"Complete stock transcript","density":"comfortable","show":["user_text","assistant_text","delegation","agent_message","completion","status","question","approval","error","tool","reasoning","memory","compaction","usage"],"scope":null,"builtin":true},{"name":"focus","label":"Focus","description":"The important entries: what the operator and the agent said","density":"compact","show":["user_text","assistant_text","question"],"scope":null,"builtin":true}],"diagnostics":[]}}
```

The daemon reads its own `<config dir>/modes/*.toml` on every call, using the
same parser and discovery rules as the TUI, with no cache or watcher. Modes are
ordered `standard`, `focus`, then valid user modes by name. `standard` lists all
14 categories in enum order. Each mode always carries `name`, nullable `label`
and `description`, `density` (`comfortable` or `compact`), `show`, nullable
`scope`, and `builtin`. A non-null scope is `{"name":null,"role":"archon-orchestrator"}`
for a role-only mode; both keys are nullable and every specified value must match
exactly. Scoped modes stay in the catalog even when the selected agent does not
match; the client applies the scope to that agent.

Invalid files are omitted and reported as `{"source":"bad.toml","reason":"..."}`
in `diagnostics`. Sources are file names only, never absolute paths; directory
errors use `modes`. Discovery accepts at most 128 TOML files, each at most 64 KiB,
and refuses symlinks and names reserved by built-in modes or TUI commands. A
missing directory returns the built-ins with no diagnostics.

## Read models

These reads answer from the store, run beside a connection's other reads,
and are open to every context that may observe (see
[authorization](remote.md#authorization)). A limit out of bounds, `after`
and `before` together, `since` after `until` or an empty `role_prefix` is
refused with `invalid_argument`.

`list_agents_page {query, after?, limit?}` answers `agents_page {agents,
next_after?}`: up to `limit` (1 to 500, default 200) agents matching `query`,
the same `AgentQuery` as `list_agents`, ordered by id ascending, with ids
greater than `after`. `next_after` is present when another page follows; send
it as the next `after`. The cursor is a key, not an offset, so a walk sees
every agent that exists throughout it exactly once and an agent created
during it at most once. A stored agent that no longer decodes is quarantined
and left out, so a page can hold fewer than `limit` agents while `next_after`
is present: keep paging until it is absent.

`get_tree {run?, include_archived, root?, role_prefix?, after?, limit?}`:
`root` keeps that agent and its descendants, `role_prefix` the agents whose
role starts with it. The filters are applied before any agent is read, and the
reply is one page: on the first, the newest live agents in scope, up to
`limit` (1 to 500, default 500), and the `root`; on each, the newest agents by
id of any state, up to `limit`, older than `after` when it is given. A page
also holds up to `limit` in-scope parents of what it shows, nearest first, so
a later page can repeat one, as it can a live agent the first page pinned.
`next_after` is present when older agents remain; send it as the next `after`.
A filter no index answers (`role_prefix`, and under a `root` any filter) is
checked on at most 4000 agents per page, and per live status for the pin, so a
page can hold fewer than `limit` agents, or none, while `next_after` is
present. An agent whose parent is not shown is a root of the reply. Spend rolls
up over every agent below a shown one, up to the next shown agents, read from
totals the store keeps per subtree, so a page costs the same however many
agents are below it: what the page leaves out lands in the `hidden_usage` of
the nearest shown agent above it, and no two roots count the same agent.
Within a `run`, only that run's agents are counted. An unknown `root` is
`not_found`.

`get_transcript_page {agent, after?, before?, limit?}` answers
`transcript_page {entries, has_before, has_after, last_seq}`. Entries are the
agent's own `agent.message` events, in seq order, up to `limit` (1 to 1000,
default 200). With `after`, the first entries with a seq greater than it; with
`before`, the newest entries with a seq below it; with neither, the newest
entries. `has_before` and `has_after` say whether entries lie beyond the page
on either side, and `last_seq` is the seq of the agent's newest entry, 0 before
its first. `last_seq` is read after the page, so an entry committed meanwhile
can put it past the page's last entry with `has_after` still false; ask again
with `after` to read it. Page backwards with `before` set to the first entry's seq, and
forwards with `after` set to the last one's.

`get_conversation {agent, after?, before?, limit?, important_only?}` answers
`conversation {entries, from_seq, to_seq, has_before, has_after, last_seq}`:
the agent's conversation as people read it, folded from its own
`task.created`, `inbox.delivered`, `inbox.consumed`, `agent.message`,
`invocation.failed`, `question.asked` and note events. A message reads where
the agent consumed it, as the TUI places it, with the `inbox.consumed` event's
seq; a trigger reads where it was delivered. A failed turn's partial text counts when the
turn was stopped or is not retried, once: a stop the runtime also committed as
an `agent.message` reads its text from that message, and from the failure only
the kinds that message lacks, such as thinking. It pages those events like `get_transcript_page` (same cursors and
`limit`), and `from_seq` and `to_seq` are the first and last seq it read, 0
for none: page backwards with `before: from_seq` and forwards with
`after: to_seq`. An event yields zero or more entries, each
`{seq, part, at, kind, important, text, links?}`; `seq` and `part` name it.
`kind` is `operator` (a message or task from the operator), `assistant` (the
agent's text in one message joined in one entry, text beside its tool calls
included, before that message's calls, as the TUI draws it), `post` (a
note), `question` (`ask_user`), `message` (from another agent), `thinking`,
`tool_call`, `tool_result` or `trigger` (a raw external trigger). The daemon
sets `important`: true for `operator`, `assistant` and `question`, the note's
own flag for a `post`, false otherwise. A client never derives it. Tool,
result and trigger text is cut to 2048 bytes. With `important_only` a page
keeps only important entries, so it may hold none while `has_before` is true.
The TUI's `/focus` draws the same important entries, beside the approvals,
failures and health notices every view mode keeps.

`usage_breakdown {scope, by, since?, until?, limit?}` answers
`usage_breakdown {rows, total, truncated}`. It sums the `usage` of
`invocation.completed` events completed at or after `since` and before
`until`. `scope` narrows them by `run`, `agent` (that agent's own),
`subtree` (the agent and every descendant) and `role_prefix`; every field
given must hold. `by` names the row key:

| `by` | Key |
| --- | --- |
| `model` | `provider/model` as the invocation recorded it |
| `provider` | The provider |
| `role` | The invoking agent's role |
| `day` | The UTC completion date, `YYYY-MM-DD` |
| `run` | The run id |

A key the event does not record reads `unknown`. Rows are ordered by key, so
the same log always answers with the same rows; each carries its `usage` and
its count of `invocations`. At most `limit` rows (1 to 1000, default 1000)
are returned and `truncated` says more groups matched; `total` counts every
invocation in scope, the cut rows' included. A native engine's message records
zero usage there, as its spend arrives as `agent.usage_updated`, so the
breakdown does not include it. A breakdown that may hold invocations history
retention removed is refused with `history_expired` rather than summed short.
A `subtree` scope reads only its own agents' invocations, so another run's
expiry does not affect it. It is refused when its root expired or when any
agent in it has an expired child, which a child created into a run of its
own can be; a root that never existed answers with no rows and a zero total. Retention
removes an expired run's agents with it, so their roles are unknown: a
`role_prefix` scope without a `subtree` reads its whole `run`, or every run,
and is refused when any of that history expired.

## Status sections

`status` reads its sections behind a lock or the store (`problems`,
`providers`, `live_agents`, `runs`, `usage_total`, `tasks_active`,
`pending_approvals`, `low_disk`, `engines`, `resource_leases`, `mcp`,
`writes`) side by side and gives each 750 ms; the whole reply comes back
within a second. A section not read by then is listed in `unavailable`, each
entry `{section, reason}` with reason `timed out`; its fields hold their
defaults, which are not figures, and `problems` leads with a line naming the
sections, for a client that does not know `unavailable`. `live_agents` covers
every `agents_*` count. The field is absent when every section was read. A
section still being read for an earlier `status` is not read again; it stays
unavailable until that read ends. `stale` is separate: it marks a whole answer
replayed from an earlier read.

`usage_total` and each run's `usage` and `agents` are read from totals the
store keeps as agents are written. A run's `rate_usd_per_hour` comes from the
usage receipts of the last 15 minutes, read newest first and at most eight
pages of them; when more remain, the rate is read from those alone, is a
floor, and the run carries `rate_approximate: true`.

`get_tree` is shared the same way, per request shape (run, archived, role
prefix, root, page): a request waits 750 ms for a read that started after it
arrived, and past that is answered with the last tree read for the same shape,
with `stale` `{read_at, waited_ms}` set. A stale tree is no newer than any tree
the client already holds; with no `read_at` it is empty because nothing was
read, not because there are no agents. Reads for 64 shapes are kept; while all
64 still read, a new shape starts none and is answered stale after the same
wait. `get_github_watcher` shares one read the same way and answers
`unavailable` past 750 ms.

## Delta order

Each delta the daemon streams for an invocation is numbered when it is
produced: `invocation_seq` starts at 1 and rises by one per delta of that
invocation, the same for every subscription and never renumbered by a
resubscription. A subscriber that sees a number skipped lost a delta, for
example by lagging behind the stream, and should read the transcript instead
of trusting its partial text. A `tool_input` delta also carries the
`tool_use_id` of the call its JSON belongs to. Both fields are sent only to a
client that listed `delta_order` in its hello.

## Expired history

History retention deletes the events of old finished runs and keeps a record
of the sequence numbers it removed. A `subscribe` or `get_events` whose range
reaches into removed events is refused rather than silently skipping them. To
a client whose hello lists the `history_expired` feature the refusal is:

```json
{"code": "history_expired",
 "message": "event history expired within sequence range 1..=2; obtain a fresh state snapshot before resuming replay",
 "first_seq": 1, "last_seq": 2}
```

`first_seq` and `last_seq` bound the expired events the request reached; no
other error carries them. Every other client receives `not_found` with the
same message and no span, as all daemons before this one sent. A client can
reload current state and resume from a cursor after `last_seq`.

`get_events` answers with the refusal and the connection stays open. A
subscription finds the gap while it replays, after `subscribed`: the daemon
sends the refusal as a notice on request id 0 and closes the connection, as
it did before. The Rust client sends the feature, and exposes the span as
`ClientError::expired_span` and, for that closing notice,
`Client::expired_span`.

## Raising a subtree's limits

A delegated child starts with a copy of its parent's absolute `deadline` and
`cost_budget`, so extending only the parent leaves the child to be stopped at
the old deadline. `update_agent` with `"subtree": true` applies the patch to
the named agent as usual and, in the same transaction, raises every live
descendant's limits to the named agent's new ones:

- A patched `deadline` or `cost_budget` reaches a descendant only where it
  raises that descendant's own value. A later deadline, a larger budget or no
  limit at all is kept, so nothing is ever shortened. Clearing a limit
  (`"clear"`, or a `cost_budget` of 0) is the highest raise and removes it.
- No other field of the patch propagates: a name, instructions, model,
  effort, turn cap or token budget changes the named agent alone.
- Finished descendants are not touched. Each descendant that changes gets one
  `agent.config_updated` event; one left as it was gets none.
- The reply is the named agent, as for a plain update. The command needs the
  same access as updating the named agent.

## Deadline warnings

An agent's `deadline` stops it as failed and cancels its live subtree. Before
that, the daemon warns the agent once: when 80 % of the time from its creation
to the deadline has passed, or ten minutes before the deadline, whichever
comes first. The warning is an inbox wake that reads "N minutes left before
your deadline (…) as of (…): commit what works now", and points to
`inspect_state` for the time left when it is read. It never cuts a tool call
short: a running engine reads it at its next step. Like any inbox item, it
ends a wait for any inbox item, which is where an idle agent sits; a wait on
tasks, a named sender or an approval goes on, and the agent reads it after. The daemon records it as a `deadline.warning` custom event on
the agent, with `deadline` (RFC 3339) and `minutes_left` in its payload, so
every served client version decodes it.

A moved deadline is a new one: an extension (or a shortening) warns again once
the new deadline is near. A deadline moved back to the one last warned about
before the new one was warned is not warned again. Each descendant has its own deadline, inherited at
delegation or set later, and gets its own warning. `inspect_state` reports
`deadline_minutes_left` beside `deadline`.

## Naming a checkout

An agent's memory is scoped by `scope.repository`. Left unset, the daemon
derives it from the agent's workspace: the normalized `origin` remote, else
the canonical path. A client whose agents work in worktrees or mirrors can
name the checkout they belong to instead, and get the id an agent working in
that checkout would get:

```json
{"cmd": "create_agent", "role": "worker", "objective": "...",
  "scope": {"workspace_root": "/src/worktrees/widget/item-7"},
  "repository_root": "/src/widget"}
```

`repository_root` sits beside `scope`, not inside it. It is input only: the
derived id is stored as `scope.repository` and the path itself is not kept.
It must be an absolute path to an existing directory, and cannot be sent with
`scope.repository`. The id then goes through the usual narrowing check, so a
child naming a different repository than its parent is refused, and a child
created without one inherits its parent's. The field is part of the
idempotency fingerprint: a key reused with a different `repository_root` is
refused. A paired device cannot send it, as it cannot send `scope.repository`,
and agents delegating with the `delegate` tool cannot set it. The id is
derived from the path given, so a subdirectory of a checkout with no `origin`
names a different scope than the checkout itself. Check the
`repository_root` feature first.

## Interactive trees

`config.interactive` on `create_agent` says a person watches this tree in an
interactive client. The TUI sets it to `true` on every root it starts. A child
inherits `true` from its parent. Creation stores `true` or `false` on every
agent, so an agent reads `null` only when it was stored before the field
existed. Trees started from a paired browser on 1.5.5 can still ask the
operator questions after an upgrade. The daemon recognizes those roots by
the device origin on their creation event.

When a daemon restart on the same boot or a lost turn cuts a mutating tool
call short, recovery parks an agent marked `true` or `null` as
`blocked: inspection` until someone runs `aether resume`. After a daemon
restart on Linux, startup stops the old daemon's in-flight commands and resumes
agents marked `false` at once. The agent learns which calls have an unknown
outcome and should check the state before repeating them. Its `agent.resumed`
event says it resumed without inspection. Where the
command may still run (a turn a live daemon lost, or a restart elsewhere than
Linux) it parks like any other agent. A server the agent detached is spared
while the agent is live (but one its engine started in the engine process the
crash cut short), and a process kept with `AETHER_KEEP_PROCESS=1` is never
stopped, so either may still run beside the resumed agent. A new child of a `null` parent, and the
successor `restart_agent` makes of a `null` agent, are headless. An older daemon ignores the field and parks every such agent, which
was its behaviour before, so no feature gates it.

## Repository aliases

An agent created with a bare `scope.repository`, such as `archon`, files its
memory under that name, apart from agents whose id was derived from the
checkout, such as `github.com/mengsig/archon`. An operator joins the two by
aliasing the old name to the derived one:

```json
{"cmd": "alias_repository", "alias": "archon", "root": "/src/archon"}
{"cmd": "alias_repository", "alias": "archon",
  "repository": "github.com/mengsig/archon", "dry_run": true}
```

Name exactly one of `root` and `repository`. A `root` is an absolute path to
a checkout, and the id is derived from it exactly as for `repository_root`. A
`repository` is taken as given. Both ids are normalized like
`scope.repository`, and must differ.

What moves: every memory scoped `repository` or `repository_role` under the
alias, in any state, including forgotten and superseded ones. Each keeps its
id, text, role, provenance, supersession links, pin and curation; only its
scope changes. A memory whose text is already current in the target scope is
moved beside it, not merged, and counted under `duplicates`. Global, role,
agent and subtree memories are not touched, and neither are agent rows: an
agent created with the alias keeps it, and its reads and writes resolve to
the target from then on. A new agent, or a child, naming the alias is created
with the target id, so a child of an agent still carrying the alias passes
the narrowing check, and so do later checks against that agent: tightening,
restarting or scheduling to the child. A `memories` query, `create_memory` and
`aether memory list --scope` given the alias read and write the target. The
row, the move and one `custom` event named `repository.aliased` are committed
together, or not at all.

The reply, `RepositoryAliased`, carries the alias, the target, `existing`
(the alias was already registered) and `counts`: memories by scope kind
(`repository`, `repository_role`), `duplicates`, and the `agents` still
carrying the alias. With `dry_run` the counts are what a real run would move
now, and nothing is written.

Registering the same pair again is accepted, and moves anything filed under
the alias since, such as an imported run's memories. Aliasing a name to a
different target is refused, and so is a chain: an alias cannot point at
another alias, and a target cannot itself become an alias. There is no command
to remove an alias. Moved memories do not move back, and a removed alias would
put an old agent's new memories under the old name again, so an alias is
permanent. `list_repository_aliases` answers `RepositoryAliases`, every alias
ordered by name. `alias_repository` is host only, so a paired device cannot
send it; it can list them. Check the `repository_aliases` feature first.

## Notes

`append_note` adds a note to an agent's transcript without starting a turn:

```json
{"cmd": "append_note", "agent": "agt_...", "text": "3 items shipped",
  "links": ["https://github.com/o/r/pull/7"], "context": "digest"}
```

`text` is at most 2048 bytes and not blank; `links` holds at most 8, each at
most 512 bytes with no control characters. A note over a limit is refused
with `invalid_argument` naming the limit. Nothing is queued in the agent's
inbox, so the note never wakes it, and it is never sent to the model as a user
message. It is stored as one `custom` event named `note.appended` whose
payload is the note, and the reply, `NoteAppended`, carries that event's
`seq`. The TUI shows it as a note, and the phone's activity feed shows its
text. `replay` puts it in the frame of the turn it follows; notes on an agent
that has taken no turn replay as a turn-0 frame whose outcome is
`not_started`.

`level` says what the note reports: `info` (the default, a plain remark),
`applied` (a host carried out an operator command such as `/answer 3 yes`) or
`refused` (it declined). A host calls `append_note` to show that result at
once, instead of waiting for a model turn. The TUI shows the note as its own
row, labelled `note`, `applied` or `refused`, and the level is part of the
event's payload for any other subscriber. `info` is left out of the payload.
The level changes only how people see the note; it never wakes the agent or
reaches the model, which sees a note only through `context: digest`. The Rust
client sends it with `Client::append_note`.

`important: true` makes the note a post the operator reads: every view mode
of the TUI draws it, as markdown with its links listed under it, and
`get_conversation` flags it important, so `important_only` readers show it. The
host that posts it sets the flag; it is absent, false, in older notes. An
important note may hold 16384 bytes of text. Send it only to a daemon that
lists the `conversation` feature, which an older daemon would not keep.

`context` is `none` by default: only people see the note. With `digest` the
agent's next turn is also given it, in a compact list in its runtime state:
the digest notes appended since its previous turn started, at most 10 (older
ones are counted), each cut to one line of 400 characters. A note reaches one
turn only. `append_note` is an operate command, so an observer device cannot
send it. Check the `notes` feature first.

## Turns that end on a failed call

When an agent's turn ends and the last tool result of that turn was an error,
with no tool call after it, Aether records one `custom` event named
`turn_ended_after_tool_error`, committed with the turn's
`agent.turn_completed` and right after it. It is recorded for turns run by a
native engine (Claude Code or Codex). Its payload:

```json
{"agent_id": "agt_...", "turn": 59, "tool": "mcp__archon__model_policy",
 "error": "Connection closed", "at": "2026-11-21T10:26:28.147Z"}
```

`turn` matches the turn's `agent.turn_completed`. `error` is the result's
text, cut to 2000 characters. A host can use it to wake an agent that stopped
on an error it never handled.

## Notification center

The daemon keeps one durable notification center. A notification is a
record:

| Field | Meaning |
|---|---|
| `id` | `ntf_...` |
| `source` | The poster: an agent id, or a service name such as `archon` |
| `kind` | `question`, `blocker`, `decision`, `outcome` or `info` |
| `title`, `body` | One line of at most 200 characters; short Markdown of at most 4096 bytes |
| `state` | `unread`, `read` or `resolved` |
| `created_at`, `updated_at` | RFC 3339 times |
| `key` | Optional; names the notification within its source, at most 200 bytes |
| `link` | Optional URL or path, at most 512 bytes |
| `actions` | Up to 8 `{id, label}` choices |
| `free_text` | Whether a typed answer is accepted |
| `answer` | Once answered: `action`, `text`, `by` and `at` |

A service posts over the socket; an agent posts with the
[`notify`](harness-tools.md) tool:

```json
{"cmd": "post_notification", "source": "archon",
  "notification": {"kind": "question", "title": "Merge #231 into next?",
    "body": "CI is green.", "key": "q-17",
    "actions": [{"id": "merge", "label": "Merge"}, {"id": "hold", "label": "Hold"}],
    "free_text": true}}
```

`source` is a service name: lowercase letters, digits, `-`, `_` and `.`, at
most 64 bytes, never an agent id. Posting again with the same `source` and
`key` updates that notification instead of adding one: a changed read
notification becomes unread again, a resolved one stays resolved, and an
identical repost records nothing. The reply is `Notification` with the record.
A post over a limit is refused with `invalid_argument` naming it.

`list_notifications {states?, source?, limit?}` returns `Notifications`,
newest first; `limit` defaults to 200 and is capped at 1000. `get_notification
{id}` and `mark_notification_read {id}` return `Notification`.
`resolve_notification` takes either `id`, or `source` and `key`; marking read
or resolving twice changes nothing. Resolved notifications beyond the newest
500 are deleted when a new notification is posted.

`answer_notification {id, action?, text?}` records the operator's answer and
resolves the notification. `action` must be one of its actions' ids, and
`text` is accepted only when `free_text` is set; a notification is answered
once, and never after it is resolved. The reply, `NotificationAnswered`,
carries the record and `delivered_to`: when an agent posted it and still
exists, the answer reaches that agent's inbox in the same commit as an
`external_trigger` with source `notification`, waking it if it waits. A
service reads the answer from the events.

Every change is one `custom` event, named `notification.posted`,
`notification.updated`, `notification.read`, `notification.answered` or
`notification.resolved`, whose payload is the whole record after the change.
A service follows its own notifications with `get_events` or `subscribe` and
matches the payload's `source` and `key`; the answer is in
`payload.answer`. An agent's notification events are filed under the agent.
Clients that predate the center see these as ordinary custom events and can
skip them by name. Reading is an observe command; posting, marking,
resolving and answering are operate commands, so an observer device can read
the center but not change it.

## Operator memory scopes

`create_memory` is operator-only. Its `spec.scope` describes which agents
recall the memory; the runtime records the authenticated user as its author.
The scopes are `{"scope": "global"}`, `{"scope": "agent", "id": "agt_..."}`,
`{"scope": "repository", "root": "/workspace"}`,
`{"scope": "role", "role": "reviewer"}` and
`{"scope": "repository_role", "repository": "aether", "role": "reviewer"}`.

A `role` memory reaches agents with that exact role in any repository.
For `repository_role`, a memory filed for `reviewer` is recalled by agents with
role `reviewer` or `reviewer.security`, but not `reviewers`, in that repository.
Surrounding spaces are trimmed. Roles must be nonempty and at most 256
characters after trimming; any control character (including a trailing newline)
is refused. A repository role family requires one to eight dot-separated,
nonempty segments. Roles such as `archon-stage:default/review` and
`archon-run:default` are accepted; the stricter directory-name grammar for
`.aether/roles` does not apply to operator scopes.

Both repository scopes accept either `root` or `repository`, never both.
`root` targets the id Aether derives for that workspace from its origin remote
or canonical path. An explicit root must be the daemon's workspace, a live
agent's workspace, or a directory within one. `repository` targets agents
created with an explicit `scope.repository` (as Archon does). The name is
normalized using the same rules as agent creation and must already be carried
by at least one agent, including terminal or archived agents, or be the
target of a [repository alias](#repository-aliases); an alias names its
target. For example,
`{"scope": "repository", "repository": "aether"}` targets that explicit scope
rather than the workspace's derived id. When neither field is set, the daemon's
workspace root is used. Unknown scope fields and invalid roles, roots or
repository names are refused before a memory is written.

## Memories by recorder

The `memories` query takes `recorded_by` to list only what one kind of
recorder authored, for example what the operator taught for a scope:

```json
{"cmd": "memories", "query": {"recorded_by": "operator",
  "scope": {"scope": "repository", "id": "aether"}, "limit": 50}}
```

The only recorder is `operator`: a memory whose runtime-recorded
`provenance.actor` is an operator of this daemon (`{"actor": "user", ...}`),
which is what `create_memory` records. That includes an operator who
authenticated remotely, over TCP or from a paired device. Memories an agent remembered, notes
synced from a repository's files (even when an operator ran the sync) and
system-recorded memories do not match. Neither does an operator memory read
out of an import (`{"actor": "imported", "was": {"actor": "user"}}`): that
person acted on another daemon, and the prompt labels such a memory
`imported`, not `operator`. The filter combines with every other field, so
`scope`, `kinds`, `include_superseded` and `include_forgotten` narrow it as
usual. An unknown recorder is refused with a decode error. Check the
`memory_recorded_by` feature first.

## Narrowing a child's events

`get_events` and `subscribe` take an event query. With `agent`, it matches the
agent's own events and its children's: those whose `parent_agent_id` is the
agent. `child_types` lists the only event types taken from the children:

```json
{"req": 9, "cmd": "get_events", "after": 0, "limit": 5000,
 "query": {"agent": "agt_...", "before": 18446744073709551615,
           "child_types": ["agent.created", "task.completed", "message.sent"]}}
```

The agent's own events are unaffected, and `families` and `types` still
apply to both. Empty, the default, takes every type, and is left off the wire.
A history page then spends its `limit` on what the client shows rather than
on a busy child's tool calls: the terminal asks for the types that draw in a
parent's transcript (`PARENT_VISIBLE_CHILD_TYPES` in `aether-tui`). Expired
history is reported only when an expired event matches the narrowed query. A
subscription with `child_types` leaves out the children's streaming deltas,
which have no type.

An older daemon ignores the field and answers with every child event, as it
always did: the event query never refused unknown fields. No `Welcome`
feature is needed, and a client talking to such a daemon gets the pages it
got before.

## Images on a message

Protocol 19 lets `send_message` carry images next to its text:

```json
{"req": 7, "cmd": "send_message", "to": "agt_...", "content": "What is this?",
 "attachments": [{"media_type": "image/png", "data": "iVBORw0KGgo...", "name": "shot.png"}]}
```

`attachments` defaults to empty and is left off the wire when empty, so a
text-only message is the frame it always was. Each entry is one image:
`media_type` (`image/png`, `image/jpeg`, `image/gif` or `image/webp`), `data`
(the file's bytes in standard base64) and an optional `name` shown to people.
`content` may be empty when there is at least one image.

The daemon checks every image before it stores or delivers anything and
refuses the whole message with `invalid_argument` and a message naming the
image and the rule:

| Rule | Limit |
| --- | --- |
| Images per message | 10 |
| One image, decoded | 3,932,160 bytes (3.75 MiB) |
| All images of one message, decoded | 10,485,760 bytes (10 MiB) |
| Type | PNG, JPEG, GIF or WebP by its leading bytes, which must agree with `media_type` |
| `data` | valid standard base64, not empty |

The limits are `MAX_IMAGES_PER_MESSAGE`, `MAX_IMAGE_BYTES` and
`MAX_MESSAGE_IMAGE_BYTES` in `aether-core`'s `attachment` module. Two more,
`MAX_REQUEST_IMAGES` (20) and `MAX_REQUEST_IMAGE_BYTES` (15 MiB), are not
checked on a command: they bound the images one request to an API model
carries across its whole history, see [engines](engines.md#images-on-a-message). Of a
`name`, only the last path component is kept, without control characters and
cut at 120 characters.

The limits also bound what an agent is handed at once. Messages that wait in
its inbox together are folded into one user turn only while their images stay
within one message's limits; the rest stay unconsumed and follow as the next
input (a steer into the running engine turn, or the next turn).

Image bytes are never written to the event log, an inbox item or a
transcript. The daemon stores each image once, under the SHA-256 of its bytes,
in `aether.attachments/` beside `aether.db` (mode 0700), and everything
durable carries a reference in its place:

```json
{"type": "image_ref", "id": "<64 hex digits>", "media_type": "image/png",
 "size_bytes": 48211, "name": "shot.png"}
```

A reference is a stored format too: store schema 19 marks a database whose
records may hold one, so a binary that cannot read it refuses the store.

That block follows the text block in a message's `content` wherever a message
appears: `inbox.delivered`, `get_inbox` and `get_transcript`. A message that
is only images has no text block. The file is named `<id>.<ext>`.

The images are part of an idempotency key's fingerprint: a retry with the
same key and the same images is the same send, and the same key with
different images is refused like any other reuse. Either is answered before
an image is decoded or stored, so a retry of a delivered send does not need
the attachment directory.

A client that negotiated protocol 17 or 18 receives each `image_ref` block
as a text block reading `[image: shot.png, 47.1 KB]`, since it has no such
variant to decode. Sending images needs a protocol 19 daemon.

Sending a message with images needs the same standing as sending one
without: `operate` in the [authorization](remote.md#authorization) matrix. An
observer device is refused with `forbidden` before any image is looked at.
[`resolve_submission`](remote.md#resolving-a-lost-acknowledgement) takes the
whole command, images included, and stores nothing.

`subtree: true` delivers the same references to every recipient; the bytes
are still stored once. The `send_message` tool that agents use to write to
each other is text only.

## Usage and cost coverage

`Usage.cost_usd` is the sum of known costs. With `cost_complete: false`, a
positive amount is a lower bound and an omitted amount means no positive
cost was known. A complete zero is written as `cost_usd: 0`.
`cost_basis` identifies list prices, provider receipts, or a mix.
The optional `cost_gap` explains incomplete coverage: `unpriced` means reported
usage had neither a price nor a provider cost; `unreported` means the engine
did not fully report usage; `interrupted` means possibly billed work lacks
closing accounting, including caller cancellation after submission. Closing
accounting means the engine's own final usage message, not a synthesized
adapter outcome or an interrupted turn completion. Any two different reasons
combine as `mixed`. `unknown` is reserved for legacy
incomplete records and unrecognized future reasons in Rust readers.

Complete totals omit `cost_gap`. Missing reasons on older incomplete records
read as `unknown`. Adding complete usage cannot repair a gap or lower known
costs or token counters. Engine failures with closing accounting keep their
reported coverage; a missing dollar figure alone is not an interruption.
Caller cancellation after submission contributes an `interrupted` gap even if
the engine reports a final cost: an aborted stream can omit output. Proven pre-launch
failures, including unsupported engine configuration, remain complete zero.
An absent start acknowledgement or usage receipt is not proof of zero spend.

`cache_write_1h_tokens`, when present, is the part of `cache_write_tokens`
written to Anthropic's 1-hour prompt cache. It is never larger than
`cache_write_tokens`, and is omitted when zero. A model price's optional
`cache_write_1h_per_mtok` prices those tokens (2x input for Claude models;
5-minute writes are 1.25x). Writes from an engine that does not report the
split, and prices without that rate, use `cache_write_per_mtok` as before.

An API request becomes possibly billed once its stream starts. A stream
failure without closing accounting keeps observed tokens and priced dollars
as a floor with an `interrupted` gap. An error response before stream start adds no spend.

After a harness stop (park, kill-switch, or exhaustion), costs are complete
only if closing accounting arrived before the stop was requested and no possible
new request followed it. A closing receipt after interrupting an in-flight
request cannot repair the `interrupted` gap. Terminal parks allow final accounting
until their grace expires; they do not request a native interrupt.
Engine message invocation records carry no usage when the engine accounts
per request. Their zero-dollar `unreported` gap describes missing per-message
usage, not missing turn accounting: request usage and its coverage belong to
the turn and agent totals.

Only possible new model work invalidates an engine's closing receipt: assistant
content, tool activity, or background results and steered messages handed to
the engine. Rejected input and bookkeeping events add no spend. A background
result delivered after a receipt is possibly billed; without another answer
within the grace period, coverage includes an `interrupted` gap.

Known limits: if streamed usage crosses a budget before the runtime reads the
closing receipt, the run remains an incomplete floor. A receipt alone cannot
prove that a cancelled request reported every output token. Usage and prices
remain dependent on what engines and providers report; list prices are estimates.

No Welcome feature flag is needed: this is optional response metadata. Older
daemons omit it, and clients must keep an absent reason unknown. Generated
Python and TypeScript clients list the known reason strings; Rust readers map
unrecognized strings to `unknown`.

### Task usage

Single-task reads (`get_task` and the harness `read_task`) include optional
`own_usage` and `delegated_usage` fields. Each is derived from retained usage
for the corresponding task IDs. `delegated_usage` follows `parent_task` links
and includes the recorded usage of all linked descendants. Existing tasks
without a link can still report their own usage. Expired event history leaves
the affected field absent.

The harness `read_task` follows only tasks created or owned by agents in the
caller's delegated scope. List responses contain task records without the
derived usage fields. A paged `read_task` restarts if new usage changes the
revision.

## Memory proposals

Check `Welcome.features` for `memory_proposals` before sending these fields or
commands. `create_memory` with `spec.proposed: true` stores an operator lesson
for review. Admission policy, duplicate detection and scope validation still
apply. It records `proposed_at` and the authenticated proposer in
`provenance.actor`. A proposal is never recalled, rendered in context, indexed,
or counted as an existing active memory by admission or repository seeding.
Agent `remember` behavior is unchanged.

```json
{"cmd":"create_memory","spec":{"text":"Run the release verification script before publishing","kind":"lesson","scope":{"scope":"global"},"proposed":true,"supersedes":"mem_..."}}
{"cmd":"memories","query":{"proposed":true,"limit":50}}
{"cmd":"accept_memory","id":"mem_...","reason":"Confirmed by three successful releases"}
{"cmd":"reject_memory","id":"mem_...","reason":"Not enough supporting evidence"}
```

`supersedes` is allowed when proposing. The old memory stays active until
acceptance. Acceptance sets `accepted_at`, preserves `proposed_at`, and applies
the replacement atomically. `reason` is optional on acceptance and is also
recorded on `memory.superseded`. If the target was forgotten or superseded
meanwhile, acceptance fails with `invalid_argument` and changes nothing;
reject the stale proposal and submit a replacement against the current record.
Acceptance also refuses an active memory with the same text in the canonical
scope, except the predecessor being replaced. The error names that memory id
and leaves records and events unchanged.
Accepting an already accepted, still-current proposal returns the same record
without another write or event. Missing ids return `not_found`; ordinary
memories, rejected/forgotten proposals and subsequently superseded accepted
proposals cannot be accepted.

Rejection requires a nonblank reason. It sets `forgotten_at`, keeps the record
and emits `memory.proposal_rejected` and `memory.forgotten`. Repeated rejection
of a forgotten pending proposal returns it unchanged without more events.
Accepted or ordinary memories cannot be rejected. `forget_memory` also curates
a pending proposal out. `restore_memory` clears that curation and emits the
usual `memory.restored`; the proposal still awaits acceptance and remains out
of recall. Pinning never bypasses review.

Creation emits `memory.candidate` and a `custom` event named `memory.proposed`.
Its payload is `{"memory":"mem_...","scope":{"scope":"global"},"tags":["build"]}`,
with the canonical scope serialized as on the memory record and an optional
`"supersedes":"mem_..."` omitted when no predecessor exists. The authenticated
actor is on the event envelope.
Acceptance emits `memory.accepted` with an optional reason, plus
`memory.superseded` when replacing a record. `memory.proposal_rejected` is
also a `custom` event name. These existing event shapes keep older subscribers
able to decode the stream.
Curation reasons and authenticated actors remain in the durable event log.
`memories` excludes pending proposals by default, even with
`include_forgotten` or `include_superseded`. Set `proposed: true` to select
pending proposals instead; add `include_forgotten: true` for rejected ones.
Accepted proposals appear with ordinary active memories.

Proposed creation, proposal listing, acceptance and rejection are host-only
commands, served on the operator socket or authenticated shared-token
transport. Paired devices cannot issue them. Agents have no proposal review
MCP tools, and runtime review methods reject agent actors. Older clients keep
their existing behavior. Schema version 21 adds an indexed proposal flag;
existing v20 memories retain their state and an older binary refuses the new
store.

The CLI uses the same workflow:

```sh
aether memory add 'Run the release verification script before publishing' --kind lesson --proposed --supersedes mem_...
aether memory list --proposed
aether memory accept mem_... --reason 'Confirmed by three successful releases'
aether memory reject mem_... --reason 'Not enough evidence'
aether memory list --proposed --all
```

`add --scope` accepts `global` (the default), `agent:<id>`, `role:<role>`,
`repo-role:<role>@<repository>`, or a repository id. `--root` instead derives
the repository from a checkout. `memory show <id>` explicitly finds proposals
as well as admitted records and marks them `proposed` or `rejected`.
`memory list --all` alone never includes pending proposals.

## Memories in context

Every model call is assembled from a context snapshot, and `snapshot.created`
announces it. The `retrieved_memory` layer of that event now carries
`memories`: the ids of the stored memories actually rendered into the prompt,
in the order the prompt shows them, after the memory budget trimmed what did
not fit. Operator and agent memories come first, then repository notes. It
is the snapshot's `memory_ids`, one list from one place. The field is left out
when the layer holds no memories, so older events decode and re-serialize
unchanged, and recording it does not change the prompt. Claude Code and Codex
turns list the ids too, including a turn whose session already holds the
memory set and so is not sent it again (`placement: "retained"`).

`memories` is what that call's layer delivered. A resumed Claude Code or Codex
session also keeps what earlier calls in it were sent, until the engine
compacts its own history, so a memory forgotten or displaced since then can
still be in that session without being listed on the later call. Read a
task's answer as a whole for everything its agents were shown.

```json
{"type":"snapshot.created","snapshot":"snp_...","turn":1,"model":{"provider":"anthropic","model":"..."},"token_estimate":1840,"layers":[{"kind":"retrieved_memory","text":"Relevant memory ...","tokens":96,"items":2,"placement":"system","memories":["mem_...","mem_..."]}]}
```

The envelope names the agent and task. An invocation names its snapshot on
`invocation.completed` and `invocation.failed`.

`memories_in_context` asks, after the fact, which memories each model call was
given. Name exactly one of `task` or `invocation`; both or neither is
`invalid_argument`, and an unknown id is `not_found`.

```json
{"cmd":"memories_in_context","task":"tsk_..."}
{"cmd":"memories_in_context","invocation":"inv_..."}
```

The reply is `MemoriesInContext`: one entry per snapshot, oldest first.

```json
{"snapshots":[{"snapshot":"snp_...","invocations":["inv_..."],"agent":"agt_...","task":"tsk_...","turn":1,"at":"2026-10-15T09:00:00Z","memories":["mem_...","mem_..."]}],"truncated":false}
```

`invocations` lists the calls answered from the snapshot. A Claude Code or
Codex turn can answer several messages from one snapshot, and it is left out
when none finished. `memories` is always present, empty when the call saw
none. By task, the answer covers every model call of the task's agents, read
through the task's indexed events, and lists at most 256 snapshots. A longer
task returns its oldest 256 with `truncated: true`. By invocation, it is that
one call's snapshot, found from its invocation record or, for a failed call
with none (daemon recovery and imported history keep none), from its
`invocation.failed` event. A chat agent with no task is reachable by
invocation, and so is a call daemon recovery closed: its event names no task,
so a task's answer lists that call's snapshot without it.

The command is host-only: the operator socket and the shared-token transport
are served, paired devices are `forbidden`, and the runtime refuses agent
actors. The CLI is `aether memory context --task <id>` or `--invocation <id>`,
with `--json` for the reply as sent.


### Memory feedback

The host can record evidence about a memory a task saw. Check the Welcome
feature `memory_feedback` first. All three commands are host-only: the local
operator socket and shared-token transport are served; paired operators and
observers are `forbidden`. The runtime also refuses agent actors, including
reads.

Feedback moves recall ranking, within strict bounds, and does nothing else:

- Only unretracted feedback with `operator` or `review` evidence counts.
  `outcome` evidence carries no weight yet.
- For each memory, each task counts once, with its latest counted verdict
  (newest `created_at`, then the larger id), and only the 20 most recent of
  those verdicts count. `helped` and `hurt` are tallied; `neutral` counts
  toward neither but still holds its task's place among the 20. Retracting a
  task's latest verdict brings back that task's previous one.
- Ranking moves only once helped plus hurt reaches 2. The factor is then
  0.75 + 0.5 × (helped + 1) / (helped + hurt + 2), always between 0.75 and
  1.25. Below 2 it is exactly 1 and recall is unchanged, bit for bit.
- The factor multiplies the final recall score (structural plus semantic) of
  a memory that is not pinned. Pinned memories are untouched.
- Feedback never hides, filters or forgets a memory, and never changes which
  memories are candidates, how many are recalled, or admission. It only
  reorders the candidates, so it can change which of them fit within the
  limit, and through that the prompt. Equal scores keep their order.

```json
{"cmd":"record_memory_feedback","memory":"mem_...","verdict":"helped","evidence":"review","task":"tsk_...","invocation":"inv_...","reason":"The release check caught the regression","idempotency_key":"release-review-17"}
```

`task` is required. `verdict` is `helped`, `hurt` or `neutral`; `evidence` is
`operator`, `review` or `outcome`. `invocation` is optional. `reason` must be
nonblank and at most 4096 Unicode characters; the stored text is preserved.
Unknown memory, task or invocation ids are `not_found`. A named invocation
must resolve to a snapshot of that task, through its invocation row or its
`invocation.failed` event when no row exists. A different task is
`invalid_argument`.

Without an invocation, the memory must occur in the retrieved-memory layer of
an announced, stored snapshot of the task (legacy events use the snapshot's
stored `memory_ids`). With an invocation, the memory must have been given to
that call or an earlier call of the same task, because a resumed Claude Code or
Codex session may retain earlier context. The named call's own stored memory
list qualifies directly; earlier calls are those whose snapshot was created at
or before the named call's snapshot, by wall-clock time. A memory seen only by
a later call or another task does not qualify. A call refused before sending,
for example over the context limit, still counts as given. This checks all
calls directly in storage, including calls beyond the 256-snapshot
`memories_in_context` limit. A never-shown proposal is refused with
`invalid_argument`. Memories forgotten or superseded after being shown remain
eligible. Expired history cannot prove new eligibility.

The reply is `MemoryFeedback`:

```json
{"id":"mfb_...","memory":"mem_...","verdict":"helped","evidence":"review","task":"tsk_...","invocation":"inv_...","reason":"The release check caught the regression","actor":{"actor":"user"},"created_at":"2026-10-15T09:00:00Z"}
```

Each unkeyed submission appends a distinct record, including repeated verdicts
on the same task. An `idempotency_key` replays the original reply and writes
neither a second record nor a second event, even after a later retraction.
Read `memory_feedback` for the current state; a keyed retry returns the original
receipt. Reusing the key with different fields is refused. Receipt retention
follows the existing keyed-submission rules. Recording emits a custom
`memory.feedback` event whose payload has `feedback` (the new id), `memory`,
`verdict`, `evidence`, `task`, optional `invocation`, and `reason`; the
envelope also carries the task.

```json
{"cmd":"retract_memory_feedback","feedback":"mfb_...","reason":"The review was based on an obsolete build"}
```

Retraction preserves every original field and sets `retracted_at` and
`retraction_reason`. It returns the record, and emits the custom event
`memory.feedback_retracted` with `{feedback, memory, reason}`. An unknown id
is `not_found`. The reason has the same bound as recording. Retrying a
retraction returns the first retracted record and emits no second event;
a different retry reason does not overwrite the first reason. If the task's
history has expired, the retraction event carries neither a task nor a run in
its envelope.

```json
{"cmd":"memory_feedback","memory":"mem_...","limit":100}
{"records":[{"id":"mfb_...","memory":"mem_...","verdict":"helped","evidence":"review","task":"tsk_...","reason":"Release check passed","actor":{"actor":"user"},"created_at":"2026-10-15T09:00:00Z","retracted_at":"2026-10-15T10:00:00Z","retraction_reason":"Obsolete build"}],"truncated":false,"ranking":{"helped":3,"hurt":1,"factor":1.0833334}}
```

This read-only command returns `MemoryFeedbackList`: newest first, including
retracted records. The default and maximum limit are 100; values outside
1–100 are `invalid_argument`. `truncated` says more records exist.
`ranking` is the memory's current `helped` and `hurt` tally under the rule
above, and the `factor` it gives recall (1.0 below the threshold), computed
over all its feedback rather than the records listed. A daemon from before
this field omits it; clients read that as no votes and a factor of 1. Feedback
survives history retention. Memory and feedback records are not part of run
export/import. Their audit events can travel with run history; typed ids in
those events are remapped, but importing does not recreate memory or feedback
records.

The CLI mirrors these commands:

```sh
aether memory feedback record <memory> --task <id> --verdict helped --evidence review --reason 'Release check passed'
aether memory feedback retract <feedback> --reason 'Obsolete build'
aether memory feedback list <memory> --json
```

Recording also accepts `--invocation <id>`. All three accept `--json`.
`list` ends with the ranking in one line, for example `ranking factor 1.08
(3 helped, 1 hurt across the latest 20 tasks)`.

## Provider quota headroom

The `providers` reply adds `headroom` to each provider row. The read-only
`provider_usage` harness/MCP tool returns `{"providers": [{"provider": "id",
"headroom": {...}}]}` for every enabled registry provider, including custom
subscriptions. Neither read performs a probe or changes scheduling decisions.

`headroom.windows` contains `name`, `window_minutes`, `remaining_percent`,
`resets_at` (UTC timestamp or null) and `resets_in_seconds` (or null). Its
`observed_at` and `age_seconds` describe the single report shared by all windows.
`stale` becomes true when that report is older than `providers.usage_stale_after`
seconds in `config.toml` (default 900). An unobserved provider has `windows: []`,
null observation and age, and `stale: true`. Usage is currently held in memory;
restarting the daemon makes it unknown until another report arrives.

Remaining percentages and reset countdowns are clamped at zero. A passed reset
does not imply replenished credit: only a new provider report changes the usage.
Future observation timestamps have age zero to tolerate clock skew. Older clients
can ignore the added fields; new clients default missing headroom to unknown.

Explicit refresh requires `operate` access and returns a `provider_usage` reply:

```json
{"cmd":"refresh_provider_usage","provider":"codex"}
{"reply":"provider_usage","data":{"providers":[{"provider":"codex","headroom":{"windows":[],"observed_at":null,"age_seconds":null,"stale":true},"status":"error","error":"usage refresh timed out"}]}}
```

Omit `provider` to consider every enabled registry provider. The harness/MCP
tool `refresh_provider_usage` takes the same optional field and rejects
unknown arguments. It is an external, network-enabled operation: a probe may
spend tokens, so each provider must explicitly opt in with
`[providers.<id>] usage_probe = "turn"` in `providers.toml`. The default is
`"disabled"`. Probe turns run through native engines, in an isolated temporary
workspace with minimal output and no MCP tools; API adapters do not probe.

Each result includes `provider`, `headroom`, and one of these `status` values:

| Status | Meaning |
| --- | --- |
| `refreshed` | The probe supplied a new usage observation. |
| `cached` | Usage is fresh, or the minimum attempt interval has not elapsed. Check `headroom.stale` before using it. |
| `in_flight` | A refresh or exhaustion canary owns this provider; no overlapping refresh starts. |
| `backoff` | The scheduler is backing this provider off; no refresh starts. |
| `unsupported` | The adapter has no usage read and probe turns are disabled. |
| `quarantined` | A previous refresh could not confirm cleanup; further refreshes are disabled until daemon restart. |
| `error` | The probe failed, timed out, or cannot run through this provider's adapter; `error` explains why. |

Refresh considers only stale observations, preserves cached headroom on failure,
and reports provider errors independently. It never chooses a route.
`providers.usage_refresh_interval` (default 600 seconds) spaces attempts,
including failed and unsupported attempts. `providers.usage_refresh_timeout`
(default 15 seconds) bounds the probe; both settings must be positive integers
in `config.toml`. Cancellation allows up to five additional seconds for cleanup.
If cleanup cannot complete, further refreshes are quarantined until daemon
restart. The live claim is released when the work future is dropped; ordinary
exhaustion recovery canaries remain eligible. Quarantine does not change backoff.

## Workspace review

An operator can review an agent's work and decide its fate without asking the
parent agent. All three commands take `agent` and need `operate`.

`workspace_diff` replies `workspace_diff` with `files` (path, `added`,
`modified` or `deleted`, and line counts, absent for a binary file), the
diffstat in `insertions` and `deletions`, `commits` newest first, and `patch`.
The patch carries at most 256 KiB; a longer one is cut on a character boundary
and ends with `[patch truncated: showing N of M bytes]`, with `patch_bytes`
giving the whole size and `patch_truncated` set. At most 1000 files and 200
commits are listed; `files_truncated` and `commits_truncated` say when more
exist, and the diffstat still counts every file.

For an agent's own isolated worktree the diff runs from the delegation snapshot
to the worktree as it is now, committed or not, and `integrated` says whether
that state was integrated already. Every other workspace is shared: the diff
runs from the HEAD the agent's first turn started on to the HEAD its last turn
ended on, so it covers committed changes only, and `ambiguous` is set because
other agents may have committed in between. Aether records the workspace HEAD
at each turn's start and end as a `workspace.head` custom event; a commit's
`turn` names the turn whose recorded HEADs bracket it.

`workspace_integrate` lands a finished child's isolated worktree in its
source through the same checks as the `integrate_workspace` tool. When the
source changed a path the child also changed, it replies with `integrated`
false and every such path in `conflicts`, and writes nothing. Other refusals,
such as a live agent or a shared workspace, are `invalid` errors; an agent
still working in the worktree, such as a restarted successor, counts as live. A landed
integration is recorded as a `workspace.integrated` custom event.

`workspace_discard` deletes an agent's isolated worktree, its refs and its
record, whatever it holds. It is refused while the agent, a descendant, or
any other agent working in the worktree (such as a restarted successor) is
live, unless `force` is true; forcing does not stop them. It is also
refused while an interrupted integration is unfinished. The discard is
recorded as a `workspace.discarded` custom event.

```sh
aether workspace diff <agent> [--patch] [--json]
aether workspace integrate <agent> [--json]
aether workspace discard <agent> [--force] [--json]
```

`integrate` exits 1 and lists the conflicting paths when conflicts refuse it.
