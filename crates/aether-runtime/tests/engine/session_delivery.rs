use super::*;

#[derive(Clone, Copy)]
pub(super) enum Refusal {
    ClaudeQuota,
    CodexQuota,
    CodexDisconnect,
}

const QUOTA: &str = "You've hit your usage limit. Try again tomorrow.";

pub(super) fn events(
    refusal: Refusal,
    call: usize,
    turn: &EngineTurn,
    tx: &mpsc::Sender<EngineEvent>,
) {
    if call == 1 {
        assert_eq!(turn.session.as_deref(), Some(ORIGINAL));
        assert!(turn.prompt.contains(RESTART_MESSAGE));
        assert!(!turn.images.is_empty());
        if matches!(refusal, Refusal::ClaudeQuota) {
            send_synthetic_refusal(tx, QUOTA);
        } else {
            turn.session_recorder
                .as_ref()
                .unwrap()
                .before_codex_prompt(turn.session.as_deref(), &turn.prompt)
                .unwrap();
            let reason = match refusal {
                Refusal::CodexDisconnect => "stream disconnected before completion",
                _ => QUOTA,
            };
            tx.try_send(EngineEvent::Done(EngineOutcome {
                is_error: true,
                error: Some(reason.into()),
                ..Default::default()
            }))
            .unwrap();
        }
        return;
    }

    let session = if call == 0 || matches!(refusal, Refusal::CodexDisconnect) {
        ORIGINAL
    } else {
        REPLACEMENT
    };
    if call == 2 && matches!(refusal, Refusal::CodexDisconnect) {
        let recorder = turn.session_recorder.as_ref().unwrap();
        assert!(recorder.codex_replay_to_confirm().is_some());
        recorder
            .before_codex_prompt(Some(session), &turn.prompt)
            .unwrap();
    }
    for event in history_with_receipt(session.into(), false) {
        tx.try_send(event).unwrap();
    }
}

async fn run_refusal(
    refusal: Refusal,
    primary: ModelRef,
    fallback: ModelRef,
) -> (tempfile::TempDir, Harness, EngineTurn, EngineTurn) {
    let attachments = tempfile::tempdir().unwrap();
    let (h, mut launches) = restart_harness_with(
        Arc::new(SqliteStore::open_in_memory().unwrap()),
        Mode::RefuseRetained(refusal),
        |config| config.attachment_dir = Some(attachments.path().into()),
    )
    .await;
    let (agent, _) = h
        .runtime
        .create_agent(
            CreateAgentSpec {
                role: "assistant".into(),
                model: Some(primary),
                fallbacks: vec![fallback],
                start: true,
                config: Some(AgentConfig {
                    long_lived: true,
                    interactive: Some(true),
                    approval: ApprovalPolicy::none(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Actor::user(),
        )
        .unwrap();
    let id = agent.id;
    tokio::time::timeout(
        RESTART_WAIT,
        engine_turn(&h, id, "establish the retained thread"),
    )
    .await
    .unwrap();
    assert!(
        launch(&mut launches, "original session")
            .await
            .session
            .is_none()
    );
    crate::attachments::send_screenshot(&h, id, RESTART_MESSAGE);
    let refused = launch(&mut launches, "retained refusal").await;
    let next = launch(&mut launches, "fallback or verification after the refusal").await;
    tokio::time::timeout(
        RESTART_WAIT,
        wait_for(h.store.as_ref(), id, |row| {
            row.stats.turns >= 2 && row.status.kind() == AgentStatusKind::Waiting
        }),
    )
    .await
    .expect("the agent completes its request");
    let row = h.store.agent(id).unwrap().unwrap();
    assert!(h.store.inbox(id, row.inbox_cursor).unwrap().is_empty());
    assert_eq!(h.store.meta(&format!("engine.replay.{id}")).unwrap(), None);
    (attachments, h, refused, next)
}

#[tokio::test]
async fn a_retained_claude_quota_refusal_passes_the_screenshot_to_native_fallback() {
    let (attachments, h, _, fallback) = run_refusal(
        Refusal::ClaudeQuota,
        ModelRef::new("claude-code", "haiku"),
        ModelRef::new("codex", "gpt-6.1-sol"),
    )
    .await;
    assert_eq!(fallback.model.as_deref(), Some("gpt-6.1-sol"));
    assert!(fallback.session.is_none());
    assert!(fallback.prompt.contains(RESTART_MESSAGE));
    crate::attachments::assert_is_the_screenshot(&fallback.images, attachments.path());
    h.runtime.shutdown().await;
}

#[tokio::test]
async fn a_live_retained_codex_failure_falls_back_or_verifies_before_retry() {
    for refusal in [Refusal::CodexQuota, Refusal::CodexDisconnect] {
        let (attachments, h, refused, next) = run_refusal(
            refusal,
            ModelRef::new("codex", "gpt-6.1-sol"),
            ModelRef::new("claude-code", "haiku"),
        )
        .await;
        if matches!(refusal, Refusal::CodexDisconnect) {
            assert_eq!(next.session.as_deref(), Some(ORIGINAL));
            let digest = aether_core::agent::EngineSentLayers::digest(&refused.prompt);
            assert_eq!(
                next.session_recorder
                    .as_ref()
                    .unwrap()
                    .codex_replay_to_confirm(),
                Some(digest.as_str())
            );
            assert!(!next.prompt.contains(RESTART_MESSAGE));
            assert!(next.images.is_empty());
        } else {
            assert_eq!(next.model.as_deref(), Some("claude-haiku-5-5"));
            assert!(next.session.is_none());
            assert!(next.prompt.contains(RESTART_MESSAGE));
            crate::attachments::assert_is_the_screenshot(&next.images, attachments.path());
        }
        h.runtime.shutdown().await;
    }
}
