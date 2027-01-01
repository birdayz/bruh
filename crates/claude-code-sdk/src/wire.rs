//! Translation at the SDK boundary. No SDK session or executable tool lives here.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use bruh_core::event::{Event, EventTx};
use bruh_core::item::{Item, Opaque, Role, Usage};
use bruh_core::provider::{Request, Response, ResponseFailure, ToolChoice};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const PROVIDER: &str = "claude-code-sdk";
const MCP_PREFIX: &str = "mcp__bruh__";

/// Conservative provider budget: twice the 20 validated with the pinned SDK,
/// under the ~100 at which the CLI rejects. Core compacts at 80% of it, so 20
/// let 16 screenshots force compaction at 13% of a 1M window. Past 20 images
/// the API's per-image limit tightens to 2000 pixels, which `image_edge`
/// already fits.
pub(crate) const MAX_IMAGES: u64 = 40;

pub(crate) struct Encoded {
    pub config: Value,
    pub messages: Vec<Value>,
    /// Wire names a response may call: every advertised tool, plus those only
    /// history names unless tools are withheld.
    pub names: HashMap<String, String>,
    /// Where trailing user text begins in the last message, when it was merged
    /// behind tool results.
    prompt_at: Option<usize>,
}

impl Encoded {
    /// Messages for a fresh SDK query. The bridge prompts with a trailing
    /// text-only user message; merged behind tool results, that text would be
    /// imported as history and answered with a synthetic continuation prompt.
    /// A parked continuation keeps the merged message instead.
    pub(crate) fn start_messages(&mut self) -> Vec<Value> {
        let mut messages = std::mem::take(&mut self.messages);
        if let Some(at) = self.prompt_at
            && let Some(content) = messages
                .last_mut()
                .and_then(|last| last["content"].as_array_mut())
        {
            let prompt = content.split_off(at);
            messages.push(json!({"role":"user", "content":prompt}));
        }
        messages
    }
}

fn digest(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

fn tool_name(name: &str) -> String {
    // MCP adds eleven characters. Keep the complete advertised name below 64.
    format!("t_{}", &digest(name)[..48])
}

/// The bridge's `WIRE_NAME`.
fn wire_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 50
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn tool_id(id: &str) -> Result<String> {
    ensure!(!id.is_empty(), "{PROVIDER}: empty historical tool call id");
    Ok(if valid_id(id) {
        id.into()
    } else {
        format!("h_{}", &digest(id)[..62])
    })
}

fn arguments(args: &str) -> Result<Value> {
    let value: Value = if args.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(args).context("invalid tool arguments JSON")?
    };
    ensure!(value.is_object(), "tool arguments must be a JSON object");
    Ok(value)
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum NativeReasoning {
    Thinking { thinking: String, signature: String },
    RedactedThinking { data: String },
}

fn reasoning(item: &Item, model: &str, text: &str) -> Option<Value> {
    if let Some(raw) = item.own_opaque(PROVIDER, model)
        && let Ok(native) = serde_json::from_value::<NativeReasoning>(raw.clone())
    {
        let valid = match native {
            NativeReasoning::Thinking {
                thinking,
                signature,
            } => {
                // Parse the entire native shape, but never trim its replay bytes.
                let _ = thinking;
                !signature.is_empty()
            }
            NativeReasoning::RedactedThinking { data } => !data.is_empty(),
        };
        if valid {
            return Some(raw.clone());
        }
    }
    let text = text.trim();
    (!text.is_empty()).then(|| json!({"type":"text", "text":text}))
}

fn append(messages: &mut Vec<Value>, role: &str, block: Value) {
    if let Some(last) = messages.last_mut()
        && last["role"] == role
    {
        last["content"].as_array_mut().unwrap().push(block);
    } else {
        messages.push(json!({"role":role, "content":[block]}));
    }
}

/// Encode the entire authoritative conversation, including image payloads which
/// `Item` deliberately omits from its journal serialization.
pub(crate) fn encode(req: &Request<'_>, resolved_model: &str) -> Result<Encoded> {
    ensure!(
        req.output.json_schema.is_none(),
        "{PROVIDER}: JSON Schema output is unsupported"
    );
    ensure!(!resolved_model.is_empty(), "{PROVIDER}: model is empty");
    let mut image_count = 0u64;
    for item in req.items {
        if let Item::ToolResult { images, .. } = item {
            image_count = image_count.saturating_add(images.len() as u64);
            ensure!(
                image_count <= MAX_IMAGES,
                "{PROVIDER}: request exceeds the conservative {MAX_IMAGES}-image provider budget"
            );
        }
    }
    let mut names = HashMap::new();
    let mut specs = Vec::new();
    let mut all_names = HashMap::new();
    let mut register_name = |name: &str| -> Result<String> {
        ensure!(!name.is_empty(), "{PROVIDER}: empty tool name");
        let native = tool_name(name);
        if let Some(previous) = all_names.insert(native.clone(), name.to_owned()) {
            ensure!(previous == name, "{PROVIDER}: tool-name digest collision");
        }
        Ok(native)
    };
    for spec in req.tools {
        let native = register_name(&spec.name)?;
        ensure!(
            !names.contains_key(&native),
            "{PROVIDER}: duplicate tool definition {}",
            spec.name
        );
        names.insert(native.clone(), spec.name.clone());
        specs.push(json!({
            "name": native, "description":spec.description, "parameters":spec.parameters
        }));
    }
    if req.output.tool_choice == ToolChoice::None {
        specs.clear();
        names.clear();
    }
    let mut config = json!({
        "model": resolved_model,
        "system": req.system,
        "tools": specs,
        "tool_choice": if req.output.tool_choice == ToolChoice::None { "none" } else { "auto" },
    });
    if let Some(effort) = req.effort {
        config["effort"] = json!(effort);
    }
    let mut messages = Vec::new();
    let mut pending = HashSet::new();
    let mut ids = HashMap::new();
    let mut receiving_results = false;
    let mut error_images = Vec::new();
    let mut prompt_at = None;
    for item in req.items {
        let after_results = receiving_results;
        if !matches!(
            item,
            Item::Message {
                role: Role::User,
                ..
            }
        ) {
            prompt_at = None;
        }
        match item {
            Item::Message {
                role: Role::User,
                text,
                ..
            } => {
                ensure!(
                    pending.is_empty(),
                    "{PROVIDER}: user message interrupts incomplete tool exchange"
                );
                receiving_results = false;
                if after_results {
                    prompt_at = messages
                        .last()
                        .and_then(|last: &Value| last["content"].as_array())
                        .map(Vec::len);
                }
                append(&mut messages, "user", json!({"type":"text", "text":text}));
            }
            Item::Message {
                role: Role::Assistant,
                text,
                ..
            } => {
                ensure!(
                    !receiving_results || pending.is_empty(),
                    "{PROVIDER}: assistant interrupts incomplete tool results"
                );
                receiving_results = false;
                append(
                    &mut messages,
                    "assistant",
                    json!({"type":"text", "text":text}),
                );
            }
            Item::Reasoning { text, .. } => {
                ensure!(
                    !receiving_results || pending.is_empty(),
                    "{PROVIDER}: reasoning interrupts incomplete tool results"
                );
                receiving_results = false;
                if let Some(block) = reasoning(item, resolved_model, text) {
                    append(&mut messages, "assistant", block);
                }
            }
            Item::ToolCall { id, name, args, .. } => {
                ensure!(
                    !receiving_results || pending.is_empty(),
                    "{PROVIDER}: tool call interrupts incomplete tool results"
                );
                receiving_results = false;
                let native_id = tool_id(id)?;
                ensure!(
                    ids.insert(native_id.clone(), id.clone()).is_none(),
                    "{PROVIDER}: duplicate or colliding tool call id {id}"
                );
                pending.insert(native_id.clone());
                let native_name = register_name(name)?;
                let input = match arguments(args) {
                    Ok(input) => input,
                    Err(_) => {
                        // Core retains the original argument string and actual
                        // tool failure. Native history requires an object: make
                        // that projection explicit instead of silently losing
                        // the malformed input or inventing a thinking signature.
                        append(
                            &mut messages,
                            "assistant",
                            json!({
                                "type":"text",
                                "text":format!("[SDK history projection for tool call {native_id}: the original arguments cannot be represented as a native JSON object, so the replayed input is {{}}. Original argument string follows verbatim.]\n{args}")
                            }),
                        );
                        json!({})
                    }
                };
                append(
                    &mut messages,
                    "assistant",
                    json!({
                        "type":"tool_use", "id":native_id,
                        "name":native_name, "input":input
                    }),
                );
            }
            Item::ToolResult {
                id,
                output,
                is_error,
                images,
                ..
            } => {
                let native_id = tool_id(id)?;
                ensure!(
                    ids.get(&native_id).is_some_and(|original| original == id),
                    "{PROVIDER}: mismatched tool result id {id}"
                );
                ensure!(
                    pending.remove(&native_id),
                    "{PROVIDER}: orphan or duplicate tool result {id}"
                );
                receiving_results = true;
                let mut content = Vec::new();
                if !output.trim().is_empty() {
                    content.push(json!({"type":"text", "text":output}));
                } else if images.is_empty() || *is_error {
                    // Both the reconstructed transcript and the live MCP result
                    // need a nonempty text block. Core keeps the original empty
                    // output; this is only its stable SDK-facing projection.
                    content.push(json!({"type":"text", "text":"(empty tool result)"}));
                }
                if *is_error && !images.is_empty() {
                    error_images.push(json!({"type":"text", "text":format!("Images returned by tool call {native_id} (error result):")}));
                }
                for image in images {
                    let block = json!({"type":"image", "source":{
                        "type":"base64", "media_type":image.media_type, "data":image.data
                    }});
                    if *is_error {
                        // The SDK drops images inside is_error results. Deliver
                        // them as user image blocks after the whole result batch,
                        // keeping parallel tool results adjacent and first.
                        error_images.push(block);
                    } else {
                        content.push(block);
                    }
                }
                append(
                    &mut messages,
                    "user",
                    json!({
                        "type":"tool_result", "tool_use_id":native_id,
                        "content":content, "is_error":is_error
                    }),
                );
                if pending.is_empty() {
                    for block in error_images.drain(..) {
                        append(&mut messages, "user", block);
                    }
                }
            }
        }
    }
    ensure!(
        pending.is_empty(),
        "{PROVIDER}: history ends with unanswered tool calls"
    );
    if req.output.tool_choice != ToolChoice::None {
        // A model may still call a tool only its history names. Return it under
        // that bruh name, for core to reject as data.
        for (native, name) in all_names {
            names.entry(native).or_insert(name);
        }
    }
    Ok(Encoded {
        config,
        messages,
        names,
        prompt_at,
    })
}

#[derive(Default, Clone, Copy)]
struct Counts {
    input: u64,
    cached: u64,
    written: u64,
    output: u64,
    thinking: u64,
}

impl Counts {
    fn update(&mut self, raw: &Value, initial: bool) -> Result<()> {
        ensure!(raw.is_object(), "usage must be an object");
        let mut next = *self;
        for (key, target) in [
            ("input_tokens", &mut next.input),
            ("cache_read_input_tokens", &mut next.cached),
            ("cache_creation_input_tokens", &mut next.written),
            ("output_tokens", &mut next.output),
        ] {
            if let Some(value) = raw.get(key).filter(|v| !v.is_null()) {
                *target = value
                    .as_u64()
                    .with_context(|| format!("invalid usage.{key}"))?;
            } else if initial && matches!(key, "input_tokens" | "output_tokens") {
                bail!("missing usage.{key}");
            }
        }
        if let Some(details) = raw.get("output_tokens_details").filter(|v| !v.is_null()) {
            ensure!(
                details.is_object(),
                "output_tokens_details must be an object"
            );
            if let Some(value) = details.get("thinking_tokens").filter(|v| !v.is_null()) {
                next.thinking = value.as_u64().context("invalid thinking_tokens")?;
            }
        }
        next.input
            .checked_add(next.cached)
            .and_then(|n| n.checked_add(next.written))
            .context("input token count overflow")?;
        ensure!(
            next.thinking <= next.output,
            "thinking token count exceeds output tokens"
        );
        *self = next;
        Ok(())
    }

    fn usage(self) -> Usage {
        Usage {
            input: self.input + self.cached + self.written,
            cached_input: self.cached,
            cache_write: self.written,
            output: self.output,
            reasoning: self.thinking,
        }
    }
}

enum Block {
    Text(String),
    Thinking {
        text: String,
        signature: String,
    },
    Redacted(String),
    Tool {
        id: String,
        name: String,
        initial: Value,
        partial: Option<String>,
    },
}

/// Exactly one model response, not the SDK's longer-lived agent query.
/// `finish` must only be called after the bridge reports its successful boundary.
pub(crate) struct Accumulator {
    model: String,
    names: HashMap<String, String>,
    message_id: Option<String>,
    block: Option<Block>,
    next_index: u64,
    items: Vec<Item>,
    call_ids: HashSet<String>,
    counts: Counts,
    measured: bool,
    stop_reason: Option<String>,
    refusal_category: Option<String>,
    refusal_explanation: Option<String>,
    complete: bool,
    failed: Option<String>,
    started: Instant,
    ttft: Option<Duration>,
    thinking_stopped: usize,
    wrapper_signatures: Vec<(String, String)>,
    unsigned: Vec<(usize, usize)>,
    trail: VecDeque<(String, usize)>,
}

const TRAIL: usize = 40;

impl Accumulator {
    pub(crate) fn new(model: &str, names: &HashMap<String, String>) -> Self {
        Self {
            model: model.into(),
            names: names.clone(),
            message_id: None,
            block: None,
            next_index: 0,
            items: Vec::new(),
            call_ids: HashSet::new(),
            counts: Counts::default(),
            measured: false,
            stop_reason: None,
            refusal_category: None,
            refusal_explanation: None,
            complete: false,
            failed: None,
            started: Instant::now(),
            ttft: None,
            thinking_stopped: 0,
            wrapper_signatures: Vec::new(),
            unsigned: Vec::new(),
            trail: VecDeque::new(),
        }
    }

    fn record(&mut self, event: &Value) {
        let text = |key: &str| event.get(key).and_then(Value::as_str);
        let len = |value: Option<&Value>, key: &str| {
            value
                .and_then(|v| v.get(key))
                .and_then(Value::as_str)
                .map_or(0, str::len)
        };
        let at = event.get("index").and_then(Value::as_u64);
        let kind = text("type").unwrap_or("?");
        let line = match kind {
            "content_block_start" => {
                let block = event.get("content_block");
                format!(
                    "start#{} {} text_len={} sig_len={}",
                    at.unwrap_or(u64::MAX),
                    block
                        .and_then(|b| b.get("type"))
                        .and_then(Value::as_str)
                        .unwrap_or("?"),
                    len(block, "thinking") + len(block, "text"),
                    len(block, "signature"),
                )
            }
            "content_block_delta" => {
                let delta = event.get("delta");
                let kind = delta
                    .and_then(|d| d.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                if kind == "signature_delta" {
                    format!(
                        "delta#{} signature_delta sig_len={}",
                        at.unwrap_or(u64::MAX),
                        len(delta, "signature")
                    )
                } else {
                    format!("delta#{} {kind}", at.unwrap_or(u64::MAX))
                }
            }
            "content_block_stop" => format!("stop#{}", at.unwrap_or(u64::MAX)),
            "assistant_thinking" => {
                format!("wrapper thinking sig_len={}", len(Some(event), "signature"))
            }
            other => other.to_owned(),
        };
        match self.trail.back_mut() {
            Some((last, count)) if *last == line => *count += 1,
            _ => {
                if self.trail.len() == TRAIL {
                    self.trail.pop_front();
                }
                self.trail.push_back((line, 1));
            }
        }
    }

    fn thinking_opaque(&self, text: &str, signature: &str) -> Opaque {
        Opaque::new(
            PROVIDER,
            &self.model,
            json!({"type":"thinking", "thinking":text, "signature":signature}),
        )
    }

    fn warn_unsigned(&self, ordinal: usize, events: &EventTx) {
        let trail = self
            .trail
            .iter()
            .map(|(line, count)| {
                if *count > 1 {
                    format!("{line} x{count}")
                } else {
                    line.clone()
                }
            })
            .collect::<Vec<_>>()
            .join("; ");
        let message = format!(
            "Thinking block {ordinal} of message {} (model {}) closed without a \
             signature; keeping its text as reasoning that is never replayed as thinking. Last stream \
             events: {trail}",
            self.message_id.as_deref().unwrap_or("unknown"),
            self.model,
        );
        let _ = events.send(Event::Notice {
            source: PROVIDER.into(),
            message,
        });
    }

    /// Include queueing, catalog lookup and bridge setup in time to first token.
    /// The lifecycle owner supplies the original request start before pushing
    /// any model events, including when it continues an existing SDK query.
    pub(crate) fn since(mut self, started: Instant) -> Self {
        self.started = started;
        self
    }

    /// No model output has been observed for this response.
    pub(crate) fn is_pristine(&self) -> bool {
        self.message_id.is_none() && self.failed.is_none() && self.items.is_empty()
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.complete && self.failed.is_none()
    }

    pub(crate) fn has_tool_calls(&self) -> bool {
        !self.call_ids.is_empty()
    }

    fn refused(&self) -> bool {
        self.stop_reason.as_deref() == Some("refusal")
    }

    /// The bridge boundary this response must end at. A refusal is final even
    /// when it cut a call short: nothing in it may run.
    pub(crate) fn boundary(&self) -> &'static str {
        if self.has_tool_calls() && !self.refused() {
            "tools"
        } else {
            "final"
        }
    }

    fn refusal(&self) -> String {
        let category = self
            .refusal_category
            .as_deref()
            .map(|category| format!(", category={category}"))
            .unwrap_or_default();
        let explanation = self
            .refusal_explanation
            .as_deref()
            .map(|text| {
                format!(
                    ": {}",
                    text.split_whitespace().collect::<Vec<_>>().join(" ")
                )
            })
            .unwrap_or_default();
        format!(
            "the API's safety classifier refused the response (stop_reason=refusal{category}); \
             its unfinished tool calls did not run{explanation}"
        )
    }

    fn token(&mut self) {
        self.ttft.get_or_insert_with(|| self.started.elapsed());
    }

    pub(crate) fn failure(&self, reason: impl std::fmt::Display) -> anyhow::Error {
        self.failure_as(reason, false)
    }

    /// `silent`: the model stopped normally and said nothing.
    fn failure_as(&self, reason: impl std::fmt::Display, silent: bool) -> anyhow::Error {
        let reason = reason.to_string();
        let reason = reason
            .strip_prefix(PROVIDER)
            .and_then(|rest| rest.strip_prefix(": "))
            .unwrap_or(&reason);
        let message = format!(
            "{PROVIDER}: {reason} (model={}, message={})",
            self.model,
            self.message_id.as_deref().unwrap_or("unknown")
        );
        let usage = self.counts.usage();
        match (self.measured, silent) {
            (true, true) => ResponseFailure::silent(message, usage, self.ttft).into(),
            (true, false) => ResponseFailure::new(message, usage, self.ttft).into(),
            (false, _) => anyhow::anyhow!(message),
        }
    }

    pub(crate) fn push(&mut self, event: &Value, events: &EventTx) -> Result<()> {
        if let Some(reason) = &self.failed {
            return Err(self.failure(reason));
        }
        match self.push_inner(event, events) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.failed = Some(format!("{error:#}"));
                Err(self.failure(error))
            }
        }
    }

    fn push_inner(&mut self, event: &Value, events: &EventTx) -> Result<()> {
        let kind = string(event, "type")?;
        if kind == "ping" {
            return Ok(());
        }
        ensure!(!self.complete, "event after completed model response");
        self.record(event);
        if kind == "error" {
            let error = event.get("error").context("missing error payload")?;
            bail!("SDK model stream error: {error}");
        }
        if kind == "message_start" {
            ensure!(
                self.message_id.is_none(),
                "repeated model attempt in one response"
            );
            let message = event
                .get("message")
                .context("missing message_start.message")?;
            let usage = message
                .get("usage")
                .context("missing message_start usage")?;
            self.counts.update(usage, true)?;
            self.measured = true;
            self.message_id = Some(nonempty(message, "id")?.to_owned());
            self.model = nonempty(message, "model")?.to_owned();
            ensure!(
                string(message, "role")? == "assistant",
                "message role is not assistant"
            );
            ensure!(
                string(message, "type")? == "message",
                "invalid message type"
            );
            ensure!(
                message
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty),
                "message_start content must be empty"
            );
            return Ok(());
        }
        ensure!(self.message_id.is_some(), "{kind} before message_start");
        match kind {
            "content_block_start" => {
                ensure!(self.stop_reason.is_none(), "content after stop reason");
                ensure!(self.block.is_none(), "overlapping content blocks");
                self.check_index(event)?;
                let raw = event
                    .get("content_block")
                    .context("missing content_block")?;
                let block = match string(raw, "type")? {
                    "text" => {
                        let text = string(raw, "text")?.to_owned();
                        if !text.is_empty() {
                            self.token();
                            let _ = events.send(Event::TextDelta(text.clone()));
                        }
                        Block::Text(text)
                    }
                    "thinking" => {
                        let text = string(raw, "thinking")?.to_owned();
                        let signature = optional_string(raw, "signature")?
                            .unwrap_or_default()
                            .to_owned();
                        if !text.is_empty() {
                            self.token();
                            let _ = events.send(Event::ReasoningDelta(text.clone()));
                        }
                        Block::Thinking { text, signature }
                    }
                    "redacted_thinking" => {
                        let data = nonempty(raw, "data")?.to_owned();
                        self.token();
                        Block::Redacted(data)
                    }
                    "tool_use" => {
                        let id = nonempty(raw, "id")?.to_owned();
                        ensure!(valid_id(&id), "invalid tool call id {id}");
                        ensure!(
                            self.call_ids.insert(id.clone()),
                            "duplicate tool call id {id}"
                        );
                        let native = nonempty(raw, "name")?;
                        let native = native.strip_prefix(MCP_PREFIX).unwrap_or(native);
                        // Neither advertised nor named by history: a native CLI
                        // tool (Write, Edit) or an invented one. Core rejects it
                        // as data; with tools withheld, any call is a failure.
                        let name = match self.names.get(native) {
                            Some(name) => name.clone(),
                            None if !self.names.is_empty() && wire_name(native) => {
                                native.to_owned()
                            }
                            None => bail!("unadvertised tool {native}"),
                        };
                        let initial = raw.get("input").context("missing tool input")?.clone();
                        self.token();
                        Block::Tool {
                            id,
                            name,
                            initial,
                            partial: None,
                        }
                    }
                    unknown => bail!("unsupported content block {unknown}"),
                };
                self.block = Some(block);
            }
            "content_block_delta" => {
                self.check_index(event)?;
                let delta = event.get("delta").context("missing content delta")?;
                let kind = string(delta, "type")?;
                let block = self
                    .block
                    .as_mut()
                    .context("delta without open content block")?;
                let output = match (block, kind) {
                    (Block::Text(text), "text_delta") => {
                        let next = string(delta, "text")?;
                        text.push_str(next);
                        Some(Event::TextDelta(next.into()))
                    }
                    (Block::Thinking { text, .. }, "thinking_delta") => {
                        let next = string(delta, "thinking")?;
                        text.push_str(next);
                        Some(Event::ReasoningDelta(next.into()))
                    }
                    (Block::Thinking { signature, .. }, "signature_delta") => {
                        signature.push_str(string(delta, "signature")?);
                        None
                    }
                    (Block::Tool { partial, .. }, "input_json_delta") => {
                        partial
                            .get_or_insert_with(String::new)
                            .push_str(string(delta, "partial_json")?);
                        None
                    }
                    _ => bail!("{kind} does not match open content block"),
                };
                if let Some(output) = output {
                    if matches!(&output, Event::TextDelta(s) | Event::ReasoningDelta(s) if !s.is_empty())
                    {
                        self.token();
                    }
                    let _ = events.send(output);
                }
            }
            "content_block_stop" => {
                self.check_index(event)?;
                let block = self
                    .block
                    .take()
                    .context("stop without open content block")?;
                let item = match block {
                    Block::Text(text) => Item::assistant(text),
                    Block::Thinking { text, signature } => {
                        let ordinal = self.thinking_stopped;
                        self.thinking_stopped += 1;
                        let signature = if signature.is_empty() {
                            match self.wrapper_signatures.get(ordinal) {
                                Some((thought, signature)) if *thought == text => signature.clone(),
                                _ => String::new(),
                            }
                        } else {
                            signature
                        };
                        if signature.is_empty() {
                            // Nothing unsigned may ever be replayed as thinking, but one
                            // such block is not worth the whole response.
                            self.warn_unsigned(ordinal, events);
                            self.unsigned.push((ordinal, self.items.len()));
                            Item::Reasoning { text, opaque: None }
                        } else {
                            Item::Reasoning {
                                opaque: Some(self.thinking_opaque(&text, &signature)),
                                text,
                            }
                        }
                    }
                    Block::Redacted(data) => Item::Reasoning {
                        text: String::new(),
                        opaque: Some(Opaque::new(
                            PROVIDER,
                            &self.model,
                            json!({"type":"redacted_thinking", "data":data}),
                        )),
                    },
                    Block::Tool {
                        id,
                        name,
                        initial,
                        partial,
                    } => {
                        // Argument syntax is core's tool-validation boundary,
                        // not a decoding failure. Even an empty delta overrides
                        // the initial input; with no deltas preserve that input.
                        let args = partial.unwrap_or_else(|| initial.to_string());
                        Item::ToolCall {
                            id,
                            name,
                            args,
                            opaque: None,
                        }
                    }
                };
                self.items.push(item);
                self.next_index += 1;
            }
            "assistant_thinking" => {
                // The CLI's own copy of a completed thinking block, forwarded by the
                // bridge. Its signature fills one the stream left empty, whether the
                // block is still open or already closed. A signature covers its exact
                // text, so it only ever applies to the block with that text.
                let thought = string(event, "thinking")?.to_owned();
                let signature = string(event, "signature")?.to_owned();
                let ordinal = self.wrapper_signatures.len();
                self.wrapper_signatures
                    .push((thought.clone(), signature.clone()));
                if !signature.is_empty()
                    && let Some(at) = self.unsigned.iter().position(|(o, _)| *o == ordinal)
                    && let item = self.unsigned[at].1
                    && matches!(&self.items[item], Item::Reasoning { text, .. } if *text == thought)
                {
                    self.unsigned.remove(at);
                    let signed = self.thinking_opaque(&thought, &signature);
                    if let Item::Reasoning { opaque, .. } = &mut self.items[item] {
                        *opaque = Some(signed);
                    }
                }
            }
            "message_delta" => {
                ensure!(
                    self.block.is_none(),
                    "message_delta before content block stop"
                );
                let delta = event.get("delta").context("missing message delta")?;
                let reason = nonempty(delta, "stop_reason")?;
                ensure!(self.stop_reason.is_none(), "duplicate stop reason");
                self.stop_reason = Some(reason.into());
                if reason == "refusal"
                    && let Some(details) = delta.get("stop_details")
                {
                    self.refusal_category = details
                        .get("category")
                        .and_then(Value::as_str)
                        .filter(|category| {
                            (1..=32).contains(&category.len())
                                && category
                                    .bytes()
                                    .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
                        })
                        .map(String::from);
                    self.refusal_explanation = details
                        .get("explanation")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(|text| text.chars().take(1000).collect());
                }
                let usage = event.get("usage").context("missing message_delta usage")?;
                ensure!(
                    !usage["output_tokens"].is_null(),
                    "missing final output token count"
                );
                self.counts.update(usage, false)?;
            }
            "message_stop" => {
                ensure!(
                    self.block.is_none(),
                    "message stopped with open content block"
                );
                ensure!(
                    self.stop_reason.is_some(),
                    "message stopped without stop reason"
                );
                self.complete = true;
            }
            unknown => bail!("unsupported model stream event {unknown}"),
        }
        Ok(())
    }

    fn check_index(&self, event: &Value) -> Result<()> {
        let index = event
            .get("index")
            .and_then(Value::as_u64)
            .context("invalid content block index")?;
        ensure!(
            index == self.next_index,
            "unexpected content index {index}, expected {}",
            self.next_index
        );
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<Response> {
        let reason = if let Some(reason) = &self.failed {
            Some(reason.clone())
        } else if !self.complete {
            Some("model response ended before message_stop".into())
        } else {
            match self.stop_reason.as_deref() {
                Some("tool_use") if !self.has_tool_calls() => {
                    Some("tool_use stop without a tool call".into())
                }
                Some("end_turn" | "stop_sequence") if self.has_tool_calls() => {
                    Some("tool calls without tool_use stop".into())
                }
                Some("refusal") if self.has_tool_calls() => Some(self.refusal()),
                Some("tool_use" | "end_turn" | "stop_sequence" | "refusal") => None,
                other => Some(format!(
                    "model response did not complete successfully: {other:?}"
                )),
            }
        };
        if let Some(reason) = reason {
            return Err(self.failure(reason));
        }
        self.items.retain(
            |item| !matches!(item, Item::Reasoning { text, opaque: None } if text.is_empty()),
        );
        let answered = self
            .items
            .iter()
            .any(|item| matches!(item, Item::Message { text, .. } if !text.trim().is_empty()));
        if self.refused()
            && !answered
            && let Some(explanation) = self.refusal_explanation.take()
        {
            self.items.push(Item::assistant(explanation));
        }
        let usable = self.items.iter().any(|item| match item {
            Item::Message { text, .. } => !text.trim().is_empty(),
            Item::ToolCall { .. } => true,
            _ => false,
        });
        if !usable {
            // A plain end_turn is the model choosing to say nothing.
            return Err(self.failure_as(
                "completed response has no assistant answer or tool call",
                self.stop_reason.as_deref() == Some("end_turn"),
            ));
        }
        Ok(Response {
            items: self.items,
            usage: self.counts.usage(),
            ttft: self.ttft,
        })
    }
}

fn string<'a>(object: &'a Value, key: &str) -> Result<&'a str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("missing or invalid {key}"))
}

fn nonempty<'a>(object: &'a Value, key: &str) -> Result<&'a str> {
    let value = string(object, key)?;
    ensure!(!value.is_empty(), "empty {key}");
    Ok(value)
}

fn optional_string<'a>(object: &'a Value, key: &str) -> Result<Option<&'a str>> {
    object
        .get(key)
        .map(|value| value.as_str().with_context(|| format!("invalid {key}")))
        .transpose()
}

#[cfg(test)]
#[path = "wire/tests.rs"]
mod tests;
