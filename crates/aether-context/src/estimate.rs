//! Token estimation without a tokenizer. Deliberately conservative: it
//! overestimates slightly so budgets err on the side of compacting early.

use aether_core::model::{ContentBlock, Message, ToolResultBlock, ToolSpec};

/// What a stored image costs: the providers scale one down to about this
/// many tokens whatever its file size.
const STORED_IMAGE_TOKENS: u32 = 1_600;
const BYTES_PER_TOKEN: f64 = 3.6;

#[derive(Debug, Clone, Copy, Default)]
pub struct TokenEstimator;

impl TokenEstimator {
    /// Roughly 3.6 characters per token for mixed prose and code.
    pub fn text(&self, text: &str) -> u32 {
        self.text_bytes(text.len())
    }

    pub(crate) fn text_bytes(&self, bytes: usize) -> u32 {
        (bytes as f64 / BYTES_PER_TOKEN).ceil() as u32
    }

    /// Byte limit for text that must fit in an estimated token budget.
    pub fn text_byte_budget(&self, tokens: u32) -> usize {
        (f64::from(tokens) * BYTES_PER_TOKEN).floor() as usize
    }

    pub fn stored_image_tokens(&self, count: usize) -> u32 {
        u32::try_from(count)
            .unwrap_or(u32::MAX)
            .saturating_mul(STORED_IMAGE_TOKENS)
    }

    pub fn message(&self, message: &Message) -> u32 {
        let mut total: u32 = 4; // role and framing overhead
        for block in &message.content {
            let tokens = match block {
                ContentBlock::Text { text } => self.text(text),
                // No request builder replays unsigned reasoning (e.g. Codex's).
                ContentBlock::Thinking {
                    signature: None,
                    redacted: false,
                    ..
                } => 0,
                // Replayed as input: the provider's count if it is larger than
                // the size, which a missing count leaves as the only signal.
                ContentBlock::ResponsesReasoning(item) => {
                    let sized = self.text_bytes(item.wire_text_len());
                    sized
                        .max(item.reported_tokens().unwrap_or(0))
                        .saturating_add(8)
                }
                ContentBlock::Thinking {
                    text, signature, ..
                } => self.text(text) + signature.as_deref().map(|s| self.text(s)).unwrap_or(0),
                ContentBlock::ToolUse { name, input, .. } => {
                    self.text(name) + self.text(&input.to_string()) + 8
                }
                ContentBlock::ToolResult { content, .. } => {
                    8 + content
                        .iter()
                        .map(|c| match c {
                            ToolResultBlock::Text { text } => self.text(text),
                            ToolResultBlock::Image { data, .. } => (data.len() / 100) as u32 + 100,
                        })
                        .sum::<u32>()
                }
                ContentBlock::Image { data, .. } => (data.len() / 100) as u32 + 100,
                ContentBlock::ImageRef(_) => STORED_IMAGE_TOKENS,
                ContentBlock::Compaction { content, .. } => self.text(content),
            };
            // A provider-reported count can be huge; saturate instead of wrapping.
            total = total.saturating_add(tokens);
        }
        total
    }

    pub fn messages(&self, messages: &[Message]) -> u32 {
        messages
            .iter()
            .fold(0, |sum, m| sum.saturating_add(self.message(m)))
    }

    /// The Anthropic API drops everything before its newest compaction block,
    /// so only the messages from that block on count against the window.
    pub fn messages_after_compaction(&self, messages: &[Message]) -> u32 {
        let live_from = messages
            .iter()
            .rposition(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::Compaction { .. }))
            })
            .unwrap_or(0);
        self.messages(&messages[live_from..])
    }

    pub fn tools(&self, tools: &[ToolSpec]) -> u32 {
        tools
            .iter()
            .map(|t| {
                self.text(&t.name)
                    + self.text(&t.description)
                    + self.text(&t.input_schema.to_string())
                    + 12
            })
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_server_compaction_count_ignores_history_before_the_summary() {
        let e = TokenEstimator;
        let old = Message::user_text("word ".repeat(2_000));
        let summary = Message {
            role: aether_core::model::MessageRole::Assistant,
            content: vec![ContentBlock::Compaction {
                content: "short".into(),
                signature: None,
            }],
        };
        let history = [old, summary];
        assert!(e.messages_after_compaction(&history) < e.messages(&history) / 10);
        assert_eq!(
            e.messages_after_compaction(&history[..1]),
            e.messages(&history[..1])
        );
    }

    #[test]
    fn replayed_reasoning_counts_its_reported_tokens_or_its_size() {
        let e = TokenEstimator;
        let mut item = aether_core::model::ResponsesReasoningItem::new(serde_json::json!({
            "type": "reasoning", "id": "rs_1", "encrypted_content": "x".repeat(3_600)
        }))
        .unwrap();
        let message = |item: &aether_core::model::ResponsesReasoningItem| Message {
            role: aether_core::model::MessageRole::Assistant,
            content: vec![ContentBlock::ResponsesReasoning(item.clone())],
        };
        let sized = e.message(&message(&item));
        assert!(sized >= 1_000, "{sized}");
        item.set_reported_tokens(5_000);
        assert!(e.message(&message(&item)) >= 5_000);
        item.set_reported_tokens(10);
        assert_eq!(e.message(&message(&item)), sized);
        item.set_reported_tokens(u32::MAX);
        assert_eq!(e.message(&message(&item)), u32::MAX);
        let mut half = item.clone();
        half.set_reported_tokens(u32::MAX / 2 + 1);
        assert_eq!(e.messages(&[message(&half), message(&half)]), u32::MAX);
    }

    #[test]
    fn estimates_scale_with_length() {
        let e = TokenEstimator;
        assert!(e.text("") == 0);
        assert!(e.text("hello world") >= 3);
        let short = Message::user_text("hi");
        let long = Message::user_text("word ".repeat(200));
        assert!(e.message(&long) > e.message(&short) * 10);
    }

    #[test]
    fn only_reasoning_a_provider_is_sent_counts() {
        let e = TokenEstimator;
        let thinking = |signature: Option<&str>| ContentBlock::Thinking {
            text: "reasoning ".repeat(3_600),
            signature: signature.map(str::to_owned),
            redacted: false,
        };
        let with = |block| Message {
            content: vec![
                block,
                ContentBlock::Text {
                    text: "done".into(),
                },
            ],
            ..Message::assistant_text("done")
        };
        let plain = e.message(&Message::assistant_text("done"));
        assert_eq!(e.message(&with(thinking(None))), plain);
        assert!(e.message(&with(thinking(Some("sig")))) > plain + 9_000);
    }
}
