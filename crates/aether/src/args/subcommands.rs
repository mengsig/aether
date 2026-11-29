use crate::cli;
use clap::Subcommand;
use std::path::PathBuf;

#[derive(Debug, Subcommand)]
pub(crate) enum MemoryCmd {
    /// Record, retract or inspect host evidence about memories.
    Feedback {
        #[command(subcommand)]
        command: cli::MemoryFeedbackCmd,
    },
    /// Record an operator memory, optionally awaiting review.
    Add {
        #[command(flatten)]
        memory: cli::MemoryAddArgs,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Accept a proposed memory and apply its deferred replacement.
    Accept {
        id: String,
        /// Why it is accepted.
        #[arg(long)]
        reason: Option<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Reject a proposed memory with an explanation.
    Reject {
        id: String,
        /// Why it is rejected.
        #[arg(long)]
        reason: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List durable memories, most important first.
    List {
        /// Only this scope: `global`, `role:<role>`, `agent:<agent>`,
        /// `subtree:<agent>`, `repo-role:<role>@<repository>`, or a
        /// repository id.
        #[arg(long)]
        scope: Option<cli::MemoryScopeRef>,
        /// Full-text search over memory text and tags.
        #[arg(long)]
        text: Option<String>,
        /// Only memories carrying this tag; repeat for several.
        #[arg(long)]
        tag: Vec<String>,
        /// Only memories this kind of recorder authored. `operator`: filed by an
        /// operator of this daemon (local or remote), not imported, not a repo note.
        #[arg(long, value_parser = cli::parse_memory_recorder)]
        recorded_by: Option<aether_core::memory::MemoryRecorder>,
        /// Include superseded and forgotten memories.
        #[arg(long)]
        all: bool,
        /// Show pending proposals instead of admitted memories; --all includes rejected ones.
        #[arg(long)]
        proposed: bool,
        /// Most memories to show.
        #[arg(long, default_value_t = 40)]
        limit: usize,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one memory in full, with its provenance and supersession chain.
    Show {
        id: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stop retrieving a memory. The record stays in history.
    Forget {
        id: String,
        /// Why it is forgotten.
        #[arg(long)]
        reason: Option<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Put a forgotten memory back. Undoes `memory forget`.
    Restore {
        id: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Keep a memory in front of the model on every turn in its scope.
    Pin {
        id: String,
        /// Undo the pin.
        #[arg(long)]
        unpin: bool,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Import a repository's committed notes (.aether/knowledge/*.md).
    Sync {
        /// Repository root (default: the daemon's workspace). Must be the
        /// daemon's workspace root or a live agent's, or inside one.
        #[arg(long)]
        root: Option<PathBuf>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// File an old repository name under the id its checkout derives now,
    /// moving its memories there. Moved memories do not move back.
    Alias {
        /// The old repository id, e.g. `archon`.
        alias: String,
        /// The checkout whose derived id the alias resolves to.
        #[arg(
            long,
            required_unless_present = "repository",
            conflicts_with = "repository"
        )]
        root: Option<PathBuf>,
        /// The repository id the alias resolves to, named outright.
        #[arg(long)]
        repository: Option<String>,
        /// Report what would move; move nothing.
        #[arg(long)]
        dry_run: bool,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List repository aliases and the id each resolves to.
    Aliases {
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Which memories each model call had in context.
    Context {
        /// Every model call of this task, oldest first.
        #[arg(
            long,
            required_unless_present = "invocation",
            conflicts_with = "invocation"
        )]
        task: Option<cli::TaskRef>,
        /// The one model call with this invocation id.
        #[arg(long)]
        invocation: Option<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    #[command(flatten)]
    V2(cli::MemoryV2Cmd),
}

/// Keep an answer as a durable rule. Without `--remember` nothing is kept.
///
/// The rule is the narrowest reading of the answer: the agent that was
/// answered, and this call's own command or path. Widening is explicit.
#[derive(Debug, clap::Args)]
pub(crate) struct RememberArgs {
    /// Answer a snapshot of pending approvals in an explicit scope.
    #[arg(long, conflicts_with_all = ["remember", "tool_wide", "everywhere"])]
    pub(crate) all_pending: bool,
    /// Skip confirmation of the pending count.
    #[arg(long, requires = "all_pending")]
    pub(crate) yes: bool,
    /// Remember this answer for later calls like it.
    #[arg(long)]
    pub(crate) remember: bool,
    /// Print the result as JSON.
    #[arg(long)]
    pub(crate) json: bool,
    /// Cover every call of the tool, not just this command or path.
    #[arg(long)]
    pub(crate) tool_wide: bool,
    #[command(flatten)]
    pub(crate) scope: ScopeArgs,
}

#[derive(Debug, clap::Args)]
pub(crate) struct ApprovalScopeArgs {
    /// One agent only.
    #[arg(long, conflicts_with_all = ["subtree", "run"])]
    agent: Option<cli::AgentRef>,
    /// An agent and all its descendants.
    #[arg(long, conflicts_with_all = ["agent", "run"])]
    subtree: Option<cli::AgentRef>,
    /// Every agent in one run.
    #[arg(long, conflicts_with_all = ["agent", "subtree"])]
    run: Option<cli::RunRef>,
}

impl From<ApprovalScopeArgs> for cli::RuleScopeArgs {
    fn from(scope: ApprovalScopeArgs) -> Self {
        Self {
            agent: scope.agent,
            subtree: scope.subtree,
            run: scope.run,
            everywhere: false,
        }
    }
}

/// Where a rule applies. A hand-written rule names its scope; answering an
/// approval without one keeps the answer for the agent that was answered.
#[derive(Debug, clap::Args)]
pub(crate) struct ScopeArgs {
    /// One agent only.
    #[arg(long, conflicts_with_all = ["subtree", "run", "everywhere"])]
    pub(crate) agent: Option<cli::AgentRef>,
    /// An agent and everything it delegates to.
    #[arg(long, conflicts_with_all = ["agent", "run", "everywhere"])]
    pub(crate) subtree: Option<cli::AgentRef>,
    /// Every agent in one run.
    #[arg(long, conflicts_with_all = ["agent", "subtree", "everywhere"])]
    pub(crate) run: Option<cli::RunRef>,
    /// Every agent this daemon will ever run. Say it deliberately.
    #[arg(long, conflicts_with_all = ["agent", "subtree", "run"])]
    pub(crate) everywhere: bool,
}

impl From<ScopeArgs> for cli::RuleScopeArgs {
    fn from(a: ScopeArgs) -> Self {
        Self {
            agent: a.agent,
            subtree: a.subtree,
            run: a.run,
            everywhere: a.everywhere,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum RunsCmd {
    /// List runs, newest first.
    List {
        /// Most runs to show.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// What a run did, composed from its events: agents, tasks, tools, cost
    /// per subtree, approvals, failures and the timeline.
    Report {
        run: cli::RunRef,
        /// The whole document as JSON, for another process.
        #[arg(long, conflicts_with = "md")]
        json: bool,
        /// The whole document as markdown, to keep beside the run. Without
        /// either flag a digest is printed.
        #[arg(long)]
        md: bool,
        /// Write to this file instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Write a finished run - events, snapshots, checkpoints, artifacts - to
    /// one file, to inspect it in another daemon.
    Export {
        run: cli::RunRef,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
        /// The file to write. The daemon opens it, so it must be reachable
        /// from the daemon's machine.
        #[arg(long)]
        out: PathBuf,
    },
    /// Recreate a run from such a file, under fresh ids, with provenance to
    /// where it came from.
    Import {
        file: PathBuf,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum NotifyCmd {
    /// List open notifications, newest first: id, kind, age, title.
    List {
        /// Resolved notifications too.
        #[arg(long)]
        all: bool,
        /// Print the notifications as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Resolve one notification, or every open one with `--all`.
    Resolve {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        id: Option<aether_core::id::NotificationId>,
        /// Resolve every open notification and print how many.
        #[arg(long)]
        all: bool,
        /// Print the resolved notifications as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ArtifactsCmd {
    /// List artifacts, newest first.
    List {
        /// Only this agent's artifacts.
        #[arg(long)]
        agent: Option<cli::AgentRef>,
        /// Only this task's artifacts.
        #[arg(long)]
        task: Option<cli::TaskRef>,
        /// Skip artifacts whose bytes retention has dropped.
        #[arg(long)]
        with_bytes: bool,
        /// Most artifacts to show.
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one artifact and print its content.
    Show {
        id: String,
        /// Bytes of content to print.
        #[arg(long, default_value_t = 64 * 1024)]
        max_bytes: usize,
        /// Print the record as JSON instead of the content.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum McpCmd {
    /// Configured servers, their health and their tools.
    List {
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Reconnect and rediscover tools, all servers or one.
    Refresh {
        /// Only this server.
        server: Option<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Serve Aether's own surface over MCP so another process can drive it.
    Serve {
        /// Serve on stdin/stdout. The default, and the only mode without
        /// `--http`; naming it is allowed so a caller can be explicit.
        #[arg(long, conflicts_with = "http")]
        stdio: bool,
        /// Serve streamable HTTP on this address, e.g. 127.0.0.1:9200.
        #[arg(long)]
        http: Option<std::net::SocketAddr>,
        /// Environment variable holding the bearer token HTTP callers must
        /// present. Required with --http; Aether stores no token.
        #[arg(long, default_value = "AETHER_MCP_TOKEN")]
        token_env: String,
        /// Allow --http to bind outside loopback. This endpoint can create
        /// agents that run commands on this machine, and Aether terminates
        /// no TLS, so meaning it has to be said.
        #[arg(long, requires = "http")]
        allow_remote: bool,
    },
}

/// A global-hotkey command: no payload beyond the action, and no `--socket`
/// of its own - it reaches the TUI already attached to the resolved daemon
/// `--socket`/`AETHER_SOCKET`.
#[derive(Debug, Subcommand)]
pub(crate) enum VoiceCmd {
    /// Inspect the running TUI's reply eligibility and lifecycle; never toggles audio.
    Status {
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Start recording a global voice reply, or finish and send the one in
    /// progress - the same toggle either way.
    Reply {
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Discard the global voice reply in progress, if any.
    Cancel {
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
}

// Parsed once, at startup, like [`Cmd`].
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Subcommand)]
pub(crate) enum GithubWatcherCmd {
    /// Show configuration, delivery counts and polling errors.
    Status {
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Add or update a repository. A new repository defaults to automatic
    /// dispatch: a managed checkout and agent per issue/PR thread. Override with
    /// --agent (fixed target) or --spawn-role + --spawn-objective (thread template).
    /// Updating an existing repository without either flag leaves its
    /// dispatch mode unchanged.
    Add {
        repository: String,
        /// Deliver every request to this existing agent.
        #[arg(
            long,
            conflicts_with_all = [
                "spawn_role", "spawn_objective", "spawn_model", "spawn_effort",
                "spawn_token_budget", "spawn_cost_budget", "spawn_max_turns",
                "spawn_backend", "spawn_network",
            ]
        )]
        agent: Option<cli::AgentRef>,
        /// Thread dispatch: role label for the agent spawned per thread.
        #[arg(long, requires = "spawn_objective")]
        spawn_role: Option<String>,
        /// Thread dispatch: task each spawned agent gets.
        #[arg(long, requires = "spawn_role")]
        spawn_objective: Option<String>,
        /// Thread dispatch: provider/model[,provider/model...] for spawned
        /// agents. Without it the daemon's default is frozen in now.
        #[arg(long, requires = "spawn_role")]
        spawn_model: Option<String>,
        /// Thread dispatch: reasoning effort: low, medium, high, xhigh, max.
        #[arg(long, requires = "spawn_role")]
        spawn_effort: Option<String>,
        /// Thread dispatch: token budget for each spawned run.
        #[arg(long, requires = "spawn_role")]
        spawn_token_budget: Option<u64>,
        /// Thread dispatch: dollar budget for each spawned run.
        #[arg(long, requires = "spawn_role")]
        spawn_cost_budget: Option<f64>,
        /// Thread dispatch: turn limit for each spawned run.
        #[arg(long, requires = "spawn_role")]
        spawn_max_turns: Option<u32>,
        /// Thread dispatch: `host` (default) or `container:<image>`.
        #[arg(long, requires = "spawn_role")]
        spawn_backend: Option<String>,
        /// Thread dispatch: override the network default; --spawn-network=false denies.
        #[arg(
            long,
            requires = "spawn_role",
            num_args = 0..=1,
            default_missing_value = "true",
            require_equals = true
        )]
        spawn_network: Option<bool>,
        /// Only these GitHub logins (comma-separated) may dispatch; each still
        /// needs write access unless it is an operator login. Omitted keeps an
        /// existing repository's list.
        #[arg(long, value_delimiter = ',', value_name = "LOGIN,...")]
        allowed_users: Option<Vec<String>>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Narrow who may dispatch for a repository, or --clear to allow every
    /// collaborator with write access again. Never widens the write check.
    AllowedUsers {
        repository: String,
        /// GitHub logins that may dispatch; replaces the current list.
        #[arg(
            value_delimiter = ',',
            required_unless_present = "clear",
            conflicts_with = "clear"
        )]
        logins: Vec<String>,
        /// Remove the allowlist.
        #[arg(long)]
        clear: bool,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Name the GitHub logins whose own requests carry the local operator's
    /// authority, or --clear so that none does. A listed account is as
    /// powerful as you are. It may dispatch without write access, but each
    /// repository's allowlist still applies.
    OperatorUsers {
        /// GitHub logins with operator authority; replaces the current list.
        #[arg(
            value_delimiter = ',',
            required_unless_present = "clear",
            conflicts_with = "clear"
        )]
        logins: Vec<String>,
        /// Give no GitHub login operator authority.
        #[arg(long)]
        clear: bool,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove a repository from the watch list.
    Remove {
        repository: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Start polling globally, or enable one repository.
    Enable {
        repository: Option<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stop polling globally, or disable one repository.
    Disable {
        repository: Option<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Change matching expressions or the polling interval.
    Configure {
        /// Regular expression that makes a comment trigger the watcher.
        #[arg(long)]
        mention_regex: Option<String>,
        /// Regular expression that makes a label trigger the watcher.
        #[arg(long)]
        label_regex: Option<String>,
        /// Seconds between polls of GitHub.
        #[arg(long)]
        poll_interval_secs: Option<u64>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Subcommand)]
pub(crate) enum ScheduleCmd {
    /// Create a timer that triggers an existing agent (--target), or starts a
    /// fresh root run in this directory or --workspace on each occurrence
    /// (--objective).
    #[command(group(clap::ArgGroup::new("recurrence").required(true).args(["every", "cron"])))]
    #[command(
        after_help = "Examples:\n  aether schedule create tick --every 5m --objective \"check the build\"\n  aether schedule create ping --every 1h --target planner --payload \"status?\""
    )]
    Create {
        /// Name to refer to the schedule by later, in place of its id.
        name: String,
        /// Agent whose inbox receives each trigger; --payload sets what it
        /// carries (default: null).
        #[arg(
            long,
            required_unless_present = "objective",
            conflicts_with_all = [
                "objective", "role", "model", "effort", "token_budget",
                "cost_budget", "max_turns", "backend", "network", "workspace",
            ]
        )]
        target: Option<cli::AgentRef>,
        /// Start a new root run with this task on each occurrence.
        #[arg(long)]
        objective: Option<String>,
        /// Spawned runs: workspace on the selected host (default: this
        /// directory); required for --remote, and validated on the host.
        #[arg(long, requires = "objective")]
        workspace: Option<std::path::PathBuf>,
        /// Spawned runs: role label (default: assistant).
        #[arg(long, requires = "objective")]
        role: Option<String>,
        /// Spawned runs: provider/model[,provider/model...]. Without it the
        /// daemon's default is frozen into the schedule now.
        #[arg(long, requires = "objective")]
        model: Option<String>,
        /// Spawned runs: reasoning effort: low, medium, high, xhigh, max.
        #[arg(long, requires = "objective")]
        effort: Option<String>,
        /// Spawned runs: token budget for each run.
        #[arg(long, requires = "objective")]
        token_budget: Option<u64>,
        /// Spawned runs: dollar budget for each run.
        #[arg(long, requires = "objective")]
        cost_budget: Option<f64>,
        /// Spawned runs: turn limit for each run.
        #[arg(long, requires = "objective")]
        max_turns: Option<u32>,
        /// Spawned runs: `host` (default) or `container:<image>`.
        #[arg(long, requires = "objective")]
        backend: Option<String>,
        /// Spawned runs: override the network default; --network=false denies.
        #[arg(
            long,
            requires = "objective",
            num_args = 0..=1,
            default_missing_value = "true",
            require_equals = true
        )]
        network: Option<bool>,
        /// Interval of at least 1m, such as 90s, 5m, 1h or 1d (a bare number
        /// is seconds), preserving its cadence across restarts.
        #[arg(long, value_parser = cli::parse_every)]
        every: Option<std::num::NonZeroU64>,
        /// Five-field cron expression: minute hour day month weekday.
        #[arg(long)]
        cron: Option<String>,
        /// IANA timezone for cron expressions (default: UTC).
        #[arg(long, requires = "cron", conflicts_with = "every")]
        timezone: Option<String>,
        /// Skip overdue windows instead of delivering one coalesced trigger.
        #[arg(long)]
        skip_missed: bool,
        /// While the target is busy, deliver once its previous trigger was
        /// consumed instead of skipping the occurrence.
        #[arg(long, conflicts_with = "objective")]
        queue_one: bool,
        /// JSON payload; plain text becomes a string. Spawned runs see it at
        /// the end of their task, so keep secrets out of it.
        #[arg(long)]
        payload: Option<String>,
        /// Stop after this many deliveries or runs. Agent budgets also apply.
        /// Skipped occurrences, such as ticks for a paused target, are dropped,
        /// not counted and never replayed.
        #[arg(long)]
        max_deliveries: Option<std::num::NonZeroU64>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List schedules and their state.
    List {
        /// Only schedules that deliver to this agent.
        #[arg(long)]
        target: Option<cli::AgentRef>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one schedule by id, id prefix or name; finished ones too.
    Inspect {
        /// Schedule id, id prefix or name.
        id: cli::ScheduleRef,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stop a schedule firing until it is resumed.
    Pause {
        id: cli::ScheduleRef,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Resume a paused schedule.
    Resume {
        id: cli::ScheduleRef,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Cancel a schedule for good; its history stays.
    Cancel {
        id: cli::ScheduleRef,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show a schedule's occurrences, newest first.
    History {
        id: cli::ScheduleRef,
        /// Most deliveries to show.
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum RulesCmd {
    /// List remembered decisions.
    List {
        /// Include revoked rules.
        #[arg(long)]
        all: bool,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Always allow calls matching this rule.
    Allow {
        #[command(flatten)]
        matcher: MatchArgs,
        #[command(flatten)]
        scope: ScopeArgs,
        /// A note kept with the rule.
        #[arg(long)]
        note: Option<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Always refuse calls matching this rule.
    Deny {
        #[command(flatten)]
        matcher: MatchArgs,
        #[command(flatten)]
        scope: ScopeArgs,
        /// A note kept with the rule.
        #[arg(long)]
        note: Option<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stop a rule from deciding anything from here on.
    Revoke {
        id: String,
        /// Why it is revoked.
        #[arg(long)]
        reason: Option<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
}

/// What a rule matches. An absent field matches anything.
#[derive(Debug, clap::Args)]
pub(crate) struct MatchArgs {
    /// Tool name, e.g. `bash`.
    #[arg(long)]
    pub(crate) tool: Option<String>,
    /// Glob over the call's command, e.g. `git status*`.
    #[arg(long)]
    pub(crate) argument: Option<String>,
    /// Resource key prefix a touched resource must start with, e.g.
    /// `file:/repo/src`.
    #[arg(long)]
    pub(crate) resource: Option<String>,
}

/// Remote operations whose delivery the host could not confirm.
#[derive(Debug, Subcommand)]
pub(crate) enum OutboxCmd {
    /// List the operations that may or may not have run on the host.
    List {
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Record that an operation did run, and stop tracking it. Sends nothing.
    Delivered {
        /// The operation's idempotency key, as `outbox list` prints it.
        key: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Send an operation again under its original key, accepting that it may
    /// run a second time if the host no longer holds its receipt.
    Resend {
        key: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Record that an operation is no longer wanted, and stop tracking it.
    /// Sends nothing; it may already have run.
    Discard {
        key: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum RetentionCmd {
    /// Preview eligible runs, protected reasons, payload bytes, and pending cleanup.
    Preview {
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum StorageCmd {
    /// Write a verified, compressed copy of the database, running daemon or not.
    /// Reads the local store file, so it needs no daemon.
    Backup {
        /// Directory for the copy [default: `backups/` beside the database].
        #[arg(long, value_name = "DIR")]
        output: Option<std::path::PathBuf>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// The build cache against its budget, each partition with why it is
    /// kept or would go. Previews unless `--prune`.
    BuildCache {
        /// Run storage GC now, which evicts the cache to its budget and
        /// drops finished runs' partitions, then report what it did.
        #[arg(long)]
        prune: bool,
        /// Print the build cache report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove eligible workspaces and migration backups.
    Gc {
        /// Report what would be removed; remove nothing.
        #[arg(long)]
        dry_run: bool,
        /// Also delete ignored build output (`target/`, `node_modules/`, ...)
        /// from finished workspaces that are kept for another reason.
        #[arg(long)]
        prune_build_output: bool,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum WorkspaceCmd {
    /// Files, diffstat and commits an agent's turns made.
    Diff {
        agent: cli::AgentRef,
        /// Also print the patch, capped for transport.
        #[arg(long)]
        patch: bool,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Land a finished child's isolated workspace in its source repository.
    /// Exits 1 with the conflicting paths when the source changed them too.
    Integrate {
        agent: cli::AgentRef,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Delete an agent's isolated workspace and the work in it.
    Discard {
        agent: cli::AgentRef,
        /// Discard even while an agent that uses the workspace is live; it
        /// is not stopped.
        #[arg(long)]
        force: bool,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
}
