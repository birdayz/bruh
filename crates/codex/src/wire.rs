//! Translation between the neutral item model and the Responses protocol.
//!
//! Isolated here so that the rest of the crate is transport and the rest of the
//! program is provider-agnostic. If OpenAI renames a field, this file changes
//! and nothing else does.

use anyhow::{Context, Result, bail};
use bruh_core::event::{Event, EventTx};
use bruh_core::item::{Item, Opaque, Role, Usage, short_hash};
use bruh_core::provider::{Request, Response};
pub(crate) use bruh_core::provider::{tool_names, wire_tool_name};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// This crate's name, as it appears in an `Opaque` tag.
pub const PROVIDER: &str = "codex";

mod envelope;
mod opaque;
mod snapshots;

/// Classify assistant replies using retained Codex metadata's recorded model,
/// not the requested alias. Valid owned messages are final for `final_answer` or
/// a missing/null legacy phase; `commentary`, `partial_answer`, unknown phases
/// and malformed owned metadata are not final. Assistant items without Codex-owned
/// metadata retain the legacy final fallback, including neutral foreign items.
pub(crate) fn is_final_message(_model: &str, item: &Item) -> bool {
    if !matches!(
        item,
        Item::Message {
            role: Role::Assistant,
            ..
        }
    ) {
        return false;
    }
    let Some(own) = item.opaque().filter(|opaque| opaque.provider == PROVIDER) else {
        return true;
    };
    let Some(raw) = opaque::validated_own(item, &own.model, "message") else {
        return false;
    };
    match raw.get("phase") {
        None | Some(Value::Null) => true,
        Some(phase) => phase.as_str() == Some("final_answer"),
    }
}

const DIAGNOSTIC_KINDS: usize = 32;
/// Separator between reasoning summary parts, as the Codex CLI renders them.
///
/// Emitted live when a part after the first is added and used to join the
/// parts of the final `Item::Reasoning` text, so the concatenated
/// `ReasoningDelta`s equal the recorded text.
pub(crate) const SUMMARY_PART_BREAK: &str = "\n\n";
const DIAGNOSTIC_KIND_CHARS: usize = 80;

fn count_diagnostic_kind(counts: &mut BTreeMap<String, usize>, kind: &str) {
    let mut key: String = kind.chars().take(DIAGNOSTIC_KIND_CHARS).collect();
    if kind.chars().count() > DIAGNOSTIC_KIND_CHARS {
        key.push('…');
    }
    if !counts.contains_key(&key) && counts.len() >= DIAGNOSTIC_KINDS {
        key = "<other>".into();
    }
    *counts.entry(key).or_default() += 1;
}

/// Build the POST body.
///
/// `store: false` keeps nothing server-side, which is also why `include` asks
/// for encrypted reasoning: with no server copy, the only way the model sees
/// its own prior thinking is if we hand it back.
pub fn request_body(req: &Request<'_>, reasoning_effort: &str) -> Value {
    let input: Vec<Value> = req
        .items
        .iter()
        .flat_map(|i| to_wire_all(i, req.model))
        .collect();

    let tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "name": wire_tool_name(&t.name),
                "description": t.description,
                "parameters": t.parameters,
                "strict": false,
            })
        })
        .collect();

    let mut body = json!({
        "model": req.model,
        "instructions": req.system,
        "input": input,
        "tools": tools,
        "tool_choice": match req.output.tool_choice {
            bruh_core::provider::ToolChoice::Auto => "auto",
            bruh_core::provider::ToolChoice::None => "none",
        },
        // The model may ask for several at once; core orders them by each
        // tool's `Concurrency`.
        "parallel_tool_calls": true,
        "stream": true,
        "store": false,
        "include": ["reasoning.encrypted_content"],
        "reasoning": { "effort": reasoning_effort, "summary": "auto" },
    });
    if let Some(id) = req.conversation_id {
        body["prompt_cache_key"] = json!(id);
    }
    if let Some(format) = &req.output.json_schema {
        body["text"] = json!({"format": {
            "type": "json_schema", "name": format.name,
            "schema": format.schema, "strict": true,
        }});
    }
    body
}

/// One item, and whatever has to follow it.
///
/// `function_call_output.output` is a string on this API, so an image in a tool
/// result cannot ride inside the result it belongs to. It goes in the next user
/// turn instead, named so the model can tell which call drew it — dropping it
/// would leave a model that asked for a screenshot to guess at one.
fn to_wire_all(item: &Item, model: &str) -> Vec<Value> {
    let mut out: Vec<Value> = to_wire(item, model).into_iter().collect();
    if let Item::ToolResult { id, images, .. } = item
        && !images.is_empty()
    {
        let mut content = vec![json!({
            "type": "input_text",
            "text": format!("Image output of tool call {}:", wire_tool_id(id)),
        })];
        content.extend(images.iter().map(|img| {
            json!({
                "type": "input_image",
                "image_url": format!("data:{};base64,{}", img.media_type, img.data),
                "detail": "auto",
            })
        }));
        out.push(json!({ "type": "message", "role": "user", "content": content }));
    }
    out
}

/// Encode one item for the wire, or drop it.
///
/// Takes `model` because an opaque blob is replayable only to the exact model
/// that minted it. See `docs/specs/provider.md`.
fn to_wire(item: &Item, model: &str) -> Option<Value> {
    Some(match item {
        Item::Message {
            role: Role::User,
            text,
            ..
        } => json!({
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": text }],
        }),
        Item::Message {
            role: Role::Assistant,
            text,
            ..
        } => match own(item, model, "message") {
            // Ours: replay whole. The item carries `id` and `phase`, and losing
            // `phase` makes a preamble read as a final answer — a correctness
            // loss, not a cosmetic one.
            Some(v) => v.clone(),
            None => json!({
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": text }],
            }),
        },
        Item::Reasoning { text, .. } => match own(item, model, "reasoning") {
            Some(v) => v.clone(),
            // Degrade rather than drop: the encrypted blob is what cannot be
            // replayed, the summary prose is still context. Nothing to say
            // means nothing to send.
            None if !text.trim().is_empty() => json!({
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": text }],
            }),
            None => return None,
        },
        Item::ToolCall { id, name, args, .. } => {
            let mut call = own(item, model, "function_call")
                .cloned()
                .unwrap_or_else(|| json!({"type": "function_call"}));
            // Preserve native metadata, but keep the neutral call/result pair
            // under the same deterministic ID and advertised-name mapping.
            call["call_id"] = json!(wire_tool_id(id));
            call["name"] = json!(wire_tool_name(name));
            call["arguments"] = json!(args);
            call
        }
        Item::ToolResult { id, output, .. } => json!({
            "type": "function_call_output",
            "call_id": wire_tool_id(id),
            "output": output,
        }),
    })
}

/// This item's blob, if this model minted it *and* it still parses as the wire
/// item it claims to be.
///
/// Two of the three nets in one place: provenance, then parse-or-drop. The
/// second is what saves a session resumed from a file whose provenance was
/// lost or hand-edited.
fn own<'a>(item: &'a Item, model: &str, expect: &str) -> Option<&'a Value> {
    opaque::validated_own(item, model, expect)
}

/// Rewrite a foreign tool id into this API's shape.
///
/// Deterministic: a `function_call` and its `function_call_output` must land on
/// the same id or the pair is rejected.
fn wire_tool_id(id: &str) -> String {
    if id.starts_with("call_") {
        id.to_string()
    } else {
        format!("call_{}", short_hash(id))
    }
}

/// Collects a streamed response into finished items.
///
/// Deltas drive the display; completed item/content snapshots are what gets
/// kept. Overlapping snapshots are reconciled by output/content index, never
/// appended as another item. Partial deltas cannot build executable calls.
#[derive(Default)]
pub struct Accumulator {
    pub items: Vec<Item>,
    pub usage: Usage,
    measured_usage: bool,
    /// First received output delta, relative to `started`. A delivery latency,
    /// not when generation began: hidden reasoning and buffering may precede it.
    pub ttft: Option<Duration>,
    started: Option<Instant>,
    /// The model this response came from. An `Opaque` is only replayable to
    /// the exact model that minted it, so decoding has to know which that was.
    model: String,
    /// Exact reverse map for names advertised in this request. Wire-safe names
    /// can be lossy, so decoding must not guess at the neutral executor name.
    tool_names: BTreeMap<String, String>,
    /// Set only by the terminal success event. Items arriving first do not make
    /// a response complete: a severed stream can contain convincing partial
    /// output and must still be an error.
    completed: Option<String>,
    /// Bounded structural diagnostics retained for nominally successful streams
    /// that nevertheless decode to no provider-neutral items.
    event_counts: BTreeMap<String, usize>,
    output_item_counts: BTreeMap<String, usize>,
    text_delta_events: usize,
    text_delta_chars: usize,
    reasoning_delta_events: usize,
    reasoning_delta_chars: usize,
    snapshots: snapshots::Snapshots,
    /// Completed items the service marked `incomplete`: what it had produced
    /// when it stopped early. Never decoded or committed; only an incomplete
    /// terminal may follow them.
    incomplete_items: usize,
}

impl Accumulator {
    pub fn new(model: impl Into<String>) -> Self {
        Accumulator {
            model: model.into(),
            started: Some(Instant::now()),
            ..Default::default()
        }
    }

    /// Start the clock from when the request went out, not from when this was
    /// built.
    ///
    /// `send()` returns when response *headers* arrive, and a server that
    /// withholds headers until it has content makes that the same moment as
    /// the first token — which is how time-to-first-token came to read 0ms.
    pub fn since(mut self, started: Instant) -> Self {
        self.started = Some(started);
        self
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

    /// Note that output has begun. Idempotent: only the first call counts.
    fn first_output(&mut self, delta: &str) {
        if !delta.is_empty()
            && self.ttft.is_none()
            && let Some(started) = self.started
        {
            self.ttft = Some(started.elapsed());
        }
    }

    pub fn event(&mut self, v: &Value, tx: &EventTx) -> Result<()> {
        let kind = v
            .get("type")
            .and_then(Value::as_str)
            .context("codex: malformed response event: missing string type")?;
        count_diagnostic_kind(&mut self.event_counts, kind);

        match kind {
            "response.created" | "response.in_progress" => self.observe_model(v)?,
            "response.output_text.delta" => {
                let d = v
                    .get("delta")
                    .and_then(Value::as_str)
                    .context("codex: malformed output_text.delta: expected string delta")?;
                self.text_delta_events += 1;
                self.text_delta_chars += d.chars().count();
                self.snapshots.delta(v, d)?;
                self.first_output(d);
                let delivered = tx.send(Event::TextDelta(d.to_string())).is_ok() && !d.is_empty();
                if delivered {
                    self.snapshots.note_delivery(v);
                }
            }
            "response.refusal.delta" => {
                let d = v
                    .get("delta")
                    .and_then(Value::as_str)
                    .context("codex: malformed refusal.delta: expected string delta")?;
                self.snapshots.delta(v, d)?;
                self.first_output(d);
                let delivered = tx.send(Event::TextDelta(d.to_string())).is_ok() && !d.is_empty();
                if delivered {
                    self.snapshots.note_delivery(v);
                }
            }
            "response.output_text.done" | "response.refusal.done" => {
                let (field, part_type) = if kind == "response.refusal.done" {
                    ("refusal", "refusal")
                } else {
                    ("text", "output_text")
                };
                let text = v
                    .get(field)
                    .and_then(Value::as_str)
                    .with_context(|| format!("codex: malformed {kind}: expected string {field}"))?;
                let mut part = json!({"type": part_type});
                part[field] = json!(text);
                self.snapshots.part(v, part)?;
            }
            "response.content_part.done" => {
                let part = v
                    .get("part")
                    .context("codex: malformed content_part.done: missing part")?;
                snapshots::part_text(part)?;
                self.snapshots.part(v, part.clone())?;
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let d = v
                    .get("delta")
                    .and_then(Value::as_str)
                    .context("codex: malformed reasoning delta: expected string delta")?;
                self.reasoning_delta_events += 1;
                self.reasoning_delta_chars += d.chars().count();
                self.first_output(d);
                let delivered =
                    tx.send(Event::ReasoningDelta(d.to_string())).is_ok() && !d.is_empty();
                if delivered {
                    self.snapshots.note_delivery(v);
                }
            }
            // Parts after the first are separated by a section break, live and
            // in the final item text alike.
            "response.reasoning_summary_part.added" => {
                if v.get("summary_index")
                    .and_then(Value::as_u64)
                    .is_some_and(|index| index > 0)
                {
                    let _ = tx.send(Event::ReasoningDelta(SUMMARY_PART_BREAK.into()));
                }
            }
            // A tool-only round's first bytes are argument deltas. The content
            // is assembled from `output_item.done`, so nothing is accumulated
            // here — but they still mark first observed output, and without
            // this the whole round reports no time-to-first-token.
            "response.function_call_arguments.delta" => {
                let d = v.get("delta").and_then(Value::as_str).context(
                    "codex: malformed function_call_arguments.delta: expected string delta",
                )?;
                self.first_output(d);
            }
            "response.output_item.done" => {
                let wire_type = v
                    .pointer("/item/type")
                    .and_then(Value::as_str)
                    .unwrap_or("<missing>");
                count_diagnostic_kind(&mut self.output_item_counts, wire_type);
                // At an output-limit stop the service closes the item it was
                // writing as `incomplete`, then ends the response incomplete. A
                // cut-off tool call's arguments are not even valid JSON.
                if v.pointer("/item/status").and_then(Value::as_str) == Some("incomplete") {
                    self.incomplete_items += 1;
                    return Ok(());
                }
                let item = v
                    .get("item")
                    .context("codex: malformed output_item.done: missing item")?;
                self.snapshots
                    .item(v.get("output_index").and_then(Value::as_u64), item)?;
                from_wire(item, &self.model, &self.tool_names)?;
                self.decode_snapshots(false)?;
            }
            "response.completed" => {
                if self.incomplete_items > 0 {
                    return Err(self.failure(
                        v,
                        format!(
                            "codex: response {} completed with {} incomplete output item(s)",
                            response_id(v).unwrap_or("unknown"),
                            self.incomplete_items
                        ),
                    ));
                }
                let reconciled = (|| -> Result<()> {
                    let measured = envelope::validate_terminal(v)?;
                    self.observe_model(v)?;
                    self.measured_usage = measured.is_some();
                    self.usage = measured.unwrap_or_default();
                    if let Some(output) = v
                        .pointer("/response/output")
                        .filter(|output| !output.is_null())
                    {
                        let output = output.as_array().context(
                            "codex: malformed completed response: expected output array",
                        )?;
                        // Codex recorded streams often carry output:[] despite
                        // valid output_item.done events. Empty does not delete them.
                        for (index, item) in output.iter().enumerate() {
                            self.snapshots.item(Some(index as u64), item)?;
                        }
                    }
                    self.decode_snapshots(true)?;
                    if self.items.iter().any(|item| {
                        matches!(item, Item::Message { text, .. } if !text.trim().is_empty())
                            || matches!(item, Item::ToolCall { .. })
                    }) {
                        let resolved = self.snapshots.resolved(true)?;
                        self.snapshots.display(&resolved, tx)?;
                    }
                    Ok(())
                })();
                if let Err(error) = reconciled {
                    return Err(self.failure(
                        v,
                        format!(
                            "codex: response {} failed validation: {error:#}",
                            response_id(v).unwrap_or("unknown")
                        ),
                    ));
                }
                self.completed = Some(response_id(v).unwrap_or("unknown").to_string());
            }
            "response.incomplete" => {
                let id = response_id(v).unwrap_or("unknown");
                let detail = v
                    .pointer("/response/incomplete_details/reason")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .or_else(|| {
                        v.pointer("/response/incomplete_details")
                            .filter(|detail| !detail.is_null())
                            .map(Value::to_string)
                    })
                    .unwrap_or_else(|| "the provider gave no reason".into());
                // A confirmed output-limit stop with measured usage: core
                // resamples the step with a notice (`docs/specs/provider.md`).
                if let Some(measured) = output_limit_stop(v) {
                    return Err(bruh_core::provider::ResponseFailure::truncated(
                        format!("codex: response {id} was incomplete: max_output_tokens"),
                        measured,
                        self.ttft,
                    )
                    .into());
                }
                let validation = envelope::validate_terminal(v)
                    .err()
                    .map(|error| format!("; malformed terminal response: {error:#}"))
                    .unwrap_or_default();
                return Err(self.failure(
                    v,
                    format!("codex: response {id} was incomplete: {detail}{validation}"),
                ));
            }
            "response.failed" | "error" => {
                let msg = v
                    .pointer("/response/error/message")
                    .or_else(|| v.pointer("/error/message"))
                    .and_then(Value::as_str)
                    .unwrap_or("provider reported a failure");
                let code = v
                    .pointer("/response/error/code")
                    .or_else(|| v.pointer("/error/code"))
                    .and_then(Value::as_str);
                // A failure is reported as the service sent it: its code and
                // message. The id and status a successful terminal must carry
                // are not required here; the service omits or empties them.
                let subject = match response_id(v).filter(|id| !id.is_empty()) {
                    Some(id) => format!("response {id}"),
                    None => "response".into(),
                };
                let message = match code {
                    Some(code) => format!("codex: {subject} failed ({code}): {msg}"),
                    None => format!("codex: {subject} failed (no error code): {msg}"),
                };
                // Unmeasured and not a final code: the official client retries
                // it, and so does core (`ApiError::Retryable`, README).
                let measured = envelope::validate_usage(v.pointer("/response/usage"))
                    .ok()
                    .flatten()
                    .is_some();
                if !measured && !final_failure(code) {
                    return Err(bruh_core::provider::Interrupted::new(
                        "codex: stream interrupted",
                        anyhow::anyhow!(message),
                        true,
                    )
                    .into());
                }
                return Err(self.failure(v, message));
            }
            _ => {}
        }
        Ok(())
    }

    fn observe_model(&mut self, event: &Value) -> Result<()> {
        if let Some(model) = event.pointer("/response/model") {
            self.model = model
                .as_str()
                .filter(|model| !model.is_empty())
                .context("codex: malformed response model: expected nonempty string")?
                .into();
        }
        Ok(())
    }

    fn decode_snapshots(&mut self, terminal: bool) -> Result<()> {
        self.items = self
            .snapshots
            .resolved(terminal)?
            .iter()
            .filter_map(|(_, item)| from_wire(item, &self.model, &self.tool_names).transpose())
            .collect::<Result<Vec<_>>>()?;
        Ok(())
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.completed.is_some()
    }

    fn failure(&self, event: &Value, message: String) -> anyhow::Error {
        if let Some(measured) = envelope::validate_usage(event.pointer("/response/usage"))
            .ok()
            .flatten()
        {
            bruh_core::provider::ResponseFailure::new(message, measured, self.ttft).into()
        } else {
            anyhow::anyhow!(message)
        }
    }

    /// Validate the protocol's terminal response. HTTP shutdown is not a second
    /// completion condition, and partial items never constitute success.
    pub fn finish(self) -> Result<Response> {
        let Some(id) = self.completed.as_deref() else {
            bail!("codex: response stream ended before response.completed");
        };
        if !self.items.iter().any(|item| {
            matches!(
                item,
                Item::Message { role: Role::Assistant, text, .. } if !text.trim().is_empty()
            ) || matches!(item, Item::ToolCall { .. })
        }) {
            let message = format!(
                "codex: response {id} completed without usable output \
                 ({} input tokens, {} output tokens, {} reasoning tokens; \
                 stream events: {}; output item types: {}; decoded items: {}; \
                 text deltas: {} events/{} chars; reasoning deltas: {} events/{} chars; {})",
                self.usage.input,
                self.usage.output,
                self.usage.reasoning,
                diagnostic_counts(&self.event_counts),
                diagnostic_counts(&self.output_item_counts),
                self.items.len(),
                self.text_delta_events,
                self.text_delta_chars,
                self.reasoning_delta_events,
                self.reasoning_delta_chars,
                self.snapshots.shape(),
            );
            // `response.completed` is an ordinary stop; incomplete and failed
            // responses never get here. Nothing usable is the model saying nothing.
            return Err(if self.measured_usage {
                bruh_core::provider::ResponseFailure::silent(message, self.usage, self.ttft).into()
            } else {
                anyhow::anyhow!(message)
            });
        }
        Ok(Response {
            items: self.items,
            usage: self.usage,
            ttft: self.ttft,
        })
    }
}

fn diagnostic_counts(counts: &BTreeMap<String, usize>) -> String {
    if counts.is_empty() {
        return "none".into();
    }
    counts
        .iter()
        .map(|(kind, count)| format!("{kind}={count}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn response_id(v: &Value) -> Option<&str> {
    v.pointer("/response/id").and_then(Value::as_str)
}

/// Failure codes the official client does not retry: the request, account or
/// content is at fault (`codex-api` `parse_failed_response` at the pinned
/// revision). Every other failure, including one without a code, is transient.
fn final_failure(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "context_length_exceeded"
                | "insufficient_quota"
                | "credit_balance_exhausted"
                | "organization_spend_limit_exceeded"
                | "project_spend_limit_exceeded"
                | "usage_not_included"
                | "cyber_policy"
                | "bio_policy"
                | "misalignment_policy_violation"
                | "invalid_prompt"
                | "flex_unavailable"
        )
    )
}

/// The measured usage of a well-formed `response.incomplete` terminal whose
/// reason is `max_output_tokens`: a confirmed output-limit stop. Anything else
/// (another or no reason, no or malformed usage, a malformed terminal) is not.
/// Both clients classify with this, the upstream one from the raw frame.
pub(crate) fn output_limit_stop(event: &Value) -> Option<Usage> {
    if event.get("type").and_then(Value::as_str) != Some("response.incomplete")
        || event
            .pointer("/response/incomplete_details/reason")
            .and_then(Value::as_str)
            != Some("max_output_tokens")
    {
        return None;
    }
    envelope::validate_terminal(event).ok().flatten()
}

pub(crate) fn from_wire(
    item: &Value,
    model: &str,
    tool_names: &BTreeMap<String, String>,
) -> Result<Option<Item>> {
    let tag = || Opaque::new(PROVIDER, model, item.clone());
    let kind = item
        .get("type")
        .and_then(Value::as_str)
        .context("codex: malformed output item: missing string type")?;
    for field in ["id", "encrypted_content"] {
        if let Some(value) = item.get(field) {
            anyhow::ensure!(
                value.is_null() || value.is_string(),
                "codex: malformed output item: expected string {field}"
            );
        }
    }
    if let Some(status) = item.get("status") {
        anyhow::ensure!(
            status.is_null() || status.as_str() == Some("completed"),
            "codex: incomplete completed output item status"
        );
    }
    Ok(match kind {
        "message" => {
            if let Some(role) = item.get("role") {
                anyhow::ensure!(
                    role.as_str() == Some("assistant"),
                    "codex: malformed output message role"
                );
            }
            let parts = item
                .get("content")
                .and_then(Value::as_array)
                .context("codex: malformed message item: expected content array")?;
            let text = parts
                .iter()
                .map(snapshots::part_text)
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect::<String>();
            (!text.is_empty()).then(|| Item::Message {
                role: Role::Assistant,
                text,
                origin: None,
                // Retain id/phase and refusal content exactly for native replay.
                opaque: Some(tag()),
            })
        }
        "reasoning" => {
            let mut text = Vec::new();
            if let Some(summary) = item.get("summary") {
                let parts = summary
                    .as_array()
                    .context("codex: malformed reasoning summary: expected array")?;
                for part in parts {
                    text.push(
                        part.get("text")
                            .and_then(Value::as_str)
                            .context("codex: malformed reasoning summary: expected string text")?,
                    );
                }
            }
            Some(Item::Reasoning {
                text: text.join(SUMMARY_PART_BREAK),
                opaque: Some(tag()),
            })
        }
        "function_call" => {
            let malformed = || "codex: malformed function_call item: expected nonempty call_id/name and string arguments";
            // call_id, not id: function_call_output references the former.
            let id = item
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .context(malformed())?;
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .context(malformed())?;
            let args = item
                .get("arguments")
                .and_then(Value::as_str)
                .context(malformed())?;
            Some(Item::ToolCall {
                id: id.into(),
                name: tool_names.get(name).cloned().unwrap_or_else(|| name.into()),
                args: args.into(),
                opaque: Some(tag()),
            })
        }
        _ => None,
    })
}

#[cfg(test)]
mod agent_reply_tests;
#[cfg(test)]
mod cutoff_tests;
#[cfg(test)]
mod response_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::event::EventRx;
    use bruh_core::provider::ToolSpec;

    /// Streams recorded from the live endpoint. Hand-written JSON only proves
    /// the test author and the code agree; these prove the server does.
    /// The model the fixtures were recorded from, and therefore the only one
    /// their opaque blobs may be replayed to.
    const MODEL: &str = "gpt-5.6-sol";

    const TOOL_CALL: &str = include_str!("../tests/fixtures/tool_call.sse");
    const TEXT: &str = include_str!("../tests/fixtures/text_reasoning.sse");
    const REASONING: &str = include_str!("../tests/fixtures/reasoning.sse");

    #[test]
    fn ttft_ignores_empty_output_deltas() {
        let (tx, _) = bruh_core::event::channel();
        for kind in [
            "response.output_text.delta",
            "response.refusal.delta",
            "response.reasoning_summary_text.delta",
            "response.reasoning_text.delta",
            "response.function_call_arguments.delta",
        ] {
            let mut acc = Accumulator::new(MODEL).since(Instant::now() - Duration::from_secs(2));
            let mut event = json!({"type":kind,"delta":"","output_index":0,"content_index":0});
            acc.event(&event, &tx).unwrap();
            assert_eq!(acc.ttft, None, "{kind}");
            event["delta"] = json!("x");
            acc.event(&event, &tx).unwrap();
            let first = acc.ttft.unwrap();
            assert!(first >= Duration::from_secs(2), "{kind}");
            acc.event(&event, &tx).unwrap();
            assert_eq!(acc.ttft, Some(first), "first output is recorded only once");
        }
    }

    #[test]
    fn normalized_message_phases_classify_final_answers_without_promoting_commentary() {
        for (phase, expected) in [
            (Some("commentary"), false),
            (Some("partial_answer"), false),
            (Some("final_answer"), true),
            (None, true),
        ] {
            let mut raw = json!({
                "type": "message", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": "normalized text"}],
            });
            if let Some(phase) = phase {
                raw["phase"] = json!(phase);
            }
            let item = from_wire(&raw, MODEL, &BTreeMap::new()).unwrap().unwrap();
            assert_eq!(
                bruh_core::Provider::is_final_message(&crate::Codex::new(), MODEL, &item),
                expected,
                "phase {phase:?}",
            );
            assert_eq!(
                bruh_core::Provider::is_final_message(
                    &crate::Codex::new(),
                    "requested-alias",
                    &item
                ),
                expected,
            );
            assert_eq!(item.own_opaque(PROVIDER, MODEL), Some(&raw));
        }
    }

    #[test]
    fn unknown_or_invalid_owned_message_metadata_is_never_a_final_answer() {
        let raw = json!({
            "type": "message", "role": "assistant", "phase": "final_answer",
            "content": [{"type": "output_text", "text": "normalized text"}],
        });
        let owned = |raw| Item::Message {
            role: Role::Assistant,
            text: "neutral text".into(),
            origin: None,
            opaque: Some(Opaque::new(PROVIDER, MODEL, raw)),
        };
        for (field, value) in [
            ("phase", json!("unknown_future_phase")),
            ("phase", json!(17)),
            ("content", json!(17)),
            ("role", json!("user")),
            ("type", json!("reasoning")),
        ] {
            let mut invalid = raw.clone();
            invalid[field] = value;
            assert!(!is_final_message(MODEL, &owned(invalid)), "field {field}");
        }
        let mut nullable_phase = raw;
        nullable_phase["phase"] = Value::Null;
        assert!(is_final_message(MODEL, &owned(nullable_phase)));
        assert!(is_final_message(MODEL, &Item::assistant("legacy final")));
        let foreign = Item::Message {
            role: Role::Assistant,
            text: "foreign text".into(),
            origin: None,
            opaque: Some(Opaque::new("other-provider", MODEL, json!(17))),
        };
        assert!(is_final_message(MODEL, &foreign));
    }

    #[test]
    fn generated_input_provenance_does_not_change_the_provider_payload() {
        use bruh_core::item::MessageOrigin;
        let expected = to_wire(&Item::user("context"), MODEL).unwrap();
        for origin in [MessageOrigin::Runtime, MessageOrigin::Compaction] {
            let item = Item::user_from("context", Some(origin));
            assert_eq!(to_wire(&item, MODEL).unwrap(), expected);
        }
    }

    /// Replay a recorded stream, one byte at a time.
    ///
    /// Byte-at-a-time because that is the worst thing the network can do and the
    /// cheapest way to prove the parser survives it.
    fn replay(fixture: &str) -> (Accumulator, EventRx) {
        let (tx, rx) = bruh_core::event::channel();
        let mut parser = bruh_core::provider::sse::Parser::new().with_label("codex");
        let mut acc = Accumulator::new(MODEL);
        for byte in fixture.as_bytes() {
            for payload in parser
                .push(&bytes::Bytes::copy_from_slice(&[*byte]))
                .unwrap()
            {
                let v: Value = match serde_json::from_str(&payload) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                acc.event(&v, &tx).expect("fixture should not error");
            }
        }
        (acc, rx)
    }

    fn deltas(mut rx: EventRx) -> (String, String) {
        let (mut text, mut reasoning) = (String::new(), String::new());
        while let Ok(ev) = rx.try_recv() {
            match ev {
                Event::TextDelta(d) => text.push_str(&d),
                Event::ReasoningDelta(d) => reasoning.push_str(&d),
                _ => {}
            }
        }
        (text, reasoning)
    }

    // ---- responses in ----------------------------------------------------

    #[test]
    fn a_recorded_tool_call_becomes_a_tool_call_item() {
        let (acc, _rx) = replay(TOOL_CALL);

        assert_eq!(acc.items.len(), 1, "{:?}", acc.items);
        match &acc.items[0] {
            Item::ToolCall { id, name, args, .. } => {
                assert_eq!(name, "ping");
                // call_id, not the fc_ item id: the output must reference this
                // one or the next request is rejected.
                assert!(id.starts_with("call_"), "id was {id}");
                let parsed: Value = serde_json::from_str(args).expect("arguments are JSON");
                assert_eq!(parsed["value"], 7);
            }
            other => panic!("expected a tool call, got {other:?}"),
        }
    }

    #[test]
    fn a_recorded_text_reply_becomes_an_assistant_message() {
        let (acc, rx) = replay(TEXT);

        assert_eq!(acc.items.len(), 1, "{:?}", acc.items);
        match &acc.items[0] {
            Item::Message {
                role: Role::Assistant,
                text,
                ..
            } => assert_eq!(text.trim(), "seventeen"),
            other => panic!("expected an assistant message, got {other:?}"),
        }
        // The deltas must reconstruct the same text, or the live display and the
        // saved session disagree.
        let (text, _) = deltas(rx);
        assert_eq!(text.trim(), "seventeen");
    }

    #[test]
    fn usage_is_read_from_the_completed_event() {
        let (acc, _rx) = replay(TEXT);

        assert_eq!(acc.usage.input, 31);
        assert_eq!(acc.usage.output, 6);
        assert_eq!(acc.usage.cached_input, 0);
        assert_eq!(acc.usage.cache_write, 0);
    }

    #[test]
    fn reasoning_tokens_are_read_from_the_output_details() {
        let (acc, _rx) = replay(REASONING);

        assert_eq!(acc.usage.output, 112);
        assert_eq!(acc.usage.reasoning, 65);
    }

    #[test]
    fn recorded_usage_satisfies_the_input_contract() {
        for (what, fixture) in [
            ("tool_call", TOOL_CALL),
            ("text_reasoning", TEXT),
            ("reasoning", REASONING),
        ] {
            let (acc, _rx) = replay(fixture);
            bruh_core::item::assert_usage_contract(what, &acc.usage);
        }
    }

    #[test]
    fn a_recorded_reasoning_item_keeps_its_encrypted_content() {
        let (acc, rx) = replay(REASONING);

        let reasoning = acc
            .items
            .iter()
            .find(|i| matches!(i, Item::Reasoning { .. }))
            .expect("fixture has a reasoning item");
        match reasoning {
            Item::Reasoning { text, opaque } => {
                assert!(!text.is_empty(), "summary text was dropped");
                let raw = &opaque.as_ref().expect("raw form was dropped").value;
                // This is the whole reason the item is kept: without it the
                // model loses its chain of thought on the next request.
                assert!(
                    raw["encrypted_content"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty()),
                    "encrypted_content was dropped"
                );
                assert_eq!(raw["type"], "reasoning");
            }
            other => panic!("expected reasoning, got {other:?}"),
        }
        // And the summary reached the display.
        let (_, summary) = deltas(rx);
        assert!(!summary.is_empty(), "no reasoning deltas were emitted");
    }

    #[test]
    fn summary_parts_are_separated_alike_in_deltas_and_the_item() {
        let (tx, rx) = bruh_core::event::channel();
        let mut acc = Accumulator::new(MODEL);
        let raw = json!({"type": "reasoning", "id": "rs_parts", "encrypted_content": "opaque",
            "summary": [{"type": "summary_text", "text": "First"},
                {"type": "summary_text", "text": "Second"}]});
        for (index, text) in ["First", "Second"].into_iter().enumerate() {
            for event in [
                json!({"type": "response.reasoning_summary_part.added", "output_index": 0,
                    "item_id": "rs_parts", "summary_index": index,
                    "part": {"type": "summary_text", "text": ""}}),
                json!({"type": "response.reasoning_summary_text.delta", "output_index": 0,
                    "item_id": "rs_parts", "summary_index": index, "delta": text}),
            ] {
                acc.event(&event, &tx).unwrap();
            }
        }
        acc.event(
            &json!({"type": "response.output_item.done", "output_index": 0, "item": raw}),
            &tx,
        )
        .unwrap();
        match &acc.items[..] {
            [Item::Reasoning { text, opaque }] => {
                assert_eq!(text, "First\n\nSecond");
                // Display only: the replayed value is the wire item, untouched.
                assert_eq!(opaque.as_ref().unwrap().value, raw);
                assert_eq!(&deltas(rx).1, text, "live and saved reasoning differ");
            }
            other => panic!("expected one reasoning item, got {other:?}"),
        }
    }

    #[test]
    fn reasoning_precedes_the_message_it_belongs_to() {
        let (acc, _rx) = replay(REASONING);

        // Order matters on resend: the API rejects a reasoning item that does
        // not sit with its output.
        assert!(matches!(acc.items[0], Item::Reasoning { .. }));
        assert!(matches!(acc.items[1], Item::Message { .. }));
    }

    #[test]
    fn a_failure_event_becomes_an_error() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut acc = Accumulator::new(MODEL);

        let err = acc
            .event(
                &json!({
                    "type": "response.failed",
                    "response": {
                        "id": "resp_failed",
                        "error": { "message": "rate limit reached" }
                    }
                }),
                &tx,
            )
            .unwrap_err();

        assert!(format!("{err:#}").contains("resp_failed"), "{err:#}");
        assert!(format!("{err:#}").contains("rate limit reached"), "{err:#}");
    }

    #[test]
    fn an_incomplete_response_returns_the_provider_reason() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut acc = Accumulator::new(MODEL);

        let err = acc
            .event(
                &json!({
                    "type": "response.incomplete",
                    "response": {
                        "id": "resp_short",
                        "incomplete_details": { "reason": "max_output_tokens" }
                    }
                }),
                &tx,
            )
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "codex: response resp_short was incomplete: max_output_tokens"
        );
    }

    #[test]
    fn a_completed_response_with_no_output_is_an_error_with_usage() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut acc = Accumulator::new(MODEL);
        acc.event(
            &json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_empty",
                    "usage": {
                        "input_tokens": 34799,
                        "output_tokens": 4,
                        "output_tokens_details": { "reasoning_tokens": 0 }
                    }
                }
            }),
            &tx,
        )
        .unwrap();

        let err = match acc.finish() {
            Err(error) => error,
            Ok(_) => panic!("empty response was accepted"),
        };
        assert_eq!(
            err.to_string(),
            "codex: response resp_empty completed without usable output (34799 input tokens, 4 output tokens, 0 reasoning tokens; stream events: response.completed=1; output item types: none; decoded items: 0; text deltas: 0 events/0 chars; reasoning deltas: 0 events/0 chars; completed content: none; completed text: 0 chars)"
        );
        let failure = err
            .downcast_ref::<bruh_core::provider::ResponseFailure>()
            .expect("usage-bearing failures remain typed");
        assert!(
            failure.is_silent(),
            "a completed response that said nothing"
        );
        assert_eq!(failure.usage().input, 34799);
    }

    #[test]
    fn an_undecodable_completed_response_reports_its_wire_shape() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut acc = Accumulator::new(MODEL);
        acc.event(
            &json!({ "type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": "odd" }),
            &tx,
        )
        .unwrap();
        acc.event(
            &json!({
                "type": "response.output_item.done",
                "item": { "type": "new_server_item", "value": "not logged" }
            }),
            &tx,
        )
        .unwrap();
        acc.event(
            &json!({
                "type": "response.completed",
                "response": { "id": "resp_new" }
            }),
            &tx,
        )
        .unwrap();

        let error = match acc.finish() {
            Err(error) => error.to_string(),
            Ok(_) => panic!("undecodable response was accepted"),
        };
        assert!(error.contains("new_server_item=1"), "{error}");
        assert!(error.contains("text deltas: 1 events/3 chars"), "{error}");
        assert!(!error.contains("not logged"), "{error}");
    }

    #[test]
    fn a_stream_without_a_terminal_event_is_an_error() {
        let (acc, _rx) = replay(
            TEXT.lines()
                .take(10)
                .collect::<Vec<_>>()
                .join("\n")
                .as_str(),
        );

        let err = match acc.finish() {
            Err(error) => error,
            Ok(_) => panic!("unterminated response was accepted"),
        };
        assert_eq!(
            err.to_string(),
            "codex: response stream ended before response.completed"
        );
    }

    #[test]
    fn a_recorded_completed_response_finishes_successfully() {
        let (acc, _rx) = replay(TEXT);
        let response = acc.finish().unwrap();

        assert_eq!(response.items.len(), 1);
        assert_eq!(response.usage.input, 31);
    }

    #[test]
    fn an_unknown_event_is_ignored() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut acc = Accumulator::new(MODEL);

        // New event types appear without warning; they must not be fatal.
        acc.event(&json!({ "type": "response.something.new" }), &tx)
            .unwrap();
        assert!(acc.event(&json!({ "no_type_at_all": true }), &tx).is_err());

        assert!(acc.items.is_empty());
    }

    #[test]
    fn an_unknown_output_item_kind_is_skipped_not_faked() {
        assert!(
            from_wire(
                &json!({ "type": "web_search_call", "id": "ws_1" }),
                MODEL,
                &BTreeMap::new(),
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn an_empty_message_produces_no_item() {
        // An assistant turn that is only a tool call still emits a message item
        // in some shapes; an empty one would show as a blank reply.
        assert!(
            from_wire(
                &json!({ "type": "message", "content": [] }),
                MODEL,
                &BTreeMap::new(),
            )
            .unwrap()
            .is_none()
        );
    }

    // ---- requests out ----------------------------------------------------

    /// A tool result carrying a screenshot, as `browser` produces one.
    fn shot(id: &str) -> Item {
        Item::ToolResult {
            output_kind: Default::default(),
            metadata: Default::default(),
            id: id.into(),
            output: "clicked (10, 20)".into(),
            is_error: false,
            presentation: None,
            synthetic: None,
            elapsed: None,
            images: vec![bruh_core::item::Image {
                media_type: "image/png".into(),
                data: "QUJD".into(),
            }],
        }
    }

    /// `function_call_output.output` is a string on this API, so a screenshot
    /// cannot ride inside the result. It follows as a user turn instead —
    /// dropped, the model that asked for a screenshot would get prose about one.
    #[test]
    fn an_image_in_a_result_follows_it_as_a_user_turn() {
        let b = body(&[
            Item::ToolCall {
                id: "c1".into(),
                name: "browser".into(),
                args: "{}".into(),
                opaque: None,
            },
            shot("c1"),
        ]);
        let input = b["input"].as_array().unwrap();

        assert_eq!(input[1]["type"], "function_call_output");
        assert_eq!(input[1]["output"], "clicked (10, 20)");

        let carried = &input[2];
        assert_eq!(carried["type"], "message");
        assert_eq!(carried["role"], "user");
        // Named, so the model can tell which of several calls drew it.
        assert!(
            carried["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(input[1]["call_id"].as_str().unwrap()),
            "the image does not name its call: {carried}"
        );
        assert_eq!(carried["content"][1]["type"], "input_image");
        assert_eq!(
            carried["content"][1]["image_url"],
            "data:image/png;base64,QUJD"
        );
    }

    /// Several images in one result stay in one turn, in order.
    #[test]
    fn every_image_of_a_result_is_carried() {
        let mut item = shot("c1");
        if let Item::ToolResult { images, .. } = &mut item {
            images.push(bruh_core::item::Image {
                media_type: "image/jpeg".into(),
                data: "WFla".into(),
            });
        }
        let b = body(&[
            Item::ToolCall {
                id: "c1".into(),
                name: "browser".into(),
                args: "{}".into(),
                opaque: None,
            },
            item,
        ]);
        let content = b["input"][2]["content"].as_array().unwrap();

        // One caption, then one part per image, in the order given.
        assert_eq!(content.len(), 3);
        assert_eq!(content[1]["image_url"], "data:image/png;base64,QUJD");
        assert_eq!(content[2]["image_url"], "data:image/jpeg;base64,WFla");
    }

    /// The common case must not grow a turn it never had.
    #[test]
    fn a_result_without_an_image_is_one_item() {
        let b = body(&[
            Item::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                args: "{}".into(),
                opaque: None,
            },
            Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: "c1".into(),
                output: "contents".into(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            },
        ]);
        assert_eq!(b["input"].as_array().unwrap().len(), 2);
    }

    fn body(items: &[Item]) -> Value {
        let tools = vec![ToolSpec {
            name: "read".into(),
            description: "read a file".into(),
            parameters: json!({ "type": "object", "properties": {} }),
        }];
        request_body(
            &Request {
                conversation_id: None,
                output: Default::default(),
                model: "gpt-5.6-sol",
                effort: None,
                system: "be terse",
                items,
                tools: &tools,
            },
            "medium",
        )
    }

    #[test]
    fn the_request_disables_server_side_storage_and_asks_for_encrypted_reasoning() {
        let b = body(&[]);

        // These two go together: with no server copy, the encrypted blob is the
        // only way the model sees its own prior reasoning.
        assert_eq!(b["store"], false);
        assert_eq!(b["include"][0], "reasoning.encrypted_content");
        assert_eq!(b["stream"], true);
        assert_eq!(b["model"], "gpt-5.6-sol");
        assert_eq!(b["instructions"], "be terse");
        assert_eq!(b["reasoning"]["effort"], "medium");
    }

    #[test]
    fn summary_output_preserves_native_prefix_and_tools_and_encodes_strict_schema() {
        use bruh_core::provider::{JsonSchema, OutputOptions, ToolChoice};
        let (recorded, _) = replay(REASONING);
        let prefix = recorded.items;
        let tools = [ToolSpec {
            name: "read".into(),
            description: "read".into(),
            parameters: json!({"type":"object"}),
        }];
        let mut req = Request {
            conversation_id: None,
            model: MODEL,
            effort: None,
            system: "main system",
            items: &prefix,
            tools: &tools,
            output: OutputOptions::default(),
        };
        let original = request_body(&req, "medium");
        assert_eq!(original["tool_choice"], "auto");
        assert!(original.get("text").is_none());
        let mut summary = prefix.clone();
        summary.push(Item::user("Summarize, do not continue"));
        req.items = &summary;
        req.output.tool_choice = ToolChoice::None;
        let plain = request_body(&req, "medium");
        assert_eq!(plain["tool_choice"], "none");
        assert_eq!(plain["tools"], original["tools"]);
        assert_eq!(plain["instructions"], original["instructions"]);
        let original_input = original["input"].as_array().unwrap();
        assert!(!original_input.is_empty());
        assert_eq!(
            &plain["input"].as_array().unwrap()[..original_input.len()],
            original_input
        );
        let schema = json!({"type":"object", "properties":{"summary":{"type":"string"}}, "required":["summary"], "additionalProperties":false});
        req.output.json_schema = Some(JsonSchema {
            name: "compaction_summary".into(),
            schema: schema.clone(),
        });
        let structured = request_body(&req, "medium");
        assert_eq!(
            structured["text"]["format"],
            json!({
                "type":"json_schema", "name":"compaction_summary", "schema":schema, "strict":true,
            })
        );
        assert_eq!(structured["input"], plain["input"]);
        assert_eq!(structured["tools"], plain["tools"]);
    }

    #[test]
    fn tools_are_flat_function_entries() {
        let b = body(&[]);

        // The Responses API puts name and parameters at the top level of the
        // tool, unlike Chat Completions which nests them under "function".
        assert_eq!(b["tools"][0]["type"], "function");
        assert_eq!(b["tools"][0]["name"], "read");
        assert!(b["tools"][0]["parameters"].is_object());
        assert!(b["tools"][0]["function"].is_null());
    }

    #[test]
    fn a_neutral_tool_name_is_wire_safe_and_maps_back_exactly() {
        let tools = vec![ToolSpec {
            name: "demo.echo".into(),
            description: "echo".into(),
            parameters: json!({ "type": "object" }),
        }];
        let request = Request {
            conversation_id: None,
            output: Default::default(),
            model: MODEL,
            effort: None,
            system: "",
            items: &[],
            tools: &tools,
        };
        let body = request_body(&request, "medium");
        let wire_name = body["tools"][0]["name"].as_str().unwrap();
        assert!(!wire_name.contains('.'));
        assert!(
            wire_name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        );

        let (tx, _rx) = bruh_core::event::channel();
        let mut acc = Accumulator::new(MODEL).with_tool_names(["demo.echo"]);
        acc.event(
            &json!({
                "type": "response.output_item.done",
                "item": {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": wire_name,
                    "arguments": "{}"
                }
            }),
            &tx,
        )
        .unwrap();
        assert!(matches!(
            &acc.items[0],
            Item::ToolCall { name, .. } if name == "demo.echo"
        ));
    }

    #[test]
    fn messages_use_input_text_for_the_user_and_output_text_for_the_assistant() {
        let b = body(&[Item::user("hi"), Item::assistant("hello")]);

        assert_eq!(b["input"][0]["role"], "user");
        assert_eq!(b["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(b["input"][1]["role"], "assistant");
        assert_eq!(b["input"][1]["content"][0]["type"], "output_text");
    }

    #[test]
    fn a_tool_exchange_keys_on_call_id() {
        let b = body(&[
            Item::ToolCall {
                id: "call_9".into(),
                name: "read".into(),
                args: "{\"path\":\"a\"}".into(),
                opaque: None,
            },
            Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: "call_9".into(),
                output: "contents".into(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            },
        ]);

        assert_eq!(b["input"][0]["type"], "function_call");
        assert_eq!(b["input"][0]["call_id"], "call_9");
        // Arguments stay a string. Re-encoding them risks changing them.
        assert_eq!(b["input"][0]["arguments"], "{\"path\":\"a\"}");
        assert_eq!(b["input"][1]["type"], "function_call_output");
        assert_eq!(b["input"][1]["call_id"], "call_9");
        assert_eq!(b["input"][1]["output"], "contents");
    }

    #[test]
    fn an_errored_tool_result_is_still_sent_as_output() {
        // The model has to see the failure to work around it.
        let b = body(&[Item::ToolResult {
            output_kind: Default::default(),
            metadata: Default::default(),
            id: "call_1".into(),
            output: "no such file".into(),
            is_error: true,
            presentation: None,
            synthetic: None,
            elapsed: None,
            images: Vec::new(),
        }]);

        assert_eq!(b["input"][0]["type"], "function_call_output");
        assert_eq!(b["input"][0]["output"], "no such file");
    }

    #[test]
    fn reasoning_is_sent_back_byte_for_byte() {
        let raw = json!({
            "type": "reasoning",
            "id": "rs_1",
            "summary": [{ "type": "summary_text", "text": "s" }],
            "encrypted_content": "OPAQUE",
        });
        let b = body(&[Item::Reasoning {
            text: "s".into(),
            opaque: Some(Opaque::new(PROVIDER, MODEL, raw.clone())),
        }]);

        assert_eq!(b["input"][0], raw);
    }

    #[test]
    fn foreign_reasoning_is_demoted_to_prose_never_replayed() {
        // Minted by another provider, or another model of this one. The blob is
        // unreplayable — a foreign field on a reasoning item is a 400 — but the
        // summary is still context, so it goes back as ordinary assistant text.
        let b = body(&[
            Item::user("hi"),
            Item::Reasoning {
                text: "orphan".into(),
                opaque: Some(Opaque::new(
                    "anthropic",
                    "claude-sonnet-4-6",
                    json!({ "type": "thinking", "signature": "sig" }),
                )),
            },
        ]);

        let input = b["input"].as_array().unwrap();
        assert_eq!(input.len(), 2);
        assert_eq!(input[1]["type"], "message");
        assert_eq!(input[1]["role"], "assistant");
        assert_eq!(input[1]["content"][0]["text"], "orphan");
        // The part that would have been rejected must be nowhere on the wire.
        assert!(!b.to_string().contains("signature"), "{b}");
    }

    #[test]
    fn the_same_blob_from_another_model_of_this_provider_is_still_foreign() {
        // Anthropic's own instruction, and it generalises: blobs are tied to the
        // model that produced them, so provider-level provenance is not enough.
        let b = body(&[Item::Reasoning {
            text: "mine but stale".into(),
            opaque: Some(Opaque::new(
                PROVIDER,
                "gpt-5.4",
                json!({ "type": "reasoning" }),
            )),
        }]);

        assert_eq!(b["input"][0]["type"], "message");
    }

    #[test]
    fn reasoning_with_nothing_to_say_is_dropped() {
        // Degrading an empty summary would put an empty assistant message in the
        // history, which reads as the model having said nothing out loud.
        let b = body(&[
            Item::user("hi"),
            Item::Reasoning {
                text: "  ".into(),
                opaque: None,
            },
        ]);

        assert_eq!(b["input"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_foreign_tool_id_is_rewritten_and_its_result_follows_it() {
        // Anthropic mints `toolu_`; Responses wants `call_`. Both halves of the
        // pair must land on the same id or the exchange is rejected.
        let b = body(&[
            Item::ToolCall {
                id: "toolu_01abc".into(),
                name: "read".into(),
                args: "{}".into(),
                opaque: None,
            },
            Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: "toolu_01abc".into(),
                output: "ok".into(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            },
        ]);

        let call = b["input"][0]["call_id"].as_str().unwrap();
        let result = b["input"][1]["call_id"].as_str().unwrap();
        assert!(call.starts_with("call_"), "{call}");
        assert_eq!(call, result, "the pair was split across two ids");
    }

    #[test]
    fn an_id_this_api_already_accepts_is_left_alone() {
        // Rewriting our own ids would churn the prompt prefix and cost cache
        // hits for nothing.
        let b = body(&[Item::ToolCall {
            id: "call_9".into(),
            name: "read".into(),
            args: "{}".into(),
            opaque: None,
        }]);

        assert_eq!(b["input"][0]["call_id"], "call_9");
    }

    #[test]
    fn a_recorded_response_can_be_sent_straight_back() {
        // The round trip that matters: whatever the server said, we must be
        // able to replay as history without touching it.
        let (acc, _rx) = replay(REASONING);
        let b = body(&acc.items);

        let input = b["input"].as_array().unwrap();
        assert_eq!(input.len(), acc.items.len());
        assert_eq!(input[0]["type"], "reasoning");
        assert!(input[0]["encrypted_content"].as_str().is_some());
        assert_eq!(input[1]["role"], "assistant");
    }
}
