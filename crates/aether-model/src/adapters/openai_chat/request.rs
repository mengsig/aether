//! Canonical request → OpenAI Chat Completions body.

use aether_core::model::{
    CapabilityProfile, ContentBlock, Message, MessageRole, ModelRequest, ToolChoice,
    ToolResultBlock,
};
use serde_json::{Value, json};

use crate::adapters::{add_openai_cache, merge_extra_body, openai_system_prompt};
use crate::registry::{Protocol, ProviderFlags};

/// Fail before sending an unsupported GPT-6 tool request; never silently drop
/// tools, lower effort, or switch the operator's configured endpoint.
pub(super) fn validate_tool_compatibility(
    body: &Value,
) -> Result<(), aether_core::model::ModelError> {
    let has_tools = body["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty());
    let incompatible = match body["model"].as_str() {
        // These GPT-6 models have no `none` effort, so Chat tools are never allowed.
        Some(
            "gpt-6.3-astra" | "gpt-6.2-astra" | "gpt-6.2-sol" | "gpt-6-astra" | "gpt-6.1-sol"
            | "gpt-6.1-terra",
        ) => has_tools,
        Some("gpt-6-sol" | "gpt-6-luna") => has_tools && body["reasoning_effort"] != "none",
        _ => false,
    };
    if incompatible {
        return Err(aether_core::model::ModelError::new(
            aether_core::model::ModelErrorClass::InvalidRequest,
            "GPT-6 reasoning with tools requires Responses: use openai-responses/<model> (or codex/<model> for the native harness)",
        ));
    }
    Ok(())
}

#[test]
fn gpt6_chat_tools_require_the_documented_endpoint_or_effort() {
    for model in [
        "gpt-6.3-astra",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "gpt-6-astra",
        "gpt-6.1-sol",
        "gpt-6.1-terra",
        "gpt-6-sol",
        "gpt-6-luna",
    ] {
        for effort in [None, Some("medium"), Some("none")] {
            let mut body = json!({"model": model, "tools": [{"type": "function"}]});
            if let Some(effort) = effort {
                body["reasoning_effort"] = json!(effort);
            }
            assert_eq!(
                validate_tool_compatibility(&body).is_ok(),
                matches!(model, "gpt-6-sol" | "gpt-6-luna") && effort == Some("none"),
                "{model} {effort:?}"
            );
        }
        assert!(validate_tool_compatibility(&json!({"model":model})).is_ok());
    }
    assert!(validate_tool_compatibility(&json!({"model":"gpt-5.6-sol", "tools":[{}]})).is_ok());
}

pub fn build(req: &ModelRequest, profile: &CapabilityProfile, flags: &ProviderFlags) -> Value {
    let (stable, volatile) = openai_system_prompt(req, profile, req.model.provider == "openai");
    let mut body = json!({
        "model": req.model.model,
        "stream": true,
    });
    let obj = body
        .as_object_mut()
        .unwrap_or_else(|| unreachable!("json! object"));

    if flags.stream_options {
        obj.insert("stream_options".into(), json!({"include_usage": true}));
    }

    add_tools(obj, req, profile);
    let explicit = volatile.is_some() && add_openai_cache(obj, &stable, profile);
    let messages = build_messages(req, &stable, volatile.as_deref(), explicit);
    obj.insert("messages".into(), Value::Array(messages));

    if let Some(max) = req.max_output_tokens {
        let key = if flags.max_completion_tokens {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        obj.insert(key.into(), json!(max));
    }
    if let Some(effort) = Protocol::OpenaiChatCompletions.effective_effort(profile, req.effort) {
        obj.insert("reasoning_effort".into(), json!(effort.as_str()));
    }
    if let Some(t) = req.temperature {
        obj.insert("temperature".into(), json!(t));
    }
    if !req.stop_sequences.is_empty() {
        obj.insert("stop".into(), json!(req.stop_sequences));
    }
    if let Some(user) = req.metadata.get("user_id") {
        obj.insert("user".into(), json!(user));
    }

    for (key, value) in &req.extensions {
        match key.as_str() {
            "openai.extra_body" => {
                if let Some(extra) = value.as_object() {
                    merge_extra_body(obj, extra, &["model", "stream", "messages"]);
                }
            }
            other if other.starts_with("openai.") => {
                tracing::warn!(extension = other, "ignoring unknown openai extension");
            }
            _ => {}
        }
    }

    body
}

fn add_tools(
    obj: &mut serde_json::Map<String, Value>,
    req: &ModelRequest,
    profile: &CapabilityProfile,
) {
    if req.tools.is_empty() {
        return;
    }
    let tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| {
            let mut function = json!({
                "name": t.name,
                "description": t.description,
                "parameters": t.input_schema,
            });
            if t.strict && profile.strict_tools {
                function["strict"] = Value::Bool(true);
            }
            json!({"type": "function", "function": function})
        })
        .collect();
    obj.insert("tools".into(), Value::Array(tools));
    obj.insert(
        "tool_choice".into(),
        match req.tool_choice {
            ToolChoice::Auto => json!("auto"),
            ToolChoice::None => json!("none"),
        },
    );
    if !profile.parallel_tools {
        obj.insert("parallel_tool_calls".into(), Value::Bool(false));
    }
    debug_assert_eq!(
        obj.get("tools").and_then(Value::as_array).map(Vec::len),
        Some(req.tools.len())
    );
    debug_assert_eq!(
        obj["tools"][0]["function"]["name"].as_str(),
        req.tools.first().map(|tool| tool.name.as_str())
    );
}

fn build_messages(
    req: &ModelRequest,
    stable: &str,
    volatile: Option<&str>,
    explicit: bool,
) -> Vec<Value> {
    let mut out = Vec::with_capacity(req.messages.len() + 2);
    debug_assert!(!explicit || !stable.is_empty());
    if !stable.is_empty() {
        let content = if explicit {
            json!([{"type": "text", "text": stable, "prompt_cache_breakpoint": {"mode": "explicit"}}])
        } else {
            json!(stable)
        };
        out.push(json!({"role": "system", "content": content}));
    }
    if let Some(volatile) = volatile.filter(|text| !text.is_empty()) {
        out.push(json!({"role": "system", "content": volatile}));
    }
    debug_assert!(!explicit || out[0]["content"].is_array());
    for msg in &req.messages {
        match msg.role {
            MessageRole::User => push_user(&mut out, msg),
            MessageRole::Assistant => push_assistant(&mut out, msg),
        }
    }
    out
}

/// Tool results become `tool` messages; remaining text and images become
/// one `user` message.
fn push_user(out: &mut Vec<Value>, msg: &Message) {
    let mut parts: Vec<Value> = Vec::new();
    let mut only_text = true;
    for block in &msg.content {
        match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let mut text = content
                    .iter()
                    .filter_map(|c| match c {
                        ToolResultBlock::Text { text } => Some(text.as_str()),
                        ToolResultBlock::Image { .. } => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if *is_error && !text.to_lowercase().starts_with("error") {
                    text = format!("Error: {text}");
                }
                out.push(json!({"role": "tool", "tool_call_id": tool_use_id, "content": text}));
            }
            ContentBlock::Text { text } => {
                if !text.is_empty() {
                    parts.push(json!({"type": "text", "text": text}));
                }
            }
            ContentBlock::Image { media_type, data } => {
                only_text = false;
                parts.push(json!({
                    "type": "image_url",
                    "image_url": {"url": format!("data:{media_type};base64,{data}")}
                }));
            }
            // Inlined by the runtime before a request; see the Anthropic adapter.
            ContentBlock::ImageRef(image) => {
                parts.push(json!({"type": "text", "text": image.label()}));
            }
            ContentBlock::Thinking { .. }
            | ContentBlock::ResponsesReasoning(_)
            | ContentBlock::ToolUse { .. }
            | ContentBlock::Compaction { .. } => {}
        }
    }
    if parts.is_empty() {
        return;
    }
    let content = if only_text {
        let joined = parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        json!(joined)
    } else {
        Value::Array(parts)
    };
    out.push(json!({"role": "user", "content": content}));
}

fn push_assistant(out: &mut Vec<Value>, msg: &Message) {
    let mut text = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Text { text: t } => text.push_str(t),
            ContentBlock::ToolUse { id, name, input } => tool_calls.push(json!({
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": input.to_string()}
            })),
            // Reasoning cannot be replayed portably across OpenAI-compatible servers.
            ContentBlock::Thinking { .. }
            | ContentBlock::ResponsesReasoning(_)
            | ContentBlock::ToolResult { .. }
            | ContentBlock::Image { .. }
            | ContentBlock::ImageRef(_)
            | ContentBlock::Compaction { .. } => {}
        }
    }
    if text.is_empty() && tool_calls.is_empty() {
        return;
    }
    let mut m = json!({"role": "assistant"});
    m["content"] = if text.is_empty() {
        Value::Null
    } else {
        json!(text)
    };
    if !tool_calls.is_empty() {
        m["tool_calls"] = Value::Array(tool_calls);
    }
    out.push(m);
}

#[cfg(test)]
mod tests {
    use super::*;
    use aether_core::model::{Effort, ModelRef, SystemBlock, ToolSpec};
    use pretty_assertions::assert_eq;

    #[test]
    fn upper_efforts_send_high_only_on_effort_models() {
        let mut req = ModelRequest::new(ModelRef::new("openai", "sol"), vec![]);
        let plain = CapabilityProfile::default();
        let profile = CapabilityProfile {
            effort: true,
            ..Default::default()
        };
        let flags = ProviderFlags::default();
        for level in [Effort::XHigh, Effort::Max] {
            req.effort = Some(level);
            assert_eq!(build(&req, &profile, &flags)["reasoning_effort"], "high");
            assert!(
                build(&req, &plain, &flags)
                    .get("reasoning_effort")
                    .is_none()
            );
        }
    }

    #[test]
    fn request_shape_with_tools_and_results() {
        let mut req = ModelRequest::new(
            ModelRef::new("openai", "gpt-5"),
            vec![
                Message::user_text("hi"),
                Message::assistant_blocks(vec![
                    ContentBlock::text("checking"),
                    ContentBlock::ToolUse {
                        id: "call_1".into(),
                        name: "echo".into(),
                        input: json!({"x": 1}),
                    },
                ]),
                Message::user_blocks(vec![
                    ContentBlock::tool_result_text("call_1", "boom", true),
                    ContentBlock::text("continue"),
                ]),
            ],
        );
        req.system = vec![SystemBlock {
            text: "sys".into(),
            cache: true,
        }];
        req.tools = vec![ToolSpec {
            name: "echo".into(),
            description: "Echo".into(),
            input_schema: json!({"type": "object"}),
            strict: false,
        }];
        req.effort = Some(Effort::Max);
        req.max_output_tokens = Some(500);
        req.extensions
            .insert("openai.extra_body".into(), json!({"top_p": 0.9}));
        let profile = CapabilityProfile {
            effort: true,
            ..Default::default()
        };
        let flags = ProviderFlags {
            max_completion_tokens: true,
            ..Default::default()
        };
        let body = build(&req, &profile, &flags);
        let expected = json!({
            "model": "gpt-5",
            "stream": true,
            "stream_options": {"include_usage": true},
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "checking", "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "echo", "arguments": "{\"x\":1}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": "Error: boom"},
                {"role": "user", "content": "continue"}
            ],
            "tools": [{"type": "function", "function": {"name": "echo", "description": "Echo", "parameters": {"type": "object"}}}],
            "tool_choice": "auto",
            "max_completion_tokens": 500,
            "reasoning_effort": "high",
            "top_p": 0.9
        });
        assert_eq!(body, expected);
    }

    #[test]
    fn chat_cache_key_and_system_prefix_exclude_the_live_system_message() {
        let mut req = ModelRequest::new(
            ModelRef::new("openai", "gpt-4o"),
            vec![Message::user_text("Hello")],
        );
        req.system = vec![
            SystemBlock {
                text: "Stable assignment".into(),
                cache: true,
            },
            SystemBlock {
                text: "Turn 1".into(),
                cache: false,
            },
        ];
        let profile = CapabilityProfile {
            prompt_caching: true,
            ..Default::default()
        };
        let flags = ProviderFlags::default();
        let first = build(&req, &profile, &flags);
        req.system[1].text = "Turn 2".into();
        let second = build(&req, &profile, &flags);
        assert_eq!(first["messages"][0], second["messages"][0]);
        assert_eq!(
            second["messages"][0],
            json!({"role":"system", "content":"Stable assignment"})
        );
        assert_eq!(
            second["messages"][1],
            json!({"role":"system", "content":"Turn 2"})
        );
        assert_eq!(second["messages"][2]["role"], "user");
        assert!(first["prompt_cache_key"].is_string());
        assert_eq!(first["prompt_cache_key"], second["prompt_cache_key"]);

        req.model.provider = "compatible".into();
        let compatible = build(&req, &profile, &flags);
        assert!(compatible.get("prompt_cache_key").is_none());
        assert_eq!(
            compatible["messages"][0]["content"],
            "Stable assignment\n\nTurn 2"
        );
        assert_eq!(compatible["messages"][1]["role"], "user");
    }

    #[test]
    fn chat_marks_the_stable_text_part_on_explicit_cache_models() {
        let model = ModelRef::new("openai", "gpt-6-luna");
        let profile = crate::Registry::builtin()
            .resolve(&model)
            .unwrap()
            .model
            .capabilities;
        let mut req = ModelRequest::new(model, vec![Message::user_text("First inbox message")]);
        req.system = vec![
            SystemBlock {
                text: "Stable assignment".into(),
                cache: true,
            },
            SystemBlock {
                text: "Turn 1".into(),
                cache: false,
            },
        ];
        let flags = ProviderFlags::default();
        let first = build(&req, &profile, &flags);
        req.system[1].text = "Turn 2".into();
        req.messages[0] = Message::user_text("Second inbox message");
        let next = build(&req, &profile, &flags);

        assert_eq!(next["prompt_cache_options"], json!({"mode": "explicit"}));
        assert!(first["prompt_cache_key"].is_string());
        assert_eq!(first["prompt_cache_key"], next["prompt_cache_key"]);
        assert_eq!(first["messages"][0], next["messages"][0]);
        assert_eq!(
            next["messages"][0],
            json!({"role": "system", "content": [{
                "type": "text", "text": "Stable assignment", "prompt_cache_breakpoint": {"mode": "explicit"}
            }]})
        );
        assert_eq!(next["messages"][1]["content"], "Turn 2");
        assert_eq!(next["messages"][2]["content"], "Second inbox message");
        req.model.provider = "compatible".into();
        let compatible = build(&req, &profile, &flags);
        assert!(compatible.get("prompt_cache_options").is_none());
        assert!(compatible.get("prompt_cache_key").is_none());
        assert_eq!(
            compatible["messages"][0]["content"],
            "Stable assignment\n\nTurn 2"
        );
    }

    #[test]
    fn images_become_parts_and_local_flags_omit_stream_options() {
        let req = ModelRequest::new(
            ModelRef::new("ollama", "llava"),
            vec![Message::user_blocks(vec![
                ContentBlock::text("what is this"),
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: "AAA".into(),
                },
            ])],
        );
        let flags = ProviderFlags {
            stream_options: false,
            ..Default::default()
        };
        let body = build(&req, &CapabilityProfile::default(), &flags);
        assert!(body.get("stream_options").is_none());
        assert_eq!(
            body["messages"][0]["content"][1]["image_url"]["url"],
            json!("data:image/png;base64,AAA")
        );
    }
}
