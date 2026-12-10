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
