use super::*;
use aether_core::task::TaskStatus;

fn completed_task(store: &SqliteStore) -> Task {
    let mut owner = agent();
    owner.status = AgentStatus::Ready;
    let mut task = Task::new("x", Actor::user(), owner.run, now());
    task.owner = Some(owner.id);
    task.transition(TaskStatus::Assigned, now())
        .expect("assign");
    task.transition(TaskStatus::Active, now()).expect("start");
    let result = TaskResult::summary("done");
    task.transition(TaskStatus::Completed { result }, now())
        .expect("complete");
    store
        .commit(
            Commit::new()
                .mutate(Mutation::UpsertAgent(owner))
                .mutate(Mutation::UpsertTask(task.clone())),
        )
        .expect("commit");
    task
}

fn rewrite_result(store: &SqliteStore, task: &Task, edit: impl Fn(&mut serde_json::Value)) {
    let mut body = serde_json::to_value(task).unwrap();
    let result = &mut body["status"]["result"];
    assert!(result.is_object(), "the body carries a completed result");
    edit(result);
    let changed = store
        .conn
        .lock()
        .execute(
            "UPDATE tasks SET body = ?1 WHERE id = ?2",
            params![body.to_string(), task.id.to_string()],
        )
        .unwrap();
    assert_eq!(changed, 1, "one task row is rewritten");
}

fn ended_without_completion(store: &SqliteStore, task: &Task) -> bool {
    match store.task(task.id).unwrap().expect("task").status {
        TaskStatus::Completed { result } => result.ended_without_completion,
        other => panic!("expected a completed task, got {other:?}"),
    }
}

#[test]
fn task_rows_from_earlier_releases_load_the_text_only_flag() {
    let store = SqliteStore::open_in_memory().expect("open");
    let task = completed_task(&store);

    rewrite_result(&store, &task, |result| {
        result
            .as_object_mut()
            .unwrap()
            .remove("ended_without_completion");
    });
    assert!(!ended_without_completion(&store, &task), "1.5.3 rows");

    rewrite_result(&store, &task, |result| result["implicit"] = true.into());
    assert!(
        ended_without_completion(&store, &task),
        "1.5.1 and 1.5.2 rows"
    );

    let current = TaskResult {
        ended_without_completion: true,
        ..TaskResult::summary("done")
    };
    let encoded = serde_json::to_value(&current).unwrap();
    assert_eq!(encoded["ended_without_completion"], true);
    assert!(
        encoded.get("implicit").is_none(),
        "new rows use the new name"
    );
}
