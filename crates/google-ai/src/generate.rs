//! The Gemini `generateContent` API, streamed (`streamGenerateContent?alt=sse`),
//! for the `gemini` type's `api: generate_content`: endpoints and gateways
//! that do not forward the Interactions API.
//!
//! Stateless like the Interactions wire: every request carries the whole
//! history as `contents`. Gemini signs its reasoning with a `thoughtSignature`
//! on whichever part it chose (a thought, a text or a function call); the
//! signature stays on the item that part became and replays on the same part.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use anyhow::Result;
use bruh_core::event::{Event, EventTx};
use bruh_core::item::{Item, Opaque, Role, Usage, short_hash};
use bruh_core::provider::{Request, ToolChoice, tool_names, wire_tool_name};
use serde_json::{Value, json};

use crate::wire::{self, SKIP_THOUGHT_SIGNATURE, parameters, signature_of, stream_error, wire_id};

/// The streamed method for `model`, relative to the versioned base.
pub fn path(model: &str) -> String {
    format!("/models/{model}:streamGenerateContent?alt=sse")
}

/// The request body for one turn. `thinking_level` is the wire level, already
/// checked against the model; `None` leaves the server's default. `summaries`
/// sets `includeThoughts`, which Google refuses for a model that does not think.
pub fn request_body(
    req: &Request<'_>,
    provider: &str,
    thinking_level: Option<&str>,
    summaries: bool,
) -> Value {
    let mut body = json!({ "contents": contents(req.items, provider, req.model) });
    if !req.system.trim().is_empty() {
        body["systemInstruction"] = json!({ "parts": [{ "text": req.system }] });
    }
    if !req.tools.is_empty() {
        let declarations: Vec<Value> = req
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": wire_tool_name(&tool.name),
                    "description": tool.description,
                    "parameters": parameters(&tool.parameters),
                })
            })
            .collect();
        body["tools"] = json!([{ "functionDeclarations": declarations }]);
        if req.output.tool_choice == ToolChoice::None {
            body["toolConfig"] = json!({ "functionCallingConfig": { "mode": "NONE" } });
        }
    }
    let mut thinking = serde_json::Map::new();
    if let Some(level) = thinking_level {
        thinking.insert("thinkingLevel".into(), json!(level));
    }
    if summaries {
        thinking.insert("includeThoughts".into(), json!(true));
    }
    if !thinking.is_empty() {
        body["generationConfig"] = json!({ "thinkingConfig": thinking });
    }
    body
}

fn push(contents: &mut Vec<Value>, role: &str, part: Value) {
    match contents.last_mut() {
        Some(last) if last["role"] == role => {
            if let Some(parts) = last["parts"].as_array_mut() {
                parts.push(part);
            }
        }
        _ => contents.push(json!({ "role": role, "parts": [part] })),
    }
}

/// Neutral history to `contents`, consecutive parts of one role merged into
/// one turn, so a step's function responses travel together.
///
/// This model's signed parts replay with their signatures; its unsigned
/// thoughts are dropped, and other models' reasoning degrades to prose. The
/// first function call of a step with no signature ahead of it carries the
/// validator-skip sentinel: Gemini rejects an unsigned call outright.
pub fn contents(items: &[Item], provider: &str, model: &str) -> Vec<Value> {
    let mut contents = Vec::new();
    let mut calls: HashMap<String, (usize, String)> = HashMap::new();
    let mut signed = false;
    let mut items = items.iter().enumerate().peekable();
    while let Some((index, item)) = items.next() {
        match item {
            Item::Message {
                role: Role::User,
                text,
                ..
            } => {
                signed = false;
                if !text.trim().is_empty() {
                    push(&mut contents, "user", json!({ "text": text }));
                }
            }
            Item::Message {
                role: Role::Assistant,
                text,
                ..
            } => {
                let signature = signature_of(item, provider, model);
                if !text.trim().is_empty() || signature.is_some() {
                    let mut part = json!({ "text": text });
                    if let Some(signature) = signature {
                        signed = true;
                        part["thoughtSignature"] = json!(signature);
                    }
                    push(&mut contents, "model", part);
                }
            }
            Item::Reasoning { text, opaque } => {
                let mine = opaque.as_ref().is_some_and(|o| o.is_mine(provider, model));
                if let Some(signature) = signature_of(item, provider, model) {
                    signed = true;
                    push(
                        &mut contents,
                        "model",
                        json!({ "text": text, "thought": true, "thoughtSignature": signature }),
                    );
                } else if !mine && !text.trim().is_empty() {
                    push(&mut contents, "model", json!({ "text": text }));
                }
            }
            Item::ToolCall { id, name, args, .. } => {
                let name = wire_tool_name(name);
                calls.insert(wire_id(id), (index, name.clone()));
                let args = serde_json::from_str::<Value>(args)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                let mut part = json!({ "functionCall": { "name": name, "args": args } });
                match signature_of(item, provider, model) {
                    Some(signature) => part["thoughtSignature"] = json!(signature),
                    None if !signed => part["thoughtSignature"] = json!(SKIP_THOUGHT_SIGNATURE),
                    None => {}
                }
                signed = true;
                push(&mut contents, "model", part);
            }
            Item::ToolResult { .. } => {
                signed = false;
                // The native API matches responses by name and position, not
                // ID. In history, parallel results arrive in completion order.
                let siblings = std::iter::from_fn(|| {
                    items.next_if(|(_, next)| matches!(next, Item::ToolResult { .. }))
                        .map(|(_, next)| next)
                });
                let mut responses: Vec<_> = std::iter::once(item)
                    .chain(siblings)
                    .filter_map(|result| {
                        let Item::ToolResult { id, output, is_error, images, .. } = result else {
                            unreachable!("only tool results in this block");
                        };
                        // An orphan cannot be expressed.
                        let (index, name) = calls.get(&wire_id(id))?;
                        Some((*index, name, output, is_error, images))
                    })
                    .collect();
                responses.sort_by_key(|(index, ..)| *index);
                for (_, name, output, is_error, images) in responses {
                    let key = if *is_error { "error" } else { "output" };
                    push(
                        &mut contents,
                        "user",
                        json!({ "functionResponse": { "name": name, "response": { key: output } } }),
                    );
                    for image in images {
                        push(
                            &mut contents,
                            "user",
                            json!({ "inlineData": { "mimeType": image.media_type, "data": image.data } }),
                        );
                    }
                }
            }
        }
    }
    contents
}

enum Part {
    Thought {
        text: String,
        signature: Option<String>,
    },
    Text {
        text: String,
        signature: Option<String>,
    },
    Call {
        id: String,
        name: String,
        args: String,
        signature: Option<String>,
    },
}

impl Part {
    fn signature(&mut self) -> &mut Option<String> {
        match self {
            Part::Thought { signature, .. }
            | Part::Text { signature, .. }
            | Part::Call { signature, .. } => signature,
        }
    }
}

/// The nonce of the call ids one response mints, `call_<nonce>_<n>`: taken
/// once per response from the model, the clock and a process-wide counter, so
/// a minted id is unique within the conversation however its history was
/// compacted (docs/specs/provider.md § Tool call ids). A minted id is
/// journaled once, so it need not be reproducible.
pub(crate) fn call_nonce(model: &str) -> String {
    static RESPONSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let response = RESPONSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    short_hash(&format!(
        "{model}:{nanos}:{}:{response}",
        std::process::id()
    ))
}

/// Folds `GenerateContentResponse` chunks into items. Text of one kind
/// accumulates until a signature closes it; a call arrives whole.
pub struct Fold {
    provider: String,
    model: String,
    names: BTreeMap<String, String>,
    parts: Vec<Part>,
    started: Instant,
    /// The nonce and count of the call ids this response minted.
    call_nonce: String,
    next_call: usize,
    /// The first nonempty `finishReason` from the candidate.
    pub finish_reason: Option<String>,
    pub(crate) awaits_usage: bool,
    /// `promptFeedback.blockReason`: the prompt was refused outright.
    pub blocked: Option<String>,
    pub usage: Usage,
    pub(crate) measured_usage: bool,
    pub(crate) malformed_call: Option<anyhow::Error>,
    pub ttft: Option<Duration>,
}

impl Fold {
    pub fn new(provider: &str, req: &Request<'_>, started: Instant) -> Self {
        Self {
            provider: provider.into(),
            model: req.model.into(),
            names: tool_names(req),
            parts: Vec::new(),
            started,
            call_nonce: call_nonce(req.model),
            next_call: 0,
            finish_reason: None,
            awaits_usage: false,
            blocked: None,
            usage: Usage::default(),
            measured_usage: false,
            malformed_call: None,
            ttft: None,
        }
    }

    /// Response items are final; `awaits_usage` may still allow a usage trailer.
    pub fn ended(&self) -> bool {
        self.finish_reason.is_some() || self.blocked.is_some()
    }

    fn progress(&mut self) {
        self.ttft.get_or_insert_with(|| self.started.elapsed());
    }

    fn record_usage(&mut self, usage: &Value) -> bool {
        let measured = [
            "totalTokenCount",
            "promptTokenCount",
            "candidatesTokenCount",
            "thoughtsTokenCount",
        ]
        .iter()
        .any(|key| usage[key].is_u64());
        if measured {
            self.usage = map_usage(usage);
            self.measured_usage = true;
        }
        measured
    }

    pub fn event(&mut self, chunk: &Value, tx: &EventTx) -> Result<()> {
        self.event_for_accounting(chunk, tx)?;
        self.malformed_call.take().map_or(Ok(()), Err)
    }

    /// After a malformed call, keep reading only for final accounting.
    pub(crate) fn event_for_accounting(&mut self, chunk: &Value, tx: &EventTx) -> Result<()> {
        if self.ended() {
            // Some gateways send the final counts in the next event. A late
            // candidate (even one with usage) cannot modify the response.
            let candidates = &chunk["candidates"];
            if self.awaits_usage
                && (candidates.is_null() || candidates.as_array().is_some_and(Vec::is_empty))
                && !chunk["error"].is_object()
                && chunk["usageMetadata"].is_object()
            {
                self.record_usage(&chunk["usageMetadata"]);
            }
            self.awaits_usage = false;
            return Ok(());
        }
        if chunk["error"].is_object() {
            return Err(stream_error(&chunk["error"]));
        }
        let measured = self.record_usage(&chunk["usageMetadata"]);
        if let Some(reason) = chunk["promptFeedback"]["blockReason"].as_str() {
            self.blocked = Some(reason.into());
        }
        let candidate = &chunk["candidates"][0];
        if self.malformed_call.is_none() {
            for part in candidate["content"]["parts"].as_array().into_iter().flatten() {
                if let Err(error) = self.part(part, tx) {
                    self.malformed_call = Some(error);
                    break;
                }
            }
        }
        if let Some(reason) = candidate["finishReason"].as_str().filter(|s| !s.is_empty()) {
            self.finish_reason = Some(reason.into());
            self.awaits_usage = self.blocked.is_none() && !measured;
        }
        Ok(())
    }

    fn part(&mut self, part: &Value, tx: &EventTx) -> Result<()> {
        let signature = part["thoughtSignature"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(call) = part.get("functionCall") {
            let (name, args) = wire::function_call_fields(call, "args", &self.provider)?;
            let provided = call["id"].as_str().filter(|id| !id.is_empty());
            self.progress();
            let id = match provided {
                Some(id) => id.to_string(),
                _ => {
                    self.next_call += 1;
                    format!("call_{}_{}", self.call_nonce, self.next_call)
                }
            };
            let args = args.map(Value::to_string).unwrap_or_else(|| "{}".into());
            self.parts.push(Part::Call {
                id,
                name: name.into(),
                args,
                signature,
            });
            return Ok(());
        }
        let Some(text) = part["text"].as_str() else {
            if let Some(signature) = signature {
                self.sign(signature);
            }
            return Ok(());
        };
        let thought = part["thought"].as_bool().unwrap_or(false);
        if !text.is_empty() {
            self.progress();
            let _ = tx.send(if thought {
                Event::ReasoningDelta(text.into())
            } else {
                Event::TextDelta(text.into())
            });
        }
        let open = match self.parts.last_mut() {
            Some(Part::Thought {
                text: body,
                signature: None,
            }) if thought => Some(body),
            Some(Part::Text {
                text: body,
                signature: None,
            }) if !thought => Some(body),
            _ => None,
        };
        match open {
            Some(body) => body.push_str(text),
            None if text.is_empty() && signature.is_some() => {
                self.sign(signature.clone().unwrap_or_default());
                return Ok(());
            }
            None if text.is_empty() => return Ok(()),
            None => self.parts.push(if thought {
                Part::Thought {
                    text: text.into(),
                    signature: None,
                }
            } else {
                Part::Text {
                    text: text.into(),
                    signature: None,
                }
            }),
        }
        if let Some(signature) = signature
            && let Some(last) = self.parts.last_mut()
        {
            *last.signature() = Some(signature);
        }
        Ok(())
    }

    /// A signature on a part with nothing else signs the part before it, or
    /// stands alone as a signed thought.
    fn sign(&mut self, signature: String) {
        if let Some(slot) = self.parts.last_mut().map(Part::signature)
            && slot.is_none()
        {
            *slot = Some(signature);
            return;
        }
        self.parts.push(Part::Thought {
            text: String::new(),
            signature: Some(signature),
        });
    }

    fn deduplicate_calls(&mut self) -> Result<()> {
        crate::wire::deduplicate_tool_calls(
            &mut self.parts,
            &self.provider,
            |part| match part {
                Part::Call { id, name, args, .. } => Some((id, name, args)),
                _ => None,
            },
            Part::signature,
        )
    }

    /// Items from a completed fold. Invalid call replays produce no items;
    /// use [`Self::try_finish`] to inspect protocol failures.
    pub fn finish(self) -> Vec<Item> {
        self.try_finish().unwrap_or_default()
    }

    pub fn try_finish(mut self) -> Result<Vec<Item>> {
        self.deduplicate_calls()?;
        let opaque = |signature: Option<String>| {
            signature.map(|signature| {
                Opaque::new(
                    self.provider.clone(),
                    self.model.clone(),
                    json!({ "signature": signature }),
                )
            })
        };
        let mut items = Vec::new();
        for part in self.parts {
            match part {
                Part::Thought { text, signature } => {
                    if text.is_empty() && signature.is_none() {
                        continue;
                    }
                    // Unsigned, it stays marked as this model's, so replay
                    // drops it instead of degrading it to prose.
                    let opaque = opaque(signature).unwrap_or_else(|| {
                        Opaque::new(self.provider.clone(), self.model.clone(), json!({}))
                    });
                    items.push(Item::Reasoning {
                        text,
                        opaque: Some(opaque),
                    });
                }
                Part::Text { text, signature } if text.is_empty() => {
                    if signature.is_some() {
                        items.push(Item::Reasoning {
                            text,
                            opaque: opaque(signature),
                        });
                    }
                }
                Part::Text { text, signature } => items.push(Item::Message {
                    role: Role::Assistant,
                    text,
                    origin: None,
                    opaque: opaque(signature),
                }),
                Part::Call {
                    id,
                    name,
                    args,
                    signature,
                } => {
                    let name = self.names.get(&name).cloned().unwrap_or(name);
                    items.push(Item::ToolCall {
                        id,
                        name,
                        args,
                        opaque: opaque(signature),
                    });
                }
            }
        }
        Ok(items)
    }
}

/// `usageMetadata` to bruh's: `promptTokenCount` includes the cached part,
/// `candidatesTokenCount` excludes thinking.
pub fn map_usage(usage: &Value) -> Usage {
    let count = |key: &str| usage[key].as_u64().unwrap_or(0);
    let input = count("promptTokenCount");
    let thought = count("thoughtsTokenCount");
    Usage {
        input,
        cached_input: count("cachedContentTokenCount").min(input),
        cache_write: 0,
        output: count("candidatesTokenCount") + thought,
        reasoning: thought,
    }
}
