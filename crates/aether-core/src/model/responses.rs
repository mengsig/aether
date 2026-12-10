use std::{fmt, sync::Arc};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

/// A stateless Responses reasoning item. Only the private invocation store
/// and the Responses wire encoder serialize its contents.
#[derive(Clone)]
pub struct ResponsesReasoningItem {
    item: Arc<Value>,
    /// The provider's reasoning-token count behind this item, when reported:
    /// an estimation hint, not part of its identity.
    reported_tokens: Option<u32>,
}

impl ResponsesReasoningItem {
    pub fn new(item: Value) -> Option<Self> {
        if item["type"].as_str() != Some("reasoning") || Self::has_unfinished_status(&item) {
            return None;
        }
        for field in ["id", "encrypted_content"] {
            if item[field].as_str().is_none_or(str::is_empty) {
                return None;
            }
        }
        Some(Self {
            item: Arc::new(item),
            reported_tokens: None,
        })
    }

    /// Any present status but `completed`, including null or one this build
    /// does not know, marks the item unusable for replay.
    pub fn has_unfinished_status(item: &Value) -> bool {
        item.get("status")
            .is_some_and(|status| status.as_str() != Some("completed"))
    }

    pub fn wire_item(&self) -> &Value {
        &self.item
    }

    pub fn reported_tokens(&self) -> Option<u32> {
        self.reported_tokens
    }

    pub fn set_reported_tokens(&mut self, tokens: u32) {
        self.reported_tokens = Some(tokens);
    }

    /// Bytes of the strings the item carries back to the provider.
    pub fn wire_text_len(&self) -> usize {
        let text = |value: &Value| value.as_str().map_or(0, str::len);
        let parts_text = |field: &str| -> usize {
            self.item[field].as_array().map_or(0, |parts| {
                parts.iter().map(|part| text(&part["text"])).sum()
            })
        };
        text(&self.item["id"])
            + text(&self.item["encrypted_content"])
            + parts_text("summary")
            + parts_text("content")
    }
}

impl PartialEq for ResponsesReasoningItem {
    fn eq(&self, other: &Self) -> bool {
        self.item == other.item
    }
}

impl fmt::Debug for ResponsesReasoningItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ResponsesReasoningItem(<redacted>)")
    }
}

impl Serialize for ResponsesReasoningItem {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.item.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ResponsesReasoningItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(Value::deserialize(deserializer)?)
            .ok_or_else(|| serde::de::Error::custom("invalid stored Responses reasoning item"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn responses_reasoning_rejects_explicitly_unfinished_items() {
        let mut item = json!({
            "type": "reasoning", "id": "rs_fixture", "encrypted_content": "opaque_fixture"
        });
        assert!(ResponsesReasoningItem::new(item.clone()).is_some());
        for status in ["incomplete", "in_progress", "failed", "searching"] {
            item["status"] = json!(status);
            assert!(
                ResponsesReasoningItem::new(item.clone()).is_none(),
                "{status}"
            );
        }
        item.as_object_mut().unwrap().remove("status");
        item["summary"] = json!([{"type": "summary_text", "text": "abc"}]);
        item["content"] = json!([{"type": "reasoning_text", "text": "defgh"}]);
        let mut sized = ResponsesReasoningItem::new(item.clone()).unwrap();
        assert_eq!(
            sized.wire_text_len(),
            "rs_fixture".len() + "opaque_fixture".len() + 3 + 5
        );
        let unreported = sized.clone();
        sized.set_reported_tokens(9);
        assert_eq!(
            (sized.reported_tokens(), unreported.reported_tokens()),
            (Some(9), None)
        );
        assert_eq!(sized, unreported);
        for status in [json!(7), Value::Null] {
            item["status"] = status;
            assert!(ResponsesReasoningItem::new(item.clone()).is_none());
        }
        item["status"] = json!("completed");
        assert_eq!(
            ResponsesReasoningItem::new(item.clone())
                .unwrap()
                .wire_item(),
            &item
        );
    }
}
