//! Agents an older daemon ended or passed by: a wake reads the pause over one
//! from the current rows of its tree, failing safe, never from the history.

use super::pause_scenarios::{row, tree, wake_like_sibling};
use super::scenarios::{completed, create, end, failed, runtime, upsert};
use crate::Runtime;
use crate::commands::wake_pause::kept_key;
use aether_core::event::{Actor, EventDraft, EventKind};
use aether_core::id::AgentId;
use aether_core::time::now;
use aether_store::{Commit, EventFilter, Mutation, Store, WRITER_EPOCH_META};
use std::path::Path;
use std::sync::Arc;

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

/// An older release wrote since: the open after it starts a new writer epoch,
/// as here, so no stamp kept before is trusted.
fn upgraded_now(runtime: &Runtime) {
    let key = WRITER_EPOCH_META.into();
    let value = ulid::Ulid::generate().to_string();
    let epoch = Commit::new().mutate(Mutation::SetMeta { key, value });
    runtime.apply(epoch).expect("a new writer epoch");
}

fn stamp(runtime: &Runtime, id: AgentId) -> (bool, Option<AgentId>) {
    let agent = row(runtime, id);
    (agent.paused, agent.paused_via)
}

fn wake(runtime: &Runtime, id: AgentId) -> (bool, Option<AgentId>) {
    let woken = runtime.wake_agent(id, Actor::user()).expect("reopened");
    (woken.paused, woken.paused_via)
}

/// An older pause of the parent passed its completed child by; the parent's
/// own record, kept after it ended, holds the reopened child with its sibling.
#[tokio::test]
async fn an_older_pause_holds_a_child_that_had_already_finished() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    legacy_subtree(&runtime, tree.parent, true);
    end(&runtime, tree.parent, failed(), 0);
    upgraded_now(&runtime);
    assert_eq!(stamp(&runtime, tree.child), (false, None), "passed by");

    let woken = wake_like_sibling(&runtime, &tree);

    assert_eq!((woken.paused, woken.paused_via), (true, Some(tree.parent)));
}

/// The accepted limit: an older resume from above passed by both the ended
/// parent and its child, so the parent's record still holds the child. The
/// wake says so, and one subtree resume of the parent lifts it.
#[tokio::test]
async fn an_older_resume_from_above_leaves_the_ended_parents_hold_visible() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    legacy_subtree(&runtime, tree.parent, true);
    end(&runtime, tree.parent, failed(), 0);
    legacy_subtree(&runtime, tree.root, false);
    upgraded_now(&runtime);
    assert_eq!(stamp(&runtime, tree.sibling), (false, None));

    assert_eq!(wake(&runtime, tree.child), (true, Some(tree.parent)));

    let events = runtime
        .store
        .events(0, 1000, &EventFilter::for_agent(tree.child))
        .unwrap();
    let reason = events.iter().rev().find_map(|event| match &event.kind {
        EventKind::AgentResumed { reason, .. } => Some(reason.clone()),
        _ => None,
    });
    let reason = reason.expect("the wake is recorded");
    let parent = tree.parent;
    assert!(
        reason.contains(&format!("held by the pause on agent {parent}"))
            && reason.contains(&format!("`aether resume {parent} --subtree`")),
        "{reason}"
    );
    let lifted = runtime.resume_agent(parent, true, Actor::user()).unwrap();
    assert!(lifted.iter().any(|a| a.id == tree.child), "{lifted:?}");
    assert_eq!(stamp(&runtime, tree.child), (false, None));
}

/// A live ancestor's subtree pause holds what an older pause passed by; a
/// plain pause of another holds nothing below it.
#[tokio::test]
async fn a_live_ancestors_subtree_pause_holds_and_a_plain_one_does_not() {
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
    upgraded_now(&runtime);

    assert_eq!(wake(&runtime, held_child), (true, Some(held)));
    assert_eq!(wake(&runtime, plain_child), (false, None));
}

/// An older resume of the ended parent, or a plain one before it ended, may leave
/// the child's stamp stale: the wake fails safe, naming the parent to resume.
#[tokio::test]
async fn an_older_resume_of_an_ended_root_leaves_what_it_passed_by_held_until_resumed() {
    let (runtime, _dir) = runtime().await;
    let root = create(&runtime, None).id;
    let parent = create(&runtime, Some(root)).id;
    let child = create(&runtime, Some(parent)).id;
    legacy_subtree(&runtime, parent, true);
    end(&runtime, child, completed(), 0);
    end(&runtime, parent, failed(), 0);
    assert!(runtime.resume_agent(parent, false, Actor::user()).is_err());
    legacy_subtree(&runtime, parent, false);
    upgraded_now(&runtime);
    assert_eq!(stamp(&runtime, child), (true, Some(parent)), "stale");

    assert_eq!(wake(&runtime, child), (true, Some(parent)));

    let lifted = runtime.resume_agent(parent, true, Actor::user()).unwrap();
    assert!(lifted.iter().any(|a| a.id == child), "{lifted:?}");
    assert_eq!(stamp(&runtime, child), (false, None));
}

/// An older agent's own subtree stamp holds it, its own pause or an ancestor's,
/// even one lifted since; a plain pause lapses with the end.
#[tokio::test]
async fn an_older_agents_own_subtree_stamp_holds_it_and_a_plain_one_lapses() {
    for named in [None, Some("self"), Some("parent")] {
        let (runtime, _dir) = runtime().await;
        let tree = tree(&runtime);
        let via = match named {
            None => None,
            Some("self") => Some(tree.child),
            Some(_) => Some(tree.parent),
        };
        let mut child = row(&runtime, tree.child);
        (child.paused, child.paused_via) = (true, via);
        upsert(&runtime, child);
        upgraded_now(&runtime);

        assert_eq!(
            wake(&runtime, tree.child),
            (via.is_some(), via),
            "{named:?}"
        );
    }
}

/// The ancestor an older stamp names still holds the agent while it is
/// paused, even by a plain pause taken after its subtree record was lifted.
#[tokio::test]
async fn an_older_stamp_holds_while_the_ancestor_it_names_is_paused() {
    let (runtime, _dir) = runtime().await;
    let root = create(&runtime, None).id;
    let parent = create(&runtime, Some(root)).id;
    let child = create(&runtime, Some(parent)).id;
    legacy_subtree(&runtime, parent, true);
    end(&runtime, child, completed(), 0);
    runtime.resume_agent(parent, false, Actor::user()).unwrap();
    runtime.pause_agent(parent, false, Actor::user()).unwrap();
    upgraded_now(&runtime);
    assert_eq!(stamp(&runtime, parent), (true, None), "plain");

    assert_eq!(wake(&runtime, child), (true, Some(parent)));
}

/// Probe 5 of the last review: a plain pause, then an older subtree resume
/// from above that passed the ended agent by. The stored row is left as it
/// was, and the wake runs it unpaused.
#[tokio::test]
async fn a_covering_resume_frees_a_plain_pause_on_an_older_finished_agent() {
    let (runtime, _dir) = runtime().await;
    let root = create(&runtime, None).id;
    let ended = create(&runtime, Some(root)).id;
    let live = create(&runtime, Some(root)).id;
    runtime.pause_agent(ended, false, Actor::user()).unwrap();
    runtime.pause_agent(live, false, Actor::user()).unwrap();
    end(&runtime, ended, failed(), 0);
    legacy_subtree(&runtime, root, false);
    upgraded_now(&runtime);
    assert_eq!(stamp(&runtime, ended), (true, None), "passed by");

    assert_eq!(wake(&runtime, ended), (false, None));
    assert_eq!(stamp(&runtime, live), (false, None));
}

/// Probe 4 of the last review: an archive after the pause, on a row with no
/// recorded end, changes nothing a wake reads.
#[tokio::test]
async fn archiving_after_an_older_pause_keeps_the_pause() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    let mut child = row(&runtime, tree.child);
    child.status_since = None;
    upsert(&runtime, child);
    legacy_subtree(&runtime, tree.parent, true);
    upgraded_now(&runtime);
    let target = aether_core::agent::ArchiveTarget::Agent(tree.child);
    runtime.archive_agents(target, true, Actor::user()).unwrap();

    let woken = wake_like_sibling(&runtime, &tree);

    assert_eq!((woken.paused, woken.paused_via), (true, Some(tree.parent)));
}

/// F3 past a plain resume of the pause root: the child stays held with its
/// sibling, by the kept stamp or, once an older release wrote, by its own.
#[tokio::test]
async fn a_kept_or_older_stamp_holds_the_child_like_its_sibling_past_a_plain_resume() {
    for older in [false, true] {
        let (runtime, _dir) = runtime().await;
        let tree = tree(&runtime);
        runtime
            .pause_agent(tree.parent, true, Actor::user())
            .unwrap();
        runtime
            .resume_agent(tree.parent, false, Actor::user())
            .unwrap();
        assert_eq!(stamp(&runtime, tree.child), (true, Some(tree.parent)));
        if older {
            upgraded_now(&runtime);
        }

        let woken = wake_like_sibling(&runtime, &tree);

        let held = (woken.paused, woken.paused_via);
        assert_eq!(held, (true, Some(tree.parent)), "older: {older}");
    }
}

/// Starts a daemon like `runtime` over `store`, and stops its scheduler.
async fn start_on(runtime: &Runtime, store: Arc<dyn Store>) -> Arc<Runtime> {
    let (config, models, tools) = (
        runtime.config.clone(),
        runtime.models.clone(),
        runtime.tools.clone(),
    );
    let started =
        Runtime::start_with_engines(config, store, models, tools, None, Default::default());
    let restarted = started.await.expect("restart");
    restarted.shutdown().await;
    restarted
}

/// Restarts a daemon over `runtime`'s store, as a new process would.
async fn restart(runtime: &Runtime) -> Arc<Runtime> {
    start_on(runtime, runtime.store.clone()).await
}

fn recovery_failed(runtime: &Runtime) -> bool {
    runtime
        .recovery_failed
        .load(std::sync::atomic::Ordering::Relaxed)
}

/// Probes 2 and 3 of the last review: an unrelated run whose history
/// expired no longer stops startup, and the wake after it reads the pause
/// from current state with nothing left pending.
#[tokio::test]
async fn a_restart_with_an_expired_run_elsewhere_recovers_and_wakes() {
    let (runtime, _dir) = runtime().await;
    let gone = create(&runtime, None);
    legacy_subtree(&runtime, gone.id, true);
    end(&runtime, gone.id, completed(), 0);
    let later = now() + chrono::Duration::days(40);
    let expiry = runtime.expire_run_history(gone.run, later).unwrap();
    assert!(
        matches!(expiry, aether_store::RunExpiry::Expired { .. }),
        "{expiry:?}"
    );
    let tree = tree(&runtime);
    legacy_subtree(&runtime, tree.parent, true);
    // Nothing the restarted scheduler could run before it is stopped.
    runtime
        .pause_agent(tree.root, false, Actor::user())
        .unwrap();
    upgraded_now(&runtime);
    let marked = |id| runtime.store.meta(&kept_key(id)).unwrap();
    assert!(
        marked(gone.id).is_none(),
        "expiry deletes the mark with the agent"
    );
    assert!(marked(tree.child).is_some());

    let restarted = restart(&runtime).await;

    assert!(!recovery_failed(&restarted), "startup recovery succeeded");
    let woken = restarted.wake_agent(tree.child, Actor::user()).unwrap();
    assert_eq!((woken.paused, woken.paused_via), (true, Some(tree.parent)));
}

/// F2a: this daemon's subtree pause stamps an agent an older daemon ended, so
/// past a plain resume of the pause root it stays held with its live sibling.
#[tokio::test]
async fn a_newer_subtree_pause_holds_an_older_agent_past_a_plain_resume() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    upgraded_now(&runtime);
    runtime
        .pause_agent(tree.parent, true, Actor::user())
        .unwrap();
    runtime
        .resume_agent(tree.parent, false, Actor::user())
        .unwrap();
    assert_eq!(stamp(&runtime, tree.child), (true, Some(tree.parent)));

    let woken = wake_like_sibling(&runtime, &tree);

    assert_eq!((woken.paused, woken.paused_via), (true, Some(tree.parent)));
}

/// F2a under an older pause that passed the ended child by: past a plain resume
/// of the parent, the live sibling's stamp alone holds the child too.
#[tokio::test]
async fn an_older_subtree_pause_holds_an_older_agent_past_a_plain_resume() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    legacy_subtree(&runtime, tree.parent, true);
    upgraded_now(&runtime);
    runtime
        .resume_agent(tree.parent, false, Actor::user())
        .unwrap();
    assert_eq!(stamp(&runtime, tree.child), (false, None), "passed by");
    assert_eq!(stamp(&runtime, tree.parent), (false, None));

    let woken = wake_like_sibling(&runtime, &tree);

    assert_eq!((woken.paused, woken.paused_via), (true, Some(tree.parent)));
}

/// F2b: an inner subtree resume frees an older agent the outer pause
/// stamped, as it frees its live sibling.
#[tokio::test]
async fn a_newer_inner_resume_frees_an_older_agent() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    upgraded_now(&runtime);
    runtime.pause_agent(tree.root, true, Actor::user()).unwrap();
    runtime
        .resume_agent(tree.parent, true, Actor::user())
        .unwrap();
    assert_eq!(stamp(&runtime, tree.root), (true, Some(tree.root)));

    let woken = wake_like_sibling(&runtime, &tree);

    assert_eq!((woken.paused, woken.paused_via), (false, None));
}

/// The end each of `ids` records, which the resume window and retention read.
fn ends(runtime: &Runtime, ids: &[AgentId]) -> Vec<Option<aether_core::time::Timestamp>> {
    ids.iter()
        .map(|id| row(runtime, *id).status_since)
        .collect()
}

/// F1, confirming: a newer subtree resume finding older agents' stamps already
/// clear, its ended root's included, records them free and keeps their ends.
#[tokio::test]
async fn a_newer_resume_frees_an_older_agent_whose_stamp_was_already_clear() {
    let (runtime, _dir) = runtime().await;
    let root = create(&runtime, None).id;
    let parent = create(&runtime, Some(root)).id;
    let child = create(&runtime, Some(parent)).id;
    end(&runtime, child, completed(), 2);
    end(&runtime, parent, failed(), 1);
    legacy_subtree(&runtime, root, true);
    upgraded_now(&runtime);
    assert_eq!(stamp(&runtime, child), (false, None), "passed by");
    let ended = ends(&runtime, &[parent, child]);

    let resumed = runtime.resume_agent(parent, true, Actor::user()).unwrap();

    assert!(resumed.is_empty(), "no live agent moved: {resumed:?}");
    assert_eq!(ends(&runtime, &[parent, child]), ended);
    let again = runtime.resume_agent(parent, true, Actor::user());
    assert!(again.is_err(), "nothing left to record");
    assert_eq!(wake(&runtime, child), (false, None));
    assert_eq!(wake(&runtime, parent), (false, None), "its root runs too");
}

/// F1, clearing: a newer subtree resume rooted at an older ended agent clears its
/// and its finished child's stamps, keeps their ends and replies with it alone.
#[tokio::test]
async fn a_newer_resume_of_an_older_ended_root_frees_it() {
    let (runtime, _dir) = runtime().await;
    let outer = create(&runtime, None).id;
    let inner = create(&runtime, Some(outer)).id;
    let leaf = create(&runtime, Some(inner)).id;
    legacy_subtree(&runtime, outer, true);
    end(&runtime, leaf, completed(), 2);
    end(&runtime, inner, failed(), 1);
    upgraded_now(&runtime);
    assert_eq!(stamp(&runtime, inner), (true, Some(outer)));
    let ended = ends(&runtime, &[inner, leaf]);

    let resumed = runtime.resume_agent(inner, true, Actor::user()).unwrap();

    let ids: Vec<AgentId> = resumed.iter().map(|agent| agent.id).collect();
    assert_eq!(ids, [inner], "the ended root is unpaused");
    assert_eq!(ends(&runtime, &[inner, leaf]), ended);
    assert_eq!(stamp(&runtime, leaf), (false, None));
    assert_eq!(wake(&runtime, inner), (false, None));
    assert_eq!(wake(&runtime, leaf), (false, None));
}

/// A newer subtree resume of an older ended root whose stamp is already clear,
/// with nothing beneath it, records that and is not refused.
#[tokio::test]
async fn a_newer_resume_confirms_an_older_ended_roots_clear_stamp() {
    let (runtime, _dir) = runtime().await;
    let outer = create(&runtime, None).id;
    let inner = create(&runtime, Some(outer)).id;
    end(&runtime, inner, completed(), 0);
    legacy_subtree(&runtime, outer, true);
    upgraded_now(&runtime);
    assert_eq!(stamp(&runtime, inner), (false, None), "passed by");

    let resumed = runtime.resume_agent(inner, true, Actor::user()).unwrap();

    assert!(resumed.is_empty(), "nothing live moved: {resumed:?}");
    let again = runtime.resume_agent(inner, true, Actor::user());
    assert!(again.is_err(), "nothing left to record");
    assert_eq!(wake(&runtime, inner), (false, None));
}

/// An agent ending through the shared end path marks its stamp kept, so after
/// a plain resume of its pause root it stays held like a live sibling.
#[tokio::test]
async fn an_end_here_keeps_the_stamp_it_ends_with() {
    let (runtime, _dir) = runtime().await;
    let parent = create(&runtime, None).id;
    let child = create(&runtime, Some(parent)).id;
    runtime.pause_agent(parent, true, Actor::user()).unwrap();
    let hold = runtime.hold();
    let mut commit = Commit::new();
    let ending = row(&runtime, child);
    let reap = runtime
        .terminate_agent(&hold, &mut commit, ending, failed(), Actor::System)
        .unwrap();
    runtime.apply_held(hold, commit).unwrap();
    runtime.reap_ended_agent(reap);
    runtime.resume_agent(parent, false, Actor::user()).unwrap();

    assert_eq!(wake(&runtime, child), (true, Some(parent)));
}

/// An older release only advances `last_seq`, as its own start does.
fn older_release_wrote(path: &Path) {
    let conn = rusqlite::Connection::open(path).unwrap();
    let sql = "UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'last_seq'";
    assert_eq!(conn.execute(sql, []).unwrap(), 1);
}

/// F3: an older release's subtree pause passed by a child this daemon kept; the
/// open after it starts a new writer epoch, so the wake reads the parent's pause.
#[tokio::test]
async fn an_older_release_writing_after_an_end_here_is_read_from_current_state() {
    let (runtime, path, _dir) = on_disk().await;
    let parent = create(&runtime, None).id;
    let child = create(&runtime, Some(parent)).id;
    end(&runtime, child, completed(), 0);
    let kept = runtime.store.meta(WRITER_EPOCH_META).unwrap();
    assert_eq!(runtime.store.meta(&kept_key(child)).unwrap(), kept);
    // Its pause rows, then its start, which records nothing.
    legacy_subtree(&runtime, parent, true);
    older_release_wrote(&path);
    assert_eq!(stamp(&runtime, child), (false, None), "passed by");

    let store = Arc::new(aether_store::SqliteStore::open(&path).unwrap());
    let reopened = start_on(&runtime, store).await;

    let epoch = reopened.store.meta(WRITER_EPOCH_META).unwrap();
    assert!(epoch.is_some() && epoch != kept, "a new epoch: {epoch:?}");
    assert_eq!(stamp(&reopened, parent), (true, Some(parent)));
    assert_eq!(wake(&reopened, child), (true, Some(parent)));
}

/// F3 past a plain resume of the completed parent: after an older release wrote,
/// a restart trusts no mark, and the child's own stamp holds it with its sibling.
#[tokio::test]
async fn a_restart_after_an_older_release_holds_the_child_past_a_plain_resume() {
    let (runtime, path, _dir) = on_disk().await;
    let tree = tree(&runtime);
    runtime
        .pause_agent(tree.parent, true, Actor::user())
        .unwrap();
    runtime
        .resume_agent(tree.parent, false, Actor::user())
        .unwrap();
    end(&runtime, tree.parent, completed(), 0);
    // Nothing the restarted scheduler could run before it is stopped.
    runtime
        .pause_agent(tree.root, false, Actor::user())
        .unwrap();
    older_release_wrote(&path);

    let store = Arc::new(aether_store::SqliteStore::open(&path).unwrap());
    let reopened = start_on(&runtime, store).await;

    assert_eq!(stamp(&reopened, tree.parent), (false, None));
    let woken = wake_like_sibling(&reopened, &tree);
    assert_eq!((woken.paused, woken.paused_via), (true, Some(tree.parent)));
}

/// An ended sibling's stamp from an older pause holds an older agent beside it
/// once completed; a cancelled one is never woken, so its stamp holds nothing.
#[tokio::test]
async fn an_ended_siblings_stamp_holds_an_older_agent_unless_cancelled() {
    for cancelled in [false, true] {
        let (runtime, _dir) = runtime().await;
        let tree = tree(&runtime);
        legacy_subtree(&runtime, tree.parent, true);
        if cancelled {
            let mut sibling = row(&runtime, tree.sibling);
            sibling.status = aether_core::agent::AgentStatus::Cancelled { reason: None };
            upsert(&runtime, sibling);
        } else {
            end(&runtime, tree.sibling, completed(), 0);
        }
        legacy_subtree(&runtime, tree.parent, false);
        upgraded_now(&runtime);
        assert_eq!(stamp(&runtime, tree.sibling), (true, Some(tree.parent)));

        let held = (!cancelled).then_some(tree.parent);
        assert_eq!(wake(&runtime, tree.child), (held.is_some(), held));
    }
}

/// A live child's stamp naming an older agent's own subtree pause does not
/// hold the agent: a plain resume lifted that pause from the agent alone.
#[tokio::test]
async fn a_childs_stamp_naming_an_older_agent_leaves_it_free() {
    let (runtime, _dir) = runtime().await;
    let top = create(&runtime, None).id;
    let agent = create(&runtime, Some(top)).id;
    let child = create(&runtime, Some(agent)).id;
    legacy_subtree(&runtime, agent, true);
    runtime.resume_agent(agent, false, Actor::user()).unwrap();
    end(&runtime, agent, completed(), 0);
    upgraded_now(&runtime);
    assert_eq!(stamp(&runtime, child), (true, Some(agent)));

    assert_eq!(wake(&runtime, agent), (false, None));
    assert_eq!(stamp(&runtime, child), (true, Some(agent)), "still held");
}

/// A live parent's subtree stamp names the hold over the roots at or above it:
/// the outer pause it carries outranks the child's stale stamp naming it.
#[tokio::test]
async fn a_live_parents_outer_pause_outranks_a_stale_inner_stamp() {
    for newer in [false, true] {
        let (runtime, _dir) = runtime().await;
        let root = create(&runtime, None).id;
        let parent = create(&runtime, Some(root)).id;
        let child = create(&runtime, Some(parent)).id;
        let sibling = create(&runtime, Some(parent)).id;
        if newer {
            end(&runtime, child, failed(), 0);
            runtime.pause_agent(parent, true, Actor::user()).unwrap();
        } else {
            legacy_subtree(&runtime, parent, true);
            end(&runtime, child, failed(), 0);
        }
        legacy_subtree(&runtime, root, true);
        upgraded_now(&runtime);
        assert_eq!(stamp(&runtime, child), (true, Some(parent)), "stale");
        assert_eq!(stamp(&runtime, sibling), (true, Some(root)));

        assert_eq!(wake(&runtime, child), (true, Some(root)), "newer {newer}");
    }
}

/// An archived bystander's stale stamp naming the live parent gives way to the
/// outer pause the parent and the child's sibling carry.
#[tokio::test]
async fn a_stale_bystander_stamp_gives_way_to_the_live_parents_outer_pause() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    let bystander = create(&runtime, Some(tree.parent)).id;
    legacy_subtree(&runtime, tree.parent, true);
    end(&runtime, bystander, failed(), 0);
    let target = aether_core::agent::ArchiveTarget::Agent(bystander);
    runtime.archive_agents(target, true, Actor::user()).unwrap();
    legacy_subtree(&runtime, tree.root, true);
    upgraded_now(&runtime);
    assert!(row(&runtime, bystander).archived);
    assert_eq!(
        stamp(&runtime, bystander),
        (true, Some(tree.parent)),
        "stale"
    );

    let woken = wake_like_sibling(&runtime, &tree);

    assert_eq!((woken.paused, woken.paused_via), (true, Some(tree.root)));
}

/// A daemon over a database file, so a test can break a row beneath it.
async fn on_disk() -> (Arc<Runtime>, std::path::PathBuf, tempfile::TempDir) {
    let (base, dir) = runtime().await;
    let path = dir.path().join("legacy.db");
    let store = Arc::new(aether_store::SqliteStore::open(&path).unwrap());
    (start_on(&base, store).await, path, dir)
}

/// Probe 6 of the last review: a row in quarantine at a start leaves
/// nothing pending, so once repaired it wakes under the pause that holds it.
#[tokio::test]
async fn a_row_repaired_after_a_start_wakes_under_the_pause_over_it() {
    let (runtime, path, _dir) = on_disk().await;
    let tree = tree(&runtime);
    legacy_subtree(&runtime, tree.parent, true);
    runtime
        .pause_agent(tree.root, false, Actor::user())
        .unwrap();
    let original = row(&runtime, tree.child);
    upgraded_now(&runtime);
    let conn = rusqlite::Connection::open(&path).unwrap();
    aether_store::register_sql_functions(&conn).unwrap();
    let sql = "UPDATE agents SET body='{' WHERE id=?1";
    conn.execute(sql, [tree.child.to_string()]).unwrap();

    let restarted = restart(&runtime).await;

    upsert(&restarted, original);
    let woken = wake_like_sibling(&restarted, &tree);
    assert_eq!((woken.paused, woken.paused_via), (true, Some(tree.parent)));
}

/// The tree read leaves out an unreadable row, here the sole witness of the
/// pause: with nothing else holding it, the agent wakes held under its parent.
#[tokio::test]
async fn an_unreadable_witness_holds_an_older_agent_under_its_parent() {
    let (runtime, path, _dir) = on_disk().await;
    let tree = tree(&runtime);
    legacy_subtree(&runtime, tree.parent, true);
    runtime
        .resume_agent(tree.parent, false, Actor::user())
        .unwrap();
    upgraded_now(&runtime);
    assert_eq!(stamp(&runtime, tree.sibling), (true, Some(tree.parent)));
    let conn = rusqlite::Connection::open(&path).unwrap();
    aether_store::register_sql_functions(&conn).unwrap();
    let sql = "UPDATE agents SET body = json_set(body, '$.created_at', 'bad') WHERE id = ?1";
    assert_eq!(conn.execute(sql, [tree.sibling.to_string()]).unwrap(), 1);

    assert_eq!(wake(&runtime, tree.child), (true, Some(tree.parent)));

    let quarantined = runtime.store.quarantines().unwrap();
    let sibling = tree.sibling.to_string();
    assert!(
        quarantined.iter().any(|record| record.id == sibling),
        "{quarantined:?}"
    );
}
