use anyhow::{Context, Result};
use bruh_chat_completions::{ToolCallAccumulator, ToolResultImages, UsageAccumulator, bounded_usage};
use bruh_core::event::{Event, EventTx};
use bruh_core::item::{Item, Role, Usage};
use bruh_core::provider::{
    Interrupted, Request, Response, ResponseFailure, tool_names, wire_tool_name,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub fn request_body(req: &Request<'_>) -> Value {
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
        "messages": messages(req.system, req.items),
    });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }
    if let Some(effort) = req.effort {
        body["reasoning_effort"] = json!(effort);
    }
    if req.output.tool_choice == bruh_core::provider::ToolChoice::None && !req.tools.is_empty() {
        body["tool_choice"] = json!("none");
    }
    if let Some(format) = &req.output.json_schema {
        body["response_format"] = json!({"type": "json_schema", "json_schema": {
            "name": format.name, "schema": format.schema, "strict": true,
        }});
    }
    body
}

/// Fold assistant prose after tool calls into the same message as the calls.
/// Keep earlier prose, with a blank line only between nonempty fragments.
fn messages(system: &str, items: &[Item]) -> Vec<Value> {
    let mut out = vec![json!({ "role": "system", "content": system })];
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
                if let Some(message) = out
                    .last_mut()
                    .filter(|m| m["role"] == "assistant" && m.get("tool_calls").is_some())
                {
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
            // Chat Completions has no portable field for replaying reasoning.
            // Sending it as assistant prose teaches reasoning models to imitate
            // their old scratchpad instead of producing a final answer.
            Item::Reasoning { .. } => {}
            Item::ToolCall { id, name, args, .. } => {
                let call = json!({
                    "id": id,
                    "type": "function",
                    "function": { "name": wire_tool_name(name), "arguments": args },
                });
                if let Some(message) = out.last_mut().filter(|m| m["role"] == "assistant") {
                    if message.get("tool_calls").is_none() {
                        message["tool_calls"] = json!([]);
                    }
                    message["tool_calls"].as_array_mut().unwrap().push(call);
                } else {
                    out.push(json!({ "role": "assistant", "content": null, "tool_calls": [call] }));
                }
            }
            Item::ToolResult {
                id, output, images, ..
            } => {
                out.push(json!({
                    "role": "tool", "tool_call_id": id, "content": output,
                }));
                // A `tool` message is text-only across the servers that
                // implement this API, and the ones that would accept an array
                // disagree about its shape. So images are buffered until the
                // run of tool results ends, then emitted in one user turn.
                pending_images.push(id, images);
            }
        }
    }
    pending_images.flush_into(&mut out);
    out
}

pub struct Accumulator {
    text: String,
    reasoning: String,
    tools: ToolCallAccumulator,
    tool_names: BTreeMap<String, String>,
    pub usage: Usage,
    usage_counts: UsageAccumulator,
    measured_usage: bool,
    finish_reason: Option<String>,
    done: bool,
    started: Instant,
    pub ttft: Option<Duration>,
}

fn is_retryable_stream_error(error: &Value) -> bool {
    let transient_type = matches!(
        error["type"].as_str(),
        Some("server_error" | "rate_limit_error")
    );
    let transient_code = matches!(
        error["code"].as_str(),
        Some("internal_server_error" | "rate_limit_exceeded")
    ) || error["code"]
        .as_u64()
        .is_some_and(|status| status == 429 || (500..600).contains(&status));
    transient_type || transient_code
}

impl Accumulator {
    pub fn new(_model: &str, started: Instant) -> Self {
        Self {
            text: String::new(),
            reasoning: String::new(),
            tools: ToolCallAccumulator::new(),
            tool_names: BTreeMap::new(),
            usage: Usage::default(),
            usage_counts: UsageAccumulator::default(),
            measured_usage: false,
            finish_reason: None,
            done: false,
            started,
            ttft: None,
        }
    }

    pub(crate) fn with_request_tools(mut self, req: &Request<'_>) -> Self {
        self.tool_names = tool_names(req);
        self
    }

    pub fn mark_done(&mut self) {
        self.done = true;
    }

    pub(crate) fn has_terminal_failure(&self) -> bool {
        self.finish_reason
            .as_deref()
            .is_some_and(|reason| !matches!(reason, "stop" | "tool_calls"))
    }

    pub(crate) fn failure(&self, message: impl Into<String>) -> anyhow::Error {
        let message = message.into();
        self.measured_interruption(&message)
            .unwrap_or_else(|| anyhow::anyhow!(message))
    }

    fn stream_error(&self, error: &Value) -> anyhow::Error {
        let message = format!("openai-compat: provider error: {error}");
        if let Some(failure) = self.measured_interruption(&message) {
            return failure;
        }
        if is_retryable_stream_error(error) {
            return Interrupted::new(
                "openai-compat: stream interrupted",
                anyhow::anyhow!(message),
                true,
            )
            .into();
        }
        anyhow::anyhow!(message)
    }

    pub(crate) fn measured_interruption(&self, message: impl Into<String>) -> Option<anyhow::Error> {
        self.usage_counts.interruption_usage().map(|usage| {
            ResponseFailure::new(message, usage, self.ttft).into()
        })
    }

    /// Unpaired usage details stay buffered until their totals arrive;
    /// published success and failure usage obey the same bounds.
    fn record_usage(&mut self, value: &Value, strict: bool) -> Result<()> {
        if let Some(usage) = value
            .get("usage")
            .filter(|v| !v.is_null())
            .or_else(|| value.pointer("/choices/0/usage").filter(|v| !v.is_null()))
        {
            let obj = usage
                .as_object()
                .context("openai-compat: malformed usage: expected object")?;
            if strict {
                for key in ["prompt_tokens", "completion_tokens"] {
                    if let Some(count) = obj.get(key).filter(|v| !v.is_null()) {
                        count
                            .as_u64()
                            .with_context(|| format!("openai-compat: malformed usage {key}"))?;
                    }
                }
            }
            self.measured_usage |= usage["prompt_tokens"].is_u64() || usage["completion_tokens"].is_u64();
            self.usage = bounded_usage(self.usage_counts.push(usage, None));
        }
        Ok(())
    }

    pub fn event(&mut self, value: &Value, tx: &EventTx) -> Result<()> {
        if let Some(error) = value.get("error").filter(|v| !v.is_null()) {
            // An error frame may contain both valid and invalid counters.
            // Preserve each valid count without masking the provider's error.
            let _ = self.record_usage(value, false);
            return Err(self.stream_error(error));
        }
        self.record_usage(value, true)?;
        let Some(choice) = value["choices"].as_array().and_then(|c| c.first()) else {
            return Ok(());
        };
        if let Some(reason) = choice.get("finish_reason").filter(|v| !v.is_null()) {
            let reason = reason
                .as_str()
                .filter(|s| !s.is_empty())
                .context("openai-compat: malformed finish_reason: expected nonempty string")?;
            self.finish_reason = Some(reason.into());
        }
        let Some(delta) = choice.get("delta").filter(|v| !v.is_null()) else {
            return Ok(());
        };
        if let Some(text) = delta["content"].as_str().filter(|s| !s.is_empty()) {
            self.first_delta();
            self.text.push_str(text);
            let _ = tx.send(Event::TextDelta(text.into()));
        }
        // The first nonempty one: a server may send an empty `reasoning` beside
        // a filled `reasoning_content`.
        let thought = ["reasoning", "reasoning_content"]
            .into_iter()
            .find_map(|key| delta[key].as_str().filter(|s| !s.is_empty()));
        if let Some(text) = thought {
            self.first_delta();
            self.reasoning.push_str(text);
            let _ = tx.send(Event::ReasoningDelta(text.into()));
        }
        if let Some(calls) = delta["tool_calls"].as_array()
            && self.tools.push_deltas(calls, "openai-compat")?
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

    pub fn finish(self) -> Result<Response> {
        let reason = match self.finish_reason.as_deref() {
            Some(reason @ ("stop" | "tool_calls")) => reason,
            Some("length") if self.done && self.usage_counts.interruption_usage().is_some() => {
                return Err(ResponseFailure::truncated(
                    "openai-compat: response cut off at the output limit (length)",
                    self.usage,
                    self.ttft,
                )
                .into());
            }
            Some(other) => {
                return Err(
                    self.failure(format!("openai-compat: response did not complete: {other}"))
                );
            }
            None => {
                return Err(self.failure("openai-compat: stream ended without a finish_reason"));
            }
        };
        if !self.done {
            return Err(self.failure("openai-compat: stream ended before [DONE]"));
        }
        let has_output = !self.text.trim().is_empty() || !self.tools.is_empty();
        if !has_output {
            let message = if self.reasoning.is_empty() {
                format!(
                    "openai-compat: model completed without returning an answer or tool call (finish_reason: {reason})"
                )
            } else {
                format!(
                    "openai-compat: model completed after reasoning without returning an answer or tool call (finish_reason: {reason})"
                )
            };
            return Err(if reason == "stop" && self.measured_usage {
                ResponseFailure::silent(message, self.usage, self.ttft).into()
            } else {
                self.failure(message)
            });
        }
        if self.tools.calls().iter().any(|call| call.id.is_empty()) {
            return Err(self.failure(
                "openai-compat: malformed function_call: expected nonempty id",
            ));
        }
        self.tools
            .validate("openai-compat")
            .map_err(|error| self.failure(error.to_string()))?;
        let mut items = Vec::new();
        if !self.reasoning.is_empty() {
            items.push(Item::Reasoning {
                text: self.reasoning,
                opaque: None,
            });
        }
        if !self.text.is_empty() {
            items.push(Item::assistant(self.text));
        }
        items.extend(self.tools.into_calls().into_iter().map(|call| {
            Item::ToolCall {
                id: call.id,
                name: self
                    .tool_names
                    .get(&call.name)
                    .cloned()
                    .unwrap_or(call.name),
                args: call.args,
                opaque: None,
            }
        }));
        Ok(Response {
            items,
            usage: self.usage,
            ttft: self.ttft,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::provider::ToolSpec;

    #[test]
    fn omitted_call_arguments_differ_from_an_explicit_empty_string() {
        let (tx, _rx) = bruh_core::event::channel();
        let run = |args: Option<&str>| {
            let mut acc = Accumulator::new("openai-compat", Instant::now());
            let mut function = json!({"name":"read"});
            if let Some(args) = args {
                function["arguments"] = json!(args);
            }
            acc.event(&json!({"choices":[{"delta":{"content":"ok","tool_calls":[{"index":0,"id":"call","function":function}]},"finish_reason":"tool_calls"}]}), &tx)
                .unwrap();
        acc.mark_done();
            acc
        };
        let error = run(None).finish().err().expect("missing arguments must fail");
        assert!(format!("{error:#}").contains("arguments"));
        let acc = run(Some(""));
        let items = acc.finish().unwrap().items;
        assert!(matches!(items.last(), Some(Item::ToolCall { args, .. }) if args.is_empty()));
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
            acc.mark_done();
            let error = acc.finish().err().unwrap();
            let failure = error.downcast_ref::<ResponseFailure>();
            assert_eq!(failure.is_some_and(ResponseFailure::is_truncated), measured);
            assert_eq!(failure.is_some(), measured);
        }
    }

    #[test]
    fn published_usage_omits_details_without_corresponding_totals() {
        let (tx, _rx) = bruh_core::event::channel();
        for reason in ["stop", "length"] {
            let mut acc = Accumulator::new("fixture", Instant::now());
            for chunk in [
                json!({"choices":[{"delta":{"content":"ok"},"finish_reason":reason}],"usage":{"completion_tokens":5}}),
                json!({"usage":{"prompt_tokens_details":{"cached_tokens":9}}}),
            ] {
                acc.event(&chunk, &tx).unwrap();
            }
            acc.mark_done();
            let usage = match acc.finish() {
                Ok(response) if reason == "stop" => response.usage,
                Err(error) if reason == "length" => error.downcast_ref::<ResponseFailure>().unwrap().usage(),
                _ => panic!("unexpected outcome for finish_reason {reason}"),
            };
            assert_eq!(usage, Usage { output: 5, ..Usage::default() });
        }
    }

    #[test]
    fn split_usage_preserves_earlier_counts() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut acc = Accumulator::new("fixture", Instant::now());
        for chunk in [
            json!({"usage":{"prompt_tokens_details":{"cached_tokens":9},"completion_tokens_details":{"reasoning_tokens":2}}}),
            json!({"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":13,"completion_tokens":8}}),
            json!({"choices":[],"usage":{"completion_tokens":5}}),
        ] {
            acc.event(&chunk, &tx).unwrap();
        }
        acc.mark_done();
        let usage = acc.finish().unwrap().usage;
        assert_eq!(
            (usage.input, usage.cached_input, usage.output, usage.reasoning),
            (13, 9, 5, 2)
        );
    }

    /// A `tool` message is text-only across the servers implementing this API,
    /// and those that take an array disagree about its shape. So the image goes
    /// in a user turn, which all of them take.
    #[test]
    fn an_image_in_a_result_follows_it_as_a_user_turn() {
        let out = messages(
            "be terse",
            &[Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: "call_1".into(),
                output: "clicked (10, 20)".into(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: vec![bruh_core::item::Image {
                    media_type: "image/png".into(),
                    data: "QUJD".into(),
                }],
            }],
        );

        assert_eq!(out[1]["role"], "tool");
        assert_eq!(out[1]["content"], "clicked (10, 20)");

        assert_eq!(out[2]["role"], "user");
        assert!(
            out[2]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("call_1"),
            "the image does not name its call: {}",
            out[2]
        );
        assert_eq!(
            out[2]["content"][1],
            json!({
                "type": "image_url",
                "image_url": { "url": "data:image/png;base64,QUJD" },
            })
        );
    }

    /// The common case must not grow a message it never had.
    #[test]
    fn a_result_without_an_image_is_one_message() {
        let out = messages(
            "be terse",
            &[Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: "call_1".into(),
                output: "contents".into(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            }],
        );
        // The system message, and the result. Nothing else.
        assert_eq!(out.len(), 2, "{out:?}");
    }

    #[test]
    fn parallel_tool_results_emit_all_tool_messages_before_images() {
        let img = bruh_core::item::Image {
            media_type: "image/png".into(),
            data: "QUJD".into(),
        };
        let out = messages(
            "be terse",
            &[
                Item::ToolCall {
                    id: "call_1".into(),
                    name: "browser".into(),
                    args: "{}".into(),
                    opaque: None,
                },
                Item::ToolCall {
                    id: "call_2".into(),
                    name: "browser".into(),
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
            ],
        );

        let roles: Vec<&str> = out.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, vec!["system", "assistant", "tool", "tool", "user"]);
        assert_eq!(out[2]["tool_call_id"], "call_1");
        assert_eq!(out[3]["tool_call_id"], "call_2");
        let content = out[4]["content"].as_array().unwrap();
        assert_eq!(content.len(), 4);
        assert!(content[0]["text"].as_str().unwrap().contains("call_1"));
        assert!(content[2]["text"].as_str().unwrap().contains("call_2"));
    }

    #[test]
    fn tool_result_images_flush_before_following_turn() {
        let img = bruh_core::item::Image {
            media_type: "image/png".into(),
            data: "QUJD".into(),
        };
        let out = messages(
            "be terse",
            &[
                Item::ToolCall {
                    id: "call_1".into(),
                    name: "browser".into(),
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
            ],
        );

        let roles: Vec<&str> = out.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(
            roles,
            vec!["system", "assistant", "tool", "user", "assistant", "user"]
        );
        assert_eq!(out[2]["tool_call_id"], "call_1");
        assert!(
            out[3]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("call_1"),
            "{}",
            out[3]
        );
        assert_eq!(out[4]["content"], "saw it");
        assert_eq!(out[5]["content"], "next");
    }

    #[test]
    fn keeps_assistant_text_before_and_after_a_tool_call() {
        for (before, after, expected) in [
            (Some("first"), "second", "first\n\nsecond"),
            (Some("first"), "", "first"),
            (Some(""), "second", "second"),
            (None, "second", "second"),
        ] {
            let mut items = vec![Item::user("ask")];
            items.extend(before.map(Item::assistant));
            items.extend([
                Item::ToolCall {
                    id: "call_1".into(),
                    name: "demo".into(),
                    args: "{}".into(),
                    opaque: None,
                },
                Item::assistant(after),
                Item::ToolResult {
                    id: "call_1".into(),
                    output: "ok".into(),
                    is_error: false,
                    presentation: None,
                    synthetic: None,
                    elapsed: None,
                    images: vec![],
                    output_kind: Default::default(),
                    metadata: Default::default(),
                },
            ]);
            let out = messages("system", &items);

            assert_eq!(out.len(), 4);
            assert_eq!(out[2]["role"], "assistant");
            assert_eq!(out[2]["content"], expected, "{before:?} / {after:?}");
            assert_eq!(out[2]["tool_calls"][0]["id"], "call_1");
            assert_eq!(
                out[3],
                json!({"role": "tool", "tool_call_id": "call_1", "content": "ok"})
            );
        }
    }

    #[test]
    fn encodes_tools_and_results_as_chat_completions() {
        let tools = [ToolSpec {
            name: "bash".into(),
            description: "run".into(),
            parameters: json!({"type":"object"}),
        }];
        let items = [
            Item::user("look"),
            Item::Reasoning {
                text: "private scratchpad".into(),
                opaque: None,
            },
            Item::ToolCall {
                id: "call_1".into(),
                name: "bash".into(),
                args: "{\"command\":\"pwd\"}".into(),
                opaque: None,
            },
            Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: "call_1".into(),
                output: "/tmp".into(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            },
        ];
        let req = Request {
            conversation_id: None,
            output: Default::default(),
            model: "qwen",
            effort: None,
            system: "system",
            items: &items,
            tools: &tools,
        };
        let body = request_body(&req);
        assert_eq!(
            body["messages"][2]["tool_calls"][0]["function"]["name"],
            "bash"
        );
        assert_eq!(body["messages"][3]["tool_call_id"], "call_1");
        assert!(!body.to_string().contains("private scratchpad"));
        assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");
    }

    #[test]
    fn a_selected_effort_goes_out_as_reasoning_effort() {
        let request = |effort| Request {
            conversation_id: None,
            output: Default::default(),
            model: "us.amazon.ergo-1.0",
            effort,
            system: "system",
            items: &[],
            tools: &[],
        };
        for level in ["low", "xhigh", "max"] {
            assert_eq!(
                request_body(&request(Some(level)))["reasoning_effort"],
                level
            );
        }
        assert!(
            request_body(&request(None))
                .get("reasoning_effort")
                .is_none()
        );
    }

    #[test]
    fn summary_output_keeps_the_prompt_and_tools_and_uses_response_format() {
        use bruh_core::provider::{JsonSchema, OutputOptions, ToolChoice};
        let tools = [ToolSpec {
            name: "read".into(),
            description: "read".into(),
            parameters: json!({"type":"object"}),
        }];
        let items = [
            Item::user("existing conversation"),
            Item::assistant("answer"),
        ];
        let mut req = Request {
            conversation_id: None,
            model: "model",
            effort: None,
            system: "main system",
            items: &items,
            tools: &tools,
            output: OutputOptions::default(),
        };
        let original = request_body(&req);
        assert!(original.get("response_format").is_none());
        assert!(original.get("tool_choice").is_none());
        req.output.tool_choice = ToolChoice::None;
        let schema = json!({"type":"object", "properties":{"summary":{"type":"string"}}, "required":["summary"], "additionalProperties":false});
        req.output.json_schema = Some(JsonSchema {
            name: "compaction_summary".into(),
            schema: schema.clone(),
        });
        let summary = request_body(&req);
        assert_eq!(summary["messages"], original["messages"]);
        assert_eq!(summary["tools"], original["tools"]);
        assert_eq!(summary["tool_choice"], "none");
        assert_eq!(
            summary["response_format"],
            json!({
                "type":"json_schema", "json_schema":{
                    "name":"compaction_summary", "schema":schema, "strict":true,
                },
            })
        );
    }

    #[test]
    fn ttft_ignores_role_empty_content_and_tool_metadata() {
        let (tx, _) = bruh_core::event::channel();
        for output in [
            json!({"content":"x"}),
            json!({"reasoning":"x"}),
            json!({"tool_calls":[{"index":0,"function":{"name":"read"}}]}),
            json!({"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]}),
        ] {
            let mut acc = Accumulator::new("qwen", Instant::now() - Duration::from_secs(2));
            for delta in [
                json!({"role":"assistant"}),
                json!({"content":"","reasoning":""}),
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
    fn accumulates_streamed_text_reasoning_tools_and_usage() {
        let (tx, _) = bruh_core::event::channel();
        let mut acc = Accumulator::new("qwen", Instant::now());
        acc.event(&json!({"choices":[{"delta":{"reasoning":"think"}}]}), &tx)
            .unwrap();
        acc.event(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"bash","arguments":"{\"com"}}]}}]}), &tx).unwrap();
        acc.event(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"bash","arguments":"mand\":\"pwd\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":4,"completion_tokens_details":{"reasoning_tokens":2}}}), &tx).unwrap();
        acc.mark_done();
        assert_eq!(acc.usage.input, 10);
        assert_eq!(acc.usage.reasoning, 2);
        let items = acc.finish().unwrap().items;
        assert!(matches!(&items[0], Item::Reasoning { text, .. } if text == "think"));
        assert!(
            matches!(&items[1], Item::ToolCall { id, name, args, .. } if id == "call_1" && name == "bash" && args == "{\"command\":\"pwd\"}")
        );
    }

    #[test]
    fn an_empty_reasoning_field_does_not_hide_a_filled_reasoning_content() {
        let (tx, mut rx) = bruh_core::event::channel();
        let mut acc = Accumulator::new("qwen", Instant::now());
        acc.event(
            &json!({"choices":[{"delta":{"reasoning":"","reasoning_content":"think"}}]}),
            &tx,
        )
        .unwrap();
        drop(tx);
        assert!(matches!(rx.try_recv(), Ok(Event::ReasoningDelta(text)) if text == "think"));
        assert_eq!(acc.reasoning, "think");
    }

    #[test]
    fn parallel_tool_calls_without_or_reusing_index_do_not_merge_and_reject_empty_metadata() {
        let (tx, _) = bruh_core::event::channel();
        // Missing index with distinct IDs, plus repeated id/name across arg chunks
        let mut acc = Accumulator::new("qwen", Instant::now());
        acc.event(&json!({"choices":[{"delta":{"tool_calls":[{"id":"call_a","function":{"name":"read","arguments":"{\"p"}}]}}]}), &tx).unwrap();
        acc.event(&json!({"choices":[{"delta":{"tool_calls":[{"id":"call_a","function":{"name":"read","arguments":"ath\":\"a\"}"}}]}}]}), &tx).unwrap();
        acc.event(&json!({"choices":[{"delta":{"tool_calls":[{"id":"call_b","function":{"name":"write","arguments":"{\"path\":"}}]}}]}), &tx).unwrap();
        acc.event(&json!({"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"\"b\"}"}}]},"finish_reason":"tool_calls"}]}), &tx).unwrap();
        acc.mark_done();
        let items = acc.finish().unwrap().items;
        assert_eq!(items.len(), 2);
        assert!(
            matches!(&items[0], Item::ToolCall { id, name, args, .. } if id == "call_a" && name == "read" && args == "{\"path\":\"a\"}")
        );
        assert!(
            matches!(&items[1], Item::ToolCall { id, name, args, .. } if id == "call_b" && name == "write" && args == "{\"path\":\"b\"}")
        );

        // Same index: 0 with different IDs starts a new call instead of merging
        let mut acc = Accumulator::new("qwen", Instant::now());
        acc.event(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":"{}"}}]}}]}), &tx).unwrap();
        acc.event(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_2","function":{"name":"bash","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}), &tx).unwrap();
        acc.mark_done();
        let items = acc.finish().unwrap().items;
        assert_eq!(items.len(), 2);
        assert!(
            matches!(&items[0], Item::ToolCall { id, name, .. } if id == "call_1" && name == "read")
        );
        assert!(
            matches!(&items[1], Item::ToolCall { id, name, .. } if id == "call_2" && name == "bash")
        );

        // Empty id or empty name fails decoding (and preserves ResponseFailure when measured)
        for bad_call in [
            json!({"index":0,"function":{"name":"read","arguments":"{}"}}),
            json!({"index":0,"id":"call_1","function":{"arguments":"{}"}}),
        ] {
            let mut acc = Accumulator::new("qwen", Instant::now());
            acc.event(&json!({"choices":[{"delta":{"tool_calls":[bad_call]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":3}}), &tx).unwrap();
            acc.mark_done();
            let err = acc
                .finish()
                .err()
                .expect("malformed function_call must fail");
            assert!(
                err.to_string().contains("malformed function_call"),
                "{err:#}"
            );
            assert!(err.downcast_ref::<ResponseFailure>().is_some());
        }
    }

    #[test]
    fn mcp_and_reserved_tool_names_escape_deterministically_and_reverse_map() {
        let escaped = wire_tool_name("server.tool");
        let escaped_again = wire_tool_name(&escaped);
        let long_name = "long🦀.ü.tool-".repeat(10);
        let history_only = "retired.mcp_tool";
        let names = [
            "server.tool",
            escaped.as_str(),
            escaped_again.as_str(),
            long_name.as_str(),
        ];
        let tools: Vec<ToolSpec> = names
            .iter()
            .map(|name| ToolSpec {
                name: (*name).to_string(),
                description: "test".into(),
                parameters: json!({"type": "object"}),
            })
            .collect();
        let history = [
            Item::ToolCall {
                id: "call_hist".into(),
                name: history_only.into(),
                args: "{}".into(),
                opaque: None,
            },
            Item::ToolResult {
                id: "call_hist".into(),
                output: "ok".into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                elapsed: None,
                is_error: false,
                presentation: None,
                synthetic: None,
                images: Vec::new(),
            },
        ];
        let req = Request {
            conversation_id: None,
            model: "gpt-4o",
            effort: None,
            system: "sys",
            items: &history,
            tools: &tools,
            output: Default::default(),
        };
        let body = request_body(&req);
        let advertised: Vec<String> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            advertised
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            names.len()
        );
        for (idx, name) in names.iter().enumerate() {
            assert_eq!(advertised[idx], wire_tool_name(name));
            assert!(advertised[idx].len() <= 64);
            assert!(
                advertised[idx]
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            );
        }
        assert_eq!(
            body["messages"][1]["tool_calls"][0]["function"]["name"],
            wire_tool_name(history_only)
        );

        let (tx, _rx) = bruh_core::event::channel();
        let mut acc = Accumulator::new("gpt-4o", Instant::now()).with_request_tools(&req);
        for (idx, wire_name) in advertised
            .iter()
            .chain(std::iter::once(&wire_tool_name(history_only)))
            .enumerate()
        {
            acc.event(
                &json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": idx,
                                "id": format!("call_{idx}"),
                                "function": { "name": wire_name, "arguments": "{}" }
                            }]
                        }
                    }]
                }),
                &tx,
            )
            .unwrap();
        }
        acc.event(
            &json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
            &tx,
        )
        .unwrap();
        acc.mark_done();
        let response = acc.finish().unwrap();
        let expected_names: Vec<&str> = names
            .iter()
            .copied()
            .chain(std::iter::once(history_only))
            .collect();
        assert_eq!(response.items.len(), expected_names.len());
        for (item, expected) in response.items.iter().zip(expected_names) {
            assert!(matches!(item, Item::ToolCall { name, .. } if name == expected));
        }
    }
}
