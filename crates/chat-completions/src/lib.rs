//! Shared Chat Completions wire helpers for tool-call delta accumulation and
//! tool-result image buffering.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use bruh_core::item::{Image, Usage};
use serde_json::{Value, json};

/// Cumulative counts from sparse chunks of one Chat Completions response.
#[derive(Debug, Default)]
pub struct UsageAccumulator {
    input: Option<u64>,
    output: Option<u64>,
    cached: Option<u64>,
    reasoning: Option<u64>,
}

impl UsageAccumulator {
    pub fn push(&mut self, chunk: &Value, cached_override: Option<u64>) -> Usage {
        self.input = chunk["prompt_tokens"].as_u64().or(self.input);
        self.output = chunk["completion_tokens"].as_u64().or(self.output);
        if let Some(cached) = cached_override
            .or_else(|| chunk["prompt_tokens_details"]["cached_tokens"].as_u64())
        {
            self.cached = Some(cached);
        }
        if let Some(reasoning) = chunk["completion_tokens_details"]["reasoning_tokens"].as_u64() {
            self.reasoning = Some(reasoning);
        }
        self.snapshot()
    }

    fn snapshot(&self) -> Usage {
        let cached = self.cached.unwrap_or_default();
        let reasoning = self.reasoning.unwrap_or_default();
        Usage {
            input: self.input.unwrap_or_default(),
            cached_input: self.input.map_or(cached, |input| cached.min(input)),
            cache_write: 0,
            output: self.output.unwrap_or_default(),
            reasoning: self.output.map_or(reasoning, |output| reasoning.min(output)),
        }
    }

    /// Project measured usage for a failed stream with no terminal marker.
    /// A reported zero is still a measurement. Details lacking their totals
    /// cannot count towards the published usage after the stream ends.
    pub fn interruption_usage(&self) -> Option<Usage> {
        if self.input.is_none() && self.output.is_none() && self.cached.is_none() && self.reasoning.is_none() {
            return None;
        }
        let usage = self.snapshot();
        Some(Usage {
            cached_input: usage.cached_input.min(usage.input),
            reasoning: usage.reasoning.min(usage.output),
            ..usage
        })
    }
}

/// Bound published usage details by their totals, taking unreported totals as
/// zero. The raw accumulator continues to retain details for later totals.
pub fn bounded_usage(usage: Usage) -> Usage {
    Usage {
        cached_input: usage.cached_input.min(usage.input),
        reasoning: usage.reasoning.min(usage.output),
        ..usage
    }
}

/// Buffered images from consecutive `Item::ToolResult` items, emitted as one
/// `user` turn once the tool-result run ends.
#[derive(Debug, Default)]
pub struct ToolResultImages {
    parts: Vec<Value>,
}

impl ToolResultImages {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, call_id: &str, images: &[Image]) {
        if images.is_empty() {
            return;
        }
        self.parts.push(json!({
            "type": "text",
            "text": format!("Image output of tool call {call_id}:"),
        }));
        self.parts.extend(images.iter().map(|image| {
            json!({
                "type": "image_url",
                "image_url": {
                    "url": format!("data:{};base64,{}", image.media_type, image.data),
                },
            })
        }));
    }

    pub fn flush_into(&mut self, out: &mut Vec<Value>) {
        if !self.parts.is_empty() {
            out.push(json!({
                "role": "user",
                "content": std::mem::take(&mut self.parts),
            }));
        }
    }
}

/// One accumulated streamed Chat Completions tool call.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: String,
}

/// Incremental accumulator for streamed `choices[0].delta.tool_calls` arrays.
#[derive(Debug, Default)]
pub struct ToolCallAccumulator {
    calls: Vec<ToolCall>,
    slots: BTreeMap<u64, usize>,
    last_unkeyed_slot: Option<usize>,
    arguments_seen: BTreeSet<usize>,
}

impl ToolCallAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }

    pub fn calls(&self) -> &[ToolCall] {
        &self.calls
    }

    pub fn into_calls(self) -> Vec<ToolCall> {
        self.calls
    }

    /// Validate metadata after all partial deltas for a call have arrived.
    pub fn validate(&self, label: &str) -> Result<()> {
        for (slot, call) in self.calls.iter().enumerate() {
            ensure!(
                !call.name.trim().is_empty(),
                "{label}: malformed function_call: expected nonempty name"
            );
            ensure!(
                self.arguments_seen.contains(&slot),
                "{label}: malformed function_call: missing arguments"
            );
        }
        Ok(())
    }

    /// Merge streamed `tool_calls` delta objects, returning `true` if any delta
    /// carried non-empty function `name` or `arguments` output.
    pub fn push_deltas(&mut self, calls: &[Value], label: &str) -> Result<bool> {
        let mut saw_output = false;
        for raw in calls {
            if ["name", "arguments"].iter().any(|&field| {
                raw["function"][field]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
            }) {
                saw_output = true;
            }
            let index = match raw.get("index").filter(|v| !v.is_null()) {
                Some(v) => Some(
                    v.as_u64()
                        .with_context(|| format!("{label}: malformed tool_call index"))?,
                ),
                None => None,
            };
            let id = match raw.get("id").filter(|v| !v.is_null()) {
                Some(v) => Some(
                    v.as_str()
                        .with_context(|| format!("{label}: malformed tool_call id"))?,
                ),
                None => None,
            }
            .filter(|s| !s.is_empty());
            let name = match raw.pointer("/function/name").filter(|v| !v.is_null()) {
                Some(v) => Some(
                    v.as_str()
                        .with_context(|| format!("{label}: malformed tool_call function name"))?,
                ),
                None => None,
            }
            .filter(|s| !s.is_empty());
            let args = match raw.pointer("/function/arguments").filter(|v| !v.is_null()) {
                Some(v) => Some(
                    v.as_str()
                        .with_context(|| format!("{label}: malformed tool_call arguments"))?,
                ),
                None => None,
            };

            let slot = match index {
                Some(idx) => match self.slots.get(&idx).copied() {
                    Some(slot)
                        if !id.is_some_and(|new_id| {
                            !self.calls[slot].id.is_empty() && self.calls[slot].id != new_id
                        }) =>
                    {
                        slot
                    }
                    _ => {
                        let slot = self.calls.len();
                        self.calls.push(ToolCall::default());
                        self.slots.insert(idx, slot);
                        slot
                    }
                },
                None => match id {
                    Some(new_id) => {
                        if let Some(slot) = self.calls.iter().position(|call| call.id == new_id) {
                            self.last_unkeyed_slot = Some(slot);
                            slot
                        } else if let Some(slot) = self
                            .last_unkeyed_slot
                            .filter(|&slot| self.calls[slot].id.is_empty())
                        {
                            slot
                        } else {
                            let slot = self.calls.len();
                            self.calls.push(ToolCall::default());
                            self.last_unkeyed_slot = Some(slot);
                            slot
                        }
                    }
                    None => self
                        .last_unkeyed_slot
                        .or_else(|| self.calls.len().checked_sub(1))
                        .unwrap_or_else(|| {
                            self.calls.push(ToolCall::default());
                            self.last_unkeyed_slot = Some(0);
                            0
                        }),
                },
            };

            let call = &mut self.calls[slot];
            if let Some(id) = id {
                call.id = id.to_string();
            }
            if let Some(name) = name {
                call.name = name.to_string();
            }
            if let Some(args) = args {
                self.arguments_seen.insert(slot);
                call.args.push_str(args);
            }
        }
        Ok(saw_output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_details_are_bounded_by_reported_totals_not_unknown_ones() {
        let mut acc = UsageAccumulator::default();
        let details = acc.push(&json!({"prompt_tokens_details":{"cached_tokens":9},"completion_tokens_details":{"reasoning_tokens":6}}), None);
        assert_eq!((details.cached_input, details.reasoning), (9, 6));
        assert_eq!(bounded_usage(details), Usage::default());
        let totals = acc.push(&json!({"prompt_tokens":8,"completion_tokens":5}), None);
        assert_eq!((totals.cached_input, totals.reasoning), (8, 5));
        let corrected = acc.push(&json!({"prompt_tokens":12,"completion_tokens":0}), None);
        assert_eq!((corrected.cached_input, corrected.reasoning), (9, 0));
        let reset = acc.push(&json!({"completion_tokens":10,"prompt_tokens_details":{"cached_tokens":0},"completion_tokens_details":{"reasoning_tokens":0}}), None);
        assert_eq!((reset.cached_input, reset.reasoning), (0, 0));
    }

    #[test]
    fn tool_call_accumulator_isolates_indexed_and_unkeyed_slots() {
        let mut acc = ToolCallAccumulator::new();
        assert!(acc.is_empty());

        // Indexed slot, then conflicting id on same index allocates a new slot.
        assert!(
            acc.push_deltas(
                &[
                    json!({"index": 0, "id": "c1", "function": {"name": "read", "arguments": "{\"a\":"}}),
                    json!({"index": 0, "function": {"arguments": "1}"}}),
                    json!({"index": 0, "id": "c2", "function": {"name": "write", "arguments": "{}"}}),
                ],
                "test-provider",
            )
            .unwrap()
        );
        // Unkeyed continuation attaches to last_unkeyed_slot or falls back cleanly,
        // and new unkeyed id opens a distinct slot.
        assert!(
            !acc.push_deltas(&[json!({"id": "c3"})], "test-provider")
                .unwrap()
        );
        assert!(
            acc.push_deltas(
                &[json!({"function": {"name": "bash", "arguments": "{}"}})],
                "test-provider",
            )
            .unwrap()
        );

        let calls = acc.into_calls();
        assert_eq!(
            calls,
            vec![
                ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    args: "{\"a\":1}".into(),
                },
                ToolCall {
                    id: "c2".into(),
                    name: "write".into(),
                    args: "{}".into(),
                },
                ToolCall {
                    id: "c3".into(),
                    name: "bash".into(),
                    args: "{}".into(),
                },
            ]
        );
    }

    #[test]
    fn tool_call_accumulator_rejects_malformed_fields_with_label() {
        let mut acc = ToolCallAccumulator::new();
        let err = acc
            .push_deltas(&[json!({"index": "bad"})], "demo-label")
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("demo-label: malformed tool_call index")
        );

        let err = acc
            .push_deltas(&[json!({"index": 0, "id": 123})], "demo-label")
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("demo-label: malformed tool_call id")
        );

        let err = acc
            .push_deltas(
                &[json!({"index": 0, "function": {"name": 42}})],
                "demo-label",
            )
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("demo-label: malformed tool_call function name")
        );

        let err = acc
            .push_deltas(
                &[json!({"index": 0, "function": {"arguments": {}}})],
                "demo-label",
            )
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("demo-label: malformed tool_call arguments")
        );
    }

    #[test]
    fn tool_result_images_buffer_consecutive_results_and_clear_on_flush() {
        let mut buf = ToolResultImages::new();
        let mut out = Vec::new();
        buf.flush_into(&mut out);
        assert!(out.is_empty());

        buf.push("c1", &[]);
        buf.flush_into(&mut out);
        assert!(out.is_empty());

        buf.push(
            "c1",
            &[Image {
                media_type: "image/png".into(),
                data: "AAA".into(),
            }],
        );
        buf.push(
            "c2",
            &[Image {
                media_type: "image/jpeg".into(),
                data: "BBB".into(),
            }],
        );
        buf.flush_into(&mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["role"], "user");
        assert_eq!(out[0]["content"].as_array().unwrap().len(), 4);
        assert_eq!(
            out[0]["content"][0]["text"],
            "Image output of tool call c1:"
        );
        assert_eq!(
            out[0]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAA"
        );
        assert_eq!(
            out[0]["content"][2]["text"],
            "Image output of tool call c2:"
        );
        assert_eq!(
            out[0]["content"][3]["image_url"]["url"],
            "data:image/jpeg;base64,BBB"
        );

        // Second flush is a no-op.
        buf.flush_into(&mut out);
        assert_eq!(out.len(), 1);
    }
}
