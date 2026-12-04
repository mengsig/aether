use std::{fmt, sync::Arc};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

/// A stateless Responses reasoning item. Only the private invocation store
/// and the Responses wire encoder serialize its contents.
#[derive(Clone, PartialEq)]
pub struct ResponsesReasoningItem(Arc<Value>);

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
        Some(Self(Arc::new(item)))
    }

    /// Any explicit status but `completed`, including one this build does not
    /// know, marks the item unusable for replay.
    pub fn has_unfinished_status(item: &Value) -> bool {
        !matches!(item["status"], Value::Null) && item["status"].as_str() != Some("completed")
    }

    pub fn wire_item(&self) -> &Value {
        &self.0
    }
}

impl fmt::Debug for ResponsesReasoningItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ResponsesReasoningItem(<redacted>)")
    }
}

impl Serialize for ResponsesReasoningItem {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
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
        item["status"] = json!(7);
        assert!(ResponsesReasoningItem::new(item.clone()).is_none());
        item["status"] = json!("completed");
        assert_eq!(
            ResponsesReasoningItem::new(item.clone())
                .unwrap()
                .wire_item(),
            &item
        );
    }
}
