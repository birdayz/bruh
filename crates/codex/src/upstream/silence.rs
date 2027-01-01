//! Negative-only evidence that an empty typed completion really said nothing.
//! The SDK remains the output decoder: these checks never recover or commit raw
//! items. Unknown, refused, malformed or discarded output must not become silence.

use codex_protocol::models::{
    ContentItem, ReasoningItemContent, ReasoningItemReasoningSummary, ResponseItem,
};
use serde_json::Value;

#[derive(Default)]
pub(super) struct Certificate {
    completed: bool,
    blocked: bool,
}

impl Certificate {
    pub(super) fn invalidate(&mut self) {
        self.blocked = true;
    }

    pub(super) fn allows(&self, end_turn: Option<bool>) -> bool {
        self.completed && !self.blocked && end_turn != Some(false)
    }

    pub(super) fn record(&mut self, value: &Value) {
        let safe = match value["type"].as_str() {
            Some("response.completed") => {
                self.completed = true;
                ordinary_completion(value)
            }
            Some("response.output_item.done") => {
                value.get("item").is_some_and(|item| blank_item(item, true))
            }
            Some("response.output_item.added") => value
                .get("item")
                .is_some_and(|item| blank_item(item, false)),
            Some("response.output_text.delta") => blank_text(value.get("delta")),
            Some("response.output_text.done") => blank_text(value.get("text")),
            Some("response.content_part.added" | "response.content_part.done") => {
                value.get("part").is_some_and(blank_part)
            }
            Some("response.reasoning_summary_text.delta" | "response.reasoning_text.delta") => {
                value.get("delta").is_some_and(Value::is_string)
            }
            Some("response.reasoning_summary_text.done" | "response.reasoning_text.done") => {
                value.get("text").is_some_and(Value::is_string)
            }
            Some(
                "response.reasoning_summary_part.added" | "response.reasoning_summary_part.done",
            ) => value.get("part").is_some_and(|part| {
                serde_json::from_value::<ReasoningItemReasoningSummary>(part.clone()).is_ok()
            }),
            Some("response.reasoning_part.added" | "response.reasoning_part.done") => {
                value.get("part").is_some_and(|part| {
                    serde_json::from_value::<ReasoningItemContent>(part.clone()).is_ok()
                })
            }
            Some(
                "response.created"
                | "response.in_progress"
                | "response.queued"
                | "response.metadata"
                | "codex.response.metadata"
                | "codex.rate_limits"
                | "responsesapi.websocket_timing",
            ) => true,
            // In particular, SDK `Other` items, refusal events, failed or
            // incomplete terminals and unrecognized output events are not silence.
            _ => false,
        };
        self.blocked |= !safe;
    }
}

fn ordinary_completion(value: &Value) -> bool {
    let Some(response) = value.get("response").filter(|value| value.is_object()) else {
        return false;
    };
    response
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
        && response
            .get("status")
            .is_none_or(|status| status.as_str() == Some("completed"))
        && response
            .get("end_turn")
            .is_none_or(|end_turn| end_turn.is_null() || end_turn.as_bool() == Some(true))
        && [
            "error",
            "incomplete_details",
            "stop_reason",
            "finish_reason",
        ]
        .iter()
        .all(|field| response.get(field).is_none_or(Value::is_null))
        && response.get("output").is_none_or(|output| {
            output
                .as_array()
                .is_some_and(|items| items.iter().all(|item| blank_item(item, true)))
        })
}

fn blank_item(value: &Value, completed: bool) -> bool {
    // Reasoning's typed representation omits status, so inspect it before the
    // same SDK deserialization used for output_item.done can discard that field.
    if value.get("status").is_some_and(|status| {
        !status.is_null()
            && status.as_str() != Some("completed")
            && (completed || status.as_str() != Some("in_progress"))
    }) {
        return false;
    }
    match serde_json::from_value::<ResponseItem>(value.clone()) {
        Ok(ResponseItem::Reasoning { .. }) => true,
        Ok(ResponseItem::Message {
            role,
            content,
            encrypted_content,
            ..
        }) => {
            role == "assistant"
                && encrypted_content.is_none_or(|text| text.is_empty())
                && content.iter().all(|part| {
                    matches!(part, ContentItem::OutputText { text, .. } if text.trim().is_empty())
                })
        }
        _ => false,
    }
}

fn blank_part(value: &Value) -> bool {
    matches!(serde_json::from_value::<ContentItem>(value.clone()),
        Ok(ContentItem::OutputText { text, .. }) if text.trim().is_empty())
}

fn blank_text(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|text| text.trim().is_empty())
}
