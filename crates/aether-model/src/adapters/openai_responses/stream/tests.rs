use super::*;
use crate::adapters::streaming::mapped_stream;
use crate::client::collect;
use serde_json::json;

fn ev(name: &str, v: Value) -> SseEvent {
    SseEvent {
        event: Some(name.to_owned()),
        data: v.to_string(),
        id: None,
    }
}

#[tokio::test]
async fn text_reasoning_and_usage_assemble() {
    let events = vec![
        ev(
            "response.created",
            json!({"type":"response.created","response":{"id":"resp_1","model":"gpt-5"}}),
        ),
        ev(
            "response.output_item.added",
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1"}}),
        ),
        ev(
            "response.reasoning_summary_text.delta",
            json!({"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"weighing it"}),
        ),
        ev(
            "response.output_item.done",
            json!({"type":"response.output_item.done","output_index":0}),
        ),
        ev(
            "response.content_part.added",
            json!({"type":"response.content_part.added","output_index":1,"content_index":0,"part":{"type":"output_text"}}),
        ),
        ev(
            "response.output_text.delta",
            json!({"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"Hello, "}),
        ),
        ev(
            "response.output_text.delta",
            json!({"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"world."}),
        ),
        ev(
            "response.completed",
            json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","usage":{"input_tokens":30,"output_tokens":12,"input_tokens_details":{"cached_tokens":10,"cache_write_tokens":5},"output_tokens_details":{"reasoning_tokens":4}}}}),
        ),
    ];
    let resp = collect(mapped_stream(events, OpenAiResponsesMapper::new()), |_| {})
        .await
        .expect("collect");
    assert_eq!(resp.provider_message_id.as_deref(), Some("resp_1"));
    assert_eq!(resp.text(), "Hello, world.");
    assert_eq!(resp.stop_reason, Some(StopReason::EndTurn));
    assert_eq!(resp.usage.input_tokens, 15);
    assert_eq!(resp.usage.cache_read_tokens, 10);
    assert_eq!(resp.usage.cache_write_tokens, 5);
    assert_eq!(resp.usage.context_tokens(), 30);
    assert_eq!(resp.usage.output_tokens, 12);
    assert_eq!(resp.usage.reasoning_tokens, Some(4));
    assert!(
        matches!(&resp.content[0], aether_core::model::ContentBlock::Thinking { text, .. } if text == "weighing it")
    );
}

#[tokio::test]
async fn tool_call_arguments_assemble() {
    let events = vec![
        ev(
            "response.created",
            json!({"type":"response.created","response":{"id":"resp_2","model":"gpt-5"}}),
        ),
        ev(
            "response.output_item.added",
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_abc","name":"get_weather"}}),
        ),
        ev(
            "response.function_call_arguments.delta",
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"loc"}),
        ),
        ev(
            "response.function_call_arguments.delta",
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"ation\":\"Paris\"}"}),
        ),
        ev(
            "response.output_item.done",
            json!({"type":"response.output_item.done","output_index":0}),
        ),
        ev(
            "response.completed",
            json!({"type":"response.completed","response":{"id":"resp_2","status":"completed","usage":{"input_tokens":5,"output_tokens":9}}}),
        ),
    ];
    let resp = collect(mapped_stream(events, OpenAiResponsesMapper::new()), |_| {})
        .await
        .expect("collect");
    assert_eq!(
        resp.tool_uses().collect::<Vec<_>>(),
        vec![("call_abc", "get_weather", &json!({"location": "Paris"}))]
    );
    assert_eq!(resp.stop_reason, Some(StopReason::ToolUse));
}

#[tokio::test]
async fn a_refusal_part_stops_the_turn_as_a_refusal() {
    let events = vec![
        ev(
            "response.created",
            json!({"type":"response.created","response":{"id":"r","model":"gpt-5"}}),
        ),
        ev(
            "response.content_part.added",
            json!({"type":"response.content_part.added","output_index":0,"content_index":0,"part":{"type":"refusal"}}),
        ),
        ev(
            "response.refusal.delta",
            json!({"type":"response.refusal.delta","output_index":0,"content_index":0,"delta":"I can't help with that."}),
        ),
        ev(
            "response.completed",
            json!({"type":"response.completed","response":{"id":"r","status":"completed"}}),
        ),
    ];
    let resp = collect(mapped_stream(events, OpenAiResponsesMapper::new()), |_| {})
        .await
        .expect("collect");
    assert_eq!(
        resp.stop_reason,
        Some(StopReason::Refusal {
            category: Some("refusal".into())
        })
    );
    assert_eq!(resp.text(), "I can't help with that.");
}

#[tokio::test]
async fn incomplete_and_failed_map_to_reason_and_error() {
    let events = vec![
        ev(
            "response.created",
            json!({"type":"response.created","response":{"id":"r","model":"gpt-5"}}),
        ),
        ev(
            "response.incomplete",
            json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}),
        ),
    ];
    let resp = collect(mapped_stream(events, OpenAiResponsesMapper::new()), |_| {})
        .await
        .expect("collect");
    assert_eq!(resp.stop_reason, Some(StopReason::MaxTokens));

    let events = vec![ev(
        "response.failed",
        json!({"type":"response.failed","response":{"error":{"code":"rate_limit_exceeded","message":"Rate limit reached"}}}),
    )];
    let err = collect(mapped_stream(events, OpenAiResponsesMapper::new()), |_| {})
        .await
        .unwrap_err();
    assert_eq!(err.class, ModelErrorClass::RateLimit);
    assert_eq!(err.provider_code.as_deref(), Some("rate_limit_exceeded"));
}

/// The shape the Responses API actually sends for an internal fault: a
/// `type`, no `code`, and a message that matches no substring rule. It
/// must still be retryable, or the turn neither retries nor falls back.
#[tokio::test]
async fn an_untyped_server_failure_is_retryable_and_keeps_its_usage() {
    let events = vec![
        ev(
            "response.created",
            json!({"type":"response.created","response":{"id":"r","model":"gpt-5"}}),
        ),
        ev(
            "response.output_text.delta",
            json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"Half an ans"}),
        ),
        ev(
            "response.failed",
            json!({"type":"response.failed","response":{"status":"failed","usage":{"input_tokens":30,"output_tokens":12,"input_tokens_details":{"cached_tokens":10}},"error":{"type":"server_error","message":"An internal error occurred"}}}),
        ),
    ];
    let failure =
        crate::client::collect_partial(mapped_stream(events, OpenAiResponsesMapper::new()), |_| {})
            .await
            .expect_err("a failed response is not an answer");
    assert_eq!(failure.error.class, ModelErrorClass::Server);
    assert!(failure.error.is_retryable());
    // `param` is not a code, and this error has none.
    assert_eq!(failure.error.provider_code, None);
    // The tokens the failed turn burned are still accounted for.
    assert_eq!(failure.partial.usage.input_tokens, 20);
    assert_eq!(failure.partial.usage.cache_read_tokens, 10);
    assert_eq!(failure.partial.usage.output_tokens, 12);
    assert_eq!(failure.partial.text(), "Half an ans");
}

/// A stream cut at an event boundary reached no `response.completed`, so
/// the mapper has positive evidence the answer never finished. Reporting
/// EndTurn there would keep a truncated answer as a finished turn and skip
/// both the retry and the fallback chain.
#[tokio::test]
async fn a_stream_cut_at_an_event_boundary_is_interrupted_not_a_finished_turn() {
    let events = vec![
        ev(
            "response.created",
            json!({"type":"response.created","response":{"id":"r","model":"gpt-5"}}),
        ),
        ev(
            "response.output_text.delta",
            json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"half"}),
        ),
    ];
    let failure =
        crate::client::collect_partial(mapped_stream(events, OpenAiResponsesMapper::new()), |_| {})
            .await
            .expect_err("a cut stream is not a finished turn");
    assert_eq!(failure.error.class, ModelErrorClass::Network);
    assert!(failure.error.is_retryable());
    // What did arrive is still kept, so the retry has the context.
    assert_eq!(failure.partial.text(), "half");
    assert_eq!(failure.partial.stop_reason, None);
}

fn opaque_item(id: &str) -> Value {
    json!({
        "type": "reasoning",
        "id": id,
        "encrypted_content": format!("opaque_fixture_{id}"),
        "summary": [{"type": "summary_text", "text": "fixture reasoning"}],
        "status": "completed"
    })
}

#[test]
fn nested_sse_error_keeps_its_class_with_replay_redaction() {
    let mut mapper = OpenAiResponsesMapper::replaying(true);
    let error = mapper
        .map(&ev(
            "error",
            json!({"type": "error", "error": {
                "code": "rate_limit_exceeded", "message": "rejected rs_private"
            }}),
        ))
        .unwrap_err();
    assert_eq!(error.class, ModelErrorClass::RateLimit);
    assert!(error.is_retryable());
    assert!(!error.message.contains("rs_private"));
    assert_eq!(error.provider_code, None);
}

#[test]
fn failed_response_classifies_a_string_error() {
    let mut mapper = OpenAiResponsesMapper::replaying(true);
    mapper
        .map(&ev(
            "response.failed",
            json!({"response": {"error": "server_error"}}),
        ))
        .unwrap();
    let error = mapper.finish().unwrap_err();
    assert_eq!(error.class, ModelErrorClass::Server);
    assert!(error.is_retryable());
    assert!(!error.message.contains("server_error"));
}

#[test]
fn flat_sse_error_keeps_its_class_and_public_fields() {
    let mut mapper = OpenAiResponsesMapper::new();
    let error = mapper
        .map(&ev(
            "error",
            json!({"type": "error", "code": "rate_limit_exceeded", "message": "Try again."}),
        ))
        .unwrap_err();
    assert_eq!(error.class, ModelErrorClass::RateLimit);
    assert_eq!(error.message, "Try again.");
    assert_eq!(error.provider_code.as_deref(), Some("rate_limit_exceeded"));
}

#[test]
fn named_sse_error_uses_the_payload_type_as_the_error_class() {
    let mut mapper = OpenAiResponsesMapper::new();
    let error = mapper
        .map(&ev(
            "error",
            json!({"type": "server_error", "message": "Try again."}),
        ))
        .unwrap_err();
    assert_eq!(error.class, ModelErrorClass::Server);
    assert_eq!(error.message, "Try again.");
}

#[test]
fn an_unnamed_sse_event_can_carry_an_error_envelope() {
    let mut mapper = OpenAiResponsesMapper::new();
    let error = mapper
        .map(&SseEvent {
            data: json!({"error": "server_error"}).to_string(),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(error.class, ModelErrorClass::Server);
    assert!(error.is_retryable());
}

#[test]
fn sse_classification_sees_fields_beyond_the_public_limits() {
    for data in [
        json!({"message": format!("{} server_error", "x ".repeat(1100))}),
        json!({"code": format!("{}server_error", "x".repeat(210))}),
    ] {
        let mut mapper = OpenAiResponsesMapper::new();
        let error = mapper.map(&ev("error", data)).unwrap_err();
        assert_eq!(error.class, ModelErrorClass::Server);
        assert!(error.is_retryable());
        assert!(!error.message.contains("server_error"));
        assert!(
            !error
                .provider_code
                .as_deref()
                .unwrap_or("")
                .contains("server_error")
        );
    }
}

#[test]
fn uninformative_nested_errors_use_the_outer_error_signals() {
    for (message, expected) in [
        ("rate limit reached", ModelErrorClass::RateLimit),
        ("server_error", ModelErrorClass::Server),
        ("context window exceeded", ModelErrorClass::ContextLimit),
        ("insufficient_quota", ModelErrorClass::QuotaExhausted),
    ] {
        for detail in [json!("failure"), json!({"message": "Something went wrong"})] {
            let data = json!({"message": message, "error": detail});
            let error = OpenAiResponsesMapper::new()
                .map(&ev("error", data.clone()))
                .unwrap_err();
            assert_eq!(error.class, expected, "{data}");
            assert_eq!(error.message, message);

            let mut mapper = OpenAiResponsesMapper::replaying(true);
            mapper
                .map(&ev("response.failed", json!({"response": {"error": data}})))
                .unwrap();
            let error = mapper.finish().unwrap_err();
            assert_eq!(error.class, expected, "{data}");
            assert!(!error.message.contains(message));
        }
    }
}

#[test]
fn a_wrapped_api_error_is_a_retryable_server_error_like_a_flat_one() {
    for payload in [
        json!({"type": "api_error", "message": "oops"}),
        json!({"type": "error", "error": {"type": "api_error", "message": "oops"}}),
    ] {
        let error = OpenAiResponsesMapper::new()
            .map(&ev("error", payload.clone()))
            .unwrap_err();
        assert_eq!(error.class, ModelErrorClass::Server, "{payload}");
        assert!(error.is_retryable(), "{payload}");
    }
}

#[test]
fn mixed_level_error_signals_keep_classifier_precedence() {
    for (payload, expected) in [
        (
            json!({"code": "insufficient_quota", "error": {
                "type": "rate_limit_error", "message": "Try again later"
            }}),
            ModelErrorClass::QuotaExhausted,
        ),
        (
            json!({"code": "invalid_api_key", "error": {"type": "invalid_request_error"}}),
            ModelErrorClass::Auth,
        ),
        (
            json!({"type": "authentication_error", "error": "insufficient_quota"}),
            ModelErrorClass::Auth,
        ),
        (
            json!({"code": "insufficient_quota", "error": {
                "type": "rate_limit_error", "code": "slow_down"
            }}),
            ModelErrorClass::QuotaExhausted,
        ),
        (
            json!({"message": "context window exceeded", "error": {
                "type": "rate_limit_error", "message": "Try again later"
            }}),
            ModelErrorClass::ContextLimit,
        ),
    ] {
        let error = OpenAiResponsesMapper::new()
            .map(&ev("error", payload.clone()))
            .unwrap_err();
        assert_eq!(error.class, expected, "{payload}");
        assert!(!error.is_retryable(), "{payload}");
    }
}

#[test]
fn conflicting_terminal_items_invalidate_completion_receipts() {
    let completed = opaque_item("rs_completed");
    let mut receipt = completed.clone();
    receipt.as_object_mut().unwrap().remove("encrypted_content");
    let mut replacement = opaque_item("rs_replacement");
    replacement.as_object_mut().unwrap().remove("status");
    let mut replacement_without_ciphertext = replacement.clone();
    replacement_without_ciphertext
        .as_object_mut()
        .unwrap()
        .remove("encrypted_content");

    for (done, terminal) in [
        (receipt, replacement.clone()),
        (completed.clone(), replacement),
        (completed.clone(), replacement_without_ciphertext),
        (completed, json!({"type": "message", "id": "msg_final"})),
    ] {
        let mut mapper = OpenAiResponsesMapper::new();
        mapper
            .map(&ev(
                "response.output_item.done",
                json!({"output_index": 0, "item": done}),
            ))
            .unwrap();
        assert!(!format!("{mapper:?}").contains("rs_completed"));
        let events = mapper
            .map(&ev(
                "response.incomplete",
                json!({"response": {
                    "incomplete_details": {"reason": "max_output_tokens"},
                    "output": [terminal]
                }}),
            ))
            .unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Stop {
                reason: StopReason::MaxTokens
            }
        )));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, StreamEvent::ResponsesOutputOrder { .. })),
            "{terminal}"
        );
    }
}

#[tokio::test]
async fn reasoning_replay_follows_output_order_and_preserves_the_wire_items() {
    use crate::adapters::openai_responses::{Dialect, request};
    use aether_core::model::{CapabilityProfile, Message, ModelRef, ModelRequest, ThinkingSupport};

    let first = opaque_item("rs_fixture_first");
    let mut last = opaque_item("rs_fixture_last");
    last.as_object_mut().unwrap().remove("status");
    let events = vec![
        ev(
            "response.output_item.added",
            json!({
                "output_index": 2, "item": {"type": "function_call", "call_id": "call_1", "name": "echo"}
            }),
        ),
        ev(
            "response.output_text.delta",
            json!({"output_index": 1, "delta": "Checking."}),
        ),
        ev(
            "response.output_item.done",
            json!({"output_index": 0, "item": first}),
        ),
        ev(
            "response.completed",
            json!({"response": {"output": [
                first, {"type": "message"}, {"type": "function_call"}, last,
                {"type": "reasoning", "id": "rs_unusable"}
            ]}}),
        ),
    ];
    let response =
        crate::client::collect_partial(mapped_stream(events, OpenAiResponsesMapper::new()), |_| {})
            .await
            .unwrap();
    assert_eq!(response.text(), "Checking.");
    assert!(!format!("{response:?}").contains("rs_fixture_"));
    let req = ModelRequest::new(
        ModelRef::new("openai-responses", "fixture"),
        vec![
            Message::user_text("Check this"),
            Message::assistant_blocks(response.content),
            Message::user_blocks(vec![aether_core::model::ContentBlock::tool_result_text(
                "call_1", "ok", false,
            )]),
        ],
    );
    let profile = CapabilityProfile {
        thinking: ThinkingSupport::Adaptive,
        ..Default::default()
    };
    for dialect in [Dialect::OpenAi, Dialect::Codex] {
        let body = request::build(&req, &profile, dialect);
        assert_eq!(body["store"], false);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(
            body["input"],
            json!([
                {"role": "user", "content": [{"type": "input_text", "text": "Check this"}]},
                first,
                {"role": "assistant", "content": [{"type": "output_text", "text": "Checking."}]},
                {"type": "function_call", "call_id": "call_1", "name": "echo", "arguments": "{}"},
                last,
                {"type": "function_call_output", "call_id": "call_1", "output": "ok"}
            ])
        );
    }
}

#[test]
fn malformed_and_failed_stream_diagnostics_exclude_opaque_items() {
    let mut mapper = OpenAiResponsesMapper::new();
    let item = opaque_item("rs_fixture_private");
    mapper
        .map(&ev(
            "response.output_item.done",
            json!({"output_index": 0, "item": item}),
        ))
        .unwrap();
    let malformed = SseEvent {
        data: format!("{} malformed", item),
        ..Default::default()
    };
    let malformed = mapper.map(&malformed).unwrap_err();
    assert!(!malformed.message.contains("rs_fixture_private"));
    let failure = mapper
        .map(&ev(
            "error",
            json!({
                "message": format!("rejected: {}", item),
                "code": "rate_limit_exceeded"
            }),
        ))
        .unwrap_err();
    assert_eq!(failure.class, ModelErrorClass::RateLimit);
    assert!(!format!("{failure:?}").contains("rs_fixture_private"));
}

#[tokio::test]
async fn first_turn_errors_keep_reasoning_out_of_diagnostics_before_item_completion() {
    let id = "rs_fixture_private";
    let item = opaque_item(id);
    let events = [
        vec![
            ev(
                "response.output_item.added",
                json!({"output_index": 0, "item": {"type": "reasoning", "id": id}}),
            ),
            ev(
                "error",
                json!({"message": format!("rejected {id}"), "code": "rate_limit_exceeded"}),
            ),
        ],
        vec![ev(
            "response.failed",
            json!({"response": {
                "output": [item],
                "error": {"message": format!("rejected {item}"), "type": "rate_limit_error"}
            }}),
        )],
    ];
    for events in events {
        let stream = mapped_stream(events, OpenAiResponsesMapper::new());
        let failure = crate::client::collect_partial(stream, |_| {})
            .await
            .unwrap_err();
        assert_eq!(failure.error.class, ModelErrorClass::RateLimit);
        assert!(!failure.error.message.contains(id));
        assert!(!failure.error.message.contains("opaque_fixture"));
        assert!(!failure.partial.content.iter().any(|block| matches!(
            block,
            aether_core::model::ContentBlock::ResponsesReasoning(_)
        )));
    }
}

#[test]
fn an_unknown_incomplete_reason_cannot_echo_the_opaque_item() {
    let item = opaque_item("rs_fixture_private");
    let mut mapper = OpenAiResponsesMapper::new();
    let events = mapper
        .map(&ev(
            "response.incomplete",
            json!({"response": {
                "output": [item],
                "incomplete_details": {"reason": format!("incomplete {item}")}
            }}),
        ))
        .unwrap();
    assert!(events.iter().any(|event| matches!(
        event,
        StreamEvent::Stop { reason: StopReason::Other { value } } if value == "incomplete"
    )));
    assert!(!format!("{events:?}").contains("rs_fixture_private"));
}

#[test]
fn an_outer_auth_type_outranks_a_nested_rate_limit_with_and_without_redaction() {
    let failed = json!({"response": {"error": {
        "type": "authentication_error", "message": "Key rejected",
        "error": {"type": "rate_limit_error", "message": "Try again later"}
    }}});
    for replaying in [false, true] {
        let mut mapper = OpenAiResponsesMapper::replaying(replaying);
        mapper.map(&ev("response.failed", failed.clone())).unwrap();
        let error = mapper.finish().unwrap_err();
        assert_eq!(error.class, ModelErrorClass::Auth, "replaying={replaying}");
        assert!(!error.is_retryable(), "replaying={replaying}");
        assert_eq!(error.message.contains("Key rejected"), !replaying);
    }
}

#[test]
fn an_outer_quota_code_outranks_a_nested_rate_limit_on_http_429() {
    let body = json!({"code": "insufficient_quota", "error": {
        "type": "rate_limit_error", "message": "Try again later"
    }});
    let error =
        crate::http::map_http_error(429, &reqwest::header::HeaderMap::new(), &body.to_string());
    assert_eq!(error.class, ModelErrorClass::QuotaExhausted);
    assert!(!error.is_retryable());
    let redacted = super::super::redact_replay_error(error);
    assert_eq!(redacted.class, ModelErrorClass::QuotaExhausted);
    assert!(!redacted.is_retryable());
    assert!(!redacted.message.contains("Try again later"));
}

#[tokio::test]
async fn the_public_collect_flow_cannot_carry_reasoning_to_another_model() {
    use crate::adapters::openai_responses::{Dialect, request};
    use aether_core::model::{CapabilityProfile, Message, ModelRef, ModelRequest, ThinkingSupport};

    let item = opaque_item("rs_fixture_private");
    let events = || {
        vec![
            ev(
                "response.output_text.delta",
                json!({"output_index": 1, "delta": "Answer."}),
            ),
            ev(
                "response.completed",
                json!({"response": {"output": [item, {"type": "message"}]}}),
            ),
        ]
    };
    let collected = collect(
        mapped_stream(events(), OpenAiResponsesMapper::new()),
        |_| {},
    )
    .await
    .unwrap();
    let partial = crate::client::collect_partial(
        mapped_stream(events(), OpenAiResponsesMapper::new()),
        |_| {},
    )
    .await
    .unwrap();
    assert!(partial.content.iter().any(|block| matches!(
        block,
        aether_core::model::ContentBlock::ResponsesReasoning(_)
    )));
    assert!(serde_json::to_string(&collected).is_ok());
    let profile = CapabilityProfile {
        thinking: ThinkingSupport::Adaptive,
        ..Default::default()
    };
    for message in [collected.as_message(), partial.as_message()] {
        assert_eq!(message.text(), "Answer.");
        let req = ModelRequest::new(
            ModelRef::new("openai-responses", "another-model"),
            vec![
                Message::user_text("Hi"),
                message,
                Message::user_text("More"),
            ],
        );
        let body = request::build(&req, &profile, Dialect::OpenAi).to_string();
        assert!(!body.contains("rs_fixture_private"));
        assert!(!body.contains("opaque_fixture_"));
    }
}
