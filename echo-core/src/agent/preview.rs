//! Optional transient plaintext observations for one active invocation.
//!
//! These observations never grant publication, persistence, recovery or a
//! terminal result. An observer must be bounded and must not block the producer.

use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// One actual model request, ordered within its original invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPreviewRequest {
    pub request_id: String,
    #[serde(with = "decimal_u64")]
    pub request_index: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPreviewResetReason {
    RequestReplaced,
    CriticRejected,
    Cancelled,
    Failed,
    Finished,
    ConsumerClosed,
    OverBudget,
}

/// Uncommitted visible text, separate from every canonical event envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantPreviewEvent {
    Begin {
        request: AssistantPreviewRequest,
    },
    Text {
        request: AssistantPreviewRequest,
        source_request_id: String,
        block_id: String,
        #[serde(with = "decimal_u64")]
        piece_index: u64,
        delta: String,
    },
    Reset {
        request: Option<AssistantPreviewRequest>,
        reason: AssistantPreviewResetReason,
    },
}

/// Owned, invocation-local observer. Failure or overflow only retires preview.
pub type AssistantPreviewSink = Arc<dyn Fn(AssistantPreviewEvent) + Send + Sync + 'static>;

mod decimal_u64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        let text = String::deserialize(deserializer)?;
        let value = text.parse::<u64>().map_err(serde::de::Error::custom)?;
        if value.to_string() != text {
            return Err(serde::de::Error::custom("noncanonical preview index"));
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_indices_preserve_large_values_without_json_number_rounding() {
        let event = AssistantPreviewEvent::Text {
            request: AssistantPreviewRequest {
                request_id: "actual-request".into(),
                request_index: u64::MAX,
            },
            source_request_id: "provider-request".into(),
            block_id: "text-block".into(),
            piece_index: u64::MAX,
            delta: "临时🙂".into(),
        };
        let mut encoded = serde_json::to_value(&event).expect("preview serialize");
        assert_eq!(encoded["request"]["request_index"], u64::MAX.to_string());
        assert_eq!(encoded["piece_index"], u64::MAX.to_string());
        assert_eq!(
            serde_json::from_value::<AssistantPreviewEvent>(encoded.clone())
                .expect("preview parse"),
            event
        );
        encoded["piece_index"] = serde_json::json!(u64::MAX);
        assert!(serde_json::from_value::<AssistantPreviewEvent>(encoded).is_err());
    }
}
