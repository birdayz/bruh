//! Translation between neutral items and Kimi's Chat Completions dialect.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use bruh_chat_completions::{ToolCallAccumulator, ToolResultImages, UsageAccumulator, bounded_usage};
use bruh_core::event::{Event, EventTx};
use bruh_core::item::{Item, Opaque, Role, Usage, short_hash};
pub(crate) use bruh_core::provider::wire_tool_name;
use bruh_core::provider::{
    Request, ResponseFailure, tool_names, valid_wire_identifier as valid_identifier,
};
use serde_json::{Map, Value, json};

pub const PROVIDER: &str = "kimi-code";

pub fn request_body(req: &Request<'_>, thinking: bool) -> Value {
    let tools: Vec<Value> = req
        .tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": wire_tool_name(&tool.name),
                    "description": tool.description,
                    "parameters": tool.parameters,
                }
            })
        })
        .collect();
    let mut body = json!({
        "model": req.model,
        "stream": true,
        "stream_options": { "include_usage": true },
        "messages": messages(req.system, req.items, req.model, thinking),
    });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
        if req.output.tool_choice == bruh_core::provider::ToolChoice::None {
            body["tool_choice"] = json!("none");
        }
    }
    if thinking {
        let mut config = json!({ "type": "enabled", "keep": "all" });
        if let Some(effort) = req.effort {
            config["effort"] = json!(effort);
        }
        body["thinking"] = config;
    }
    body
}

fn messages(system: &str, items: &[Item], model: &str, thinking: bool) -> Vec<Value> {
    let mut out = Vec::new();
    if !system.trim().is_empty() {
        out.push(json!({ "role": "system", "content": system }));
    }
    let mut pending_images = ToolResultImages::new();

    for item in items {
        if !matches!(item, Item::ToolResult { .. }) {
            pending_images.flush_into(&mut out);
        }
        match item {
            Item::Message {
                role: Role::User,
                text,
                ..
            } => out.push(json!({ "role": "user", "content": text })),
            Item::Message {
                role: Role::Assistant,
                text,
                ..
            } => {
                if let Some(message) = out.last_mut().filter(|m| m["role"] == "assistant") {
                    match message.get("content").and_then(Value::as_str) {
                        Some(existing) if !existing.is_empty() && !text.is_empty() => {
                            message["content"] = json!(format!("{existing}\n\n{text}"));
                        }
                        Some(existing) if !existing.is_empty() => {}
                        _ => message["content"] = json!(text),
                    }
                } else {
                    out.push(json!({ "role": "assistant", "content": text }));
                }
            }
            Item::Reasoning { .. } if thinking => {
                let Some(opaque) = item.own_opaque(PROVIDER, model).and_then(Value::as_object)
                else {
                    continue;
                };
                let Some((key, value)) = reasoning_field(opaque) else {
                    continue;
                };
                if let Some(message) = out.last_mut().filter(|m| m["role"] == "assistant") {
                    message[key] = value.clone();
                } else {
                    let mut message = json!({ "role": "assistant" });
                    message[key] = value.clone();
                    out.push(message);
                }
            }
            Item::Reasoning { .. } => {}
            Item::ToolCall { id, name, args, .. } => {
                let call = json!({
                    "id": wire_id(id),
                    "type": "function",
                    "function": { "name": wire_tool_name(name), "arguments": args },
                });
                if let Some(message) = out.last_mut().filter(|m| m["role"] == "assistant") {
                    if message.get("tool_calls").is_none() {
                        message["tool_calls"] = json!([]);
                    }
                    message["tool_calls"].as_array_mut().unwrap().push(call);
                } else {
                    out.push(json!({ "role": "assistant", "tool_calls": [call] }));
                }
            }
            Item::ToolResult {
                id, output, images, ..
            } => {
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": wire_id(id),
                    "content": output,
                }));
                pending_images.push(id, images);
            }
        }
    }
    pending_images.flush_into(&mut out);

    // With thinking on, an assistant tool-call turn without `reasoning_content`
    // is a 400 ("thinking is enabled but reasoning_content is missing in
    // assistant tool call message"). Turns minted by another model or provider,
    // or whose reasoning came back empty, have none to give; an empty one is
    // what kimi-cli sends for "reasoned, but empty".
    if thinking {
        for message in out.iter_mut().filter(|m| m["role"] == "assistant") {
            let object = message.as_object().expect("assistant messages are objects");
            if reasoning_field(object).is_none() {
                message["reasoning_content"] = json!("");
            }
        }
    }
    out
}

fn reasoning_field(object: &Map<String, Value>) -> Option<(&str, &Value)> {
    ["reasoning_content", "reasoning", "reasoning_details"]
        .into_iter()
        .find_map(|key| object.get(key).map(|value| (key, value)))
}

fn wire_id(id: &str) -> String {
    if valid_identifier(id) {
        id.to_string()
    } else {
        format!("call_{}", short_hash(id))
    }
}

pub struct Accumulator {
    model: String,
    tool_names: BTreeMap<String, String>,
    text: String,
    reasoning: String,
    reasoning_key: Option<String>,
    tools: ToolCallAccumulator,
    pub usage: Usage,
    usage_counts: UsageAccumulator,
    measured_usage: bool,
    finish_reason: Option<String>,
    started: Instant,
    pub ttft: Option<Duration>,
}

impl Accumulator {
    pub fn new(model: &str, started: Instant) -> Self {
        Self {
            model: model.into(),
            tool_names: BTreeMap::new(),
            text: String::new(),
            reasoning: String::new(),
            reasoning_key: None,
            tools: ToolCallAccumulator::new(),
            usage: Usage::default(),
            usage_counts: UsageAccumulator::default(),
            measured_usage: false,
            finish_reason: None,
            started,
            ttft: None,
        }
    }

    pub(crate) fn with_request_tools(mut self, req: &Request<'_>) -> Self {
        self.tool_names = tool_names(req);
        self
    }

    #[cfg(test)]
    pub fn with_tool_names<'a>(mut self, names: impl IntoIterator<Item = &'a str>) -> Self {
        self.tool_names = bruh_core::provider::wire_tool_names(names);
        self
    }

    pub(crate) fn interruption_usage(&self) -> Option<Usage> {
        self.usage_counts.interruption_usage()
    }

    /// Fold usage fields without losing details reported before their totals.
    /// Both response outcomes publish only details backed by those totals.
    pub fn event(&mut self, value: &Value, tx: &EventTx) -> Result<()> {
        if let Some(usage) = usage(value) {
            self.usage = bounded_usage(self.usage_counts.push(usage, None));
            self.measured_usage = true;
        }
        if let Some(error) = value.get("error") {
            let message = format!("kimi-code: provider error: {error}");
            if self.measured_usage {
                return Err(ResponseFailure::new(message, self.usage, self.ttft).into());
            }
            bail!("{message}");
        }
        let Some(choice) = value["choices"].as_array().and_then(|c| c.first()) else {
            return Ok(());
        };
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finish_reason = Some(reason.into());
        }
        let Some(delta) = choice.get("delta") else {
            return Ok(());
        };
        if let Some(text) = delta["content"].as_str().filter(|s| !s.is_empty()) {
            self.first_delta();
            self.text.push_str(text);
            let _ = tx.send(Event::TextDelta(text.into()));
        }
        for key in ["reasoning_content", "reasoning", "reasoning_details"] {
            if let Some(text) = delta[key].as_str().filter(|s| !s.is_empty()) {
                self.first_delta();
                self.reasoning_key.get_or_insert_with(|| key.into());
                self.reasoning.push_str(text);
                let _ = tx.send(Event::ReasoningDelta(text.into()));
                break;
            }
        }
        if let Some(calls) = delta["tool_calls"].as_array()
            && self.tools.push_deltas(calls, PROVIDER)?
        {
            self.first_delta();
        }
        Ok(())
    }

    fn first_delta(&mut self) {
        if self.ttft.is_none() {
            self.ttft = Some(self.started.elapsed());
        }
    }

    pub fn finish(self) -> Result<Vec<Item>> {
        let fail = |message: String| -> anyhow::Error {
            if self.measured_usage {
                ResponseFailure::new(message, self.usage, self.ttft).into()
            } else {
                anyhow::anyhow!(message)
            }
        };
        match self.finish_reason.as_deref() {
            Some("stop" | "tool_calls") => {}
            Some("length") if self.interruption_usage().is_some() => {
                return Err(ResponseFailure::truncated(
                    "kimi-code: response cut off at the output limit (length)",
                    self.usage,
                    self.ttft,
                )
                .into());
            }
            Some(reason) => {
                return Err(fail(format!(
                    "kimi-code: response did not complete: {reason}"
                )));
            }
            None => {
                return Err(fail(
                    "kimi-code: stream ended without a finish reason".into(),
                ));
            }
        }
        if self.text.trim().is_empty() && self.tools.is_empty() {
            let message = if self.reasoning.is_empty() {
                "kimi-code: response completed without usable output"
            } else {
                "kimi-code: response contained reasoning but no answer or tool call"
            }
            .to_string();
            if self.finish_reason.as_deref() == Some("stop") && self.measured_usage {
                return Err(ResponseFailure::silent(message, self.usage, self.ttft).into());
            }
            return Err(fail(message));
        }

        self.tools
            .validate(PROVIDER)
            .map_err(|error| fail(error.to_string()))?;
        let mut items = Vec::new();
        if !self.reasoning.is_empty() {
            let key = self.reasoning_key.as_deref().unwrap_or("reasoning_content");
            let text = self.reasoning.clone();
            let mut opaque = Map::new();
            opaque.insert(key.into(), Value::String(self.reasoning));
            items.push(Item::Reasoning {
                text,
                opaque: Some(Opaque::new(PROVIDER, &self.model, Value::Object(opaque))),
            });
        }
        if !self.text.is_empty() {
            items.push(Item::assistant(self.text));
        }
        items.extend(self.tools.into_calls().into_iter().map(|call| {
            let name = self
                .tool_names
                .get(&call.name)
                .cloned()
                .unwrap_or(call.name);
            Item::ToolCall {
                id: if call.id.is_empty() {
                    format!("call_{}", uuid::Uuid::new_v4().simple())
                } else {
                    call.id
                },
                name,
                args: call.args,
                opaque: None,
            }
        }));
        Ok(items)
    }
}

fn usage(value: &Value) -> Option<&Value> {
    value
        .get("usage")
        .filter(|v| v.is_object())
        .or_else(|| value.pointer("/choices/0/usage").filter(|v| v.is_object()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::provider::ToolSpec;

    #[test]
    fn omitted_call_arguments_differ_from_an_explicit_empty_string() {
        let (tx, _rx) = bruh_core::event::channel();
        let run = |args: Option<&str>| {
            let mut acc = Accumulator::new("kimi-code", Instant::now());
            let mut function = json!({"name":"read"});
            if let Some(args) = args {
                function["arguments"] = json!(args);
            }
            acc.event(&json!({"choices":[{"delta":{"content":"ok","tool_calls":[{"index":0,"id":"call","function":function}]},"finish_reason":"tool_calls"}]}), &tx)
                .unwrap();
            acc
        };
        let error = run(None).finish().expect_err("missing arguments must fail");
        assert!(format!("{error:#}").contains("arguments"));
        let acc = run(Some(""));
        let items = acc.finish().unwrap();
        assert!(matches!(items.last(), Some(Item::ToolCall { args, .. }) if args.is_empty()));
    }



    #[test]
    fn detail_only_usage_keeps_measured_failure_classification() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut acc = Accumulator::new("test", Instant::now());
        acc.event(
            &json!({"choices":[{"finish_reason":"stop"}],"usage":{"completion_tokens_details":{"reasoning_tokens":2}}}),
            &tx,
        )
        .unwrap();
        let error = acc.finish().unwrap_err();
        let failure = error.downcast_ref::<ResponseFailure>().unwrap();
        assert!(failure.is_silent());
        assert_eq!(failure.usage().reasoning, 0);
    }

    #[test]
    fn sparse_error_usage_does_not_invent_a_missing_prompt_total() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut acc = Accumulator::new("fixture", Instant::now());
        for chunk in [
            json!({"usage":{"prompt_tokens_details":{"cached_tokens":9}}}),
            json!({"usage":{"completion_tokens":5}}),
        ] {
            acc.event(&chunk, &tx).unwrap();
        }
        let error = acc.event(&json!({"error":{"code":503}}), &tx).unwrap_err();
        let failure = error.downcast_ref::<ResponseFailure>().unwrap();
        assert_eq!(failure.usage(), Usage { output: 5, ..Usage::default() });
    }

    #[test]
    fn split_usage_preserves_earlier_counts() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut acc = Accumulator::new("kimi-demo", Instant::now());
        for chunk in [
            json!({"usage":{"prompt_tokens_details":{"cached_tokens":9},"completion_tokens_details":{"reasoning_tokens":2}}}),
            json!({"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":13,"completion_tokens":8}}),
            json!({"choices":[],"usage":{"completion_tokens":5}}),
        ] {
            acc.event(&chunk, &tx).unwrap();
        }
        let usage = acc.usage;
        acc.finish().unwrap();
        assert_eq!(
            (usage.input, usage.cached_input, usage.output, usage.reasoning),
            (13, 9, 5, 2)
        );
    }

    fn request<'a>(items: &'a [Item], tools: &'a [ToolSpec]) -> Request<'a> {
        Request {
            conversation_id: None,
            output: Default::default(),
            model: "k3",
            effort: Some("high"),
            system: "be terse",
            items,
            tools,
        }
    }

    #[test]
    fn request_uses_kimis_thinking_and_tool_shape() {
        let tools = [ToolSpec {
            name: "bash".into(),
            description: "run".into(),
            parameters: json!({ "type": "object" }),
        }];
        let body = request_body(&request(&[Item::user("hi")], &tools), true);

        assert_eq!(
            body["thinking"],
            json!({ "type": "enabled", "keep": "all", "effort": "high" })
        );
        assert_eq!(body["tools"][0]["function"]["name"], "bash");
        assert_eq!(body["messages"][0]["role"], "system");
    }

    #[test]
    fn tool_choice_none_preserves_tools_and_the_prompt() {
        let tools = [ToolSpec {
            name: "read".into(),
            description: "read".into(),
            parameters: json!({"type":"object"}),
        }];
        let items = [Item::user("hi"), Item::assistant("answer")];
        let mut req = request(&items, &tools);
        let original = request_body(&req, true);
        req.output.tool_choice = bruh_core::provider::ToolChoice::None;
        let summary = request_body(&req, true);
        assert_eq!(summary["tool_choice"], "none");
        for key in ["messages", "tools", "thinking"] {
            assert_eq!(summary[key], original[key]);
        }
    }

    #[test]
    fn native_reasoning_replays_only_to_the_model_that_minted_it() {
        let own = Item::Reasoning {
            text: "thought".into(),
            opaque: Some(Opaque::new(
                PROVIDER,
                "k3",
                json!({ "reasoning_content": "thought" }),
            )),
        };
        let foreign = Item::Reasoning {
            text: "secret".into(),
            opaque: Some(Opaque::new(
                PROVIDER,
                "kimi-for-coding",
                json!({ "reasoning_content": "secret" }),
            )),
        };
        let body = request_body(
            &request(&[own, Item::assistant("answer"), foreign], &[]),
            true,
        );

        assert_eq!(body["messages"][1]["reasoning_content"], "thought");
        assert!(!body.to_string().contains("secret"));
    }

    #[test]
    fn every_assistant_turn_carries_reasoning_while_thinking() {
        // A session moved from k3 to another model replays tool calls whose
        // reasoning belongs to k3; without the field Kimi answers 400.
        let call = Item::ToolCall {
            id: "call_1".into(),
            name: "read".into(),
            args: "{}".into(),
            opaque: None,
        };
        let items = [call];
        let body = request_body(&request(&items, &[]), true);
        assert_eq!(body["messages"][1]["role"], "assistant");
        assert_eq!(body["messages"][1]["reasoning_content"], "");
        let off = request_body(&request(&items, &[]), false);
        assert!(off["messages"][1].get("reasoning_content").is_none());
    }

    #[test]
    fn tool_ids_are_sanitized_the_same_way_for_call_and_result() {
        let id = "call|id-with-a-separator";
        let items = [
            Item::ToolCall {
                id: id.into(),
                name: "read".into(),
                args: "{}".into(),
                opaque: None,
            },
            Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: id.into(),
                output: "ok".into(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            },
        ];
        let body = request_body(&request(&items, &[]), true);
        assert_eq!(
            body["messages"][1]["tool_calls"][0]["id"],
            body["messages"][2]["tool_call_id"]
        );
    }

    #[test]
    fn an_image_in_a_result_follows_it_as_a_user_turn() {
        let items = [
            Item::ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                args: r#"{"path":"picture.png"}"#.into(),
                opaque: None,
            },
            Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: "call_1".into(),
                output: "Image file attached".into(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: vec![bruh_core::item::Image {
                    media_type: "image/png".into(),
                    data: "cGl4ZWxz".into(),
                }],
            },
        ];

        let body = request_body(&request(&items, &[]), true);

        assert_eq!(body["messages"][2]["role"], "tool");
        assert_eq!(body["messages"][2]["content"], "Image file attached");
        assert_eq!(body["messages"][3]["role"], "user");
        assert_eq!(body["messages"][3]["content"][1]["type"], "image_url");
        assert_eq!(
            body["messages"][3]["content"][1]["image_url"]["url"],
            "data:image/png;base64,cGl4ZWxz"
        );
    }

    #[test]
    fn ttft_ignores_role_empty_content_and_tool_metadata() {
        let (tx, _) = bruh_core::event::channel();
        for output in [
            json!({"content":"x"}),
            json!({"reasoning_content":"x"}),
            json!({"tool_calls":[{"index":0,"function":{"name":"read"}}]}),
            json!({"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]}),
        ] {
            let mut acc = Accumulator::new("k3", Instant::now() - Duration::from_secs(2));
            for delta in [
                json!({"role":"assistant"}),
                json!({"content":"","reasoning_content":""}),
                json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"","arguments":""}}]}),
            ] {
                acc.event(&json!({"choices":[{"delta":delta}]}), &tx)
                    .unwrap();
                assert_eq!(acc.ttft, None);
            }
            acc.event(&json!({"choices":[{"delta":output}]}), &tx)
                .unwrap();
            let first = acc.ttft.unwrap();
            assert!(first >= Duration::from_secs(2));
            acc.event(&json!({"choices":[{"delta":output}]}), &tx)
                .unwrap();
            assert_eq!(acc.ttft, Some(first));
        }
    }

    #[test]
    fn stream_accumulates_reasoning_tools_and_choice_usage() {
        let (tx, _) = bruh_core::event::channel();
        let mut acc = Accumulator::new("k3", Instant::now());
        acc.event(
            &json!({"choices":[{"delta":{"reasoning_content":"think"}}]}),
            &tx,
        )
        .unwrap();
        acc.event(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"bash","arguments":"{}"}}]},"finish_reason":"tool_calls","usage":{"prompt_tokens":10,"completion_tokens":4}}]}), &tx).unwrap();

        assert_eq!(acc.usage.input, 10);
        let items = acc.finish().unwrap();
        assert!(
            matches!(&items[0], Item::Reasoning { text, opaque: Some(_), .. } if text == "think")
        );
        assert!(matches!(&items[1], Item::ToolCall { id, .. } if id == "call_1"));
    }

    #[test]
    fn length_notice_requires_a_reported_count() {
        let (tx, _rx) = bruh_core::event::channel();
        for (usage, measured) in [
            (json!({}), false),
            (json!({"completion_tokens":0}), true),
            (
                json!({"completion_tokens_details":{"reasoning_tokens":5}}),
                true,
            ),
        ] {
            let mut acc = Accumulator::new("fixture", Instant::now());
            acc.event(
                &json!({"choices":[{"delta":{},"finish_reason":"length"}],"usage":usage}),
                &tx,
            )
            .unwrap();
            let error = acc.finish().unwrap_err();
            let failure = error.downcast_ref::<ResponseFailure>();
            assert_eq!(failure.is_some_and(ResponseFailure::is_truncated), measured);
            assert_eq!(failure.is_some_and(ResponseFailure::is_resample), measured);
        }
    }

    #[test]
    fn truncated_stream_is_an_error() {
        let (tx, _) = bruh_core::event::channel();
        let mut acc = Accumulator::new("k3", Instant::now());
        acc.event(
            &json!({"choices":[{"delta":{"content":"partial"},"finish_reason":"length"}]}),
            &tx,
        )
        .unwrap();

        assert!(acc.finish().unwrap_err().to_string().contains("length"));
    }

    #[test]
    fn mcp_and_oversized_tool_names_encode_safely_and_decode_through_reverse_map() {
        let mcp = "server.get_status";
        let long_a = format!("server.{}", "a".repeat(120));
        let long_b = format!("server.{}", "a".repeat(119) + "b");
        let reserved = wire_tool_name(mcp);

        for name in [mcp, &long_a, &long_b, &reserved] {
            let wire = wire_tool_name(name);
            assert!(valid_identifier(&wire), "invalid wire name {wire}");
        }
        assert_ne!(wire_tool_name(&long_a), wire_tool_name(&long_b));
        assert_ne!(wire_tool_name(&reserved), reserved);

        let tools = [
            ToolSpec {
                name: mcp.into(),
                description: "status".into(),
                parameters: json!({ "type": "object" }),
            },
            ToolSpec {
                name: reserved.clone(),
                description: "reserved".into(),
                parameters: json!({ "type": "object" }),
            },
        ];
        let items = [
            Item::ToolCall {
                id: "c1".into(),
                name: mcp.into(),
                args: "{}".into(),
                opaque: None,
            },
            Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: "c1".into(),
                output: "ok".into(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            },
        ];
        let body = request_body(&request(&items, &tools), true);
        assert_eq!(body["tools"][0]["function"]["name"], wire_tool_name(mcp));
        assert_eq!(
            body["tools"][1]["function"]["name"],
            wire_tool_name(&reserved)
        );
        assert_eq!(
            body["messages"][1]["tool_calls"][0]["function"]["name"],
            wire_tool_name(mcp)
        );

        let (tx, _) = bruh_core::event::channel();
        let mut acc = Accumulator::new("k3", Instant::now()).with_tool_names([
            mcp,
            reserved.as_str(),
            "read",
        ]);
        acc.event(
            &json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c2","function":{"name":wire_tool_name(mcp),"arguments":"{}"}},
                {"index":1,"id":"c3","function":{"name":wire_tool_name(&reserved),"arguments":"{}"}},
                {"index":2,"id":"c4","function":{"name":"unlisted_tool","arguments":"{}"}}
            ]},"finish_reason":"tool_calls"}]}),
            &tx,
        )
        .unwrap();
        let decoded = acc.finish().unwrap();
        assert!(matches!(&decoded[0], Item::ToolCall { name, .. } if name == mcp));
        assert!(matches!(&decoded[1], Item::ToolCall { name, .. } if name == &reserved));
        assert!(matches!(&decoded[2], Item::ToolCall { name, .. } if name == "unlisted_tool"));
    }

    #[test]
    fn terminal_failures_preserve_usage_and_empty_stop_is_silent() {
        let (tx, _) = bruh_core::event::channel();

        // Truncated with usage -> output-limit resample carrying usage and ttft.
        let mut acc = Accumulator::new("k3", Instant::now() - Duration::from_secs(1));
        acc.event(
            &json!({"choices":[{"delta":{"content":"partial"},"finish_reason":"length"}],"usage":{"prompt_tokens":12,"completion_tokens":5}}),
            &tx,
        )
        .unwrap();
        let err = acc.finish().unwrap_err();
        let failure = err.downcast_ref::<ResponseFailure>().unwrap();
        assert!(failure.is_truncated() && !failure.is_silent());
        assert_eq!(failure.usage().input, 12);
        assert_eq!(failure.usage().output, 5);
        assert!(failure.ttft().is_some());

        // Missing finish_reason with usage -> non-silent ResponseFailure carrying usage.
        let mut acc = Accumulator::new("k3", Instant::now());
        acc.event(
            &json!({"choices":[{"delta":{"content":"partial"}}],"usage":{"prompt_tokens":7,"completion_tokens":2}}),
            &tx,
        )
        .unwrap();
        let err = acc.finish().unwrap_err();
        let failure = err.downcast_ref::<ResponseFailure>().unwrap();
        assert!(!failure.is_silent());
        assert_eq!(failure.usage().input, 7);

        // Reasoning-only with finish_reason="stop" and usage -> silent ResponseFailure.
        let mut acc = Accumulator::new("k3", Instant::now());
        acc.event(
            &json!({"choices":[{"delta":{"reasoning_content":"hmm"},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":9,"completion_tokens_details":{"reasoning_tokens":9}}}),
            &tx,
        )
        .unwrap();
        let err = acc.finish().unwrap_err();
        let failure = err.downcast_ref::<ResponseFailure>().unwrap();
        assert!(failure.is_silent());
        assert_eq!(failure.usage().input, 20);
        assert_eq!(failure.usage().reasoning, 9);

        // Empty stop without measured usage -> not silent.
        let mut acc = Accumulator::new("k3", Instant::now());
        acc.event(
            &json!({"choices":[{"delta":{"reasoning_content":"hmm"},"finish_reason":"stop"}]}),
            &tx,
        )
        .unwrap();
        let err = acc.finish().unwrap_err();
        assert!(err.downcast_ref::<ResponseFailure>().is_none());
    }

    #[test]
    fn parallel_tool_results_emit_all_tool_messages_before_images() {
        let img = bruh_core::item::Image {
            media_type: "image/png".into(),
            data: "cGl4ZWxz".into(),
        };
        let items = [
            Item::ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                args: "{}".into(),
                opaque: None,
            },
            Item::ToolCall {
                id: "call_2".into(),
                name: "read".into(),
                args: "{}".into(),
                opaque: None,
            },
            Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: "call_1".into(),
                output: "first".into(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: vec![img.clone()],
            },
            Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: "call_2".into(),
                output: "second".into(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: vec![img],
            },
        ];

        let body = request_body(&request(&items, &[]), true);
        let roles: Vec<&str> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["system", "assistant", "tool", "tool", "user"]);
        assert_eq!(body["messages"][2]["tool_call_id"], "call_1");
        assert_eq!(body["messages"][3]["tool_call_id"], "call_2");
        assert_eq!(body["messages"][4]["content"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn tool_result_images_flush_before_following_turn() {
        let img = bruh_core::item::Image {
            media_type: "image/png".into(),
            data: "cGl4ZWxz".into(),
        };
        let items = [
            Item::ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                args: "{}".into(),
                opaque: None,
            },
            Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: "call_1".into(),
                output: "done".into(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: vec![img],
            },
            Item::assistant("saw it"),
            Item::user("next"),
        ];

        let body = request_body(&request(&items, &[]), true);
        let roles: Vec<&str> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            ["system", "assistant", "tool", "user", "assistant", "user"]
        );
        assert_eq!(body["messages"][2]["tool_call_id"], "call_1");
        assert!(
            body["messages"][3]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("call_1"),
            "{}",
            body["messages"][3]
        );
        assert_eq!(body["messages"][4]["content"], "saw it");
        assert_eq!(body["messages"][5]["content"], "next");
    }

    #[test]
    fn consecutive_assistant_messages_append_instead_of_overwriting() {
        let items = [
            Item::user("hi"),
            Item::assistant("commentary"),
            Item::assistant("final answer"),
        ];
        let body = request_body(&request(&items, &[]), true);
        assert_eq!(body["messages"].as_array().unwrap().len(), 3);
        assert_eq!(body["messages"][2]["content"], "commentary\n\nfinal answer");
    }

    #[test]
    fn streamed_tool_calls_assign_id_and_name_and_isolate_slots() {
        let (tx, _) = bruh_core::event::channel();

        // Repeated id/name on the same index must overwrite, not concatenate,
        // and reusing an index with a different id opens a new slot.
        let mut acc = Accumulator::new("k3", Instant::now());
        acc.event(
            &json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"call_1","function":{"name":"read","arguments":"{\"a\":"}}
            ]}}]}),
            &tx,
        )
        .unwrap();
        acc.event(
            &json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"call_1","function":{"name":"read","arguments":"1}"}},
                {"index":0,"id":"call_2","function":{"name":"bash","arguments":"{}"}}
            ]},"finish_reason":"tool_calls"}]}),
            &tx,
        )
        .unwrap();
        let items = acc.finish().unwrap();
        assert_eq!(items.len(), 2);
        assert!(
            matches!(&items[0], Item::ToolCall { id, name, args, .. } if id == "call_1" && name == "read" && args == "{\"a\":1}")
        );
        assert!(
            matches!(&items[1], Item::ToolCall { id, name, args, .. } if id == "call_2" && name == "bash" && args == "{}")
        );

        // Parallel calls without `index` isolate by `id`, and trailing
        // unkeyed argument deltas follow the last unkeyed slot.
        let mut acc = Accumulator::new("k3", Instant::now());
        acc.event(
            &json!({"choices":[{"delta":{"tool_calls":[
                {"id":"call_a","function":{"name":"read","arguments":"{\"p\":"}},
                {"function":{"arguments":"\"x\"}"}},
                {"id":"call_b","function":{"name":"bash","arguments":"{\"cmd\":\"ls\"}"}}
            ]},"finish_reason":"tool_calls"}]}),
            &tx,
        )
        .unwrap();
        let items = acc.finish().unwrap();
        assert_eq!(items.len(), 2);
        assert!(
            matches!(&items[0], Item::ToolCall { id, name, args, .. } if id == "call_a" && name == "read" && args == "{\"p\":\"x\"}")
        );
        assert!(
            matches!(&items[1], Item::ToolCall { id, name, args, .. } if id == "call_b" && name == "bash" && args == "{\"cmd\":\"ls\"}")
        );

        // Missing function name is a terminal failure rather than an empty-name call.
        let mut acc = Accumulator::new("k3", Instant::now());
        acc.event(
            &json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_x","function":{"arguments":"{}"}}]},"finish_reason":"tool_calls"}]}),
            &tx,
        )
        .unwrap();
        assert!(
            acc.finish()
                .unwrap_err()
                .to_string()
                .contains("malformed function_call")
        );
    }
}
