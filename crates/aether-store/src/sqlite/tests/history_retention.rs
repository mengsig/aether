use super::*;
use crate::{EngineSessionOwnership, ExpiredEngineSessionOwner, RunExpiry, WriteGate};
use aether_core::agent::AgentStatusKind;
use aether_core::id::{SnapshotId, TaskId};
use aether_core::task::TaskStatus;

mod provenance;
mod recheck;
mod v34_upgrade;
mod v35_upgrade;

#[test]
fn engine_session_ownership_survives_history_expiry_and_reopen() {
    let dir = tempfile::tempdir().expect("temp dir");
    let database = dir.path().join("store.sqlite");
    let log = dir.path().join("native-session.jsonl");
    std::fs::write(&log, "native log").expect("log");
    let f = Fixture::on(SqliteStore::open(&database).expect("store"));
    let mut record = f.ownership();
    record.log_paths.push(log.clone());
    f.mutate(Mutation::RecordEngineSessionOwnership(record.clone()));
    assert!(matches!(
        f.expire().expect("expiry"),
        RunExpiry::Expired { .. }
    ));
    assert!(f.store.agent(f.agent.id).expect("agent").is_none());
    drop(f);
    let store = SqliteStore::open(database).expect("reopen");
    let mut expected = record.clone();
    expected.expired_owner = Some(ExpiredEngineSessionOwner {
        status: AgentStatusKind::Completed,
        updated_at: record.created_at,
    });
    assert_eq!(
        store.engine_session_ownerships().expect("ownership"),
        vec![expected.clone()]
    );
    let mut repeated = record.clone();
    repeated.created_at += chrono::Duration::seconds(1);
    store
        .commit(Commit::new().mutate(Mutation::RecordEngineSessionOwnership(repeated)))
        .expect("idempotent ownership");
    for change_owner in [true, false] {
        let mut conflicting = record.clone();
        if change_owner {
            conflicting.agent_id = AgentId::new();
        } else {
            conflicting.log_paths.push(dir.path().join("other.jsonl"));
        }
        assert!(
            store
                .commit(Commit::new().mutate(Mutation::RecordEngineSessionOwnership(conflicting)))
                .is_err()
        );
    }
    assert_eq!(
        store
            .engine_session_ownerships()
            .expect("preserved ownership"),
        vec![expected]
    );
    assert_eq!(
        std::fs::read_to_string(log).expect("log remains"),
        "native log"
    );
}

#[test]
fn expiry_captures_final_status_and_latest_owner_state_timestamp() {
    let statuses = [
        AgentStatus::Completed { summary: None },
        AgentStatus::Cancelled { reason: None },
        AgentStatus::Failed {
            error: "failed".into(),
        },
        AgentStatus::Imported {
            was: AgentStatusKind::Completed,
        },
    ];
    for status in statuses {
        for since_offset in [None, Some(-1), Some(1)] {
            let f = Fixture::new();
            let mut owner = f.agent.clone();
            owner.status = status.clone();
            owner.status_since =
                since_offset.map(|days| owner.updated_at + chrono::Duration::days(days));
            f.mutate(Mutation::UpsertAgent(owner.clone()));
            let mut expected = f.ownership();
            f.mutate(Mutation::RecordEngineSessionOwnership(expected.clone()));
            assert!(matches!(f.expire().unwrap(), RunExpiry::Expired { .. }));
            expected.expired_owner = Some(ExpiredEngineSessionOwner {
                status: status.kind(),
                updated_at: if since_offset == Some(1) {
                    owner.updated_at + chrono::Duration::days(1)
                } else {
                    owner.updated_at
                },
            });
            assert_eq!(f.store.engine_session_ownerships().unwrap(), vec![expected]);
        }
    }
}

#[test]
fn expiry_marks_only_sessions_of_agents_in_the_expired_run() {
    let f = Fixture::new();
    let mut expected = Vec::new();
    for engine in ["claude-code", "codex"] {
        let mut record = f.ownership();
        record.engine = engine.into();
        f.mutate(Mutation::RecordEngineSessionOwnership(record.clone()));
        record.expired_owner = Some(ExpiredEngineSessionOwner {
            status: AgentStatusKind::Completed,
            updated_at: f.agent.updated_at,
        });
        expected.push(record);
    }
    let mut other_owner = f.agent.clone();
    other_owner.id = AgentId::new();
    other_owner.status = AgentStatus::Failed {
        error: "finished with failure".into(),
    };
    f.mutate(Mutation::UpsertAgent(other_owner.clone()));
    let mut record = f.ownership();
    record.session_id = "other-expired-owner".into();
    record.agent_id = other_owner.id;
    f.mutate(Mutation::RecordEngineSessionOwnership(record.clone()));
    record.expired_owner = Some(ExpiredEngineSessionOwner {
        status: AgentStatusKind::Failed,
        updated_at: other_owner.updated_at,
    });
    expected.push(record);
    for present in [false, true] {
        let owner = agent();
        if present {
            f.mutate(Mutation::UpsertAgent(owner.clone()));
        }
        let mut record = f.ownership();
        record.agent_id = owner.id;
        record.session_id = format!("other-{present}");
        f.mutate(Mutation::RecordEngineSessionOwnership(record.clone()));
        expected.push(record);
    }
    expected.sort_by(|a, b| (&a.engine, &a.session_id).cmp(&(&b.engine, &b.session_id)));
    assert!(matches!(f.expire().unwrap(), RunExpiry::Expired { .. }));
    assert_eq!(f.store.engine_session_ownerships().unwrap(), expected);
    assert_eq!(f.expire().unwrap(), RunExpiry::Missing);
    assert_eq!(f.store.engine_session_ownerships().unwrap(), expected);
}

#[test]
fn protected_history_never_acquires_expired_owner_evidence() {
    for protection in 0..4 {
        let f = Fixture::new();
        let record = f.ownership();
        f.mutate(Mutation::RecordEngineSessionOwnership(record.clone()));
        let expected_reason = match protection {
            0 => {
                let mut owner = f.agent.clone();
                owner.status = AgentStatus::Ready;
                f.mutate(Mutation::UpsertAgent(owner));
                "unfinished work"
            }
            1 => {
                let mut task = f.task.clone();
                task.status = TaskStatus::Queued;
                f.mutate(Mutation::UpsertTask(task));
                "unfinished work"
            }
            2 => {
                let mut owner = f.agent.clone();
                owner.updated_at = f.cutoff;
                f.mutate(Mutation::UpsertAgent(owner));
                "recent state change"
            }
            _ => {
                f.mutate(Mutation::SetLease(Lease::new(
                    f.agent.id,
                    "retained",
                    1,
                    f.agent.created_at,
                    std::time::Duration::from_secs(1),
                )));
                "lease"
            }
        };
        assert_eq!(f.expire().unwrap(), RunExpiry::Protected(expected_reason));
        f.assert_preserved();
        assert_eq!(f.store.engine_session_ownerships().unwrap(), vec![record]);
    }
}

#[test]
fn owner_evidence_write_failure_rolls_back_history_expiry() {
    let f = Fixture::new();
    let record = f.ownership();
    f.mutate(Mutation::RecordEngineSessionOwnership(record.clone()));
    f.store
        .conn
        .lock()
        .execute_batch(
            "CREATE TRIGGER refuse_owner_evidence BEFORE UPDATE ON engine_session_ownership \
         BEGIN SELECT RAISE(ABORT,'injected evidence failure'); END;",
        )
        .unwrap();
    assert!(f.expire().is_err());
    f.assert_preserved();
    assert_eq!(f.store.engine_session_ownerships().unwrap(), vec![record]);
    assert_eq!(f.store.last_seq().unwrap(), 1);
    let spans: i64 = f
        .store
        .conn
        .lock()
        .query_row("SELECT COUNT(*) FROM expired_event_spans", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(spans, 0);
}

struct Fixture {
    store: SqliteStore,
    agent: Agent,
    task: Task,
    cutoff: Timestamp,
    gate: WriteGate,
    /// Taken right after seeding, so expiry through it judges a test's own
    /// writes as rows written since the screen.
    early: crate::HistoryScreen,
}

impl Fixture {
    fn new() -> Self {
        Self::on(SqliteStore::open_in_memory().expect("store"))
    }

    fn on(store: SqliteStore) -> Self {
        let old = now() - chrono::Duration::days(14);
        let mut agent = agent();
        agent.status = AgentStatus::Completed { summary: None };
        agent.created_at = old;
        agent.updated_at = old;
        let mut task = Task::new("old task", Actor::agent(agent.id), agent.run, old);
        task.owner = Some(agent.id);
        task.status = TaskStatus::Completed {
            result: TaskResult::summary("finished"),
        };
        store
            .import(
                vec![ImportedEvent {
                    id: EventId::new(),
                    at: old,
                    draft: EventDraft::new(
                        Actor::System,
                        EventKind::Custom {
                            name: "old".into(),
                            payload: serde_json::json!({"text":"expired payload"}),
                        },
                    )
                    .agent(agent.id)
                    .task(task.id)
                    .run(agent.run),
                }],
                vec![
                    Mutation::UpsertAgent(agent.clone()),
                    Mutation::UpsertTask(task.clone()),
                ],
            )
            .expect("seed history");
        let cutoff = now() - chrono::Duration::days(7);
        let early = store.screen_run_expiry(agent.run, cutoff).expect("screen");
        assert_eq!(early.blocker(), None, "the seeded run may expire");
        Self {
            store,
            agent,
            task,
            cutoff,
            gate: WriteGate::new(),
            early,
        }
    }

    /// Expire the run, checking first that the lock-free screen would only
    /// have passed over a run that expiry itself keeps.
    fn expire(&self) -> Result<RunExpiry> {
        let changes = self.store.conn.lock().total_changes();
        let last_seq = self.store.last_seq()?;
        let preview = self
            .store
            .preview_run_history(self.agent.run, self.cutoff)?;
        assert_eq!(
            self.store.conn.lock().total_changes(),
            changes,
            "preview wrote to the store"
        );
        assert_eq!(self.store.last_seq()?, last_seq);
        let screen = self.store.screen_run_expiry(self.agent.run, self.cutoff)?;
        let screened = screen.blocker().cloned();
        match (&preview, &screened) {
            (None, Some(RunExpiry::Missing)) => {}
            (Some(p), Some(RunExpiry::Protected(reason))) => {
                assert_eq!(
                    p.decision,
                    aether_core::retention::RunRetentionDecision::Protected {
                        reason: (*reason).into()
                    }
                );
                assert_eq!(p.history_payload_bytes, 0);
            }
            (Some(p), None) => {
                assert_eq!(
                    p.decision,
                    aether_core::retention::RunRetentionDecision::Eligible
                );
                assert!(p.history_payload_bytes > 0);
                self.assert_preserved();
            }
            other => panic!("preview and screen disagree: {other:?}"),
        }
        let rechecked = self.store.recheck_screened(&self.early)?;
        let verdict = self.store.expire_screened_run(&screen, &self.gate.hold())?;
        match &rechecked {
            Some(kept) => assert_eq!(kept, &verdict, "the recheck and expiry disagree"),
            None => assert!(
                matches!(verdict, RunExpiry::Expired { .. }),
                "the recheck let through a run expiry kept: {verdict:?}"
            ),
        }
        if let (Some(p), RunExpiry::Expired { events, rows }) = (&preview, &verdict) {
            assert_eq!(p.events, *events as u64);
            assert_eq!(p.rows, *rows as u64);
        }
        match &screened {
            Some(kept) => assert_eq!(kept, &verdict, "the screen and expiry disagree"),
            None => assert!(
                matches!(verdict, RunExpiry::Expired { .. }),
                "the screen let through a run expiry kept: {verdict:?}"
            ),
        }
        Ok(verdict)
    }

    fn mutate(&self, mutation: Mutation) {
        self.store
            .commit(Commit::new().mutate(mutation))
            .expect("mutation");
    }

    fn ownership(&self) -> EngineSessionOwnership {
        EngineSessionOwnership {
            engine: "codex".into(),
            session_id: "new-thread".into(),
            agent_id: self.agent.id,
            log_paths: vec![],
            created_at: self.agent.created_at,
            expired_owner: None,
        }
    }

    fn snapshot_from_another_run(&self, task_id: Option<TaskId>) -> SnapshotId {
        use aether_core::snapshot::{InvocationParams, InvocationSnapshot};
        let observer = agent();
        assert_ne!(observer.run, self.agent.run);
        let id = SnapshotId::new();
        self.mutate(Mutation::UpsertAgent(observer.clone()));
        self.mutate(Mutation::PutSnapshot(InvocationSnapshot {
            id,
            agent_id: observer.id,
            task_id,
            turn: 1,
            model: observer.model,
            adapter: None,
            capabilities: None,
            memory_ids: vec![],
            layers: vec![],
            messages: vec![],
            tools: vec![],
            params: InvocationParams::default(),
            token_estimate: 0,
            created_at: self.agent.created_at,
            memory_retrieval: None,
        }));
        id
    }

    fn assert_preserved(&self) {
        assert!(self.store.agent(self.agent.id).expect("agent").is_some());
        assert!(self.store.task(self.task.id).expect("task").is_some());
        assert_eq!(
            self.store
                .events(0, 10, &EventFilter::for_run(self.agent.run))
                .expect("history")
                .len(),
            1
        );
    }
}

#[test]
fn external_snapshot_preserves_its_task_reference() {
    let f = Fixture::new();
    f.snapshot_from_another_run(Some(f.task.id));
    assert_eq!(
        f.expire().unwrap(),
        RunExpiry::Protected("external snapshot task reference")
    );
    f.assert_preserved();
}

#[test]
fn malformed_snapshot_preserves_its_task_reference() {
    for same_run in [false, true] {
        let f = Fixture::new();
        let taskless = f.snapshot_from_another_run(None);
        let changed = f
            .store
            .conn
            .lock()
            .execute(
                "UPDATE snapshots SET body=json_set(body,'$.note',?1) WHERE id=?2",
                params![f.task.id.to_string(), taskless.to_string()],
            )
            .expect("add a task mention to a valid taskless snapshot");
        assert_eq!(changed, 1);
        assert_eq!(
            f.store.recheck_screened(&f.early).unwrap(),
            None,
            "a task mentioned in valid JSON without a task_id does not pin its run"
        );
        let snapshot = f.snapshot_from_another_run(Some(f.task.id));
        let damaged = format!(r#"{{"task_id":"{}","#, f.task.id);
        let owner = same_run.then(|| f.agent.id.to_string());
        let changed = f
            .store
            .conn
            .lock()
            .execute(
                "UPDATE snapshots SET body=?1, agent_id=COALESCE(?2,agent_id) WHERE id=?3",
                params![damaged, owner, snapshot.to_string()],
            )
            .expect("damage the snapshot");
        assert_eq!(changed, 1);
        assert_eq!(
            f.expire().unwrap(),
            RunExpiry::Protected("malformed snapshot task reference"),
            "snapshot owned by the same run: {same_run}"
        );
        f.assert_preserved();
    }
}

#[test]
fn durable_memory_preserves_scope_and_provenance_targets() {
    for reference in 0..5 {
        let f = Fixture::new();
        let mut provenance = MemoryProvenance::default();
        let scope = match reference {
            0 => MemoryScope::Agent { id: f.agent.id },
            1 => MemoryScope::Subtree { root: f.agent.id },
            2 => {
                provenance.agent = Some(f.agent.id);
                MemoryScope::Global
            }
            3 => {
                provenance.task = Some(f.task.id);
                MemoryScope::Global
            }
            _ => {
                provenance.event = Some(f.store.event_by_seq(1).unwrap().unwrap().id);
                MemoryScope::Global
            }
        };
        let record = MemoryRecord::from_candidate(
            MemoryCandidate {
                scope,
                kind: MemoryKind::Fact,
                text: "Retain verifiable provenance".into(),
                structured: None,
                importance: 0.5,
                confidence: 1.0,
                tags: vec![],
                provenance,
                supersedes: None,
            },
            f.agent.created_at,
        );
        f.mutate(Mutation::PutMemory(record.clone()));
        assert_eq!(
            f.expire().unwrap(),
            RunExpiry::Protected("memory scope or provenance")
        );
        f.assert_preserved();
        assert_eq!(f.store.memory(record.id).unwrap(), Some(record));
    }
}

#[test]
fn approval_rules_preserve_scoped_runs_and_agents() {
    use aether_core::{
        approval::{ApprovalRule, RuleMatch, RuleScope},
        id::ApprovalRuleId,
        tool::ApprovalDecision,
    };
    for agent_scope in [true, false] {
        let f = Fixture::new();
        let rule = ApprovalRule {
            id: ApprovalRuleId::new(),
            decision: ApprovalDecision::Denied,
            matcher: RuleMatch::default(),
            scope: if agent_scope {
                RuleScope::Agent { id: f.agent.id }
            } else {
                RuleScope::Run { id: f.agent.run }
            },
            created_at: f.agent.created_at,
            created_by: Actor::System,
            note: None,
            revoked: None,
        };
        f.mutate(Mutation::PutApprovalRule(rule.clone()));
        assert_eq!(f.expire().unwrap(), RunExpiry::Protected("approval rule"));
        f.assert_preserved();
        assert_eq!(f.store.approval_rule(rule.id).unwrap(), Some(rule));
    }
}

#[test]
fn finished_old_run_expires_without_recycling_sequences() {
    let f = Fixture::new();
    assert_eq!(
        f.expire().unwrap(),
        RunExpiry::Expired { events: 1, rows: 2 }
    );
    assert!(f.store.agent(f.agent.id).unwrap().is_none());
    assert!(f.store.task(f.task.id).unwrap().is_none());
    assert!(matches!(
        f.store.events(0, 10, &EventFilter::for_run(f.agent.run)),
        Err(StoreError::HistoryExpired { .. })
    ));
    assert_eq!(f.store.last_seq().unwrap(), 1);
    assert_eq!(f.expire().unwrap(), RunExpiry::Missing);
    let next = f
        .store
        .commit(
            Commit::new().event(
                EventDraft::new(
                    Actor::System,
                    EventKind::Custom {
                        name: "new".into(),
                        payload: serde_json::json!({}),
                    },
                )
                .run(RunId::new()),
            ),
        )
        .unwrap();
    assert_eq!(next[0].seq, 2);
}

#[test]
fn unfinished_agents_and_tasks_protect_the_whole_run() {
    for agent_unfinished in [true, false] {
        let f = Fixture::new();
        if agent_unfinished {
            let mut agent = f.agent.clone();
            agent.status = AgentStatus::Ready;
            f.mutate(Mutation::UpsertAgent(agent));
        } else {
            let mut task = f.task.clone();
            task.status = TaskStatus::Queued;
            f.mutate(Mutation::UpsertTask(task));
        }
        assert_eq!(f.expire().unwrap(), RunExpiry::Protected("unfinished work"));
        f.assert_preserved();
    }
}

#[test]
fn cutoff_is_strict_and_recent_events_extend_retention() {
    let f = Fixture::new();
    let mut task = f.task.clone();
    task.updated_at = f.cutoff;
    f.mutate(Mutation::UpsertTask(task));
    assert_eq!(
        f.expire().unwrap(),
        RunExpiry::Protected("recent state change")
    );
    f.assert_preserved();
    let f = Fixture::new();
    f.store
        .commit(
            Commit::new().event(
                EventDraft::new(
                    Actor::System,
                    EventKind::Custom {
                        name: "recent".into(),
                        payload: serde_json::json!({}),
                    },
                )
                .run(f.agent.run),
            ),
        )
        .unwrap();
    assert_eq!(
        f.expire().unwrap(),
        RunExpiry::Protected("recent event or invalid event timestamp")
    );
}

#[test]
fn even_an_expired_lease_blocks_deletion_until_recovery_releases_it() {
    let f = Fixture::new();
    f.mutate(Mutation::SetLease(Lease::new(
        f.agent.id,
        "old",
        1,
        f.agent.created_at,
        std::time::Duration::from_secs(1),
    )));
    assert_eq!(f.expire().unwrap(), RunExpiry::Protected("lease"));
    f.assert_preserved();
}

#[test]
fn external_task_dependencies_and_artifacts_are_protected() {
    let f = Fixture::new();
    let mut dependent = Task::new("dependent", Actor::System, RunId::new(), now());
    dependent.dependencies.push(f.task.id);
    f.mutate(Mutation::UpsertTask(dependent));
    assert_eq!(
        f.expire().unwrap(),
        RunExpiry::Protected("external task reference")
    );
    f.assert_preserved();
    let f = Fixture::new();
    let mut artifact = artifact_named("keep");
    artifact.agent_id = Some(f.agent.id);
    f.mutate(Mutation::PutArtifact(artifact));
    assert_eq!(f.expire().unwrap(), RunExpiry::Protected("artifact"));
    f.assert_preserved();
    let f = Fixture::new();
    let mut artifact = artifact_named("creator only");
    artifact.agent_id = None;
    artifact.task_id = None;
    artifact.created_by = Actor::agent(f.agent.id);
    f.mutate(Mutation::PutArtifact(artifact));
    assert_eq!(f.expire().unwrap(), RunExpiry::Protected("artifact"));
    f.assert_preserved();
}

#[test]
fn deletion_failure_rolls_back_payloads_and_expiry_spans_together() {
    let f = Fixture::new();
    let ownership = f.ownership();
    f.mutate(Mutation::RecordEngineSessionOwnership(ownership.clone()));
    f.store.conn.lock().execute_batch("CREATE TRIGGER refuse_expiry BEFORE DELETE ON agents BEGIN SELECT RAISE(ABORT,'injected failure'); END;").unwrap();
    assert!(f.expire().is_err());
    f.assert_preserved();
    let spans: i64 = f
        .store
        .conn
        .lock()
        .query_row("SELECT COUNT(*) FROM expired_event_spans", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(spans, 0);
    assert_eq!(f.store.last_seq().unwrap(), 1);
    assert_eq!(
        f.store.engine_session_ownerships().unwrap(),
        vec![ownership]
    );
}

#[test]
fn pending_cancellation_protects_its_target_and_invalid_journal_fails_closed() {
    let f = Fixture::new();
    f.mutate(Mutation::SetMeta {
        key: "runtime.pending_cancellations".into(),
        value: serde_json::json!({f.agent.id.to_string(): {"reason":"pending"}}).to_string(),
    });
    assert_eq!(
        f.expire().unwrap(),
        RunExpiry::Protected("pending cancellation")
    );
    f.assert_preserved();
    f.mutate(Mutation::SetMeta {
        key: "runtime.pending_cancellations".into(),
        value: "invalid json".into(),
    });
    assert!(f.store.preview_run_history(f.agent.run, f.cutoff).is_err());
    assert!(
        f.store
            .expire_run_history(f.agent.run, f.cutoff, &f.gate.hold())
            .is_err()
    );
    f.assert_preserved();
}

#[test]
fn external_agent_waits_are_references_even_without_task_dependencies() {
    let f = Fixture::new();
    let mut waiter = agent();
    waiter.status = AgentStatus::Waiting {
        condition: aether_core::agent::WaitCondition::Task { id: f.task.id },
    };
    f.mutate(Mutation::UpsertAgent(waiter));
    assert_eq!(
        f.expire().unwrap(),
        RunExpiry::Protected("external agent reference")
    );
    f.assert_preserved();
}

#[test]
fn pending_approval_preserves_its_terminal_agent() {
    use aether_core::{
        id::ApprovalId,
        tool::{ApprovalRequest, ApprovalStatus, SideEffectClass},
    };
    let f = Fixture::new();
    f.mutate(Mutation::PutApproval(ApprovalRequest {
        id: ApprovalId::new(),
        agent_id: f.agent.id,
        task_id: Some(f.task.id),
        call_id: ToolCallId::new(),
        tool: "shell".into(),
        description: "pending".into(),
        argument: None,
        resources: vec![],
        side_effect: SideEffectClass::External,
        requested_at: f.agent.created_at,
        status: ApprovalStatus::Pending,
    }));
    assert_eq!(
        f.expire().unwrap(),
        RunExpiry::Protected("pending approval")
    );
    f.assert_preserved();
}

#[test]
fn a_submission_replay_record_preserves_the_created_work() {
    use aether_core::idempotency::{RecordedSubmission, SubmissionOutcome};
    let f = Fixture::new();
    f.mutate(Mutation::RecordSubmission(RecordedSubmission {
        key: IdempotencyKey("retention-key".into()),
        fingerprint: "test".into(),
        scheme: 1,
        at: now(),
        outcome: SubmissionOutcome::Agent {
            agent: f.agent.id,
            task: Some(f.task.id),
        },
    }));
    assert_eq!(
        f.expire().unwrap(),
        RunExpiry::Protected("submission replay record")
    );
    f.assert_preserved();
}

#[test]
fn unscoped_events_are_not_orphaned_by_run_deletion() {
    let f = Fixture::new();
    f.store
        .import(
            vec![ImportedEvent {
                id: EventId::new(),
                at: f.agent.created_at,
                draft: EventDraft::new(Actor::System, EventKind::AgentReady).agent(f.agent.id),
            }],
            vec![],
        )
        .unwrap();
    assert_eq!(
        f.expire().unwrap(),
        RunExpiry::Protected("external or unscoped event reference")
    );
    f.assert_preserved();
}

#[test]
fn the_v25_migration_releases_a_run_pinned_by_runless_lease_and_memory_events() {
    let f = Fixture::new();
    f.store
        .import(
            vec![
                ImportedEvent {
                    id: EventId::new(),
                    at: f.agent.created_at,
                    draft: EventDraft::new(
                        Actor::Scheduler,
                        EventKind::LeaseRenewed {
                            expires_at: f.agent.created_at,
                        },
                    )
                    .agent(f.agent.id),
                },
                ImportedEvent {
                    id: EventId::new(),
                    at: f.agent.created_at,
                    draft: EventDraft::new(
                        Actor::System,
                        EventKind::MemoryRejected {
                            reason: "duplicate".into(),
                        },
                    )
                    .agent(f.agent.id),
                },
            ],
            vec![],
        )
        .unwrap();
    assert_eq!(
        f.expire().unwrap(),
        RunExpiry::Protected("external or unscoped event reference")
    );

    {
        let conn = f.store.conn.lock();
        conn.execute(
            "UPDATE meta SET value = '24' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        crate::schema::migrate(&conn).unwrap();
    }
    assert_eq!(
        f.store
            .screen_run_expiry(f.agent.run, f.cutoff)
            .unwrap()
            .blocker(),
        None
    );
    let verdict = f
        .store
        .expire_run_history(f.agent.run, f.cutoff, &f.gate.hold())
        .unwrap();
    assert!(matches!(verdict, RunExpiry::Expired { .. }), "{verdict:?}");
}

#[test]
fn another_runs_inbox_preserves_referenced_task_and_sender() {
    use aether_core::{
        id::InboxItemId,
        inbox::{InboxItem, InboxKind},
    };

    for reference_task in [true, false] {
        let f = Fixture::new();
        let recipient = agent();
        f.mutate(Mutation::UpsertAgent(recipient.clone()));
        let kind = if reference_task {
            InboxKind::TaskCancelled {
                task: f.task.id,
                reason: None,
            }
        } else {
            InboxKind::ChildResumed { agent: f.agent.id }
        };
        f.mutate(Mutation::DeliverInbox(InboxItem {
            id: InboxItemId::new(),
            agent_id: recipient.id,
            seq: 1,
            kind,
            delivered_at: f.agent.created_at,
        }));
        assert_eq!(
            f.expire().unwrap(),
            RunExpiry::Protected("external inbox reference")
        );
        f.assert_preserved();
        assert_eq!(f.store.inbox(recipient.id, 0).unwrap().len(), 1);
    }
}

#[test]
fn unrelated_external_inbox_does_not_prevent_expiry() {
    use aether_core::{
        id::InboxItemId,
        inbox::{InboxItem, InboxKind},
    };

    let f = Fixture::new();
    let recipient = agent();
    f.mutate(Mutation::UpsertAgent(recipient.clone()));
    f.mutate(Mutation::DeliverInbox(InboxItem {
        id: InboxItemId::new(),
        agent_id: recipient.id,
        seq: 1,
        kind: InboxKind::Wake {
            reason: "unrelated".into(),
        },
        delivered_at: now(),
    }));
    assert!(matches!(f.expire().unwrap(), RunExpiry::Expired { .. }));
    assert_eq!(f.store.inbox(recipient.id, 0).unwrap().len(), 1);
}

/// An inbox item carries its own result: once its recipient has read it, or
/// has finished, it no longer keeps the run it names, and stays itself (#549).
#[test]
fn a_read_or_finished_recipients_inbox_item_lets_the_run_expire() {
    use aether_core::{
        id::InboxItemId,
        inbox::{InboxItem, InboxKind},
    };

    for finished in [false, true] {
        let f = Fixture::new();
        let mut recipient = agent();
        if finished {
            recipient.status = AgentStatus::Completed { summary: None };
        } else {
            recipient.status = AgentStatus::Ready;
            recipient.inbox_cursor = 1;
        }
        f.mutate(Mutation::UpsertAgent(recipient.clone()));
        let result = TaskResult::summary("the child's answer");
        f.mutate(Mutation::DeliverInbox(InboxItem {
            id: InboxItemId::new(),
            agent_id: recipient.id,
            seq: 1,
            kind: InboxKind::TaskCompleted {
                task: f.task.id,
                result: result.clone(),
                agent: Some(f.agent.id),
            },
            delivered_at: f.agent.created_at,
        }));
        assert!(matches!(f.expire().unwrap(), RunExpiry::Expired { .. }));
        assert!(f.store.agent(f.agent.id).unwrap().is_none());
        assert!(f.store.task(f.task.id).unwrap().is_none());
        let kept = f.store.inbox(recipient.id, 0).unwrap();
        assert_eq!(kept.len(), 1, "the recipient keeps its item");
        assert!(
            matches!(&kept[0].kind, InboxKind::TaskCompleted { result: kept, .. } if kept == &result),
            "{:?}",
            kept[0].kind
        );
    }
}

#[test]
fn paused_delivery_schedules_protect_their_target_even_without_next_due() {
    use aether_core::{
        id::ScheduleId,
        schedule::{
            BusyPolicy, MissedRunPolicy, Recurrence, Schedule, ScheduleMode, ScheduleStatus,
        },
    };
    let f = Fixture::new();
    f.mutate(Mutation::UpsertSchedule(Schedule {
        id: ScheduleId::new(),
        name: "paused".into(),
        owner: Actor::System,
        mode: ScheduleMode::Deliver {
            target: f.agent.id,
            run: f.agent.run,
            last_inbox_seq: None,
        },
        recurrence: Recurrence::Interval {
            seconds: std::num::NonZeroU64::new(60).unwrap(),
        },
        missed: MissedRunPolicy::Skip,
        busy: BusyPolicy::Skip,
        payload: serde_json::Value::Null,
        status: ScheduleStatus::Paused {
            next_due: f.agent.created_at,
        },
        max_deliveries: None,
        deliveries: 0,
        last: None,
        created_at: f.agent.created_at,
        updated_at: f.agent.updated_at,
    }));
    assert_eq!(f.expire().unwrap(), RunExpiry::Protected("schedule"));
    f.assert_preserved();
}

/// A sweep screens every old run each hour. On the store's own connections
/// that queued every commit and read behind table scans.
#[test]
fn screening_a_file_store_takes_neither_of_its_connections() {
    let dir = tempfile::tempdir().expect("tmp");
    let f = Fixture::on(SqliteStore::open(dir.path().join("aether.db")).expect("open"));
    let mut agent = f.agent.clone();
    agent.status = AgentStatus::Ready;
    f.mutate(Mutation::UpsertAgent(agent));
    let writer = f.store.conn.lock();
    let reader = f
        .store
        .reader
        .as_ref()
        .expect("a file store reads apart")
        .lease()
        .expect("a read connection");
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel();
        let store = &f.store;
        let (run, cutoff) = (f.agent.run, f.cutoff);
        scope.spawn(move || tx.send(store.screen_run_expiry(run, cutoff)));
        let screened = rx.recv_timeout(std::time::Duration::from_secs(10));
        drop((writer, reader));
        assert_eq!(
            screened
                .expect("screened while both connections were held")
                .unwrap()
                .blocker(),
            Some(&RunExpiry::Protected("unfinished work"))
        );
    });
}

#[test]
fn schedule_occurrence_preserves_spawned_run_history() {
    use aether_core::{
        id::ScheduleId,
        schedule::{ScheduleOccurrence, ScheduleOutcome},
    };
    let f = Fixture::new();
    let observer = agent();
    let schedule = ScheduleId::new();
    use aether_core::schedule::{
        BusyPolicy, MissedRunPolicy, Recurrence, Schedule, ScheduleMode, ScheduleStatus,
    };
    f.mutate(Mutation::UpsertAgent(observer.clone()));
    f.mutate(Mutation::UpsertSchedule(Schedule {
        id: schedule,
        name: "unrelated delivery".into(),
        owner: Actor::System,
        mode: ScheduleMode::Deliver {
            target: observer.id,
            run: observer.run,
            last_inbox_seq: None,
        },
        recurrence: Recurrence::Interval {
            seconds: std::num::NonZeroU64::new(60).unwrap(),
        },
        missed: MissedRunPolicy::Skip,
        busy: BusyPolicy::Skip,
        payload: serde_json::Value::Null,
        status: ScheduleStatus::Paused {
            next_due: f.agent.created_at,
        },
        max_deliveries: None,
        deliveries: 0,
        last: None,
        created_at: f.agent.created_at,
        updated_at: f.agent.updated_at,
    }));
    f.mutate(Mutation::RecordScheduleOccurrence(ScheduleOccurrence {
        schedule,
        due: f.agent.created_at,
        recorded_at: f.agent.created_at,
        outcome: ScheduleOutcome::Spawned {
            agent: f.agent.id,
            task: f.task.id,
            run: f.agent.run,
        },
    }));
    assert_eq!(
        f.expire().unwrap(),
        RunExpiry::Protected("schedule occurrence")
    );
    f.assert_preserved();
}

#[test]
fn external_resolved_approval_preserves_its_task_reference() {
    use aether_core::{
        id::ApprovalId,
        tool::{ApprovalRequest, ApprovalStatus, SideEffectClass},
    };
    let f = Fixture::new();
    let observer = agent();
    f.mutate(Mutation::UpsertAgent(observer.clone()));
    f.mutate(Mutation::PutApproval(ApprovalRequest {
        id: ApprovalId::new(),
        agent_id: observer.id,
        task_id: Some(f.task.id),
        call_id: ToolCallId::new(),
        tool: "shell".into(),
        description: "resolved".into(),
        argument: None,
        resources: vec![],
        side_effect: SideEffectClass::External,
        requested_at: f.agent.created_at,
        status: ApprovalStatus::Resolved {
            decision: aether_core::tool::ApprovalDecision::Denied,
            by: Actor::System,
            at: f.agent.created_at,
            note: None,
        },
    }));
    assert_eq!(
        f.expire().unwrap(),
        RunExpiry::Protected("external approval reference")
    );
    f.assert_preserved();
}

#[test]
fn feedback_rows_survive_expiring_their_task_history() {
    use aether_core::memory_feedback::{
        FeedbackTally, MemoryEvidence, MemoryFeedback, MemoryFeedbackSpec, MemoryVerdict,
    };
    let f = Fixture::new();
    let record = MemoryFeedback {
        id: aether_core::id::MemoryFeedbackId::new(),
        spec: MemoryFeedbackSpec {
            memory: MemoryId::new(),
            verdict: MemoryVerdict::Hurt,
            evidence: MemoryEvidence::Review,
            task: f.task.id,
            invocation: Some(InvocationId::new()),
            reason: "Review failed".into(),
        },
        actor: Actor::user(),
        created_at: now(),
        retracted_at: None,
        retraction_reason: None,
    };
    f.mutate(Mutation::RecordMemoryFeedback(record.clone()));
    assert!(matches!(f.expire().unwrap(), RunExpiry::Expired { .. }));
    assert!(f.store.task(f.task.id).unwrap().is_none());
    assert_eq!(
        f.store
            .memory_feedback_tallies(&[record.spec.memory])
            .unwrap()
            .get(&record.spec.memory),
        Some(&FeedbackTally { helped: 0, hurt: 1 })
    );
    let task_id: String = f
        .store
        .read_conn()
        .expect("a read connection")
        .query_row(
            "SELECT task_id FROM memory_feedback WHERE id = ?1",
            [record.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(task_id, record.spec.task.to_string());
    assert_eq!(
        f.store.memory_feedback_record(record.id).unwrap(),
        Some(record.clone())
    );
    assert_eq!(
        f.store.memory_feedback(record.spec.memory, 100).unwrap(),
        vec![record]
    );
}

#[test]
fn expiry_collects_the_blobs_only_its_run_referenced() {
    let f = Fixture::new();
    let old = f.agent.created_at;
    let output = |seed: &str| -> String {
        (0..400)
            .map(|n| format!("{seed} output line {n}\n"))
            .collect()
    };
    let result = |text: String, agent: AgentId, run: RunId| ImportedEvent {
        id: EventId::new(),
        at: old,
        draft: EventDraft::new(
            Actor::System,
            EventKind::ToolSucceeded {
                call: ToolCallId::new(),
                outcome: ToolOutcome::ok(text),
            },
        )
        .agent(agent)
        .run(run),
    };
    let other_run = RunId::new();
    f.store
        .import(
            vec![
                result(output("own"), f.agent.id, f.agent.run),
                result(output("shared"), f.agent.id, f.agent.run),
                result(output("shared"), AgentId::new(), other_run),
            ],
            vec![],
        )
        .expect("tool results");
    let blobs = |store: &SqliteStore| -> i64 {
        store
            .conn
            .lock()
            .query_row("SELECT COUNT(*) FROM event_blobs", [], |row| row.get(0))
            .expect("count")
    };
    assert_eq!(blobs(&f.store), 2);
    let preview = f
        .store
        .preview_run_history(f.agent.run, f.cutoff)
        .expect("preview")
        .expect("eligible");
    assert_eq!(
        preview.decision,
        aether_core::retention::RunRetentionDecision::Eligible,
        "{preview:?}"
    );
    assert_eq!(preview.events, 3);

    let verdict = f
        .store
        .expire_run_history(f.agent.run, f.cutoff, &f.gate.hold())
        .expect("expire");
    assert!(matches!(verdict, RunExpiry::Expired { events: 3, .. }));
    assert_eq!(
        blobs(&f.store),
        1,
        "the shared output stays for the other run"
    );
    let kept = f
        .store
        .events(0, 10, &EventFilter::for_run(other_run))
        .expect("other run");
    assert!(matches!(&kept[0].kind,
        EventKind::ToolSucceeded { outcome, .. } if outcome.content == output("shared")));
}
