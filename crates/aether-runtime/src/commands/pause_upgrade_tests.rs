//! A database an older daemon wrote: its subtree pauses and resumes passed
//! finished agents by, and the first start of this one brings their stamps up
//! to date from the event log before any wake reads them.

use super::pause_scenarios::{Tree, row, tree, wake_like_sibling};
use super::scenarios::{completed, create, end, failed, runtime};
use crate::Runtime;
use crate::commands::pause_upgrade::{FINISHED_STAMPS_META, UPGRADED};
use aether_core::event::{Actor, EventDraft, EventKind};
use aether_core::id::AgentId;
use aether_core::time::now;
use aether_store::{Commit, Mutation};

/// What an older daemon's subtree pause or resume wrote: it moved the root and
/// the live agents below it, passed finished ones by, and dated each move.
fn legacy_subtree(runtime: &Runtime, root: AgentId, pause: bool) {
    let agents = runtime.store.subtree_agents(root).unwrap();
    let root_row = agents.iter().find(|a| a.id == root).expect("root read");
    assert!(
        !pause || !root_row.status.is_terminal(),
        "a pause needs a live root"
    );
    let mut commit = Commit::new();
    let moved = agents
        .into_iter()
        .filter(|a| a.id == root || !a.status.is_terminal());
    for mut agent in moved {
        let via = (agent.id != root).then_some(root);
        let kind = if pause {
            if agent.paused && agent.paused_via == Some(root) {
                continue;
            }
            (agent.paused, agent.paused_via) = (true, Some(root));
            EventKind::AgentPaused { via }
        } else {
            if !agent.paused {
                continue;
            }
            (agent.paused, agent.paused_via) = (false, None);
            let reason = "unpaused by operator".into();
            EventKind::AgentResumed { reason, via }
        };
        agent.updated_at = now();
        let event = EventDraft::new(Actor::user(), kind).agent(agent.id);
        commit.push_event(event.run(agent.run));
        commit.push_mutation(Mutation::UpsertAgent(agent));
    }
    runtime.apply(commit).unwrap();
}

/// Marks the upgrade as not yet run, as on a database an older daemon wrote.
fn pending(runtime: &Runtime) {
    let key = FINISHED_STAMPS_META.into();
    let value = String::new();
    runtime
        .apply(Commit::new().mutate(Mutation::SetMeta { key, value }))
        .unwrap();
}

fn stamp(runtime: &Runtime, id: AgentId) -> (bool, Option<AgentId>) {
    let agent = row(runtime, id);
    (agent.paused, agent.paused_via)
}

/// An older pause of the parent passed its completed child by; after the
/// upgrade the reopened child is held with its live sibling.
#[tokio::test]
async fn an_older_pause_holds_a_child_that_had_already_finished() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    legacy_subtree(&runtime, tree.parent, true);
    end(&runtime, tree.parent, failed(), 0);
    assert_eq!(stamp(&runtime, tree.child), (false, None), "passed by");
    pending(&runtime);

    let restamped = runtime.upgrade_finished_stamps().unwrap();

    assert_eq!(
        restamped,
        vec![tree.child],
        "only the passed-by child moves"
    );
    let woken = wake_like_sibling(&runtime, &tree);
    assert_eq!((woken.paused, woken.paused_via), (true, Some(tree.parent)));
}

/// An older resume from above freed the live sibling but passed by the child
/// that had ended paused; after the upgrade the reopened child runs free too.
#[tokio::test]
async fn an_older_resume_from_above_frees_a_child_that_ended_paused() {
    let (runtime, _dir) = runtime().await;
    let root = create(&runtime, None).id;
    let parent = create(&runtime, Some(root)).id;
    let child = create(&runtime, Some(parent)).id;
    let sibling = create(&runtime, Some(parent)).id;
    legacy_subtree(&runtime, parent, true);
    end(&runtime, child, completed(), 0);
    end(&runtime, parent, failed(), 0);
    legacy_subtree(&runtime, root, false);
    assert_eq!(stamp(&runtime, child), (true, Some(parent)), "stale");
    pending(&runtime);

    runtime.upgrade_finished_stamps().unwrap();

    let tree = Tree {
        root,
        parent,
        child,
        sibling,
    };
    let woken = wake_like_sibling(&runtime, &tree);
    assert_eq!((woken.paused, woken.paused_via), (false, None));
}

/// A pause that reached no live agent left only its root's event; the root's
/// own stamp tells it from a plain pause, which holds nothing below.
#[tokio::test]
async fn an_older_pause_that_reached_no_live_agent_still_holds() {
    let (runtime, _dir) = runtime().await;
    let root = create(&runtime, None).id;
    let held = create(&runtime, Some(root)).id;
    let plain = create(&runtime, Some(root)).id;
    let (held_child, plain_child) = (
        create(&runtime, Some(held)).id,
        create(&runtime, Some(plain)).id,
    );
    end(&runtime, held_child, completed(), 1);
    end(&runtime, plain_child, completed(), 1);
    legacy_subtree(&runtime, held, true);
    runtime.pause_agent(plain, false, Actor::user()).unwrap();
    pending(&runtime);

    runtime.upgrade_finished_stamps().unwrap();

    assert_eq!(stamp(&runtime, held_child), (true, Some(held)));
    assert_eq!(stamp(&runtime, plain_child), (false, None));
}

/// With no command after its end, the stamp a finished agent ended with
/// stands, and the upgrade runs at the first start only.
#[tokio::test]
async fn the_upgrade_runs_once_at_start_and_keeps_untouched_stamps() {
    let (runtime, _dir) = runtime().await;
    let meta = runtime.store.meta(FINISHED_STAMPS_META).unwrap();
    assert_eq!(
        meta.as_deref(),
        Some(UPGRADED),
        "run when the daemon opened"
    );
    let tree = tree(&runtime);
    legacy_subtree(&runtime, tree.parent, true);
    end(&runtime, tree.sibling, completed(), 0);
    let ended = row(&runtime, tree.sibling);
    pending(&runtime);

    crate::recovery::recover(&runtime).expect("startup recovery");

    assert_eq!(
        row(&runtime, tree.sibling),
        ended,
        "no command passed it by"
    );
    assert_eq!(stamp(&runtime, tree.child), (true, Some(tree.parent)));
    let meta = runtime.store.meta(FINISHED_STAMPS_META).unwrap();
    assert_eq!(meta.as_deref(), Some(UPGRADED));
    legacy_subtree(&runtime, tree.root, false);
    assert!(
        runtime.upgrade_finished_stamps().unwrap().is_empty(),
        "once"
    );
    assert_eq!(stamp(&runtime, tree.child), (true, Some(tree.parent)));
}

/// An older subtree resume of a parent that had ended moved only that parent,
/// yet a plain resume of it was refused: it covered the child below too.
#[tokio::test]
async fn an_older_resume_of_an_ended_root_frees_what_it_passed_by() {
    let (runtime, _dir) = runtime().await;
    let root = create(&runtime, None).id;
    let parent = create(&runtime, Some(root)).id;
    let child = create(&runtime, Some(parent)).id;
    legacy_subtree(&runtime, parent, true);
    end(&runtime, child, completed(), 0);
    end(&runtime, parent, failed(), 0);
    assert!(runtime.resume_agent(parent, false, Actor::user()).is_err());
    legacy_subtree(&runtime, parent, false);
    assert_eq!(stamp(&runtime, child), (true, Some(parent)), "passed by");
    pending(&runtime);

    crate::recovery::recover(&runtime).unwrap();

    let woken = runtime.wake_agent(child, Actor::user()).unwrap();
    assert_eq!((woken.paused, woken.paused_via), (false, None));
}

/// A pause of a live parent with nothing live below may have been a subtree
/// one; a later plain resume of the parent leaves the finished child held.
#[tokio::test]
async fn a_pause_that_may_have_held_below_stays_held_after_a_plain_resume() {
    let (runtime, _dir) = runtime().await;
    let root = create(&runtime, None).id;
    let parent = create(&runtime, Some(root)).id;
    let child = create(&runtime, Some(parent)).id;
    end(&runtime, child, completed(), 0);
    legacy_subtree(&runtime, parent, true);
    runtime.resume_agent(parent, false, Actor::user()).unwrap();
    pending(&runtime);

    crate::recovery::recover(&runtime).unwrap();

    let woken = runtime.wake_agent(child, Actor::user()).unwrap();
    assert_eq!((woken.paused, woken.paused_via), (true, Some(parent)));
}

/// A subtree pause would have moved the live child, and it did not: the
/// parent's pause was plain and holds nothing that had finished below.
#[tokio::test]
async fn a_plain_pause_beside_a_live_child_holds_nothing_finished() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    runtime
        .pause_agent(tree.parent, false, Actor::user())
        .unwrap();
    runtime
        .resume_agent(tree.parent, false, Actor::user())
        .unwrap();
    pending(&runtime);

    crate::recovery::recover(&runtime).unwrap();

    assert_eq!(stamp(&runtime, tree.child), (false, None));
    assert_eq!(stamp(&runtime, tree.sibling), (false, None));
}

/// A plain pause, then a subtree resume from above that passed the ended
/// agent by: both stamp fields are cleared, not only the root it names.
#[tokio::test]
async fn a_covering_resume_clears_a_plain_pause_on_a_finished_agent() {
    let (runtime, _dir) = runtime().await;
    let root = create(&runtime, None).id;
    let ended = create(&runtime, Some(root)).id;
    let live = create(&runtime, Some(root)).id;
    runtime.pause_agent(ended, false, Actor::user()).unwrap();
    runtime.pause_agent(live, false, Actor::user()).unwrap();
    end(&runtime, ended, failed(), 0);
    legacy_subtree(&runtime, root, false);
    assert_eq!(stamp(&runtime, ended), (true, None), "passed by");
    pending(&runtime);

    crate::recovery::recover(&runtime).unwrap();

    assert_eq!(stamp(&runtime, ended), (false, None));
    assert_eq!(stamp(&runtime, live), (false, None));
}

/// Archiving dates a row without moving its place in the history, so a pause
/// after the child ended and before it was archived still holds it.
#[tokio::test]
async fn archiving_after_a_pause_keeps_the_pause() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    let mut child = row(&runtime, tree.child);
    child.status_since = None;
    super::scenarios::upsert(&runtime, child);
    legacy_subtree(&runtime, tree.parent, true);
    let target = aether_core::agent::ArchiveTarget::Agent(tree.child);
    runtime.archive_agents(target, true, Actor::user()).unwrap();
    pending(&runtime);

    crate::recovery::recover(&runtime).unwrap();

    assert_eq!(stamp(&runtime, tree.sibling), (true, Some(tree.parent)));
    let woken = runtime.wake_agent(tree.child, Actor::user()).unwrap();
    assert_eq!((woken.paused, woken.paused_via), (true, Some(tree.parent)));
}

/// The upgrade reads each family's runs alone, so a run whose history
/// expired does not stop startup.
#[tokio::test]
async fn an_expired_run_elsewhere_does_not_stop_the_upgrade() {
    let (runtime, _dir) = runtime().await;
    let gone = create(&runtime, None);
    legacy_subtree(&runtime, gone.id, true);
    end(&runtime, gone.id, completed(), 0);
    let later = now() + chrono::Duration::days(40);
    let expiry = runtime.expire_run_history(gone.run, later).unwrap();
    assert!(matches!(expiry, aether_store::RunExpiry::Expired { .. }));
    let tree = tree(&runtime);
    legacy_subtree(&runtime, tree.parent, true);
    pending(&runtime);

    crate::recovery::recover(&runtime).expect("startup recovery");

    assert_eq!(stamp(&runtime, tree.child), (true, Some(tree.parent)));
}

/// Until the upgrade has run, a wake is refused and changes nothing.
#[tokio::test]
async fn a_wake_waits_for_the_upgrade() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    legacy_subtree(&runtime, tree.parent, true);
    pending(&runtime);
    let before = row(&runtime, tree.child);

    let refused = runtime.wake_agent(tree.child, Actor::user()).unwrap_err();

    assert!(refused.to_string().contains("pause stamps"), "{refused}");
    assert_eq!(row(&runtime, tree.child), before);
    runtime.upgrade_finished_stamps().unwrap();
    let woken = runtime.wake_agent(tree.child, Actor::user()).unwrap();
    assert_eq!((woken.paused, woken.paused_via), (true, Some(tree.parent)));
}

/// A daemon over a database file, so a test can break a row beneath it.
async fn on_disk() -> (
    std::sync::Arc<Runtime>,
    std::path::PathBuf,
    tempfile::TempDir,
) {
    let (base, dir) = runtime().await;
    let path = dir.path().join("upgrade.db");
    let store = std::sync::Arc::new(aether_store::SqliteStore::open(&path).unwrap());
    let (config, models, tools) = (base.config.clone(), base.models.clone(), base.tools.clone());
    let started =
        Runtime::start_with_engines(config, store, models, tools, None, Default::default());
    let runtime = started.await.unwrap();
    runtime.shutdown().await;
    (runtime, path, dir)
}

/// A finished agent whose row, or an ancestor's, is in quarantine waits: it
/// is not woken, and once repaired the next start brings it up to date.
#[tokio::test]
async fn an_unreadable_row_waits_for_repair_and_the_next_start() {
    for broken_parent in [false, true] {
        let (runtime, path, _dir) = on_disk().await;
        let tree = tree(&runtime);
        legacy_subtree(&runtime, tree.parent, true);
        let broken = if broken_parent {
            tree.parent
        } else {
            tree.child
        };
        let original = row(&runtime, broken);
        pending(&runtime);
        let conn = rusqlite::Connection::open(&path).unwrap();
        aether_store::register_sql_functions(&conn).unwrap();
        let sql = "UPDATE agents SET body='{' WHERE id=?1";
        conn.execute(sql, [broken.to_string()]).unwrap();

        runtime.upgrade_finished_stamps().unwrap();

        let meta = runtime.store.meta(FINISHED_STAMPS_META).unwrap().unwrap();
        let waiting: Vec<&str> = meta.strip_prefix("pending:").unwrap().split(',').collect();
        let mut expected = vec![tree.child.to_string(), broken.to_string()];
        expected.dedup();
        assert_eq!(waiting.len(), expected.len(), "{meta}");
        assert!(
            expected.iter().all(|id| waiting.contains(&id.as_str())),
            "{meta}"
        );
        super::scenarios::upsert(&runtime, original);
        let refused = runtime.wake_agent(tree.child, Actor::user()).unwrap_err();
        assert!(refused.to_string().contains("quarantine"), "{refused}");
        crate::recovery::recover(&runtime).unwrap();
        let meta = runtime.store.meta(FINISHED_STAMPS_META).unwrap();
        assert_eq!(meta.as_deref(), Some(UPGRADED));
        let woken = runtime.wake_agent(tree.child, Actor::user()).unwrap();
        assert_eq!((woken.paused, woken.paused_via), (true, Some(tree.parent)));
    }
}
