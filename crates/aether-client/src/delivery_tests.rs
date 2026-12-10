#![allow(clippy::expect_used, clippy::panic)]
use super::*;
use crate::{Client, Transport, outbox::Outbox};
use serde_json::json;
use std::collections::BTreeSet;

fn commands() -> Vec<Command> {
    let agent = aether_core::id::AgentId::new();
    let schedule = aether_core::id::ScheduleId::new();
    let approval = aether_core::id::ApprovalId::new();
    let wires = [
        json!({"cmd":"create_agent", "role":"worker"}),
        json!({"cmd":"create_task", "objective":"ship"}),
        json!({"cmd":"send_message", "to":agent, "content":"hi"}),
        json!({"cmd":"reply_to_question", "to":agent, "question_seq":1, "content":"yes"}),
        json!({"cmd":"trigger", "agent":agent, "source":"test"}),
        json!({"cmd":"create_schedule", "spec": {"name":"timer", "target":agent, "recurrence":{"kind":"interval", "seconds":60}, "missed":"skip", "busy":"skip", "payload":null, "max_deliveries":null}}),
        json!({"cmd":"restart", "agent":agent}),
        json!({"cmd":"wake", "agent":agent}),
        json!({"cmd":"resolve_approval", "id":approval, "decision":"approved"}),
        json!({"cmd":"cancel", "agent":agent}),
        json!({"cmd":"interrupt", "agent":agent}),
        json!({"cmd":"pause", "agent":agent}),
        json!({"cmd":"resume", "agent":agent}),
        json!({"cmd":"archive", "target":"all_finished"}),
        json!({"cmd":"update_agent", "id":agent, "patch":{}}),
        json!({"cmd":"set_approvals", "agent":agent, "policy": aether_core::agent::ApprovalPolicy::default()}),
        json!({"cmd":"update_schedule", "id":schedule, "action":"pause"}),
        json!({"cmd":"create_memory", "spec":{"text":"remember", "kind":"fact", "scope":{"scope":"global"}}}),
        json!({"cmd":"record_memory_feedback", "memory":aether_core::id::MemoryId::new(),
            "task":aether_core::id::TaskId::new(), "verdict":"helped", "evidence":"review", "reason":"Verified"}),
        json!({"cmd":"add_approval_rule", "decision":"approved", "match":{}, "scope":{"scope":"everywhere"}}),
    ];
    wires
        .into_iter()
        .map(|wire| {
            serde_json::from_value(wire.clone()).unwrap_or_else(|error| panic!("{wire}: {error}"))
        })
        .collect()
}

#[tokio::test]
async fn every_keyed_schema_command_assigns_preserves_and_records_its_key() {
    let schema = aether_protocol::schema::schema();
    let variants = schema["$defs"]["ClientFrame"]["oneOf"]
        .as_array()
        .expect("variants");
    let expected: BTreeSet<_> = variants
        .iter()
        .filter(|variant| {
            let body = match variant["$ref"].as_str() {
                Some(reference) => schema
                    .pointer(reference.strip_prefix('#').expect("local reference"))
                    .expect("resolved schema"),
                None => variant,
            };
            body["properties"].get("idempotency_key").is_some()
        })
        .map(|variant| {
            variant["properties"]["cmd"]["const"]
                .as_str()
                .expect("tag")
                .to_owned()
        })
        .collect();
    let commands = commands();
    let actual: BTreeSet<_> = commands.iter().map(Command::name).collect();
    assert!(!expected.is_empty());
    assert_eq!(
        actual, expected,
        "update fixtures for every new keyed command"
    );
    let directory = tempfile::tempdir().expect("directory");
    let outbox = Outbox::open(directory.path().into()).await.expect("outbox");
    for mut command in commands {
        assert!(command.keyed_request().is_none());
        assert!(key_command(&mut command), "{}", command.name());
        let first = command.clone();
        assert!(key_command(&mut command));
        assert_eq!(command, first, "preserve existing keys");
        outbox
            .record(&command, None)
            .await
            .expect("record keyed operation");
    }
    assert_eq!(
        outbox.pending().await.expect("pending").entries.len(),
        expected.len()
    );
}

#[tokio::test]
async fn version_17_only_records_commands_supported_by_that_host() {
    let (transport, _peer) = Transport::memory(4);
    let mut client = Client::from_transport(transport);
    let (cancel, _cancelled) = tokio::sync::oneshot::channel();
    client.carrier = Some(std::sync::Arc::new(crate::ssh::Carrier::test_carrier(
        cancel,
    )));
    let mut welcome = crate::tests::welcome();
    welcome.daemon_protocol_version = Some(17);
    client.welcome = Some(welcome);
    let legacy = [
        "create_agent",
        "create_task",
        "send_message",
        "reply_to_question",
        "trigger",
        "create_schedule",
    ];
    for mut command in commands() {
        key_command(&mut command);
        let supported = legacy.contains(&command.name().as_str());
        assert_eq!(
            client
                .prepare_remote_command(&mut command)
                .expect("prepare"),
            supported
        );
        assert_eq!(
            command.keyed_request().is_some(),
            supported,
            "{}",
            command.name()
        );
    }
}

/// A host one version back ignores `attachments`, so the client refuses
/// there instead of letting the text arrive alone.
#[tokio::test]
async fn a_message_with_images_is_not_sent_to_a_host_that_would_drop_them() {
    let send = |attachments| Command::SendMessage {
        to: aether_core::id::AgentId::new(),
        content: "look".into(),
        subtree: false,
        attachments,
        idempotency_key: None,
    };
    let image = aether_core::attachment::ImageAttachment {
        media_type: "image/png".into(),
        data: "iVBORw0KGgpwaXhlbHM=".into(),
        name: None,
    };
    let (transport, _peer) = Transport::memory(4);
    let mut client = Client::from_transport(transport);
    let mut welcome = crate::tests::welcome();
    welcome.protocol_version = 18;
    welcome.daemon_protocol_version = Some(18);
    client.welcome = Some(welcome);

    let refused = client
        .request(send(vec![image.clone()]))
        .await
        .expect_err("refused before anything is written");
    let crate::ClientError::Protocol(error) = &refused else {
        panic!("a protocol refusal: {refused:?}");
    };
    assert_eq!(error.code, aether_protocol::ErrorCode::Unimplemented);
    assert!(error.message.contains("protocol 19"), "{}", error.message);
    assert!(client.check_images_supported(&send(Vec::new())).is_ok());

    let mut current = crate::tests::welcome();
    current.protocol_version = aether_protocol::PROTOCOL_VERSION;
    current.daemon_protocol_version = Some(aether_protocol::PROTOCOL_VERSION);
    client.welcome = Some(current);
    assert!(client.check_images_supported(&send(vec![image])).is_ok());
}

/// The SSH auto-key on `wake` is dropped only for a host that does not
/// announce `wake_key`; an explicit key there is refused unsent.
#[tokio::test]
async fn a_wake_is_auto_keyed_only_for_a_host_announcing_wake_key() {
    let (transport, _peer) = Transport::memory(4);
    let mut client = Client::from_transport(transport);
    let (cancel, _cancelled) = tokio::sync::oneshot::channel();
    client.carrier = Some(std::sync::Arc::new(crate::ssh::Carrier::test_carrier(
        cancel,
    )));
    let agent = aether_core::id::AgentId::new();
    let wake = |key: Option<&str>| Command::Wake {
        agent,
        message: None,
        idempotency_key: key.map(str::to_owned),
    };
    client.welcome = Some(crate::tests::welcome());
    let mut bare = wake(None);
    let keyed = client.prepare_remote_command(&mut bare).expect("prepare");
    assert!(!keyed && bare.keyed_request().is_none(), "{bare:?}");
    assert!(client.check_introduced(&wake(Some("k"))).is_err());

    let mut welcome = crate::tests::welcome();
    welcome.features = vec![aether_protocol::features::WAKE_KEY.into()];
    client.welcome = Some(welcome);
    let mut bare = wake(None);
    let keyed = client.prepare_remote_command(&mut bare).expect("prepare");
    assert!(keyed && bare.keyed_request().is_some(), "{bare:?}");
}
