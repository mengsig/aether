//! A reopened agent under subtree pauses. Subtree pauses and resumes restamp
//! finished agents too, so a reopened worker is held exactly like its live
//! sibling, whichever ancestors ended in between.

use super::scenarios::{completed, create, end, failed, runtime, upsert};
use crate::Runtime;
use aether_core::agent::Agent;
use aether_core::event::{Actor, EventKind};
use aether_core::id::AgentId;
use aether_store::EventFilter;

/// root > parent > {child, sibling}: the child completed, the sibling is live.
struct Tree {
    root: AgentId,
    parent: AgentId,
    child: AgentId,
    sibling: AgentId,
}

fn tree(runtime: &Runtime) -> Tree {
    let root = create(runtime, None);
    let parent = create(runtime, Some(root.id));
    let child = create(runtime, Some(parent.id));
    let sibling = create(runtime, Some(parent.id));
    end(runtime, child.id, completed(), 1);
    Tree {
        root: root.id,
        parent: parent.id,
        child: child.id,
        sibling: sibling.id,
    }
}

fn row(runtime: &Runtime, id: AgentId) -> Agent {
    runtime.store.agent(id).unwrap().unwrap()
}

fn pause(runtime: &Runtime, root: AgentId) {
    runtime
        .pause_agent(root, true, Actor::user())
        .expect("subtree pause");
}

fn resume(runtime: &Runtime, root: AgentId) -> Vec<AgentId> {
    let resumed = runtime
        .resume_agent(root, true, Actor::user())
        .expect("subtree resume");
    resumed.iter().map(|agent| agent.id).collect()
}

/// Wakes the child and checks it is held exactly as its live sibling is.
fn wake_like_sibling(runtime: &Runtime, tree: &Tree) -> Agent {
    let woken = runtime
        .wake_agent(tree.child, Actor::user())
        .expect("reopened");
    let sibling = row(runtime, tree.sibling);
    assert_eq!(
        (woken.paused, woken.paused_via),
        (sibling.paused, sibling.paused_via),
        "held like its sibling"
    );
    woken
}

/// Round 1: the parent's subtree pause holds a child reopened after the
/// parent ended, and a subtree resume of the ended parent lifts both.
#[tokio::test]
async fn probe_pause_rooted_at_an_ended_parent() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    pause(&runtime, tree.parent);
    end(&runtime, tree.parent, failed(), 0);

    let woken = wake_like_sibling(&runtime, &tree);
    assert!(woken.paused);
    assert_eq!(woken.paused_via, Some(tree.parent));
    let lifted = resume(&runtime, tree.parent);
    assert!(
        lifted.contains(&tree.child) && lifted.contains(&tree.sibling),
        "{lifted:?}"
    );
    for id in [tree.child, tree.sibling] {
        let agent = row(&runtime, id);
        assert!(!agent.paused && agent.paused_via.is_none(), "{agent:?}");
    }
}

/// A pause rooted at an ended parent holds a reopened child even when no
/// live agent is left beneath it to carry the stamp.
#[tokio::test]
async fn a_pause_rooted_at_an_ended_parent_holds_with_no_live_agent_left() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    pause(&runtime, tree.parent);
    end(&runtime, tree.sibling, completed(), 0);
    end(&runtime, tree.parent, failed(), 0);

    let woken = runtime
        .wake_agent(tree.child, Actor::user())
        .expect("reopened");
    assert!(woken.paused);
    assert_eq!(woken.paused_via, Some(tree.parent));
    assert_eq!(resume(&runtime, tree.parent), vec![tree.parent, tree.child]);
}

/// A pause taken after the parent ended holds the reopened child via the
/// live root, like its sibling.
#[tokio::test]
async fn delta_pause_with_ended_parent() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    end(&runtime, tree.parent, completed(), 1);
    pause(&runtime, tree.root);
    let woken = wake_like_sibling(&runtime, &tree);
    assert_eq!(woken.paused_via, Some(tree.root));
}

/// Round 2: a whole-tree resume from above the ended parent lifts its pause
/// for the reopened child too, leaving no stamp behind.
#[tokio::test]
async fn review_probe_whole_tree_resume_lifts_an_ended_parents_pause() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    pause(&runtime, tree.parent);
    end(&runtime, tree.parent, failed(), 0);

    resume(&runtime, tree.root);
    let ended = row(&runtime, tree.parent);
    assert!(!ended.paused && ended.paused_via.is_none(), "{ended:?}");
    let woken = wake_like_sibling(&runtime, &tree);
    assert!(!woken.paused && woken.paused_via.is_none(), "{woken:?}");
}

/// Round 2: a newer whole-tree pause holds the reopened child and its
/// sibling via the same root, directly or after a whole-tree resume.
#[tokio::test]
async fn review_probe_newer_whole_tree_pause_holds_both_via_its_root() {
    for resume_first in [false, true] {
        let (runtime, _dir) = runtime().await;
        let tree = tree(&runtime);
        pause(&runtime, tree.parent);
        end(&runtime, tree.parent, failed(), 0);
        if resume_first {
            resume(&runtime, tree.root);
        }

        pause(&runtime, tree.root);
        assert_eq!(row(&runtime, tree.parent).paused_via, Some(tree.root));
        let woken = wake_like_sibling(&runtime, &tree);
        assert_eq!(woken.paused_via, Some(tree.root), "{resume_first}");
        let lifted = resume(&runtime, tree.root);
        assert!(lifted.contains(&tree.child), "{lifted:?}");
    }
}

/// Grandparent (root) and parent both paused, in either order: resuming the
/// parent's subtree frees it, the child included, and the root stays held.
#[tokio::test]
async fn nested_pauses_resuming_the_inner_one_frees_only_its_subtree() {
    for inner_first in [false, true] {
        let (runtime, _dir) = runtime().await;
        let tree = tree(&runtime);
        let (first, second) = if inner_first {
            (tree.parent, tree.root)
        } else {
            (tree.root, tree.parent)
        };
        pause(&runtime, first);
        pause(&runtime, second);
        end(&runtime, tree.parent, failed(), 0);

        resume(&runtime, tree.parent);
        let root = row(&runtime, tree.root);
        assert!(root.paused, "the outer pause still holds its root");
        let woken = wake_like_sibling(&runtime, &tree);
        assert!(!woken.paused, "{inner_first}: {woken:?}");
    }
}

/// Resuming the outer pause frees everything beneath it, whoever stamped it.
#[tokio::test]
async fn nested_pauses_resuming_the_outer_one_frees_both() {
    for inner_first in [false, true] {
        let (runtime, _dir) = runtime().await;
        let tree = tree(&runtime);
        let (first, second) = if inner_first {
            (tree.parent, tree.root)
        } else {
            (tree.root, tree.parent)
        };
        pause(&runtime, first);
        pause(&runtime, second);
        end(&runtime, tree.parent, failed(), 0);
        // Reopened while both hold: under the pause that stamped last.
        let woken = wake_like_sibling(&runtime, &tree);
        assert_eq!(woken.paused_via, Some(second));

        resume(&runtime, tree.root);
        for id in [tree.root, tree.parent, tree.child, tree.sibling] {
            let agent = row(&runtime, id);
            assert!(!agent.paused && agent.paused_via.is_none(), "{agent:?}");
        }
    }
}

/// With no pause in force a reopened child runs, whether no pause was ever
/// taken or one was taken and lifted while the child and parent were ended.
#[tokio::test]
async fn a_reopen_with_no_pause_active_runs_unpaused() {
    for paused_once in [false, true] {
        let (runtime, _dir) = runtime().await;
        let tree = tree(&runtime);
        end(&runtime, tree.parent, completed(), 0);
        if paused_once {
            pause(&runtime, tree.root);
            resume(&runtime, tree.root);
        }
        let woken = wake_like_sibling(&runtime, &tree);
        assert!(!woken.paused && woken.paused_via.is_none(), "{woken:?}");
    }
}

/// A subtree pause stamps finished agents without moving them: the reply
/// names live agents only, the end time stands, and the log records it. A
/// subtree resume that finds only such stamps clears them and moves nothing.
#[tokio::test]
async fn a_subtree_pause_restamps_finished_agents_without_moving_them() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    end(&runtime, tree.parent, completed(), 1);
    let before = row(&runtime, tree.child);

    let outcome = runtime
        .pause_agent(tree.root, true, Actor::user())
        .expect("pause");
    let moved: Vec<AgentId> = outcome.changed.iter().map(|a| a.id).collect();
    assert_eq!(moved, vec![tree.root, tree.sibling]);
    let stamped = row(&runtime, tree.child);
    assert_eq!(stamped.paused_via, Some(tree.root));
    assert_eq!(stamped.status_since, before.status_since);
    assert_eq!(stamped.updated_at, before.updated_at);
    let events = runtime
        .store
        .events(0, 1000, &EventFilter::for_agent(tree.child))
        .unwrap();
    assert!(events.iter().any(|event| matches!(
        event.kind,
        EventKind::AgentPaused { via: Some(via) } if via == tree.root
    )));

    for id in [tree.root, tree.sibling] {
        runtime
            .resume_agent(id, false, Actor::user())
            .expect("resume");
    }
    assert!(resume(&runtime, tree.root).is_empty(), "nothing live moved");
    for id in [tree.parent, tree.child] {
        let agent = row(&runtime, id);
        assert!(!agent.paused && agent.paused_via.is_none(), "{agent:?}");
    }
    let err = runtime
        .resume_agent(tree.root, true, Actor::user())
        .expect_err("nothing is left to lift");
    assert!(err.to_string().contains("nothing is paused"), "{err}");
}

/// Under an ended parent a reopened child counts toward the parent's own
/// `max_parallel`, a paused live sibling included, and takes its pause.
#[tokio::test]
async fn a_reopen_under_an_ended_parent_counts_toward_its_limit() {
    let (runtime, _dir) = runtime().await;
    let tree = tree(&runtime);
    let mut limited = row(&runtime, tree.parent);
    limited.config.delegation_policy = Some(aether_core::delegation::DelegationPolicy {
        max_parallel: Some(1),
        ..Default::default()
    });
    upsert(&runtime, limited);
    pause(&runtime, tree.parent);
    end(&runtime, tree.parent, failed(), 0);

    runtime
        .wake_agent(tree.child, Actor::user())
        .expect_err("the paused sibling fills the ended parent's limit");
    assert!(row(&runtime, tree.child).status.is_terminal());
    end(&runtime, tree.sibling, completed(), 0);
    let woken = runtime
        .wake_agent(tree.child, Actor::user())
        .expect("a slot is free");
    assert_eq!(woken.paused_via, Some(tree.parent));
}
