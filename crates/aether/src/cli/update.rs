//! `aether update`: replace this binary with a released one.
//!
//! It downloads the assets `install.sh` downloads and checks the same
//! SHA-256. Requests are made because the person ran the command, or by the
//! check `aether` makes on launch (`launch`), which only ever asks first.

mod fetch;
mod install;
mod inventory;
mod launch;
mod notes;
mod processes;
mod release;
mod restart;

#[cfg(test)]
#[allow(clippy::expect_used)]
mod notes_tests;
#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests;

use std::cmp::Ordering;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail, ensure};
use install::{Installation, Refusal};
use inventory::Selection;
pub(super) use launch::launch_requires_existing_daemon;
pub use launch::{LaunchCheck, offer};
use notes::Notes;
pub use release::Version;
use release::{Archive, ReleaseSource};
pub(crate) use restart::list as list_daemons;

use super::command_hint;

/// Exit code of `aether update --check` when a newer release exists.
pub const UPDATE_AVAILABLE_EXIT_CODE: i32 = 10;
const UPDATE_COMMAND: &str = "aether update";

/// What `aether update` was asked for.
#[derive(Debug)]
pub struct UpdateOptions {
    /// Only report whether a newer release exists.
    pub check: bool,
    /// Install this release instead of the newest one.
    pub version: Option<Version>,
    /// Print the outcome as one object, with no progress lines.
    pub json: bool,
    /// Confirm one-way migrations and unmanaged daemon restarts.
    pub yes: bool,
}

/// What installing `wanted` over `running` amounts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
    UpToDate,
    /// The newest release is older than this build; only a pin goes back.
    AheadOfLatest,
    Upgrade,
    Downgrade,
}

impl Plan {
    fn replaces_the_binary(self) -> bool {
        matches!(self, Self::Upgrade | Self::Downgrade)
    }

    /// The word `--json` reports for it.
    fn action(self) -> &'static str {
        match self {
            Self::UpToDate | Self::AheadOfLatest => "none",
            Self::Upgrade => "upgraded",
            Self::Downgrade => "downgraded",
        }
    }
}

fn plan(running: Version, wanted: Version, pinned: bool) -> Plan {
    match wanted.cmp(&running) {
        Ordering::Equal => Plan::UpToDate,
        Ordering::Greater => Plan::Upgrade,
        Ordering::Less if pinned => Plan::Downgrade,
        Ordering::Less => Plan::AheadOfLatest,
    }
}

/// Run `aether update` and return its exit code.
pub async fn update(
    socket: PathBuf,
    explicit_socket: bool,
    options: UpdateOptions,
) -> anyhow::Result<i32> {
    let outcome = update_selected(Selection::new(&socket, None), explicit_socket, options).await?;
    Ok(match outcome {
        UpdateOutcome::Checked(code) => code,
        UpdateOutcome::Finished { .. } => 0,
        UpdateOutcome::RestartFailed => 1,
    })
}

#[derive(Debug)]
enum UpdateOutcome {
    Checked(i32),
    Finished { selected_restarted: bool },
    RestartFailed,
}

async fn update_selected(
    selection: Selection<'_>,
    explicit_socket: bool,
    options: UpdateOptions,
) -> anyhow::Result<UpdateOutcome> {
    let running = Version::parse(env!("CARGO_PKG_VERSION"))
        .context("this build's own version is not a release version")?;
    let pinned = options.version;
    ensure!(
        !(options.check && pinned.is_some()),
        "--check reports on the newest release and takes no --version"
    );
    let source = ReleaseSource::from_env()?;
    let client = fetch::client(&source)?;
    if options.check {
        let latest = latest_version(&client, &source).await?;
        return report_check(running, latest, options.json).map(UpdateOutcome::Checked);
    }
    // Refused before any request: a binary that is not ours to replace needs no download.
    let installation = Installation::of_running_binary()?;
    let wanted = match pinned {
        Some(version) => version,
        None => latest_version(&client, &source).await?,
    };
    let plan = plan(running, wanted, pinned.is_some());
    if !plan.replaces_the_binary() {
        if !options.json {
            println!("{}", announcement(plan, running, wanted));
        }
        let outcome = outcome(plan, running, wanted);
        return finish_update(selection, installation.binary(), running, &options, outcome).await;
    }
    let aether = command_hint(selection.socket, explicit_socket);
    let target = release::target_for(std::env::consts::OS, std::env::consts::ARCH)?;
    let archive = source.archive(wanted, target);
    let mut outcome = announce(&client, &source, plan, running, wanted, &options, &aether).await?;
    if !options.json {
        println!("Downloading {}", archive.url);
    }
    if let Some(left_behind) = replace_binary(&client, &installation, wanted, &archive).await? {
        eprintln!("Warning: {}", super::sane(&left_behind));
    }
    let binary = installation.binary();
    if !options.json {
        println!("Installed aether {wanted} at {}.", binary.display());
    }
    outcome["binary"] = serde_json::json!(binary.to_string_lossy());
    finish_update(selection, binary, wanted, &options, outcome).await
}

async fn finish_update(
    selection: Selection<'_>,
    binary: &Path,
    release: Version,
    options: &UpdateOptions,
    outcome: serde_json::Value,
) -> anyhow::Result<UpdateOutcome> {
    let report = restart::reconcile(selection, binary, release, options.yes, options.json).await;
    finish_report(selection.socket, report, outcome, options.json)
}

fn finish_report(
    socket: &Path,
    mut report: serde_json::Value,
    mut outcome: serde_json::Value,
    json: bool,
) -> anyhow::Result<UpdateOutcome> {
    debug_assert!(!socket.as_os_str().is_empty());
    let safe = restart::ensure_restart_safe(&report);
    let finished = UpdateOutcome::Finished {
        selected_restarted: restart::selected_was_restarted(&report),
    };
    if !json {
        safe?;
        return Ok(finished);
    }
    let report = report
        .as_object_mut()
        .context("daemon report must be an object")?;
    let outcome = outcome
        .as_object_mut()
        .context("update outcome must be an object")?;
    outcome.append(report);
    let status = match safe {
        Ok(()) => finished,
        Err(error) => {
            let error = anyhow::Error::from(error);
            let mut diagnostic = super::error_json(&error, socket);
            let diagnostic = diagnostic
                .as_object_mut()
                .context("JSON error must be an object")?;
            debug_assert!(diagnostic.contains_key("error"));
            outcome.append(diagnostic);
            eprintln!("Error: {}", super::error_message(&error));
            UpdateOutcome::RestartFailed
        }
    };
    println!("{}", serde_json::to_string_pretty(outcome)?);
    Ok(status)
}

/// Say what is about to happen and, before an upgrade, what its release
/// notes ask; return the `--json` outcome so far. Fails when not confirmed.
async fn announce(
    client: &reqwest::Client,
    source: &ReleaseSource,
    plan: Plan,
    running: Version,
    wanted: Version,
    options: &UpdateOptions,
    aether: &str,
) -> anyhow::Result<serde_json::Value> {
    assert!(
        plan.replaces_the_binary(),
        "{plan:?} installs nothing to announce"
    );
    if !options.json {
        println!("{}", announcement(plan, running, wanted));
    }
    let mut outcome = outcome(plan, running, wanted);
    // A downgrade's notes describe what it lacks, not what it asks of the store.
    if plan == Plan::Upgrade {
        let notes = read_notes(client, source, running, wanted).await?;
        accept_notes(&notes, wanted, options, aether)?;
        outcome["release_notes"] = notes.to_json();
    }
    Ok(outcome)
}

/// The notes `wanted` publishes for an update from `running`. Before the
/// notes asset existed releases had none, which is said, not an error.
async fn read_notes(
    client: &reqwest::Client,
    source: &ReleaseSource,
    running: Version,
    wanted: Version,
) -> anyhow::Result<Notes> {
    let url = source.tagged_url(wanted, notes::NOTES_ASSET);
    let Some(changelog) = fetch::notes(client, &url)
        .await
        .context("could not read the release notes; aether was not updated")?
    else {
        let page = source.release_page(wanted);
        return Ok(Notes::Unpublished { page });
    };
    let notes = notes::parse(&changelog, running, wanted)
        .with_context(|| format!("{url} is not usable; aether was not updated"))?;
    Ok(Notes::Published(notes))
}

/// Show the notes, and have a one-way migration confirmed unless `--yes`
/// was given. With `--json` the notes go to stderr, and only when asked about.
fn accept_notes(
    notes: &Notes,
    wanted: Version,
    options: &UpdateOptions,
    aether: &str,
) -> anyhow::Result<()> {
    let ask = notes.one_way_migration() && !options.yes;
    let text = super::sane(&notes.render(wanted));
    if !options.json {
        println!("\n{text}\n");
    } else if ask {
        eprintln!("{text}\n");
    }
    if !ask {
        return Ok(());
    }
    let mut stdin = std::io::stdin().lock();
    if confirm(&mut stdin, &mut std::io::stderr(), wanted)? {
        return Ok(());
    }
    bail!(not_confirmed(aether, wanted, options.version))
}

/// Ask on `prompt` and read the answer from `answer`: only `y` or `yes`
/// agrees, and no answer at all is a no.
fn confirm(
    answer: &mut impl BufRead,
    prompt: &mut impl Write,
    wanted: Version,
) -> anyhow::Result<bool> {
    write!(
        prompt,
        "Updating to aether {wanted} migrates the store one way: an older binary will not \
         open it afterwards. Update? [y/N] "
    )
    .and_then(|()| prompt.flush())
    .context("could not ask for confirmation")?;
    let mut line = String::new();
    answer
        .read_line(&mut line)
        .context("could not read the confirmation; pass --yes to update without asking")?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Why nothing was installed when the migration was not confirmed.
fn not_confirmed(aether: &str, wanted: Version, pinned: Option<Version>) -> String {
    format!(
        "aether was not updated: updating to {wanted} migrates the store one way and that was \
         not confirmed. Read the notes, then run `{aether} update{}` and answer y, or add --yes.",
        pin_argument(pinned)
    )
}

/// The `--version` argument that repeats a pinned update.
fn pin_argument(pinned: Option<Version>) -> String {
    pinned.map_or_else(String::new, |version| {
        format!(" --version {}", version.tag())
    })
}

/// What is about to happen, or why nothing will.
fn announcement(plan: Plan, running: Version, wanted: Version) -> String {
    match plan {
        Plan::UpToDate => format!("aether {running} is already installed."),
        Plan::AheadOfLatest => format!(
            "aether {running} is newer than the latest release, {wanted}. \
             `aether update --version {}` installs that release.",
            wanted.tag()
        ),
        Plan::Upgrade => format!("Updating aether {running} to {wanted}."),
        Plan::Downgrade => format!(
            "Downgrading aether {running} to {wanted}, an older release. A store that \
             {running} has migrated may be refused by {wanted} (docs/migration-backups.md)."
        ),
    }
}

/// The `--json` fields every outcome of an update has.
fn outcome(plan: Plan, running: Version, wanted: Version) -> serde_json::Value {
    serde_json::json!({
        "current": running.to_string(),
        "version": wanted.to_string(),
        "action": plan.action(),
    })
}

/// Say whether a newer release exists, and return the exit code that says it.
fn report_check(running: Version, latest: Version, json: bool) -> anyhow::Result<i32> {
    let available = plan(running, latest, false) == Plan::Upgrade;
    let command = if available {
        Some(update_command()?)
    } else {
        None
    };
    let value = serde_json::json!({
        "current": running.to_string(),
        "latest": latest.to_string(),
        "update_available": available,
        "update_command": command,
    });
    super::acted(json, &check_line(running, latest, command), value)?;
    Ok(if available {
        UPDATE_AVAILABLE_EXIT_CODE
    } else {
        0
    })
}

/// How this binary gets a newer release: `aether update`, or the command
/// that updates a binary `aether update` refuses. Makes no request.
fn update_command() -> anyhow::Result<&'static str> {
    let refused = match Installation::of_running_binary() {
        Ok(_) => return Ok(UPDATE_COMMAND),
        Err(refused) => refused,
    };
    let refusal = refused
        .downcast::<Refusal>()
        .context("could not tell how this binary was installed")?;
    Ok(refusal.command)
}

/// What `--check` says; `command` installs the newer release, when there is one.
fn check_line(running: Version, latest: Version, command: Option<&str>) -> String {
    let Some(command) = command else {
        return match latest.cmp(&running) {
            Ordering::Less => {
                format!("aether {running} is newer than the latest release, {latest}.")
            }
            Ordering::Equal | Ordering::Greater => format!("aether {running} is up to date."),
        };
    };
    let available = format!("aether {latest} is available; this is {running}.");
    if command == UPDATE_COMMAND {
        return format!("{available} Run `{command}` to install it.");
    }
    format!("{available} `{UPDATE_COMMAND}` leaves this binary alone; install it with `{command}`.")
}

/// The newest published release, read from its `VERSION` asset.
async fn latest_version(
    client: &reqwest::Client,
    source: &ReleaseSource,
) -> anyhow::Result<Version> {
    let url = source.latest_url(release::VERSION_ASSET);
    let text = fetch::text(client, &url)
        .await
        .context("could not learn the latest release")?;
    Version::parse(text.trim()).with_context(|| format!("{url} does not name a release"))
}

/// Download, verify and install `version`. Until the final rename succeeds,
/// every failure leaves the installed binary as it was. After it, the update
/// has happened: staging that cannot be removed is returned as a warning.
async fn replace_binary(
    client: &reqwest::Client,
    installation: &Installation,
    version: Version,
    archive: &Archive,
) -> anyhow::Result<Option<String>> {
    let staging = installation.staging()?;
    stage_and_swap(client, installation, version, archive, staging.path())
        .await
        .with_context(|| {
            format!(
                "aether was not updated; {} is unchanged",
                installation.binary().display()
            )
        })?;
    let left_behind = staging.path().to_path_buf();
    Ok(staging.close().err().map(|error| {
        format!(
            "aether was updated, but its staging directory {} could not be removed: {error}",
            left_behind.display()
        )
    }))
}

async fn stage_and_swap(
    client: &reqwest::Client,
    installation: &Installation,
    version: Version,
    archive: &Archive,
    staging: &Path,
) -> anyhow::Result<()> {
    let published = fetch::text(client, &archive.checksum_url).await?;
    let expected = release::published_digest(&published, &archive.name)?;
    let archive_path = staging.join(&archive.name);
    let actual = fetch::file(client, &archive.url, &archive_path).await?;
    ensure!(
        actual == expected,
        "checksum mismatch for {}: expected {expected}, got {actual}",
        archive.name
    );
    let unpacked = install::unpack(&archive_path, staging).await?;
    install::check_runs_as(&unpacked, version).await?;
    installation.replace_with(&unpacked)
}
