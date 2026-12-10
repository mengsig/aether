//! The stuck-wait judgement on hand-built waits: parts already met, branches
//! that can still end, and deadlines as timeouts or as gates.
use std::collections::{BTreeMap, BTreeSet};

use aether_core::agent::WaitCondition;
use aether_core::id::{AgentId, TaskId};
use aether_core::time::{Timestamp, now};
use chrono::Duration;

use super::cycle_graph::{Node, links, notices, refusal, stuck};

/// A wait of `id` on `condition`, with these open tasks by owner.
fn wait(id: AgentId, condition: WaitCondition, owned: &[(AgentId, TaskId)], at: Timestamp) -> Node {
    let mut by_owner: BTreeMap<AgentId, BTreeSet<TaskId>> = BTreeMap::new();
    for (owner, task) in owned {
        by_owner.entry(*owner).or_default().insert(*task);
    }
    Node {
        id,
        condition,
        owned: by_owner,
        heard: BTreeSet::new(),
        free: false,
        now: at,
    }
}

fn asks(id: AgentId, from: AgentId, at: Timestamp) -> Node {
    wait(id, WaitCondition::MessageFrom { agent: from }, &[], at)
}

fn task(id: TaskId) -> WaitCondition {
    WaitCondition::Task { id }
}

#[test]
fn a_branch_met_by_a_passed_deadline_holds_nothing() {
    let at = now();
    let (parent, asking, runnable) = (AgentId::new(), AgentId::new(), AgentId::new());
    let (asked, open) = (TaskId::new(), TaskId::new());
    let passed = WaitCondition::Deadline {
        at: at - Duration::seconds(1),
    };
    let condition = WaitCondition::All {
        of: vec![
            WaitCondition::Any {
                of: vec![task(asked), passed],
            },
            task(open),
        ],
    };
    let nodes = [
        wait(parent, condition, &[(asking, asked), (runnable, open)], at),
        asks(asking, parent, at),
    ];

    let partners = nodes[0].partners();
    assert_eq!(
        partners,
        BTreeSet::from([runnable]),
        "the met branch's child"
    );
    let stuck = stuck(&nodes);
    assert!(
        stuck.is_empty(),
        "the runnable child's task ends it: {stuck:?}"
    );
    assert!(notices(&links(&nodes, &stuck)).is_empty());
}

#[test]
fn a_wait_held_elsewhere_names_no_agent_of_a_branch_already_met() {
    let at = now();
    let ids: [AgentId; 4] = std::array::from_fn(|_| AgentId::new());
    let [parent, asking, left, right] = ids;
    let (asked, finished, needed) = (TaskId::new(), TaskId::new(), TaskId::new());
    // `finished` is done, so it is no open task of anyone.
    let met = WaitCondition::Any {
        of: vec![task(asked), task(finished)],
    };
    let condition = WaitCondition::All {
        of: vec![met, task(needed)],
    };
    let nodes = [
        wait(parent, condition, &[(asking, asked), (left, needed)], at),
        asks(asking, parent, at),
        asks(left, right, at),
        asks(right, left, at),
    ];

    let stuck = stuck(&nodes);
    assert_eq!(
        stuck,
        BTreeSet::from(ids),
        "the parent needs the stuck left"
    );
    let edges = links(&nodes, &stuck);
    let on: Vec<AgentId> = edges[&parent].iter().map(|link| link.on).collect();
    assert_eq!(on, [left], "the met branch's child holds nothing");
    let found = notices(&edges);
    let woken: BTreeSet<AgentId> = found.keys().copied().collect();
    assert_eq!(woken, BTreeSet::from([left, right]), "only the real cycle");
    let below = BTreeSet::from([asking, left]);
    assert_eq!(
        refusal(parent, &below, &edges),
        None,
        "no cycle runs through the parent"
    );
}

#[test]
fn a_deadline_to_come_is_a_timeout_under_any_and_a_gate_under_all() {
    let at = now();
    let later = WaitCondition::Deadline {
        at: at + Duration::hours(1),
    };
    let (parent, asking, runnable) = (AgentId::new(), AgentId::new(), AgentId::new());
    let (asked, open) = (TaskId::new(), TaskId::new());
    let owned = [(asking, asked), (runnable, open)];
    let timed = WaitCondition::Any {
        of: vec![task(asked), later.clone()],
    };
    let gated = |on: TaskId| WaitCondition::All {
        of: vec![later.clone(), task(on)],
    };

    for (condition, cycle) in [(timed, true), (gated(asked), true), (gated(open), false)] {
        let nodes = [
            wait(parent, condition.clone(), &owned, at),
            asks(asking, parent, at),
        ];
        let stuck = stuck(&nodes);
        assert_eq!(stuck.contains(&parent), cycle, "{condition:?}");
        let found = notices(&links(&nodes, &stuck));
        assert_eq!(
            found.contains_key(&parent),
            cycle,
            "{condition:?}: {found:?}"
        );
    }
}

#[test]
fn a_child_named_both_by_task_and_by_message_is_asked_once() {
    let at = now();
    let (parent, child) = (AgentId::new(), AgentId::new());
    let asked = TaskId::new();
    let condition = WaitCondition::All {
        of: vec![task(asked), WaitCondition::MessageFrom { agent: child }],
    };
    let nodes = [
        wait(parent, condition, &[(child, asked)], at),
        asks(child, parent, at),
    ];

    let stuck = stuck(&nodes);
    let edges = links(&nodes, &stuck);
    assert_eq!(edges[&parent].len(), 2, "a task link and a message link");
    let refused = refusal(parent, &BTreeSet::from([child]), &edges).expect("a cycle");
    let asked_part = refused.split_once("Do first what ").expect("names who").1;
    assert_eq!(
        asked_part.matches(&child.to_string()).count(),
        1,
        "{refused}"
    );
}

fn asks_both(id: AgentId, from: [AgentId; 2], at: Timestamp) -> Node {
    let of = from
        .map(|agent| WaitCondition::MessageFrom { agent })
        .to_vec();
    wait(id, WaitCondition::All { of }, &[], at)
}

#[test]
fn a_notice_names_every_link_of_overlapping_cycles() {
    let at = now();
    let (parent, first, second) = (AgentId::new(), AgentId::new(), AgentId::new());
    let (first_task, second_task) = (TaskId::new(), TaskId::new());
    let both = WaitCondition::All {
        of: vec![task(first_task), task(second_task)],
    };
    let owned = [(first, first_task), (second, second_task)];
    let nodes = [
        wait(parent, both, &owned, at),
        asks_both(first, [parent, second], at),
        asks(second, parent, at),
    ];

    let found = notices(&links(&nodes, &stuck(&nodes)));
    let woken: Vec<AgentId> = found.keys().copied().collect();
    assert_eq!(woken, [parent], "no message waits alone form a cycle");
    let notice = &found[&parent];
    for (child, on) in owned {
        let link = format!("{parent} waits on task {on} of {child}");
        assert!(notice.contains(&link), "{notice}");
    }
    let asked = format!("{second} waits for a message from {parent}");
    assert!(
        notice.contains(&asked),
        "the direct cycle with {second}: {notice}"
    );
}

#[test]
fn a_ring_wakes_its_task_waiters_and_its_cycles_of_message_waits() {
    let at = now();
    let (parent, first, second) = (AgentId::new(), AgentId::new(), AgentId::new());
    let first_task = TaskId::new();
    let on_first = wait(parent, task(first_task), &[(first, first_task)], at);
    let first_asks = || asks_both(first, [parent, second], at);

    // The two children wait on each other's message as well.
    let nodes = [on_first, first_asks(), asks(second, first, at)];
    let found = notices(&links(&nodes, &stuck(&nodes)));
    let woken: BTreeSet<AgentId> = found.keys().copied().collect();
    assert_eq!(woken, BTreeSet::from([parent, first, second]));

    // With no cycle of message waits alone, only the task waiter wakes.
    let on_first = wait(parent, task(first_task), &[(first, first_task)], at);
    let nodes = [on_first, first_asks(), asks(second, parent, at)];
    let found = notices(&links(&nodes, &stuck(&nodes)));
    let woken: Vec<AgentId> = found.keys().copied().collect();
    assert_eq!(woken, [parent]);
}
