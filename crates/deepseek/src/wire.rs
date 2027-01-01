//! Translation between neutral items and DeepSeek's Chat Completions dialect.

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
use serde_json::{Value, json};

pub const PROVIDER: &str = "deepseek";

/// The effort that turns thinking mode off instead of choosing its depth.
pub const NO_THINKING: &str = "none";

/// What the request builder needs to know about the target model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    /// Whether the model accepts `image_url` parts.
    pub vision: bool,
    /// The provider-selected budget sent as `max_tokens` on the initial request.
    pub max_output: Option<u64>,
}

/// Whether a `400` body refuses a request for its input plus `max_tokens`
/// passing the window. DeepInfra: "This model configuration accepts at most
/// 1048576 combined input and output tokens. However, your request has ...";
/// OpenAI-style hosts: "maximum context length".
pub fn is_window_refusal(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    detail.contains("combined input and output tokens") || detail.contains("maximum context length")
}

pub fn request_body(req: &Request<'_>, shape: Shape) -> Value {
    let thinking = req.effort != Some(NO_THINKING);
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
        "messages": messages(req.system, req.items, req.model, thinking, shape),
        "thinking": { "type": if thinking { "enabled" } else { "disabled" } },
    });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
        if req.output.tool_choice == bruh_core::provider::ToolChoice::None {
            body["tool_choice"] = json!("none");
        }
    }
    if thinking && let Some(effort) = req.effort {
        body["reasoning_effort"] = json!(effort);
    }
    if let Some(max) = shape.max_output {
        body["max_tokens"] = json!(max);
    }
    body
}

fn messages(system: &str, items: &[Item], model: &str, thinking: bool, shape: Shape) -> Vec<Value> {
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
            Item::Reasoning { .. } => {
                // Only DeepSeek's own reasoning, and only to the model that
                // produced it; another model's scratchpad is not ours to replay.
                let Some(reasoning) = item
                    .own_opaque(PROVIDER, model)
                    .and_then(|opaque| opaque.get("reasoning_content"))
                else {
                    continue;
                };
                if let Some(message) = out
                    .last_mut()
                    .filter(|m| m["role"] == "assistant" && m.get("reasoning_content").is_none())
                {
                    message["reasoning_content"] = reasoning.clone();
                } else {
                    out.push(json!({ "role": "assistant", "reasoning_content": reasoning }));
                }
            }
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
                let content = if shape.vision || images.is_empty() {
                    output.to_string()
                } else {
                    format!(
                        "{output}\n\n[{} image(s) omitted: {model} does not accept images]",
                        images.len()
                    )
                };
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": wire_id(id),
                    "content": content,
                }));
                if shape.vision {
                    pending_images.push(id, images);
                }
            }
        }
    }
    pending_images.flush_into(&mut out);

    // In thinking mode a request carrying tools must give every assistant turn
    // its `reasoning_content`, or the API answers 400. Turns minted elsewhere
    // (another provider, model, or a non-thinking request) have none to give.
    if thinking {
        for message in out.iter_mut().filter(|m| m["role"] == "assistant") {
            if message.get("reasoning_content").is_none() {
                message["reasoning_content"] = json!("");
            }
            if message.get("content").is_none() {
                message["content"] = json!("");
            }
        }
    }
    out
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

    pub(crate) fn interruption_usage(&self) -> Option<Usage> {
        self.usage_counts.interruption_usage()
    }

    /// Fold usage fields without losing details reported before their totals.
    /// Both response outcomes publish only details backed by those totals.
    pub fn event(&mut self, value: &Value, tx: &EventTx) -> Result<()> {
        if let Some(usage) = usage(value) {
            self.usage = bounded_usage(self.usage_counts.push(usage, usage["prompt_cache_hit_tokens"].as_u64()));
            self.measured_usage = true;
        }
        if let Some(error) = value.get("error") {
            let message = format!("deepseek: provider error: {error}");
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
        if let Some(text) = delta["reasoning_content"]
            .as_str()
            .filter(|s| !s.is_empty())
        {
            self.first_delta();
            self.reasoning.push_str(text);
            let _ = tx.send(Event::ReasoningDelta(text.into()));
        }
        if let Some(text) = delta["content"].as_str().filter(|s| !s.is_empty()) {
            self.first_delta();
            self.text.push_str(text);
            let _ = tx.send(Event::TextDelta(text.into()));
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
            // Cut off at the output limit, usually in a long stretch of
            // thinking: nothing of it is usable (a tool call may be half
            // written), so the step is sampled again, boundedly.
            Some("length") if self.interruption_usage().is_some() => {
                return Err(ResponseFailure::truncated(
                    "deepseek: response cut off at the output limit (length)",
                    self.usage,
                    self.ttft,
                )
                .into());
            }
            // Keep the existing unchanged-request retry when a usage object
            // arrived but contained no supported counts.
            Some("length") if self.measured_usage => {
                return Err(ResponseFailure::resample(
                    "deepseek: response did not complete: length",
                    self.usage,
                    self.ttft,
                )
                .into());
            }
            Some(reason) => {
                return Err(fail(format!(
                    "deepseek: response did not complete: {reason}"
                )));
            }
            None => {
                return Err(fail(
                    "deepseek: stream ended without a finish reason".into(),
                ));
            }
        }
        if self.text.trim().is_empty() && self.tools.is_empty() {
            let message = if self.reasoning.is_empty() {
                "deepseek: response completed without usable output"
            } else {
                "deepseek: response contained reasoning but no answer or tool call"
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
            items.push(Item::Reasoning {
                text: self.reasoning.clone(),
                opaque: Some(Opaque::new(
                    PROVIDER,
                    &self.model,
                    json!({ "reasoning_content": self.reasoning }),
                )),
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
            let mut acc = Accumulator::new("deepseek", Instant::now());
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
        let mut acc = Accumulator::new("deepseek-chat", Instant::now());
        for chunk in [
            json!({"usage":{"prompt_cache_hit_tokens":9,"prompt_tokens_details":{"cached_tokens":4},"completion_tokens_details":{"reasoning_tokens":2}}}),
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

    const TEXT: Shape = Shape { vision: false, max_output: None };

    #[test]
    fn window_refusals_are_told_apart() {
        assert!(is_window_refusal(
            "This model configuration accepts at most 1048576 combined input and output tokens."
        ));
        assert!(is_window_refusal(
            "This model's Maximum Context Length is 131072 tokens."
        ));
        assert!(!is_window_refusal(
            "Invalid tool schema: parameters must be an object"
        ));
        assert!(!is_window_refusal(""));
    }

    fn result(id: &str, output: &str, images: Vec<bruh_core::item::Image>) -> Item {
        Item::ToolResult {
            output_kind: Default::default(),
            metadata: Default::default(),
            id: id.into(),
            output: output.into(),
            is_error: false,
            presentation: None,
            synthetic: None,
            elapsed: None,
            images,
        }
    }

    fn request<'a>(
        items: &'a [Item],
        tools: &'a [ToolSpec],
        effort: Option<&'a str>,
    ) -> Request<'a> {
        Request {
            conversation_id: None,
            output: Default::default(),
            model: "deepseek-v4-pro",
            effort,
            system: "be terse",
            items,
            tools,
        }
    }

    fn tools() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "bash".into(),
            description: "run".into(),
            parameters: json!({"type":"object"}),
        }]
    }

    #[test]
    fn thinking_is_explicit_and_effort_rides_alongside() {
        let tools = tools();
        let body = request_body(&request(&[Item::user("hi")], &tools, Some("max")), TEXT);
        assert_eq!(body["thinking"], json!({"type":"enabled"}));
        assert_eq!(body["reasoning_effort"], "max");
        assert_eq!(body["tools"][0]["function"]["name"], "bash");

        let body = request_body(
            &request(&[Item::user("hi")], &tools, Some(NO_THINKING)),
            TEXT,
        );
        assert_eq!(body["thinking"], json!({"type":"disabled"}));
        assert!(body.get("reasoning_effort").is_none());
    }

    /// With tools in thinking mode, DeepSeek refuses any assistant turn that
    /// lacks `reasoning_content`, so the model's own is replayed verbatim.
    #[test]
    fn own_reasoning_replays_on_its_assistant_turn() {
        let own = Item::Reasoning {
            text: "thought".into(),
            opaque: Some(Opaque::new(
                PROVIDER,
                "deepseek-v4-pro",
                json!({"reasoning_content":"thought"}),
            )),
        };
        let foreign = Item::Reasoning {
            text: "secret".into(),
            opaque: Some(Opaque::new(
                PROVIDER,
                "deepseek-flash",
                json!({"reasoning_content":"secret"}),
            )),
        };
        let items = [
            Item::user("look"),
            own,
            Item::ToolCall {
                id: "call_1".into(),
                name: "bash".into(),
                args: "{}".into(),
                opaque: None,
            },
            result("call_1", "/tmp", Vec::new()),
            foreign,
            Item::assistant("done"),
        ];
        let tools = tools();
        let body = request_body(&request(&items, &tools, None), TEXT);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["reasoning_content"], "thought");
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[4]["content"], "done");
        assert_eq!(messages[4]["reasoning_content"], "");
        assert!(!body.to_string().contains("secret"));
    }

    #[test]
    fn images_go_to_vision_models_and_are_named_for_the_rest() {
        let image = bruh_core::item::Image {
            media_type: "image/png".into(),
            data: "QUJD".into(),
        };
        let items = [
            Item::ToolCall {
                id: "call_1".into(),
                name: "browser".into(),
                args: "{}".into(),
                opaque: None,
            },
            result("call_1", "shot", vec![image]),
        ];
        let text = messages("", &items, "deepseek-v4-pro", true, TEXT);
        assert_eq!(text.len(), 2);
        assert!(
            text[1]["content"]
                .as_str()
                .unwrap()
                .contains("1 image(s) omitted")
        );

        let vision = messages("", &items, "deepseek-flash", true, Shape { vision: true, max_output: None });
        assert_eq!(vision[1]["content"], "shot");
        assert_eq!(vision[2]["role"], "user");
        assert_eq!(vision[2]["content"][1]["type"], "image_url");
    }

    #[tokio::test]
    async fn fitted_requests_serialize_with_bounded_image_parts_and_valid_tool_order() {
        use bruh_core::compaction::{CheckpointSettings, Config, TailSettings};
        use bruh_core::provider::{Provider, RequestLimits, Response, ToolChoice};
        use bruh_core::session::SessionRecord;
        use std::sync::{Arc, Mutex};

        struct Probe {
            deepseek: crate::DeepSeek,
            vision: bool,
            sent: Mutex<Vec<(ToolChoice, Value)>>,
        }

        #[async_trait::async_trait]
        impl Provider for Probe {
            fn name(&self) -> &str {
                "deepseek"
            }
            fn default_model(&self) -> &str {
                "deepseek-ai/DeepSeek-V4.1-Flash"
            }
            async fn request_limits(&self, model: &str) -> RequestLimits {
                self.deepseek.request_limits(model).await
            }
            async fn stream(&self, req: Request<'_>, _: &EventTx) -> Result<Response> {
                let body = request_body(
                    &req,
                    Shape {
                        vision: self.vision,
                        ..TEXT
                    },
                );
                self.sent
                    .lock()
                    .unwrap()
                    .push((req.output.tool_choice, body));
                Ok(Response {
                    items: vec![Item::assistant("done")],
                    usage: Default::default(),
                    ttft: None,
                })
            }
        }

        for (capped, compact, vision, expected, marker) in [
            (false, false, true, 33, "old files"),
            (true, false, true, 26, "[images omitted: 7;"),
            (true, true, true, 28, "[an image was here"),
            (false, false, false, 0, "27 image(s) omitted"),
        ] {
            let base = if capped {
                "https://api.deepinfra.com/v1/openai"
            } else {
                crate::DEFAULT_BASE_URL
            };
            let probe = Arc::new(Probe {
                deepseek: crate::DeepSeek::new().with_base_url(base),
                vision,
                sent: Mutex::new(Vec::new()),
            });
            let mut agent = bruh_core::Agent::new(
                probe.clone(),
                bruh_core::mock::tools(),
                bruh_core::tool::ToolCtx {
                    cwd: std::env::temp_dir(),
                },
            );
            if compact {
                agent = agent
                    .with_plugin("compaction", |host| {
                        bruh_core::compaction::install_with_config(
                            host,
                            Config {
                                checkpoint: CheckpointSettings {
                                    tail: Some(Some(TailSettings {
                                        items: 1,
                                        ..Default::default()
                                    })),
                                    ..Default::default()
                                },
                                ..Default::default()
                            },
                        )
                    })
                    .unwrap();
            }
            let call = |id: &str| Item::ToolCall {
                id: id.into(),
                name: "browser".into(),
                args: "{}".into(),
                opaque: None,
            };
            let image = bruh_core::item::Image {
                media_type: "image/png".into(),
                data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==".into(),
            };
            agent
                .resume(
                    [
                        Item::user("capture screenshots"),
                        call("old"),
                        call("new"),
                        result("old", "old files", vec![image.clone(); 27]),
                        result("new", "new files", vec![image; 6]),
                        Item::assistant("ready"),
                    ]
                    .into_iter()
                    .map(SessionRecord::Item)
                    .collect(),
                )
                .unwrap();
            let (tx, _rx) = bruh_core::event::channel();
            agent.run("inspect the screenshots", &tx).await.unwrap();
            let sent = probe.sent.lock().unwrap();
            let count = |body: &Value| {
                serde_json::to_string(body)
                    .unwrap()
                    .matches(r#""type":"image_url""#)
                    .count()
            };
            assert_eq!(sent.len(), 1 + usize::from(compact));
            for (choice, body) in sent.iter() {
                if capped {
                    assert!(count(body) <= if *choice == ToolChoice::None { 28 } else { 30 });
                }
            }
            assert_eq!(count(&sent[0].1), expected);
            let messages = sent[0].1["messages"].as_array().unwrap();
            let assistant = messages
                .iter()
                .position(|m| m.get("tool_calls").is_some())
                .unwrap();
            assert_eq!(messages[assistant]["tool_calls"][0]["id"], "old");
            assert_eq!(messages[assistant]["tool_calls"][1]["id"], "new");
            assert_eq!(messages[assistant + 1]["tool_call_id"], "old");
            assert_eq!(messages[assistant + 2]["tool_call_id"], "new");
            assert!(
                messages[assistant + 1]["content"]
                    .as_str()
                    .unwrap()
                    .contains(marker)
            );
            if vision {
                assert_eq!(messages[assistant + 3]["role"], "user");
            }
        }
    }

    #[test]
    fn stream_keeps_reasoning_text_tools_and_cache_usage() {
        let (tx, _) = bruh_core::event::channel();
        let mut acc = Accumulator::new("deepseek-v4-pro", Instant::now());
        for event in [
            json!({"choices":[{"delta":{"role":"assistant","content":null,"reasoning_content":"think"}}]}),
            json!({"choices":[{"delta":{"content":"ok"}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_00_x","type":"function","function":{"name":"bash","arguments":"{}"}}]}}]}),
            json!({"choices":[{"delta":{"content":""},"finish_reason":"tool_calls"}],
                   "usage":{"prompt_tokens":100,"completion_tokens":20,"prompt_cache_hit_tokens":64,
                            "prompt_cache_miss_tokens":36,"completion_tokens_details":{"reasoning_tokens":7}}}),
        ] {
            acc.event(&event, &tx).unwrap();
        }
        assert_eq!(acc.usage.input, 100);
        assert_eq!(acc.usage.cached_input, 64);
        assert_eq!(acc.usage.reasoning, 7);
        let items = acc.finish().unwrap();
        assert!(matches!(
            &items[0],
            Item::Reasoning { text, opaque: Some(o) } if text == "think"
                && o.is_mine(PROVIDER, "deepseek-v4-pro")
        ));
        assert!(matches!(&items[1], Item::Message { text, .. } if text == "ok"));
        assert!(
            matches!(&items[2], Item::ToolCall { id, name, .. } if id == "call_00_x" && name == "bash")
        );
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
            assert!(failure.is_some_and(ResponseFailure::is_resample));
        }
    }

    #[test]
    fn length_and_silence_fail() {
        let (tx, _) = bruh_core::event::channel();
        let mut acc = Accumulator::new("m", Instant::now());
        acc.event(
            &json!({"choices":[{"delta":{"content":"x"},"finish_reason":"length"}]}),
            &tx,
        )
        .unwrap();
        assert!(acc.finish().is_err());

        // Measured, a cut-off reply is sampled again rather than ending the turn.
        let mut acc = Accumulator::new("m", Instant::now());
        acc.event(
            &json!({"choices":[{"delta":{"reasoning_content":"x"},"finish_reason":"length"}]}),
            &tx,
        )
        .unwrap();
        acc.event(
            &json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":65536}}),
            &tx,
        )
        .unwrap();
        let err = acc.finish().unwrap_err();
        let failure = err.downcast_ref::<ResponseFailure>().expect("a ResponseFailure");
        assert!(failure.is_truncated() && !failure.is_silent());
        assert_eq!(failure.usage().output, 65_536);

        let mut acc = Accumulator::new("m", Instant::now());
        acc.event(
            &json!({"choices":[{"delta":{"reasoning_content":"x"},"finish_reason":"stop"}]}),
            &tx,
        )
        .unwrap();
        assert!(acc.finish().is_err());
    }
}
