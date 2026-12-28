//! Translation between bruh's neutral items and Anthropic Messages.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use bruh_core::event::{Event, EventTx};
use bruh_core::item::{Item, Opaque, Role, Usage};
use bruh_core::provider::{Request, Response, ResponseFailure};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const DIAGNOSTIC_KINDS: usize = 32;
const DIAGNOSTIC_KIND_CHARS: usize = 80;
const DIAGNOSTIC_VALUE_CHARS: usize = 240;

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

fn bounded_text(value: &str) -> String {
    let mut bounded: String = value.chars().take(DIAGNOSTIC_VALUE_CHARS).collect();
    if value.chars().count() > DIAGNOSTIC_VALUE_CHARS {
        bounded.push('…');
    }
    bounded
}

fn bounded_diagnostic(value: &Value) -> Option<String> {
    if value.is_null() {
        return None;
    }
    Some(bounded_text(
        value
            .as_str()
            .map_or_else(|| value.to_string(), String::from)
            .as_str(),
    ))
}

/// The reply for a refusal that carries no text of the model's own.
fn refusal_message(category: Option<&str>, explanation: Option<&str>) -> String {
    let mut message = String::from("The model refused this request");
    if let Some(category) = category.filter(|c| !c.trim().is_empty()) {
        message.push_str(&format!(" (category: {category})"));
    }
    match explanation.map(str::trim).filter(|e| !e.is_empty()) {
        Some(explanation) => message.push_str(&format!(": {explanation}")),
        None => message.push('.'),
    }
    message
}

/// What to put in the request's `thinking` field.
///
/// Two modes, not a mode and an override: a budget is ignored entirely under
/// `Adaptive`, and an enum says so where a `(effort, adaptive)` pair would
/// leave one of them silently dead.
#[derive(Debug, Clone, Copy)]
pub enum Thinking<'a> {
    /// The model decides per request how much to think.
    ///
    /// A budget is a ceiling, but the model calibrates to it rather than
    /// treating it as a limit it may ignore — so one high enough for the
    /// hardest request spends thinking on every trivial one too. Adaptive is
    /// the only way to ask for depth that varies with the work.
    Adaptive,
    /// A ceiling, named. The mapping to tokens is below.
    Effort(&'a str),
    /// No `thinking` field: for a model that takes neither shape.
    Off,
}

pub fn request_body(req: &Request<'_>, thinking: Thinking<'_>, max_tokens: u64) -> Value {
    let tools: Vec<Value> = req
        .tools
        .iter()
        .map(|tool| {
            json!({
                "name": to_wire_tool_name(&tool.name),
                "description": tool.description,
                "input_schema": tool.parameters,
            })
        })
        .collect();
    let mut body = json!({
        "model": req.model,
        "max_tokens": max_tokens,
        "stream": true,
        "messages": messages(req.items, req.model),
        "tools": tools,
    });
    // The system prompt is the first cache breakpoint: it and the tool
    // definitions are the stable prefix of every request in a session.
    if !req.system.is_empty() {
        body["system"] = json!([
            { "type": "text", "text": req.system, "cache_control": { "type": "ephemeral" } }
        ]);
    }
    if req.output.tool_choice == bruh_core::provider::ToolChoice::None && !req.tools.is_empty() {
        body["tool_choice"] = json!({"type": "none"});
    }
    // Anthropic's format carries no name: the schema is the whole contract.
    if let Some(format) = &req.output.json_schema {
        body["output_config"] = json!({
            "format": { "type": "json_schema", "schema": format.schema },
        });
    }
    // `display` is asked for explicitly: Opus 4.7 and later and Claude 5
    // default to `omitted`, whose thinking blocks carry only the signature, so
    // the reasoning would never reach a frontend. The signature is the same
    // either way, so replay is unaffected.
    match thinking {
        Thinking::Adaptive => {
            body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
        }
        Thinking::Effort(effort) if max_tokens > 1024 => {
            // Every level is listed, so the catch-all is unreachable for a
            // validated effort. It stays as a floor rather than a panic: this
            // is a wire encoder, and a caller that skipped validation should
            // get a working request rather than a dead process.
            let budget = match effort {
                "minimal" => 1024,
                "low" => 4096,
                "medium" => 10240,
                "high" => 20480,
                "xhigh" => 32000,
                _ => 10240,
            };
            body["thinking"] = json!({
                "type": "enabled",
                "budget_tokens": budget.min(max_tokens - 1),
                "display": "summarized",
            });
        }
        // Enabled thinking needs at least 1024 tokens, strictly below the ceiling.
        Thinking::Effort(_) | Thinking::Off => {}
    }
    body
}

/// Give every cache breakpoint in `body` this lifetime.
pub fn set_cache_ttl(body: &mut Value, ttl: &str) {
    let messages = body["messages"].as_array_mut().into_iter().flatten();
    let content = messages.flat_map(|m| m["content"].as_array_mut().into_iter().flatten());
    for block in content {
        if let Some(mark) = block.get_mut("cache_control") {
            mark["ttl"] = json!(ttl);
        }
    }
    for block in body["system"].as_array_mut().into_iter().flatten() {
        if let Some(mark) = block.get_mut("cache_control") {
            mark["ttl"] = json!(ttl);
        }
    }
}

/// Build a request with Anthropic's native effort control. Effort is independent
/// of thinking mode on models that advertise it; in particular, adaptive
/// thinking stays adaptive rather than being replaced by an invented token
/// budget.
pub fn request_body_with_effort(
    req: &Request<'_>,
    thinking: Thinking<'_>,
    max_tokens: u64,
    effort: Option<&str>,
) -> Value {
    let mut body = request_body(req, thinking, max_tokens);
    if let Some(effort) = effort {
        // Beside any response format already in `output_config`, not over it.
        body["output_config"]["effort"] = json!(effort);
    }
    body
}

/// This crate's name, as it appears in an `Opaque` tag.
pub const PROVIDER: &str = "anthropic";

/// This item's thinking block, if this model minted it and it still parses as
/// one.
///
/// Provenance first, then shape. `redacted_thinking` counts: filtering on
/// `type == "thinking"` alone silently drops it and breaks the protocol, which
/// Anthropic calls out by name.
fn own<'a>(item: &'a Item, model: &str) -> Option<&'a Value> {
    // Validate the native shape, but return the original: deserializing and
    // serializing it back would discard fields the signature may depend on.
    #[derive(serde::Deserialize)]
    #[serde(tag = "type")]
    enum ThinkingBlock {
        #[serde(rename = "thinking")]
        Thinking {
            #[serde(rename = "thinking")]
            _thinking: String,
            #[serde(rename = "signature")]
            _signature: String,
        },
        #[serde(rename = "redacted_thinking")]
        Redacted {
            #[serde(rename = "data")]
            _data: String,
        },
    }

    item.own_opaque(PROVIDER, model).filter(|v| {
        serde_json::from_value::<ThinkingBlock>((*v).clone()).is_ok()
            && (v["type"] != "thinking" || v["signature"].as_str().is_some_and(|s| !s.is_empty()))
    })
}

/// Anthropic's limits on a whole request: how many images, and how big. They
/// bound the conversation, so compaction keeps history under them; this crate
/// never drops an image to meet them. Checked live: 101 images on a 200k model
/// and 601 on a 1M one are "Too much media", 101 on a 1M one are not; a body
/// of 32.25 MiB is a 413 and one of 31.75 MiB is not. The 413 comes from the
/// edge before the body is read, so invalid base64 is enough to measure it and
/// nothing is processed or billed. Images are cheap in tokens and heavy in
/// bytes, so the byte limit is what an image-heavy session reaches first: 83
/// contact sheets at 467k of a 1M window made every request a 413.
///
/// Per image: [`IMAGE_EDGE`] on a side, the most any current model keeps —
/// beyond it the service scales the image down itself, so more is upload for
/// nothing. 500 KB, because every image is resent every step under the 32 MiB
/// cap: the 83 contact sheets above, at up to 1.4 MB each, were 42.4 MB; fitted
/// to 2000 pixels and 500 KB they were 29.1 MB, and about 48 such images fill
/// the 80% at which compaction runs.
pub fn request_limits(window: Option<u64>) -> bruh_core::provider::RequestLimits {
    bruh_core::provider::RequestLimits {
        images: Some(if window.is_some_and(|w| w > 200_000) {
            600
        } else {
            100
        }),
        bytes: Some(32 * 1024 * 1024),
        image_edge: Some(IMAGE_EDGE),
        image_bytes: Some(IMAGE_BYTES),
    }
}

/// The longest side any current model keeps, measured by what an image costs:
/// 3200x1080 costs the same 2,943 tokens on Opus 5.5 as 2576x869 would, and
/// 8000x500 the 551 that 2576x161 would. Opus 4.7 and newer keep 2576; 4.6 and
/// older scale to 1568 (3200x1080 costs Haiku 4.5 1,063 tokens, 1568x529's
/// worth), which they do themselves. The catalog says nothing about it, so one
/// value serves every model.
const IMAGE_EDGE: u32 = 2576;

/// The most bytes worth sending one image as; see [`request_limits`].
const IMAGE_BYTES: u64 = 500 * 1024;

/// Anthropic's limit on one image: measured live, 8001 pixels on a side is "At
/// least one of the image dimensions exceed max allowed size: 8000 pixels".
///
/// There used to be a second, at 2000 pixels once a request carried more than
/// 20 images — a 4000x3000 photo read early made the twenty-first screenshot's
/// request a 400. Measured again on every model in the catalog, a 2600-pixel
/// image among 100 is answered, so that rule is gone, and keeping it would
/// withhold the 2576-pixel copies core now sends.
const EDGE_MAX: u32 = 8000;

/// The images the API would refuse, by (item, image) position, and why.
///
/// A refused request is refused whole, and history is resent every step, so
/// one bad image makes every later request fail the same way. Such an image is
/// sent as a sentence saying why it was left out. The model is told; the
/// session lives.
fn withheld(items: &[Item]) -> std::collections::HashMap<(usize, usize), String> {
    let mut out = std::collections::HashMap::new();
    for (i, item) in items.iter().enumerate() {
        let Item::ToolResult { images, .. } = item else {
            continue;
        };
        for (j, image) in images.iter().enumerate() {
            if let Some((w, h)) = dimensions(image).filter(|(w, h)| (*w).max(*h) > EDGE_MAX) {
                out.insert(
                    (i, j),
                    format!("{w}x{h} pixels is over the {EDGE_MAX}-pixel limit on a side"),
                );
            }
        }
    }
    out
}

/// Width and height from the image's header. `None` when it cannot be read;
/// that image goes out as it is and the API decides.
fn dimensions(image: &bruh_core::item::Image) -> Option<(u32, u32)> {
    use base64::Engine;
    // Base64 characters, a multiple of four. The header is near the front, and
    // this runs for every image on every request.
    const HEAD: usize = 256 * 1024;
    let engine = &base64::engine::general_purpose::STANDARD;
    let size = |bytes: Vec<u8>| {
        image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .ok()?
            .into_dimensions()
            .ok()
    };
    let head = image.data.get(..HEAD).and_then(|h| engine.decode(h).ok());
    // A JPEG's EXIF blocks can push the header past the prefix.
    head.and_then(size)
        .or_else(|| engine.decode(&image.data).ok().and_then(size))
}

fn object_args(args: &str) -> Value {
    match serde_json::from_str::<Value>(args) {
        Ok(value @ Value::Object(_)) => value,
        _ => json!({}),
    }
}

fn messages(items: &[Item], model: &str) -> Vec<Value> {
    let withheld = withheld(items);
    let image_or_note =
        |i: usize, j: usize, img: &bruh_core::item::Image| match withheld.get(&(i, j)) {
            Some(why) => json!({
                "type": "text",
                "text": format!("[image not sent: {why}]"),
            }),
            None => json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": img.media_type,
                    "data": img.data,
                },
            }),
        };
    let push = |out: &mut Vec<Value>, role: &str, block: Value| {
        if out
            .last()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some(role)
        {
            out.last_mut().unwrap()["content"]
                .as_array_mut()
                .unwrap()
                .push(block);
        } else {
            out.push(json!({ "role": role, "content": [block] }));
        }
    };
    let mut out: Vec<Value> = Vec::new();
    let mut error_images: Vec<Value> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let (role, block) = match item {
            Item::Message {
                role: Role::User,
                text,
                ..
            } => ("user", json!({ "type": "text", "text": text })),
            Item::Message {
                role: Role::Assistant,
                text,
                ..
            } => ("assistant", json!({ "type": "text", "text": text })),
            Item::Reasoning { text, .. } => {
                // Ours: replay byte-for-byte. The signature covers the exact
                // bytes, so normalising or trimming anything here is a 400.
                let block = own(item, model)
                    .cloned()
                    // Foreign: demote to bare assistant prose. Never wrapped in
                    // <thinking> tags — the reasoning_extraction classifier
                    // reads that as replayed chain-of-thought and refuses.
                    .unwrap_or_else(|| json!({ "type": "text", "text": text.trim_end() }));
                ("assistant", block)
            }
            Item::ToolCall { id, name, args, .. } => (
                "assistant",
                json!({
                    "type": "tool_use", "id": sanitize_id(id), "name": to_wire_tool_name(name),
                    "input": object_args(args),
                }),
            ),
            Item::ToolResult {
                id,
                output,
                is_error,
                images,
                ..
            } => {
                let tool_use_id = sanitize_id(id);
                // Anthropic rejects `image` blocks inside a `tool_result` when
                // `is_error` is true ("all content must be type `text` if
                // `is_error` is true"), and requires all `tool_result` blocks in
                // a turn to precede any other user content blocks. Keep the
                // failed result text-only with its flag and emit its images as
                // sibling user blocks right after the result batch.
                if *is_error && !images.is_empty() {
                    error_images.push(json!({
                        "type": "text",
                        "text": format!("Images returned by tool call {tool_use_id} (error result):"),
                    }));
                    error_images.extend(
                        images
                            .iter()
                            .enumerate()
                            .map(|(j, img)| image_or_note(i, j, img)),
                    );
                }
                (
                    "user",
                    json!({
                        "type": "tool_result", "tool_use_id": tool_use_id,
                        // A string when there is nothing but words, which is every
                        // result but a screenshot — and keeps the shape the wire
                        // has always had. With an image on a non-error result, the
                        // block list carries it directly inside the result.
                        "content": if images.is_empty() || *is_error {
                            json!(output)
                        } else {
                            let mut blocks = Vec::new();
                            // An empty text block is a 400 here, and a screenshot
                            // with no prose is a legitimate result.
                            if !output.trim().is_empty() {
                                blocks.push(json!({ "type": "text", "text": output }));
                            }
                            blocks.extend(
                                images
                                    .iter()
                                    .enumerate()
                                    .map(|(j, img)| image_or_note(i, j, img)),
                            );
                            json!(blocks)
                        },
                        "is_error": is_error,
                    }),
                )
            }
        };
        if block.get("type").and_then(Value::as_str) == Some("text")
            && block
                .get("text")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
        {
            continue;
        }
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            for err_block in error_images.drain(..) {
                push(&mut out, "user", err_block);
            }
        }
        push(&mut out, role, block);
    }
    for err_block in error_images.drain(..) {
        push(&mut out, "user", err_block);
    }
    if let Some(block) = out
        .last_mut()
        .and_then(|m| m["content"].as_array_mut())
        .and_then(|a| a.last_mut())
    {
        block["cache_control"] = json!({ "type": "ephemeral" });
    }
    out
}

fn valid_tool_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Anthropic accepts `^[a-zA-Z0-9_-]{1,64}$` for a tool-use id.
///
/// Pass through what already fits, hash what does not, exactly as
/// `docs/specs/provider.md` requires. Replacing offending characters instead
/// looks equivalent and is not: it is not injective, so `a!` and `a?` both
/// become `a_` and two live calls in one turn can collide onto one id, which
/// the API rejects; and it does not shorten, so a valid 65-character id from
/// another provider stays 65 characters and is rejected too. Determinism is the
/// only property that matters here — a `tool_call` and its `tool_result` must
/// land on the same id — and a hash has it.
fn sanitize_id(id: &str) -> String {
    if valid_tool_identifier(id) {
        id.to_string()
    } else {
        format!("tool_{}", bruh_core::item::short_hash(id))
    }
}

/// The name a tool is advertised under. Anthropic accepts
/// `[A-Za-z0-9_-]{1,64}`, so a name that already fits goes out unchanged;
/// any other, such as an MCP tool's `server.tool`, becomes a bounded stem and
/// a hash of the original.
pub fn to_wire_tool_name(name: &str) -> String {
    const MAX: usize = 64;
    let safe = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if !name.is_empty() && name.len() <= MAX && name.chars().all(safe) && !name.contains("__") {
        return name.into();
    }
    // Reserve `__` for escaped names: otherwise a neutral name equal to the
    // escaped stem/hash of `server.tool` aliases that tool. Keep a bounded
    // stem and disambiguate the original deterministically.
    let hash = bruh_core::item::short_hash(name);
    let stem: String = name
        .chars()
        .map(|c| if safe(c) { c } else { '_' })
        .take(MAX - hash.len() - 2)
        .collect();
    format!("{stem}__{hash}")
}

#[derive(Debug)]
enum Block {
    Text(String),
    /// Retain native extension fields; only streamed fields are updated.
    Thinking(Value),
    Redacted(Value),
    Unknown,
    Tool {
        id: String,
        name: String,
        input: String,
        args: Option<String>,
    },
}

#[derive(Default)]
pub struct Accumulator {
    pub items: Vec<Item>,
    pub usage: Usage,
    /// First received output delta, relative to `started`. A delivery latency,
    /// not when generation began: hidden reasoning and buffering may precede it.
    pub ttft: Option<Duration>,
    started: Option<Instant>,
    blocks: BTreeMap<u64, Block>,
    /// Closed indices remain reserved; the value says whether they own an Item.
    closed_blocks: BTreeMap<u64, bool>,
    message_started: bool,
    message_delta_seen: bool,
    tool_names: BTreeMap<String, String>,
    tool_ids: BTreeSet<String>,
    base_input: u64,
    /// The model this response came from, replaced by `message_start.model`
    /// before decoding content. Native reasoning belongs to its minting model,
    /// not a requested route or alias.
    model: String,
    response_id: Option<String>,
    completed: bool,
    stop_reason: Option<String>,
    stop_details: Option<String>,
    refusal_explanation: Option<String>,
    refusal_category: Option<String>,
    /// Bounded wire shapes retained only so an unusable response explains
    /// itself without storing the raw stream.
    event_counts: BTreeMap<String, usize>,
    content_block_counts: BTreeMap<String, usize>,
    delta_counts: BTreeMap<String, usize>,
}

impl Accumulator {
    pub fn new(model: impl Into<String>) -> Self {
        Accumulator {
            model: model.into(),
            started: Some(Instant::now()),
            ..Default::default()
        }
    }

    /// Decode calls against the same neutral names this request advertised.
    pub fn with_tool_names<'a>(mut self, names: impl IntoIterator<Item = &'a str>) -> Self {
        self.tool_names = names
            .into_iter()
            .map(|name| (to_wire_tool_name(name), name.to_string()))
            .collect();
        self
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

    /// Note that output has begun. Idempotent: only the first call counts.
    fn first_output(&mut self, delta: &str) {
        if !delta.is_empty()
            && self.ttft.is_none()
            && let Some(started) = self.started
        {
            self.ttft = Some(started.elapsed());
        }
    }

    fn malformed_tool(&self, index: u64, detail: &str) -> anyhow::Error {
        ResponseFailure::new(
            format!(
                "anthropic: response {} has malformed tool_use block at index {index}: {detail}",
                self.response_id.as_deref().unwrap_or("unknown"),
            ),
            self.usage,
            self.ttft,
        )
        .into()
    }

    fn wire_failure(&self, detail: impl std::fmt::Display) -> anyhow::Error {
        ResponseFailure::new(
            format!(
                "anthropic: response {} {detail}",
                self.response_id.as_deref().unwrap_or("unknown"),
            ),
            self.usage,
            self.ttft,
        )
        .into()
    }

    fn string_field<'a>(&self, value: &'a Value, key: &str, frame: &str) -> Result<&'a str> {
        value
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| self.wire_failure(format!("malformed {frame}: expected string {key}")))
    }

    fn index(&self, v: &Value, kind: &str) -> Result<u64> {
        v.get("index").and_then(Value::as_u64).ok_or_else(|| {
            self.wire_failure(format!(
                "malformed {kind}: expected nonnegative integer index"
            ))
        })
    }

    fn validate_usage(&self, usage: Option<&Value>, start: bool) -> Result<()> {
        let u = usage
            .filter(|u| u.is_object())
            .ok_or_else(|| self.wire_failure("malformed message usage: expected object"))?;
        for key in [
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ] {
            let required = key == "output_tokens" || (start && key == "input_tokens");
            if (required || u.get(key).is_some_and(|v| !v.is_null()))
                && u.get(key).and_then(Value::as_u64).is_none()
            {
                return Err(self.wire_failure(format!(
                    "malformed message usage: expected nonnegative integer {key}"
                )));
            }
        }
        if let Some(details) = u.get("output_tokens_details").filter(|v| !v.is_null())
            && details
                .get("thinking_tokens")
                .and_then(Value::as_u64)
                .is_none()
        {
            return Err(self.wire_failure(
                "malformed message usage: expected nonnegative integer thinking_tokens",
            ));
        }
        Ok(())
    }

    pub fn event(&mut self, v: &Value, tx: &EventTx) -> Result<()> {
        let kind = self.string_field(v, "type", "SSE event")?;
        count_diagnostic_kind(&mut self.event_counts, kind);
        if matches!(
            kind,
            "content_block_start"
                | "content_block_delta"
                | "content_block_stop"
                | "message_delta"
                | "message_stop"
        ) {
            if !self.message_started {
                return Err(self.wire_failure(format!("received {kind} before message_start")));
            }
            if self.completed {
                return Err(self.wire_failure(format!("received {kind} after message_stop")));
            }
            if kind.starts_with("content_block_") && self.stop_reason.is_some() {
                return Err(
                    self.wire_failure(format!("received {kind} after terminal stop reason"))
                );
            }
        }

        match kind {
            "message_start" => {
                if self.message_started || self.completed {
                    return Err(self.wire_failure("received duplicate message_start"));
                }
                let message = v.get("message").filter(|m| m.is_object()).ok_or_else(|| {
                    self.wire_failure("malformed message_start: expected message object")
                })?;
                self.response_id = message.get("id").and_then(Value::as_str).map(bounded_text);
                // Retain whatever has already been measured even if another
                // required envelope field is malformed.
                self.read_usage(message.get("usage"));
                self.validate_usage(message.get("usage"), true)?;
                for key in ["id", "model"] {
                    if self.string_field(message, key, "message_start")?.is_empty() {
                        return Err(
                            self.wire_failure(format!("malformed message_start: empty {key}"))
                        );
                    }
                }
                if message.get("type").and_then(Value::as_str) != Some("message")
                    || message.get("role").and_then(Value::as_str) != Some("assistant")
                    || !message
                        .get("content")
                        .and_then(Value::as_array)
                        .is_some_and(Vec::is_empty)
                {
                    return Err(self.wire_failure(
                        "malformed message_start: expected assistant message with empty content",
                    ));
                }
                self.model = message["model"].as_str().expect("validated model").into();
                self.message_started = true;
            }
            "content_block_start" => {
                let index = self.index(v, kind)?;
                if self.blocks.contains_key(&index) || self.closed_blocks.contains_key(&index) {
                    return Err(self.wire_failure(format!("duplicate content block index {index}")));
                }
                let block = v
                    .get("content_block")
                    .filter(|b| b.is_object())
                    .ok_or_else(|| {
                        self.wire_failure(format!(
                            "malformed {kind} at index {index}: expected content_block object"
                        ))
                    })?;
                let block_kind = self.string_field(block, "type", kind)?;
                count_diagnostic_kind(&mut self.content_block_counts, block_kind);
                let block = match block_kind {
                    "text" => {
                        let text = self.string_field(block, "text", "text block")?;
                        if !text.is_empty() {
                            self.first_output(text);
                            let _ = tx.send(Event::TextDelta(text.into()));
                        }
                        Block::Text(text.into())
                    }
                    "thinking" => {
                        let text = self.string_field(block, "thinking", "thinking block")?;
                        self.string_field(block, "signature", "thinking block")?;
                        if !text.is_empty() {
                            self.first_output(text);
                            let _ = tx.send(Event::ReasoningDelta(text.into()));
                        }
                        Block::Thinking(block.clone())
                    }
                    "redacted_thinking" => {
                        self.string_field(block, "data", "redacted_thinking block")?;
                        Block::Redacted(block.clone())
                    }
                    "tool_use" => {
                        let id = block.get("id").and_then(Value::as_str);
                        let name = block.get("name").and_then(Value::as_str);
                        let (Some(id), Some(name)) = (
                            id.filter(|id| valid_tool_identifier(id)),
                            name.filter(|name| valid_tool_identifier(name)),
                        ) else {
                            return Err(self.malformed_tool(
                                index,
                                "expected nonempty IDs and names matching [a-zA-Z0-9_-]{1,64}",
                            ));
                        };
                        let input = block
                            .get("input")
                            .filter(|input| input.is_object())
                            .ok_or_else(|| self.malformed_tool(index, "expected object input"))?;
                        if !self.tool_ids.insert(id.into()) {
                            return Err(self.malformed_tool(index, "duplicate tool-use ID"));
                        }
                        Block::Tool {
                            id: id.into(),
                            name: self
                                .tool_names
                                .get(name)
                                .cloned()
                                .unwrap_or_else(|| name.to_string()),
                            input: input.to_string(),
                            args: None,
                        }
                    }
                    _ => Block::Unknown,
                };
                self.blocks.insert(index, block);
            }
            "content_block_delta" => {
                let index = self.index(v, kind)?;
                if !self.blocks.contains_key(&index) {
                    return Err(self.wire_failure(format!(
                        "received delta for absent or closed content block index {index}"
                    )));
                }
                let delta = v.get("delta").filter(|d| d.is_object()).ok_or_else(|| {
                    self.wire_failure(format!(
                        "malformed {kind} at index {index}: expected delta object"
                    ))
                })?;
                let delta_kind = self.string_field(delta, "type", kind)?;
                count_diagnostic_kind(&mut self.delta_counts, delta_kind);
                let field = match delta_kind {
                    "text_delta" => "text",
                    "thinking_delta" => "thinking",
                    "signature_delta" => "signature",
                    "input_json_delta" => "partial_json",
                    // Unrecognized extensions are not evidence of malformed
                    // supported content, and their lifecycle still closes.
                    _ => return Ok(()),
                };
                let d = self.string_field(delta, field, delta_kind)?;
                match (self.blocks.get_mut(&index), delta_kind) {
                    (Some(Block::Text(text)), "text_delta") => {
                        text.push_str(d);
                        self.first_output(d);
                        let _ = tx.send(Event::TextDelta(d.into()));
                    }
                    (Some(Block::Thinking(block)), "thinking_delta") => {
                        let Value::String(text) = &mut block["thinking"] else {
                            unreachable!("validated thinking")
                        };
                        text.push_str(d);
                        self.first_output(d);
                        let _ = tx.send(Event::ReasoningDelta(d.into()));
                    }
                    (Some(Block::Thinking(block)), "signature_delta") => {
                        // This is a complete signature, not a text fragment:
                        // both official SDK accumulators replace the field.
                        block["signature"] = Value::String(d.into());
                    }
                    (Some(Block::Tool { args, .. }), "input_json_delta") => {
                        args.get_or_insert_with(String::new).push_str(d);
                        self.first_output(d);
                    }
                    (Some(Block::Unknown), _) => {}
                    _ => {
                        return Err(self.wire_failure(format!(
                            "{delta_kind} does not match content block index {index}"
                        )));
                    }
                }
            }
            "content_block_stop" => {
                let index = self.index(v, kind)?;
                let block = self.blocks.remove(&index).ok_or_else(|| {
                    self.wire_failure(format!(
                        "received stop for absent or closed content block index {index}"
                    ))
                })?;
                let item = match block {
                    Block::Text(text) if !text.is_empty() => Some(Item::assistant(text)),
                    Block::Thinking(block) => {
                        let text: String = block["thinking"].as_str().unwrap().into();
                        if block["signature"].as_str().is_none_or(str::is_empty) {
                            // Nothing unsigned may ever be replayed as thinking, but one
                            // such block is not worth the whole response. Said through
                            // the event channel: a frontend shows it, stderr would not.
                            let _ = tx.send(Event::Notice {
                                source: PROVIDER.into(),
                                message: format!(
                                    "response {} thinking block at index {index} closed without a signature; keeping its text as reasoning that is never replayed as thinking",
                                    self.response_id.as_deref().unwrap_or("unknown"),
                                ),
                            });
                            (!text.is_empty()).then_some(Item::Reasoning { text, opaque: None })
                        } else {
                            Some(Item::Reasoning {
                                text,
                                opaque: Some(Opaque::new(PROVIDER, &self.model, block)),
                            })
                        }
                    }
                    Block::Redacted(block) => Some(Item::Reasoning {
                        text: "[Reasoning redacted]".into(),
                        opaque: Some(Opaque::new(PROVIDER, &self.model, block)),
                    }),
                    Block::Tool {
                        id,
                        name,
                        input,
                        args,
                    } => Some(Item::ToolCall {
                        id,
                        name,
                        args: args.unwrap_or(input),
                        opaque: None,
                    }),
                    _ => None,
                };
                // Indices describe the final content array, not the order in
                // which overlapping blocks happened to stop. Insert only the
                // newly finished Item, never clone every earlier signed block.
                let position = self
                    .closed_blocks
                    .range(..index)
                    .filter(|(_, has_item)| **has_item)
                    .count();
                self.closed_blocks.insert(index, item.is_some());
                if let Some(item) = item {
                    self.items.insert(position, item);
                }
            }
            "message_delta" => {
                self.read_usage(v.get("usage"));
                self.validate_usage(v.get("usage"), false)?;
                let delta = v.get("delta").filter(|d| d.is_object()).ok_or_else(|| {
                    self.wire_failure("malformed message_delta: expected delta object")
                })?;
                if let Some(reason) = delta.get("stop_reason") {
                    if !reason.is_null() && !reason.is_string() {
                        return Err(self.wire_failure(
                            "malformed message_delta: expected string or null stop_reason",
                        ));
                    }
                    if let Some(reason) = reason.as_str() {
                        if self
                            .stop_reason
                            .as_deref()
                            .is_some_and(|previous| previous != reason)
                        {
                            return Err(
                                self.wire_failure("received conflicting terminal stop reasons")
                            );
                        }
                        self.stop_reason = Some(bounded_text(reason));
                    }
                }
                if let Some(details) = delta.get("stop_details") {
                    self.stop_details = bounded_diagnostic(details);
                    self.refusal_explanation = details
                        .get("explanation")
                        .and_then(Value::as_str)
                        .map(String::from);
                    self.refusal_category = details
                        .get("category")
                        .and_then(Value::as_str)
                        .map(bounded_text);
                }
                self.message_delta_seen = true;
            }
            "message_stop" => self.completed = true,
            "error" => {
                let error = v.get("error").filter(|e| e.is_object()).ok_or_else(|| {
                    self.wire_failure("malformed error event: expected error object")
                })?;
                let error_kind = bounded_text(self.string_field(error, "type", "error event")?);
                let message = bounded_text(self.string_field(error, "message", "error event")?);
                return Err(self.wire_failure(format!("reported {error_kind}: {message}")));
            }
            _ => {}
        }
        Ok(())
    }

    /// The terminal SSE event, independent of when the HTTP body closes.
    pub(crate) fn is_completed(&self) -> bool {
        self.completed
    }

    pub(crate) fn premature_eof_message(&self) -> String {
        let id = self.response_id.as_deref().unwrap_or("unknown");
        let diagnostics = self.diagnostics();
        if !self.message_started {
            format!("anthropic: response {id} ended without message_start ({diagnostics})")
        } else {
            format!("anthropic: response {id} stream ended before message_stop ({diagnostics})")
        }
    }

    fn diagnostics(&self) -> String {
        format!(
            "stop reason: {}; stop details: {}; {} input tokens, {} output tokens, \
             {} reasoning tokens; stream events: {}; content block types: {}; \
             delta types: {}; decoded items: {}",
            self.stop_reason.as_deref().unwrap_or("<missing>"),
            self.stop_details.as_deref().unwrap_or("none"),
            self.usage.input,
            self.usage.output,
            self.usage.reasoning,
            diagnostic_counts(&self.event_counts),
            diagnostic_counts(&self.content_block_counts),
            diagnostic_counts(&self.delta_counts),
            self.items.len(),
        )
    }

    /// Turn a complete wire response into the provider-neutral result.
    pub fn finish(mut self) -> Result<Response> {
        let id = self.response_id.clone().unwrap_or_else(|| "unknown".into());
        let diagnostics = self.diagnostics();
        let usage = self.usage;
        let ttft = self.ttft;
        let failure =
            |message: String| anyhow::Error::new(ResponseFailure::new(message, usage, ttft));

        if !self.message_started || !self.completed {
            return Err(failure(self.premature_eof_message()));
        }
        let truncated = self.stop_reason.as_deref() == Some("max_tokens");
        if !truncated && !self.blocks.is_empty() {
            return Err(failure(format!(
                "anthropic: response {id} stopped with {} unfinished content block(s) \
                 ({diagnostics})",
                self.blocks.len()
            )));
        }
        if !self.message_delta_seen {
            return Err(failure(format!(
                "anthropic: response {id} stopped without message_delta ({diagnostics})"
            )));
        }
        // Open and closed indices are disjoint and unique. Their union is
        // contiguous from zero exactly when all indices are below its size.
        let blocks = self.closed_blocks.len() + self.blocks.len();
        if self
            .closed_blocks
            .keys()
            .chain(self.blocks.keys())
            .any(|&index| index >= blocks as u64)
        {
            return Err(failure(format!(
                "anthropic: response {id} has noncontiguous content block indices ({diagnostics})"
            )));
        }
        let has_tools = self
            .items
            .iter()
            .any(|item| matches!(item, Item::ToolCall { .. }));
        match self.stop_reason.as_deref() {
            Some("tool_use") if has_tools => {}
            Some("tool_use") => {
                return Err(failure(format!(
                    "anthropic: response {id} stopped for tool_use without client calls ({diagnostics})"
                )));
            }
            Some("end_turn" | "stop_sequence" | "refusal") if has_tools => {
                return Err(failure(format!(
                    "anthropic: response {id} stopped without authorizing client calls ({diagnostics})"
                )));
            }
            Some("end_turn" | "stop_sequence") => {}
            Some("refusal") => {
                // A refusal is the answer. The model's own prose stands as it
                // is; without any, the reply says that the request was refused
                // and why, as the service reported it. It is never retried.
                let has_text = self.items.iter().any(|item| {
                    matches!(item,
                    Item::Message { role: Role::Assistant, text, .. } if !text.trim().is_empty())
                });
                if !has_text {
                    self.items.push(Item::assistant(refusal_message(
                        self.refusal_category.as_deref(),
                        self.refusal_explanation.as_deref(),
                    )));
                }
            }
            Some("max_tokens") => {
                // The terminal reason is authoritative even when a tool block
                // closed: its arguments might have stopped mid-JSON. Never
                // publish any items from this attempt.
                return Err(ResponseFailure::truncated(
                    format!("anthropic: response {id} hit the output limit ({diagnostics})"),
                    usage,
                    ttft,
                )
                .into());
            }
            Some("model_context_window_exceeded") => {
                return Err(failure(format!(
                    "anthropic: response {id} was truncated ({diagnostics})"
                )));
            }
            Some("pause_turn") => {
                return Err(failure(format!(
                    "anthropic: response {id} requires unsupported paused-turn continuation ({diagnostics})"
                )));
            }
            _ => {
                return Err(failure(format!(
                    "anthropic: response {id} has unknown or missing stop reason ({diagnostics})"
                )));
            }
        }
        // Thinking alone answers nothing: accepted, it ends the turn with no
        // output and leaves reasoning the next request has to drop.
        let usable = self.items.iter().any(|item| {
            matches!(
                item,
                Item::Message { role: Role::Assistant, text, .. } if !text.trim().is_empty()
            ) || matches!(item, Item::ToolCall { .. })
        });
        if !usable {
            let message =
                format!("anthropic: response {id} completed without usable output ({diagnostics})");
            // A plain end_turn is the model choosing to say nothing. Anything
            // the server qualified (context_limit, a refusal) is not.
            if self.stop_reason.as_deref() == Some("end_turn") && self.stop_details.is_none() {
                return Err(ResponseFailure::silent(message, usage, ttft).into());
            }
            return Err(failure(message));
        }

        Ok(Response {
            items: self.items,
            usage: self.usage,
            ttft: self.ttft,
        })
    }

    fn read_usage(&mut self, usage: Option<&Value>) {
        let Some(u) = usage else { return };
        if let Some(n) = u.get("input_tokens").and_then(Value::as_u64) {
            self.base_input = n;
        }
        if let Some(n) = u.get("output_tokens").and_then(Value::as_u64) {
            self.usage.output = n;
        }
        if let Some(n) = u.get("cache_read_input_tokens").and_then(Value::as_u64) {
            self.usage.cached_input = n;
        }
        if let Some(n) = u.get("cache_creation_input_tokens").and_then(Value::as_u64) {
            self.usage.cache_write = n;
        }
        // Thinking is billed inside `output_tokens`; this is the part of it
        // that was thinking. It rides the final `message_delta` and nothing
        // else — `message_start` has no `output_tokens_details` at all — so
        // this reads through a pointer that simply misses there rather than
        // overwriting a real count with a default.
        if let Some(n) = u
            .pointer("/output_tokens_details/thinking_tokens")
            .and_then(Value::as_u64)
        {
            self.usage.reasoning = n;
        }
        // Anthropic's `input_tokens` is only the part that missed the cache;
        // `Usage::input` is the whole prompt. Adding the three back together is
        // this crate's job — nothing downstream knows the difference.
        self.usage.input = self
            .base_input
            .saturating_add(self.usage.cached_input)
            .saturating_add(self.usage.cache_write);
    }
}

#[cfg(test)]
#[path = "wire_protocol_tests.rs"]
mod protocol_tests;

#[cfg(test)]
mod tests {
    /// The model the replayed wire shapes belong to, and the only one their
    /// thinking blocks may go back to.
    const MODEL: &str = "claude-sonnet-4-6";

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

    /// This API carries the image inside the result it belongs to, which is the
    /// only place it means anything. No second turn, nothing to correlate.
    #[test]
    fn an_image_rides_inside_the_tool_result() {
        let out = messages_m(&[shot("c1")]);
        let block = &out[0]["content"][0];

        assert_eq!(block["type"], "tool_result");
        assert_eq!(
            block["content"][0],
            json!({ "type": "text", "text": "clicked (10, 20)" })
        );
        assert_eq!(
            block["content"][1],
            json!({
                "type": "image",
                "source": { "type": "base64", "media_type": "image/png", "data": "QUJD" },
            })
        );
    }

    /// An empty text block is a 400 here, and a screenshot with no prose is a
    /// legitimate result.
    #[test]
    fn a_wordless_screenshot_sends_no_empty_text_block() {
        let mut item = shot("c1");
        if let Item::ToolResult { output, .. } = &mut item {
            output.clear();
        }
        let out = messages_m(&[item]);
        let content = out[0]["content"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "image");
    }

    /// Anthropic rejects `image` blocks inside a `tool_result` when `is_error`
    /// is true ("all content must be type `text` if `is_error` is true"), and
    /// requires all `tool_result` blocks in a batch to precede other user
    /// blocks. A failed result keeps `is_error: true` and text-only content,
    /// while its images follow the batch in the same user message.
    #[test]
    fn a_failed_result_keeps_its_flag_and_moves_its_images_after_the_result_batch() {
        let mut err_a = shot("a");
        if let Item::ToolResult { is_error, .. } = &mut err_a {
            *is_error = true;
        }
        let ok_b = shot("b");
        let mut err_c = sized("c", 8001, 1);
        if let Item::ToolResult { is_error, .. } = &mut err_c {
            *is_error = true;
        }
        let out = messages_m(&[err_a, ok_b, err_c, Item::user("continue")]);
        assert_eq!(out.len(), 1);
        let content = out[0]["content"].as_array().unwrap();
        assert_eq!(
            content
                .iter()
                .map(|b| b["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "tool_result",
                "tool_result",
                "tool_result",
                "text",
                "image",
                "text",
                "text",
                "text"
            ]
        );
        assert_eq!(content[0]["tool_use_id"], "a");
        assert_eq!(content[0]["is_error"], true);
        assert_eq!(content[0]["content"], "clicked (10, 20)");

        assert_eq!(content[1]["tool_use_id"], "b");
        assert_eq!(content[1]["is_error"], false);
        assert_eq!(content[1]["content"][1]["type"], "image");

        assert_eq!(content[2]["tool_use_id"], "c");
        assert_eq!(content[2]["is_error"], true);
        assert_eq!(content[2]["content"], "clicked (10, 20)");

        assert_eq!(
            content[3]["text"],
            "Images returned by tool call a (error result):"
        );
        assert_eq!(content[4]["type"], "image");
        assert_eq!(content[4]["source"]["data"], "QUJD");

        assert_eq!(
            content[5]["text"],
            "Images returned by tool call c (error result):"
        );
        assert!(
            content[6]["text"]
                .as_str()
                .unwrap()
                .starts_with("[image not sent: 8001x1"),
            "{content:?}"
        );
        assert_eq!(content[7]["text"], "continue");
    }

    /// A real PNG of the given size, as a tool result.
    fn sized(id: &str, width: u32, height: u32) -> Item {
        use base64::Engine;
        let mut png = std::io::Cursor::new(Vec::new());
        image::GrayImage::new(width, height)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let mut item = shot(id);
        if let Item::ToolResult { images, .. } = &mut item {
            images[0].data = base64::engine::general_purpose::STANDARD.encode(png.into_inner());
        }
        item
    }

    /// Every image block in the request, and every note left in place of one.
    fn image_blocks(out: &[Value]) -> (usize, Vec<String>) {
        let blocks: Vec<&Value> = out
            .iter()
            .flat_map(|m| m["content"].as_array().unwrap())
            .flat_map(|b| match b["content"].as_array() {
                Some(inner) => inner.iter().collect::<Vec<_>>(),
                None => vec![b],
            })
            .collect();
        let images = blocks.iter().filter(|b| b["type"] == "image").count();
        let notes = blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .filter(|t| t.starts_with("[image not sent"))
            .map(str::to_owned)
            .collect();
        (images, notes)
    }

    /// Measured on every model in the catalog: a 2600-pixel image among 100 is
    /// answered. The old rule — 2000 pixels once a request carries more than
    /// 20 images — would now withhold the 2576-pixel copies core sends.
    #[test]
    fn a_large_image_among_many_is_sent() {
        let mut items = vec![sized("photo", 2600, 1)];
        items.extend((0..99).map(|n| sized(&format!("s{n}"), 10, 10)));
        let (images, notes) = image_blocks(&messages_m(&items));
        assert_eq!((images, notes.len()), (100, 0), "{notes:?}");
    }

    /// The note stands where the image was, beside the result's own words.
    #[test]
    fn a_withheld_image_leaves_a_note_beside_the_results_words() {
        let out = messages_m(&[sized("photo", 8001, 1)]);
        let content = &out[0]["content"][0]["content"];
        assert_eq!(out[0]["content"][0]["tool_use_id"], "photo");
        assert_eq!(content[0]["text"], "clicked (10, 20)");
        assert!(
            content[1]["text"]
                .as_str()
                .unwrap()
                .starts_with("[image not sent: 8001x1"),
            "{content}"
        );
    }

    #[test]
    fn an_image_over_eight_thousand_pixels_is_never_sent() {
        let (images, notes) = image_blocks(&messages_m(&[sized("c1", 8001, 1)]));
        assert_eq!(images, 0);
        assert!(notes[0].contains("8001x1"), "{notes:?}");
    }

    /// How many images a request may carry is a limit on the conversation, and
    /// compaction keeps history under it. Dropping the oldest here would hide
    /// them from a model that believes it can see them.
    #[test]
    fn past_a_hundred_images_none_is_withheld() {
        let items: Vec<Item> = (0..101).map(|n| sized(&format!("s{n}"), 10, 10)).collect();
        let (images, notes) = image_blocks(&messages_m(&items));
        assert_eq!((images, notes.len()), (101, 0));
    }

    #[test]
    fn a_long_window_carries_six_hundred_images_and_every_request_32_mib() {
        let short = request_limits(Some(200_000));
        let long = request_limits(Some(1_000_000));
        assert_eq!((short.images, long.images), (Some(100), Some(600)));
        assert_eq!(
            request_limits(None).images,
            Some(100),
            "unknown is the safe one"
        );
        assert_eq!(long.bytes, Some(32 * 1024 * 1024));
        assert_eq!(
            (long.image_edge, long.image_bytes),
            (Some(2576), Some(500 * 1024))
        );
    }

    #[tokio::test]
    async fn ordinary_image_backstop_honors_both_anthropic_request_limits() {
        use bruh_core::compaction::{Config, MaskSettings, StrategyName, StrategySettings};
        use bruh_core::provider::{Provider, RequestLimits};
        use bruh_core::session::SessionRecord;
        use std::sync::{Arc, Mutex};

        struct Probe {
            window: u64,
            sent: Mutex<Vec<(usize, bool, usize)>>,
        }

        #[async_trait::async_trait]
        impl Provider for Probe {
            fn name(&self) -> &str {
                "anthropic"
            }
            fn default_model(&self) -> &str {
                MODEL
            }
            async fn request_limits(&self, _: &str) -> RequestLimits {
                request_limits(Some(self.window))
            }
            async fn stream(&self, req: Request<'_>, _: &EventTx) -> Result<Response> {
                let body = request_body(&req, Thinking::Off, 1024);
                let (images, _) = image_blocks(body["messages"].as_array().unwrap());
                let encoded = serde_json::to_string(&body)?;
                self.sent.lock().unwrap().push((
                    images,
                    encoded.contains("images omitted:"),
                    encoded.len(),
                ));
                Ok(Response {
                    items: vec![Item::assistant("done")],
                    usage: Default::default(),
                    ttft: None,
                })
            }
        }

        for (window, incoming, fitted) in [
            (200_000, 101, Some(80)),
            (1_000_000, 601, Some(480)),
            (200_000, 101, None),
        ] {
            let limits = request_limits(Some(window));
            let max_bytes = limits.bytes.unwrap() as usize;
            let probe = Arc::new(Probe {
                window,
                sent: Mutex::new(Vec::new()),
            });
            let system = if fitted.is_none() {
                // Below the cap as raw text, above it after JSON escaping,
                // even if the request contained no images at all.
                "\\".repeat(max_bytes / 2 + 1024)
            } else {
                String::new()
            };
            let mut agent = bruh_core::Agent::new(
                probe.clone(),
                bruh_core::mock::tools(),
                bruh_core::tool::ToolCtx {
                    cwd: std::env::temp_dir(),
                },
            )
            .with_system(system)
            .with_plugin("compaction", |host| {
                bruh_core::compaction::install_with_config(
                    host,
                    Config {
                        strategy: StrategyName::Mask,
                        strategies: StrategySettings {
                            mask: Some(MaskSettings {
                                min_freed_percent: 100,
                                fallback: None,
                            }),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
            })
            .unwrap();
            let mut result = sized("capture", 1, 1);
            let Item::ToolResult { images, .. } = &mut result else {
                unreachable!()
            };
            images.resize(incoming, images[0].clone());
            agent
                .resume(
                    [
                        Item::user("capture screenshots"),
                        Item::ToolCall {
                            id: "capture".into(),
                            name: "browser".into(),
                            args: "{}".into(),
                            opaque: None,
                        },
                        result.clone(),
                    ]
                    .into_iter()
                    .map(SessionRecord::Item)
                    .collect(),
                )
                .unwrap();
            let (tx, _rx) = bruh_core::event::channel();
            let run = agent.run("inspect the screenshots", &tx).await;
            let sent = probe.sent.lock().unwrap();
            if let Some(expected) = fitted {
                run.unwrap();
                let [(images, noted, bytes)] = sent.as_slice() else {
                    panic!("expected one request")
                };
                assert_eq!(*images, expected);
                assert!(*bytes <= max_bytes);
                assert!(*noted);
            } else {
                assert!(format!("{:#}", run.unwrap_err()).contains("request size limit"));
                assert!(sent.is_empty());
            }
            assert!(agent.items().contains(&result));
        }
    }

    /// Nothing to go on is not a reason to withhold: the API decides.
    #[test]
    fn an_image_whose_size_cannot_be_read_is_sent() {
        let mut items = vec![shot("junk")];
        items.extend((0..20).map(|n| sized(&format!("s{n}"), 10, 10)));
        let (images, notes) = image_blocks(&messages_m(&items));
        assert_eq!((images, notes.len()), (21, 0));
    }

    /// Every result that is only words keeps the shape the wire has always had.
    #[test]
    fn a_result_without_an_image_stays_a_string() {
        let out = messages_m(&[Item::ToolResult {
            output_kind: Default::default(),
            metadata: Default::default(),
            id: "c1".into(),
            output: "contents".into(),
            is_error: false,
            presentation: None,
            synthetic: None,
            elapsed: None,
            images: Vec::new(),
        }]);
        assert_eq!(out[0]["content"][0]["content"], "contents");
    }

    fn messages_m(items: &[Item]) -> Vec<Value> {
        messages(items, MODEL)
    }

    /// Drop the cache breakpoint before comparing a replayed block.
    ///
    /// OPEN QUESTION: we stamp `cache_control` onto the last content block,
    /// which can be a thinking block. Anthropic requires thinking blocks in the
    /// latest assistant message to go back "complete and unmodified", and it is
    /// not documented whether an added `cache_control` counts as modifying one.
    /// Left alone rather than changed on a guess — see docs/TODO.md.
    fn strip_cache_control(v: &Value) -> Value {
        let mut v = v.clone();
        v.as_object_mut().unwrap().remove("cache_control");
        v
    }

    use super::*;
    use bruh_core::event::EventRx;
    use bruh_core::provider::ToolSpec;

    /// A stream recorded from the live endpoint, thinking and tool call and
    /// all. Hand-written JSON only proves the test author and the code agree;
    /// this proves the server does — and it is the only reason we know the
    /// thinking count exists at all.
    const THINKING_TOOL_CALL: &str = include_str!("../tests/fixtures/thinking_tool_call.sse");

    /// Replay a recorded stream, one byte at a time.
    ///
    /// Byte-at-a-time because that is the worst thing the network can do and
    /// the cheapest way to prove the parser survives it.
    fn replay(fixture: &str) -> (Accumulator, EventRx) {
        let (tx, rx) = bruh_core::event::channel();
        let mut parser = bruh_core::provider::sse::Parser::new().with_label("anthropic");
        let mut acc = Accumulator::new(MODEL);
        for byte in fixture.as_bytes() {
            for payload in parser
                .push(&bytes::Bytes::copy_from_slice(&[*byte]))
                .unwrap()
            {
                let v = serde_json::from_str::<Value>(&payload).expect("fixture event is JSON");
                acc.event(&v, &tx).expect("fixture should not error");
            }
        }
        for payload in parser.finish().unwrap() {
            let v = serde_json::from_str::<Value>(&payload).expect("fixture event is JSON");
            acc.event(&v, &tx).expect("fixture should not error");
        }
        (acc, rx)
    }

    /// Complete synthetic envelopes, like the recorded wire, for focused tests.
    fn message_start(mut message: Value) -> Value {
        for (key, value) in [
            ("id", json!("msg_test")),
            ("type", json!("message")),
            ("role", json!("assistant")),
            ("model", json!(MODEL)),
            ("content", json!([])),
        ] {
            message.as_object_mut().unwrap().entry(key).or_insert(value);
        }
        let usage = message["usage"].as_object_mut().unwrap();
        usage.entry("input_tokens").or_insert(json!(0));
        usage.entry("output_tokens").or_insert(json!(0));
        json!({"type":"message_start","message":message})
    }

    fn started_accumulator(tx: &EventTx) -> Accumulator {
        let mut acc = Accumulator::new(MODEL);
        acc.event(&message_start(json!({"usage":{}})), tx).unwrap();
        acc
    }

    #[test]
    fn ttft_ignores_empty_output_deltas() {
        let (tx, _) = bruh_core::event::channel();
        for (block, kind, field) in [
            (json!({"type":"text","text":""}), "text_delta", "text"),
            (
                json!({"type":"thinking","thinking":"","signature":""}),
                "thinking_delta",
                "thinking",
            ),
            (
                json!({"type":"tool_use","id":"call_1","name":"read","input":{}}),
                "input_json_delta",
                "partial_json",
            ),
        ] {
            let mut acc = started_accumulator(&tx).since(Instant::now() - Duration::from_secs(2));
            acc.event(
                &json!({"type":"content_block_start","index":0,"content_block":block}),
                &tx,
            )
            .unwrap();
            let mut delta = json!({"type":kind});
            delta[field] = json!("");
            acc.event(
                &json!({"type":"content_block_delta","index":0,"delta":delta}),
                &tx,
            )
            .unwrap();
            assert_eq!(acc.ttft, None, "{kind}");
            delta[field] = json!("x");
            acc.event(
                &json!({"type":"content_block_delta","index":0,"delta":delta}),
                &tx,
            )
            .unwrap();
            let first = acc.ttft.unwrap();
            assert!(first >= Duration::from_secs(2), "{kind}");
            acc.event(
                &json!({"type":"content_block_delta","index":0,"delta":delta}),
                &tx,
            )
            .unwrap();
            assert_eq!(acc.ttft, Some(first), "first output is recorded only once");
        }
    }

    fn message_delta(reason: &str) -> Value {
        json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":0}})
    }

    fn empty_req<'a>(items: &'a [Item], tools: &'a [ToolSpec]) -> Request<'a> {
        Request {
            conversation_id: None,
            output: Default::default(),
            model: "claude",
            effort: None,
            system: "",
            items,
            tools,
        }
    }

    // ── request_body ────────────────────────────────────────────────────────

    #[test]
    fn request_groups_blocks_and_keeps_tool_names() {
        let items = vec![
            Item::user("hi"),
            Item::ToolCall {
                id: "x".into(),
                name: "read".into(),
                args: r#"{"path":"a"}"#.into(),
                opaque: None,
            },
            Item::ToolResult {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: "x".into(),
                output: "ok".into(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            },
        ];
        let tools = vec![ToolSpec {
            name: "read".into(),
            description: "read".into(),
            parameters: json!({"type":"object"}),
        }];
        let req = Request {
            conversation_id: None,
            output: Default::default(),
            model: "claude",
            effort: None,
            system: "system",
            items: &items,
            tools: &tools,
        };
        let body = request_body(&req, Thinking::Effort("medium"), 20_000);
        assert_eq!(body["tools"][0]["name"], "read");
        assert_eq!(body["messages"][1]["content"][0]["type"], "tool_use");
        assert_eq!(body["messages"][2]["content"][0]["tool_use_id"], "x");
        assert_eq!(body["thinking"]["budget_tokens"], 10_240);
    }

    #[test]
    fn tool_choice_none_preserves_tools_and_the_prompt() {
        let tools = [ToolSpec {
            name: "read".into(),
            description: "read".into(),
            parameters: json!({"type":"object"}),
        }];
        let items = [Item::user("hi"), Item::assistant("answer")];
        let mut req = empty_req(&items, &tools);
        let original = request_body(&req, Thinking::Adaptive, 20000);
        assert!(original.get("tool_choice").is_none());
        req.output.tool_choice = bruh_core::provider::ToolChoice::None;
        let summary = request_body(&req, Thinking::Adaptive, 20000);
        assert_eq!(summary["tool_choice"], json!({"type":"none"}));
        for key in ["messages", "system", "tools", "thinking"] {
            assert_eq!(summary[key], original[key]);
        }
    }

    #[test]
    fn a_response_schema_is_an_output_format_beside_effort() {
        let tools = [ToolSpec {
            name: "read".into(),
            description: "read".into(),
            parameters: json!({"type":"object"}),
        }];
        let items = [Item::user("hi")];
        let mut req = empty_req(&items, &tools);
        let plain = request_body_with_effort(&req, Thinking::Adaptive, 20_000, Some("low"));
        assert_eq!(plain["output_config"], json!({"effort": "low"}));

        let schema = json!({
            "type": "object",
            "properties": {"summary": {"type": "string"}},
            "required": ["summary"],
            "additionalProperties": false
        });
        req.output = bruh_core::provider::OutputOptions {
            tool_choice: bruh_core::provider::ToolChoice::None,
            json_schema: Some(bruh_core::provider::JsonSchema {
                name: "compaction_summary".into(),
                schema: schema.clone(),
            }),
        };
        // The shape verified live against claude-opus-5-5: effort and format
        // share `output_config`, with adaptive thinking and no tool choice.
        let body = request_body_with_effort(&req, Thinking::Adaptive, 20_000, Some("low"));
        assert_eq!(
            body["output_config"],
            json!({"effort": "low", "format": {"type": "json_schema", "schema": schema}})
        );
        assert_eq!(body["tool_choice"], json!({"type": "none"}));
        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
        for key in ["messages", "system", "tools"] {
            assert_eq!(body[key], plain[key]);
        }
        let no_effort = request_body_with_effort(&req, Thinking::Adaptive, 20_000, None);
        assert!(no_effort["output_config"].get("effort").is_none());
        assert_eq!(no_effort["output_config"]["format"]["schema"], schema);
    }

    #[test]
    fn thinking_asks_for_its_summary_in_both_shapes() {
        // Opus 4.7 and later default `display` to `omitted`: empty thinking
        // text, nothing for a frontend to show. Off sends no `thinking` at all,
        // and `display` is invalid without it.
        let req = empty_req(&[], &[]);
        for thinking in [Thinking::Adaptive, Thinking::Effort("high")] {
            let body = request_body(&req, thinking, 100_000);
            assert_eq!(body["thinking"]["display"], "summarized", "{thinking:?}");
        }
        assert!(
            request_body(&req, Thinking::Off, 100_000)
                .get("thinking")
                .is_none()
        );
    }

    #[test]
    fn minimal_effort_sets_small_thinking_budget() {
        let body = request_body(&empty_req(&[], &[]), Thinking::Effort("minimal"), 20_000);
        assert_eq!(body["thinking"]["budget_tokens"], 1_024);
    }

    #[test]
    fn high_effort_sets_large_thinking_budget() {
        let body = request_body(&empty_req(&[], &[]), Thinking::Effort("high"), 100_000);
        assert_eq!(body["thinking"]["budget_tokens"], 20_480);
    }

    #[test]
    fn thinking_budget_is_capped_to_max_tokens_minus_one() {
        let body = request_body(&empty_req(&[], &[]), Thinking::Effort("high"), 1025);
        assert_eq!(body["thinking"]["budget_tokens"], 1024);
    }

    #[test]
    fn thinking_is_omitted_when_the_ceiling_cannot_fit_the_minimum_budget() {
        for max_tokens in [0, 1, 100, 1024] {
            let body = request_body(&empty_req(&[], &[]), Thinking::Effort("high"), max_tokens);
            assert!(body.get("thinking").is_none(), "{body}");
        }
    }

    #[test]
    fn native_effort_keeps_adaptive_thinking() {
        let req = empty_req(&[], &[]);
        let body = request_body_with_effort(&req, Thinking::Adaptive, 20_000, Some("high"));
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "high");
        assert!(body["thinking"].get("budget_tokens").is_none());
    }

    #[test]
    fn adaptive_thinking_names_no_budget_at_all() {
        // Verified against the live endpoint: `{"type":"adaptive"}` is accepted
        // and comes back with thinking blocks. A budget alongside it would be
        // dead weight the model never sees, so none is sent.
        let body = request_body(&empty_req(&[], &[]), Thinking::Adaptive, 20_000);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert!(
            body["thinking"].get("budget_tokens").is_none(),
            "adaptive must not carry a budget: {}",
            body["thinking"]
        );
    }

    #[test]
    fn adaptive_ignores_a_max_tokens_too_small_for_any_budget() {
        // The budget path bails out under a tiny ceiling; adaptive has nothing
        // to bail out of, and dropping `thinking` here would silently turn
        // thinking off.
        let body = request_body(&empty_req(&[], &[]), Thinking::Adaptive, 1);
        assert_eq!(body["thinking"]["type"], "adaptive");
    }

    // ── messages() grouping ─────────────────────────────────────────────────

    #[test]
    fn consecutive_assistant_items_are_merged_into_one_message() {
        // reasoning immediately before a text response — both are assistant role
        let items = vec![
            Item::Reasoning {
                text: "thinking".into(),
                opaque: Some(Opaque::new(
                    PROVIDER,
                    MODEL,
                    json!({"type":"thinking","thinking":"thinking","signature":"s"}),
                )),
            },
            Item::assistant("done"),
        ];
        let msgs = messages(&items, MODEL);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["role"], "assistant");
        assert_eq!(msgs[0]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn tool_call_and_result_produce_separate_messages() {
        let items = vec![
            Item::ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                args: r#"{"command":"ls"}"#.into(),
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
        let msgs = messages(&items, MODEL);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["role"], "assistant");
        assert_eq!(msgs[0]["content"][0]["type"], "tool_use");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["content"][0]["type"], "tool_result");
    }

    #[test]
    fn last_content_block_gets_cache_control() {
        let items = vec![Item::user("hello")];
        let msgs = messages(&items, MODEL);
        let last_block = &msgs[0]["content"].as_array().unwrap().last().unwrap();
        assert_eq!(last_block["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn empty_text_items_are_omitted() {
        let items = vec![Item::assistant(""), Item::user("hi")];
        let msgs = messages(&items, MODEL);
        // the empty assistant message must not appear
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["role"], "user");
    }

    // ── tool name mapping ────────────────────────────────────────────────────

    #[test]
    fn valid_tool_names_go_out_unchanged() {
        for name in ["read", "bash", "my_tool", "web-fetch", "Read"] {
            assert_eq!(to_wire_tool_name(name), name);
        }
    }

    #[test]
    fn mcp_tool_name_survives_advertisement_response_and_history() {
        let names = [
            "weather.first".into(),
            "weather_first".into(),
            "weather-first".into(),
            format!("weather.{}x", "a".repeat(110)),
            format!("weather.{}y", "a".repeat(110)),
            "read".into(),
            "Read".into(),
        ];
        let tools: Vec<ToolSpec> = names
            .iter()
            .map(|name: &String| ToolSpec {
                name: name.clone(),
                description: "MCP tool".into(),
                parameters: json!({"type":"object"}),
            })
            .collect();
        let body = request_body(&empty_req(&[], &tools), Thinking::Adaptive, 20_000);
        let mut seen = std::collections::BTreeSet::new();
        for (index, expected) in names.iter().enumerate() {
            let wire_name = body["tools"][index]["name"].as_str().unwrap();
            assert!(seen.insert(wire_name), "aliased name: {wire_name}");
            assert!(wire_name.len() <= 64);
            assert!(
                wire_name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            );
            let (tx, _rx) = bruh_core::event::channel();
            let mut acc = started_accumulator(&tx)
                .with_tool_names(tools.iter().map(|tool| tool.name.as_str()));
            for event in [
                json!({"type":"content_block_start","index":0,"content_block":{
                    "type":"tool_use","id":"call_1","name":wire_name,"input":{}
                }}),
                json!({"type":"content_block_delta","index":0,"delta":{
                    "type":"input_json_delta","partial_json":"{}"
                }}),
                json!({"type":"content_block_stop","index":0}),
                message_delta("tool_use"),
                json!({"type":"message_stop"}),
            ] {
                acc.event(&event, &tx).unwrap();
            }
            let response = acc.finish().unwrap();
            assert!(
                matches!(
                    &response.items[0],
                    Item::ToolCall { name, .. } if name == expected
                ),
                "{:?}",
                response.items
            );
            let history = messages(&response.items, MODEL);
            assert_eq!(history[0]["content"][0]["name"], wire_name);
        }
    }

    #[test]
    fn special_chars_in_tool_name_are_replaced_with_underscores() {
        let wire = to_wire_tool_name("my tool!");
        assert!(!wire.contains(' ') && !wire.contains('!'), "got: {wire}");
    }

    // ── sanitize_id ──────────────────────────────────────────────────────────

    #[test]
    fn sanitize_id_passes_valid_chars() {
        assert_eq!(sanitize_id("call_abc-123_XYZ"), "call_abc-123_XYZ");
    }

    /// The old implementation replaced offending characters, which is not
    /// injective: two live calls in one turn could land on one id and Anthropic
    /// rejects the pair.
    #[test]
    fn sanitize_id_keeps_distinct_ids_distinct() {
        assert_ne!(sanitize_id("a!"), sanitize_id("a?"));
        assert_ne!(sanitize_id("!!!"), sanitize_id("???"));
    }

    /// Character replacement does not shorten, so a valid 65-character id from
    /// another provider stayed 65 characters and was rejected.
    #[test]
    fn sanitize_id_bounds_length() {
        let long = "a".repeat(65);
        let got = sanitize_id(&long);
        assert!(got.len() <= 64, "still {} chars", got.len());
        assert_ne!(got, long);
        // 64 is inside the limit and must survive untouched.
        let ok = "b".repeat(64);
        assert_eq!(sanitize_id(&ok), ok);
    }

    /// A call and its result must land on the same id or the pair is rejected.
    #[test]
    fn sanitize_id_is_deterministic_and_always_valid() {
        for id in ["", "!!!", "a b!c", &"x".repeat(200), "fc_abc|call_def"] {
            let a = sanitize_id(id);
            assert_eq!(a, sanitize_id(id), "not deterministic for {id:?}");
            assert!(!a.is_empty() && a.len() <= 64, "out of shape: {a:?}");
            assert!(
                a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                "invalid characters: {a:?}"
            );
        }
    }
    // ── Accumulator events ───────────────────────────────────────────────────

    #[test]
    fn stream_builds_text_thinking_and_tool_items() {
        let (tx, mut rx) = bruh_core::event::channel();
        let mut a = Accumulator::new(MODEL);
        for event in [
            message_start(json!({"usage":{"input_tokens":5,"cache_read_input_tokens":3}})),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t1","name":"bash","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"pwd\"}"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}),
        ] {
            a.event(&event, &tx).unwrap();
        }
        assert_eq!(a.usage.input, 8);
        assert_eq!(a.usage.output, 7);
        assert!(
            matches!(&a.items[0], Item::Reasoning { opaque: Some(o), .. } if o.value["signature"] == "sig")
        );
        assert!(matches!(&a.items[1], Item::ToolCall { name, .. } if name == "bash"));
        assert!(matches!(rx.try_recv().unwrap(), Event::ReasoningDelta(_)));
    }

    #[test]
    fn text_delta_reaches_the_event_channel() {
        let (tx, mut rx) = bruh_core::event::channel();
        let mut a = started_accumulator(&tx);
        a.event(&json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}), &tx).unwrap();
        a.event(&json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}), &tx).unwrap();
        a.event(&json!({"type":"content_block_stop","index":0}), &tx)
            .unwrap();
        assert!(matches!(rx.try_recv().unwrap(), Event::TextDelta(d) if d == "hello"));
        assert!(
            matches!(&a.items[0], Item::Message { role: bruh_core::item::Role::Assistant, text, .. } if text == "hello")
        );
    }

    #[test]
    fn initial_text_and_signed_thinking_survive_and_reach_the_event_channel() {
        let (tx, mut rx) = bruh_core::event::channel();
        let mut a = started_accumulator(&tx);
        for event in [
            json!({"type":"content_block_start","index":0,"content_block":{
                "type":"thinking","thinking":"initial ","signature":"sig "
            }}),
            json!({"type":"content_block_delta","index":0,"delta":{
                "type":"thinking_delta","thinking":"thought\n"
            }}),
            json!({"type":"content_block_delta","index":0,"delta":{
                "type":"signature_delta","signature":"tail\n"
            }}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{
                "type":"text","text":"initial "
            }}),
            json!({"type":"content_block_delta","index":1,"delta":{
                "type":"text_delta","text":"answer"
            }}),
            json!({"type":"content_block_stop","index":1}),
            message_delta("end_turn"),
            json!({"type":"message_stop"}),
        ] {
            a.event(&event, &tx).unwrap();
        }
        let response = a.finish().unwrap();
        assert!(response.ttft.is_some());
        let replayed = messages_m(&response.items);
        assert_eq!(
            replayed[0]["content"][0],
            json!({
                "type":"thinking","thinking":"initial thought\n","signature":"tail\n"
            })
        );
        assert_eq!(replayed[0]["content"][1]["text"], "initial answer");
        for expected in ["initial ", "thought\n"] {
            assert!(
                matches!(rx.try_recv().unwrap(), Event::ReasoningDelta(text) if text == expected)
            );
        }
        for expected in ["initial ", "answer"] {
            assert!(matches!(rx.try_recv().unwrap(), Event::TextDelta(text) if text == expected));
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn malformed_tool_identifiers_fail_even_beside_valid_prose() {
        let mut malformed = Vec::new();
        for key in ["id", "name"] {
            for value in [
                Value::Null,
                json!(7),
                json!([]),
                json!(""),
                json!("bad id"),
                json!("x".repeat(65)),
            ] {
                let mut block = json!({"type":"tool_use","id":"t1","name":"bash","input":{}});
                block[key] = value;
                malformed.push(block);
            }
            let mut block = json!({"type":"tool_use","id":"t1","name":"bash","input":{}});
            block.as_object_mut().unwrap().remove(key);
            malformed.push(block);
        }
        for block in malformed {
            let (tx, _rx) = bruh_core::event::channel();
            let mut a = Accumulator::new(MODEL);
            for event in [
                message_start(json!({"id":"msg_invalid","usage":{"input_tokens":123}})),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"hello"}}),
                json!({"type":"content_block_stop","index":0}),
            ] {
                a.event(&event, &tx).unwrap();
            }
            let error = a
                .event(
                    &json!({"type":"content_block_start","index":1,"content_block":block}),
                    &tx,
                )
                .unwrap_err();
            assert!(error.to_string().contains("msg_invalid"), "{error}");
            assert!(error.to_string().contains("malformed tool_use"), "{error}");
            assert_eq!(
                error
                    .downcast_ref::<ResponseFailure>()
                    .unwrap()
                    .usage()
                    .input,
                123
            );
            assert!(
                !a.items
                    .iter()
                    .any(|item| matches!(item, Item::ToolCall { .. }))
            );
        }
    }

    #[test]
    fn tool_input_uses_initial_object_or_verbatim_argument_deltas() {
        for (deltas, expected) in [
            (vec![], r#"{"command":"initial"}"#),
            (vec![""], ""),
            (
                vec!["{\"command\":", "\"delta\"}"],
                r#"{"command":"delta"}"#,
            ),
            (vec!["not ", "json"], "not json"),
        ] {
            let (tx, _rx) = bruh_core::event::channel();
            let mut a = started_accumulator(&tx);
            a.event(
                &json!({"type":"content_block_start","index":0,"content_block":{
                    "type":"tool_use","id":"t1","name":"bash","input":{"command":"initial"}
                }}),
                &tx,
            )
            .unwrap();
            for delta in deltas {
                a.event(
                    &json!({"type":"content_block_delta","index":0,"delta":{
                        "type":"input_json_delta","partial_json":delta
                    }}),
                    &tx,
                )
                .unwrap();
            }
            a.event(&json!({"type":"content_block_stop","index":0}), &tx)
                .unwrap();
            a.event(&message_delta("tool_use"), &tx).unwrap();
            a.event(&json!({"type":"message_stop"}), &tx).unwrap();
            let response = a.finish().unwrap();
            assert!(
                matches!(&response.items[0], Item::ToolCall { args, .. } if args == expected),
                "{:?}",
                response.items
            );
        }
    }

    #[test]
    fn malformed_argument_delta_is_not_silently_treated_as_empty_arguments() {
        for partial in [None, Some(Value::Null), Some(json!({})), Some(json!(4))] {
            let (tx, _rx) = bruh_core::event::channel();
            let mut a = started_accumulator(&tx);
            a.event(
                &json!({"type":"content_block_start","index":0,"content_block":{
                    "type":"tool_use","id":"t1","name":"bash","input":{}
                }}),
                &tx,
            )
            .unwrap();
            let mut delta = json!({"type":"input_json_delta"});
            if let Some(partial) = partial {
                delta["partial_json"] = partial;
            }
            let error = a
                .event(
                    &json!({"type":"content_block_delta","index":0,"delta":delta}),
                    &tx,
                )
                .unwrap_err();
            assert!(
                error.to_string().contains("expected string partial_json"),
                "{error}"
            );
        }
    }

    #[test]
    fn unsigned_thinking_keeps_its_text_unreplayable_and_empty_is_dropped() {
        let (tx, mut rx) = bruh_core::event::channel();
        let mut a = started_accumulator(&tx);
        for event in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hm"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_stop","index":1}),
        ] {
            a.event(&event, &tx).unwrap();
        }
        assert_eq!(a.items.len(), 1);
        assert!(
            matches!(&a.items[0], Item::Reasoning { text, opaque: None } if text == "hm"),
            "{:?}",
            a.items
        );
        // Each unsigned block is said once, as a notice a frontend shows.
        let notices = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|event| matches!(event, Event::Notice { source, message } if source == PROVIDER && message.contains("without a signature")))
            .count();
        assert_eq!(notices, 2);
    }

    #[test]
    fn redacted_thinking_becomes_a_reasoning_item_only_when_stopped() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut a = started_accumulator(&tx);
        a.event(&json!({"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"blob"}}), &tx).unwrap();
        assert!(a.items.is_empty());
        a.event(&json!({"type":"content_block_stop","index":0}), &tx)
            .unwrap();
        assert_eq!(a.items.len(), 1);
        assert!(
            matches!(&a.items[0], Item::Reasoning { opaque: Some(o), .. } if o.value["data"] == "blob")
        );
    }

    #[test]
    fn error_event_produces_an_err() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut a = Accumulator::new(MODEL);
        let err = a
            .event(
                &json!({"type":"error","error":{"type":"rate_limit_error","message":"rate limit"}}),
                &tx,
            )
            .unwrap_err();
        assert!(err.to_string().contains("rate limit"), "{err}");
    }

    #[test]
    fn a_completed_response_with_no_output_reports_its_bounded_wire_shape() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut a = Accumulator::new(MODEL);
        for event in [
            message_start(json!({"id":"msg_empty","usage":{
                "input_tokens":4,"cache_creation_input_tokens":393698,"output_tokens":1
            }})),
            json!({"type":"content_block_start","index":0,"content_block":{
                "type":"future_server_block","private":"not logged"
            }}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{
                "stop_reason":"end_turn","stop_details":{"type":"context_limit"}
            },"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ] {
            a.event(&event, &tx).unwrap();
        }

        let error = match a.finish() {
            Err(error) => error,
            Ok(_) => panic!("empty response was accepted"),
        };
        let said = error.to_string();
        assert!(said.contains("response msg_empty"), "{said}");
        assert!(said.contains("completed without usable output"), "{said}");
        assert!(said.contains("stop reason: end_turn"), "{said}");
        assert!(said.contains("context_limit"), "{said}");
        assert!(said.contains("393702 input tokens"), "{said}");
        assert!(said.contains("future_server_block=1"), "{said}");
        assert!(!said.contains("not logged"), "{said}");
        let measured = error
            .downcast_ref::<ResponseFailure>()
            .expect("usage-bearing failures remain typed");
        assert_eq!(measured.usage().input, 393_702);
        assert!(!measured.is_silent(), "the server qualified this stop");
    }

    /// The wire shape of the live failure: the model answered a delegated
    /// reply with an end_turn and no content blocks at all.
    #[test]
    fn an_empty_end_turn_is_the_model_saying_nothing() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut a = Accumulator::new(MODEL);
        for event in [
            message_start(json!({"id":"msg_silent","usage":{
                "input_tokens":4,"cache_read_input_tokens":58761,
                "cache_creation_input_tokens":141,"output_tokens":2
            }})),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_details":null},
                "usage":{"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ] {
            a.event(&event, &tx).unwrap();
        }

        let error = match a.finish() {
            Err(error) => error,
            Ok(_) => panic!("empty response was accepted"),
        };
        let said = error.to_string();
        assert!(said.contains("completed without usable output"), "{said}");
        assert!(said.contains("content block types: none"), "{said}");
        let failure = error
            .downcast_ref::<ResponseFailure>()
            .expect("usage-bearing failures remain typed");
        assert!(failure.is_silent(), "{said}");
        assert_eq!(failure.usage().input, 58_906);
        assert_eq!(failure.usage().output, 2);
    }

    #[test]
    fn a_thinking_only_response_is_not_a_success() {
        // Seen live: signed thinking, then end_turn with nothing after it.
        let (tx, _rx) = bruh_core::event::channel();
        let mut a = Accumulator::new(MODEL);
        for event in [
            message_start(json!({"id":"msg_think","usage":{
                "input_tokens":2,"cache_read_input_tokens":525851,"output_tokens":1
            }})),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},
                "usage":{"output_tokens":1229,"output_tokens_details":{"thinking_tokens":1228}}}),
            json!({"type":"message_stop"}),
        ] {
            a.event(&event, &tx).unwrap();
        }

        let error = match a.finish() {
            Err(error) => error,
            Ok(_) => panic!("thinking-only response was accepted"),
        };
        let said = error.to_string();
        assert!(said.contains("completed without usable output"), "{said}");
        assert!(said.contains("stop reason: end_turn"), "{said}");
        assert!(said.contains("thinking=1"), "{said}");
        let measured = error
            .downcast_ref::<ResponseFailure>()
            .expect("usage-bearing failures remain typed");
        assert_eq!(measured.usage().reasoning, 1228);
        assert!(measured.is_silent(), "thought, then said nothing");
    }

    #[test]
    fn a_stream_without_message_stop_is_not_a_success() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut a = Accumulator::new(MODEL);
        a.event(
            &message_start(json!({"id":"msg_cut","usage":{
                "input_tokens":12
            }})),
            &tx,
        )
        .unwrap();

        let error = match a.finish() {
            Err(error) => error,
            Ok(_) => panic!("unterminated response was accepted"),
        };
        assert!(
            error.to_string().contains("ended before message_stop"),
            "{error}"
        );
    }

    #[test]
    fn unknown_events_are_ignored() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut a = Accumulator::new(MODEL);
        a.event(&json!({"type":"ping"}), &tx).unwrap();
        a.event(&json!({"type":"future_event","unknown": true}), &tx)
            .unwrap();
        assert!(a.items.is_empty());
    }

    #[test]
    fn foreign_thinking_is_demoted_to_bare_prose() {
        // Deliberately not wrapped in <thinking> tags: Anthropic's
        // reasoning_extraction classifier reads a wrapped chain-of-thought as
        // replayed model output and refuses or leaks it.
        let msgs = messages_m(&[Item::Reasoning {
            text: "earlier thought".into(),
            opaque: Some(Opaque::new(
                "openai-compat",
                "gpt-5.6-sol",
                json!({ "type": "reasoning", "encrypted_content": "blob" }),
            )),
        }]);

        let wire = serde_json::to_string(&msgs).unwrap();
        assert!(wire.contains("earlier thought"), "{wire}");
        assert!(
            !wire.contains("encrypted_content"),
            "foreign blob reached the wire: {wire}"
        );
        assert!(
            !wire.contains("thinking"),
            "demoted prose was tagged: {wire}"
        );
        assert!(!wire.contains("&lt;think"), "{wire}");
    }

    #[test]
    fn malformed_own_thinking_is_demoted_without_replaying_the_blob() {
        for block in [
            json!({"type":"thinking"}),
            json!({"type":"thinking","thinking":"t","signature":42}),
            json!({"type":"thinking","thinking":null,"signature":"s"}),
            json!({"type":"redacted_thinking"}),
            json!({"type":"redacted_thinking","data":[]}),
        ] {
            let msgs = messages_m(&[Item::Reasoning {
                text: "fallback \n".into(),
                opaque: Some(Opaque::new(PROVIDER, MODEL, block)),
            }]);
            assert_eq!(
                strip_cache_control(&msgs[0]["content"][0]),
                json!({
                    "type":"text","text":"fallback"
                })
            );
        }
    }

    #[test]
    fn model_switch_demotes_thinking_and_trims_only_the_synthesized_prose() {
        let items = [Item::Reasoning {
            text: "  fallback \n".into(),
            opaque: Some(Opaque::new(
                PROVIDER,
                MODEL,
                json!({
                    "type":"thinking","thinking":"signed \n","signature":"sig \n"
                }),
            )),
        }];
        let switched = messages(&items, "another-model");
        assert_eq!(
            strip_cache_control(&switched[0]["content"][0]),
            json!({
                "type":"text","text":"  fallback"
            })
        );
        let original = messages_m(&items);
        assert_eq!(original[0]["content"][0]["thinking"], "signed \n");
        assert_eq!(original[0]["content"][0]["signature"], "sig \n");
        assert!(
            messages_m(&[Item::Reasoning {
                text: " \n".into(),
                opaque: None
            }])
            .is_empty()
        );
    }

    #[test]
    fn our_own_thinking_goes_back_byte_for_byte() {
        // The signature covers the exact bytes. Normalising, trimming, or
        // re-encoding any of this is a 400.
        let block = json!({ "type": "thinking", "thinking": "raw  text \n", "signature": "sig" });
        let msgs = messages_m(&[Item::Reasoning {
            text: "summary that must not be used".into(),
            opaque: Some(Opaque::new(PROVIDER, MODEL, block.clone())),
        }]);

        assert_eq!(strip_cache_control(&msgs[0]["content"][0]), block);
    }

    #[test]
    fn redacted_thinking_survives_the_shape_check() {
        // Filtering on type == "thinking" alone silently drops these and breaks
        // the multi-turn protocol — Anthropic calls this out by name.
        let block = json!({ "type": "redacted_thinking", "data": "opaque" });
        let msgs = messages_m(&[Item::Reasoning {
            text: String::new(),
            opaque: Some(Opaque::new(PROVIDER, MODEL, block.clone())),
        }]);

        assert_eq!(strip_cache_control(&msgs[0]["content"][0]), block);
    }

    #[test]
    fn cache_creation_tokens_are_included_in_input_total() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut a = Accumulator::new(MODEL);
        // message_start: 10 raw input + 5 cache_read + 3 cache_creation = 18 total input
        a.event(
            &message_start(json!({"usage":{
                "input_tokens": 10,
                "cache_read_input_tokens": 5,
                "cache_creation_input_tokens": 3,
                "output_tokens": 0
            }})),
            &tx,
        )
        .unwrap();
        assert_eq!(a.usage.input, 18);
        assert_eq!(a.usage.cached_input, 5);
        // Summed into the total and also kept: cache writes are the expensive
        // ones and disappearing them loses the only record of what they cost.
        assert_eq!(a.usage.cache_write, 3);
        assert_eq!(a.usage.fresh_input(), 10);
    }

    #[test]
    fn a_recorded_stream_finishes_at_message_stop() {
        let (acc, _rx) = replay(THINKING_TOOL_CALL);
        let response = acc.finish().unwrap();

        assert_eq!(response.items.len(), 3);
        assert_eq!(response.usage.input, 643);
    }

    #[test]
    fn a_recorded_thinking_stream_reports_what_it_thought_with() {
        let (acc, _rx) = replay(THINKING_TOOL_CALL);

        // 179 output tokens billed, 103 of them spent thinking. The count rides
        // the final `message_delta` and nothing else, so an accumulator that
        // reads usage but not that field reports every thinking turn as
        // `reasoning: 0` — which is exactly what a model that did not think
        // reports, and the reason this went unnoticed.
        assert_eq!(acc.usage.input, 643);
        assert_eq!(acc.usage.output, 179);
        assert_eq!(acc.usage.reasoning, 103);
    }

    #[test]
    fn a_recorded_stream_yields_signed_thinking_then_prose_then_the_call() {
        let (acc, _rx) = replay(THINKING_TOOL_CALL);

        assert_eq!(acc.items.len(), 3, "{:?}", acc.items);
        match &acc.items[0] {
            Item::Reasoning {
                opaque: Some(o), ..
            } => {
                // Unsigned thinking is unreplayable: the next request 400s.
                assert!(!o.value["signature"].as_str().unwrap_or("").is_empty());
                assert!(o.value["thinking"].as_str().unwrap_or("").contains("391"));
            }
            other => panic!("expected reasoning first, got {other:?}"),
        }
        assert!(matches!(&acc.items[1], Item::Message { text, .. } if text.contains("391")));
        assert!(
            matches!(&acc.items[2], Item::ToolCall { name, args, .. } if name == "bash" && args.contains("pwd"))
        );
    }

    #[test]
    fn recorded_usage_satisfies_the_input_contract() {
        let (acc, _rx) = replay(THINKING_TOOL_CALL);
        bruh_core::item::assert_usage_contract("recorded thinking stream", &acc.usage);

        // The one recorded stream is a cold, uncached turn. These are the cache
        // shapes the same endpoint sends, replayed through the same
        // accumulator: a fully cached turn, and one that both reads and writes.
        for (what, usage) in [
            (
                "cache read",
                json!({
                    "input_tokens": 12, "cache_read_input_tokens": 65_488, "output_tokens": 40
                }),
            ),
            (
                "cache read and write",
                json!({
                    "input_tokens": 12, "cache_read_input_tokens": 60_000,
                    "cache_creation_input_tokens": 5_488, "output_tokens": 40
                }),
            ),
        ] {
            let (tx, _rx) = bruh_core::event::channel();
            let mut a = Accumulator::new(MODEL);
            a.event(&message_start(json!({"usage": usage})), &tx)
                .unwrap();
            bruh_core::item::assert_usage_contract(what, &a.usage);
        }
    }

    #[test]
    fn message_delta_updates_output_without_clobbering_input() {
        let (tx, _rx) = bruh_core::event::channel();
        let mut a = Accumulator::new(MODEL);
        a.event(
            &message_start(json!({"usage":{"input_tokens":10,"cache_read_input_tokens":2}})),
            &tx,
        )
        .unwrap();
        a.event(
            &json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":20}}),
            &tx,
        )
        .unwrap();
        assert_eq!(a.usage.input, 12);
        assert_eq!(a.usage.output, 20);
    }

    #[test]
    fn non_object_tool_call_arguments_replay_as_empty_object() {
        for raw in ["", "not json", "null", "[]", "1", "\"x\"", "true"] {
            let body = request_body(
                &Request {
                    conversation_id: None,
                    output: Default::default(),
                    model: MODEL,
                    effort: None,
                    system: "",
                    items: &[Item::ToolCall {
                        id: "c1".into(),
                        name: "read".into(),
                        args: raw.into(),
                        opaque: None,
                    }],
                    tools: &[],
                },
                Thinking::Adaptive,
                1000,
            );
            assert_eq!(
                body["messages"][0]["content"][0]["input"],
                json!({}),
                "{raw}"
            );
        }
    }
}
