//! Canonical request → OpenAI Responses body.

use aether_core::model::{
    CapabilityProfile, ContentBlock, Message, MessageRole, ModelRequest, ThinkingSupport,
    ToolChoice, ToolResultBlock,
};
use serde_json::{Map, Value, json};

use super::Dialect;
use crate::adapters::{
    OPENAI_TURN_SCOPED_INSTRUCTIONS, add_openai_cache, merge_extra_body, openai_system_prompt,
};

pub fn build(req: &ModelRequest, profile: &CapabilityProfile, dialect: Dialect) -> Value {
    let mut body = Map::new();
    body.insert("model".into(), json!(req.model.model));
    body.insert("stream".into(), Value::Bool(true));
    // The transcript stays in Aether instead of being stored on the provider account.
    body.insert("store".into(), Value::Bool(false));
    add_input(&mut body, req, profile, dialect);
    add_tools(&mut body, req, profile);
    add_parameters(&mut body, req, profile, dialect);
    add_extensions(&mut body, req);
    Value::Object(body)
}

fn add_input(
    body: &mut Map<String, Value>,
    req: &ModelRequest,
    profile: &CapabilityProfile,
    dialect: Dialect,
) {
    let official = dialect == Dialect::OpenAi
        && matches!(req.model.provider.as_str(), "openai-responses" | "openai");
    let (stable, volatile) = openai_system_prompt(req, profile, official);
    let mut input = Vec::with_capacity(req.messages.len() + 2);
    let explicit = volatile.is_some() && add_openai_cache(body, &stable, profile);
    if explicit {
        input.push(json!({"role": "developer", "content": [{
            "type": "input_text",
            "text": stable,
            "prompt_cache_breakpoint": {"mode": "explicit"}
        }]}));
    } else if !stable.is_empty() {
        body.insert("instructions".into(), json!(stable));
    }
    let turn_scoped = explicit
        && profile.extensions.get(OPENAI_TURN_SCOPED_INSTRUCTIONS) == Some(&Value::Bool(true));
    if let Some(volatile) = volatile.filter(|text| !text.is_empty()) {
        // Per-turn state before the history would change the prefix of every
        // replayed reasoning item, and the provider drops such items.
        if turn_scoped {
            body.insert("instructions".into(), json!(volatile));
        } else {
            input.push(json!({"role": "developer", "content": volatile}));
        }
    }
    debug_assert!(turn_scoped || !explicit || !body.contains_key("instructions"));
    debug_assert!(!explicit || !input.is_empty());
    build_input(req, &mut input);
    body.insert("input".into(), Value::Array(input));
}

fn add_tools(obj: &mut Map<String, Value>, req: &ModelRequest, profile: &CapabilityProfile) {
    if req.tools.is_empty() {
        return;
    }
    let tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| {
            let mut tool = json!({
                "type": "function",
                "name": t.name,
                "description": t.description,
                "parameters": t.input_schema,
            });
            // Responses defaults strict to true; say so explicitly either way
            // so a schema the model cannot satisfy strictly is not rejected.
            tool["strict"] = Value::Bool(t.strict && profile.strict_tools);
            tool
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
        obj["tools"][0]["name"].as_str(),
        req.tools.first().map(|tool| tool.name.as_str())
    );
}

fn add_parameters(
    obj: &mut Map<String, Value>,
    req: &ModelRequest,
    profile: &CapabilityProfile,
    dialect: Dialect,
) {
    if let Some(max) = req.max_output_tokens {
        obj.insert("max_output_tokens".into(), json!(max));
    }
    // Reasoning models reject an explicit temperature; the profile that carries
    // effort is exactly the one where it is refused.
    if let Some(t) = req.temperature
        && !profile.effort
    {
        obj.insert("temperature".into(), json!(t));
    }
    if !req.stop_sequences.is_empty() {
        tracing::warn!(
            count = req.stop_sequences.len(),
            "openai-responses has no stop sequences; they are not sent"
        );
    }
    if let Some(user) = req.metadata.get("user_id") {
        obj.insert("safety_identifier".into(), json!(user));
    }
    insert_reasoning(obj, req, profile, dialect);
}

fn insert_reasoning(
    obj: &mut Map<String, Value>,
    req: &ModelRequest,
    profile: &CapabilityProfile,
    dialect: Dialect,
) {
    let supports_reasoning = profile.thinking != ThinkingSupport::None || profile.effort;
    if supports_reasoning {
        let mut reasoning = json!({});
        if let Some(effort) = dialect.protocol().effective_effort(profile, req.effort) {
            reasoning["effort"] = json!(effort.as_str());
        }
        // Without a summary the reasoning item streams no text at all, and the
        // person sees a silent gap where the model was thinking.
        if profile.thinking != ThinkingSupport::None {
            reasoning["summary"] = json!("auto");
        }
        if reasoning.as_object().is_some_and(|o| !o.is_empty()) {
            obj.insert("reasoning".into(), reasoning);
        }
    }
    if supports_reasoning {
        obj.insert("include".into(), json!(["reasoning.encrypted_content"]));
    } else if dialect == Dialect::Codex {
        obj.insert("include".into(), json!([]));
    }
    debug_assert_eq!(
        obj.contains_key("include"),
        supports_reasoning || dialect == Dialect::Codex
    );
    debug_assert!(!obj.contains_key("reasoning") || supports_reasoning);
}

fn add_extensions(obj: &mut Map<String, Value>, req: &ModelRequest) {
    for (key, value) in &req.extensions {
        match key.as_str() {
            "openai.extra_body" => {
                if let Some(extra) = value.as_object() {
                    merge_extra_body(
                        obj,
                        extra,
                        &[
                            "model",
                            "stream",
                            "store",
                            "input",
                            "instructions",
                            "include",
                        ],
                    );
                }
            }
            other if other.starts_with("openai.") => {
                tracing::warn!(extension = other, "ignoring unknown openai extension");
            }
            _ => {}
        }
    }
    debug_assert_eq!(obj["store"], false);
    debug_assert!(obj["input"].is_array());
}

fn build_input(req: &ModelRequest, out: &mut Vec<Value>) {
    for msg in &req.messages {
        match msg.role {
            MessageRole::User => push_user(out, msg),
            MessageRole::Assistant => push_assistant(out, msg),
        }
    }
}

/// Tool results become `function_call_output` items in place; remaining text
/// and images become one `user` message after them.
fn push_user(out: &mut Vec<Value>, msg: &Message) {
    let mut parts: Vec<Value> = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => out.push(tool_output_item(tool_use_id, content, *is_error)),
            ContentBlock::Text { text } => {
                if !text.is_empty() {
                    parts.push(json!({"type": "input_text", "text": text}));
                }
            }
            ContentBlock::Image { media_type, data } => parts.push(json!({
                "type": "input_image",
                "image_url": format!("data:{media_type};base64,{data}"),
            })),
            // Inlined by the runtime before a request; see the Anthropic adapter.
            ContentBlock::ImageRef(image) => {
                parts.push(json!({"type": "input_text", "text": image.label()}));
            }
            ContentBlock::Thinking { .. }
            | ContentBlock::ResponsesReasoning(_)
            | ContentBlock::ToolUse { .. }
            | ContentBlock::Compaction { .. } => {}
        }
    }
    if !parts.is_empty() {
        out.push(json!({"role": "user", "content": parts}));
    }
}

/// A tool result as a Responses input item, which carries text only.
fn tool_output_item(tool_use_id: &str, content: &[ToolResultBlock], is_error: bool) -> Value {
    let images = content
        .iter()
        .filter(|c| matches!(c, ToolResultBlock::Image { .. }))
        .count();
    if images > 0 {
        // A screenshot-returning tool must not lose its result in silence.
        tracing::warn!(
            images,
            tool_use_id,
            "openai-responses tool results carry no images; they are not sent"
        );
    }
    let mut text = content
        .iter()
        .filter_map(|c| match c {
            ToolResultBlock::Text { text } => Some(text.as_str()),
            ToolResultBlock::Image { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if is_error
        && !text
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("error"))
    {
        text = format!("Error: {text}");
    }
    json!({
        "type": "function_call_output",
        "call_id": tool_use_id,
        "output": text,
    })
}

fn push_assistant(out: &mut Vec<Value>, msg: &Message) {
    let has_reasoning = msg
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)));
    let mut text = String::new();
    let mut calls = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Text { text: t } => text.push_str(t),
            ContentBlock::ToolUse { id, name, input } => {
                let call = json!({
                    "type": "function_call",
                    "call_id": id,
                    "name": name,
                    "arguments": input.to_string(),
                });
                if has_reasoning {
                    push_assistant_text(out, &mut text);
                    out.push(call);
                } else {
                    calls.push(call);
                }
            }
            ContentBlock::ResponsesReasoning(item) => {
                push_assistant_text(out, &mut text);
                out.push(item.wire_item().clone());
            }
            _ => {}
        }
    }
    push_assistant_text(out, &mut text);
    out.extend(calls);
}

fn push_assistant_text(out: &mut Vec<Value>, text: &mut String) {
    if !text.is_empty() {
        out.push(json!({
            "role": "assistant",
            "content": [{"type": "output_text", "text": std::mem::take(text)}],
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::OPENAI_EXPLICIT_CACHE;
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
        for dialect in [Dialect::OpenAi, Dialect::Codex] {
            for level in [Effort::XHigh, Effort::Max] {
                req.effort = Some(level);
                assert_eq!(
                    build(&req, &profile, dialect)["reasoning"]["effort"],
                    "high"
                );
                assert!(
                    build(&req, &plain, dialect)
                        .pointer("/reasoning/effort")
                        .is_none()
                );
            }
        }
    }

    #[test]
    fn request_shape_with_tools_results_and_reasoning() {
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
            strict: true,
        }];
        req.effort = Some(Effort::Max);
        req.max_output_tokens = Some(500);
        req.temperature = Some(0.5);
        req.extensions
            .insert("openai.extra_body".into(), json!({"top_p": 0.9}));
        let profile = CapabilityProfile {
            effort: true,
            strict_tools: true,
            thinking: ThinkingSupport::Adaptive,
            ..Default::default()
        };
        let body = build(&req, &profile, Dialect::OpenAi);
        let expected = json!({
            "model": "gpt-5",
            "stream": true,
            "store": false,
            "instructions": "sys",
            "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"role": "assistant", "content": [{"type": "output_text", "text": "checking"}]},
                {"type": "function_call", "call_id": "call_1", "name": "echo", "arguments": "{\"x\":1}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "Error: boom"},
                {"role": "user", "content": [{"type": "input_text", "text": "continue"}]}
            ],
            "tools": [{"type": "function", "name": "echo", "description": "Echo", "parameters": {"type": "object"}, "strict": true}],
            "tool_choice": "auto",
            "max_output_tokens": 500,
            "reasoning": {"effort": "high", "summary": "auto"},
            "include": ["reasoning.encrypted_content"],
            "top_p": 0.9
        });
        assert_eq!(
            body, expected,
            "a reasoning model must not carry temperature"
        );
    }

    #[test]
    fn responses_cache_the_stable_developer_prefix() {
        let registry = crate::Registry::builtin();
        let model = ModelRef::new("openai-responses", "gpt-6-luna");
        let profile = registry.resolve(&model).unwrap().model.capabilities;
        let mut req = ModelRequest::new(model, vec![Message::user_text("Hello")]);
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
        let first = build(&req, &profile, Dialect::OpenAi);
        req.system[1].text = "Turn 2".into();
        req.messages[0] = Message::user_text("Inbox update");
        let second = build(&req, &profile, Dialect::OpenAi);

        assert_eq!(first["prompt_cache_options"], json!({"mode": "explicit"}));
        assert!(first["prompt_cache_key"].is_string());
        assert_eq!(first["prompt_cache_key"], second["prompt_cache_key"]);
        assert_eq!(first["input"][0], second["input"][0]);
        assert_eq!(
            second["input"][0],
            json!({"role": "developer", "content": [{
                "type": "input_text", "text": "Stable assignment", "prompt_cache_breakpoint": {"mode":"explicit"}
            }]})
        );
        assert_eq!(
            second["input"][1],
            json!({"role": "developer", "content": "Turn 2"})
        );
        assert_eq!(second["input"][2]["content"][0]["text"], "Inbox update");
        assert!(second.get("instructions").is_none());

        let mut implicit_profile = profile.clone();
        implicit_profile.extensions.remove(OPENAI_EXPLICIT_CACHE);
        let implicit = build(&req, &implicit_profile, Dialect::OpenAi);
        assert_eq!(implicit["instructions"], "Stable assignment");
        assert_eq!(implicit["input"][0]["content"], "Turn 2");
        assert!(implicit.get("prompt_cache_options").is_none());
        assert_eq!(implicit["prompt_cache_key"], second["prompt_cache_key"]);

        let codex = build(&req, &profile, Dialect::Codex);
        assert!(codex.get("prompt_cache_key").is_none());
        assert_eq!(codex["instructions"], "Stable assignment\n\nTurn 2");
        assert_eq!(codex["input"][0]["role"], "user");
    }

    #[test]
    fn images_and_plain_models_keep_temperature() {
        let mut req = ModelRequest::new(
            ModelRef::new("openai", "gpt-4o"),
            vec![Message::user_blocks(vec![
                ContentBlock::text("what is this"),
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: "AAA".into(),
                },
            ])],
        );
        req.temperature = Some(0.2);
        let body = build(&req, &CapabilityProfile::default(), Dialect::OpenAi);
        assert_eq!(body["temperature"], json!(0.2f32));
        assert_eq!(
            body["input"][0]["content"][1]["image_url"],
            json!("data:image/png;base64,AAA")
        );
        assert!(body.get("reasoning").is_none());
    }

    #[test]
    fn codex_dialect_asks_for_no_extra_output() {
        let req = ModelRequest::new(
            ModelRef::new("openai-codex", "gpt-5.3-codex"),
            vec![Message::user_text("hi")],
        );
        let body = build(&req, &CapabilityProfile::default(), Dialect::Codex);
        assert_eq!(body["include"], json!([]));
        assert_eq!(body["store"], json!(false));
    }
}
