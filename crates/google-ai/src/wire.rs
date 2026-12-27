//! The Gemini Interactions API: stateless streamed turns.
//!
//! Every request resends the full ordered step history with `store: false`.
//! Gemini signs its reasoning in `thought` steps; those replay verbatim, in the
//! position Gemini produced them, ahead of the call or output they sign.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bruh_core::event::{Event, EventTx};
use bruh_core::item::{Item, Opaque, Role, Usage, short_hash};
use bruh_core::provider::{
    Interrupted, Request, ToolChoice, tool_names, valid_wire_identifier, wire_tool_name,
};
use serde_json::{Map, Value, json};

/// The plan's per-user quota method. The standard `/interactions` method
/// rejects per-user quota tokens (403 ACCESS_TOKEN_SCOPE_INSUFFICIENT).
pub const PLAN_PATH: &str = "/interactions:createPerUserQuota";
/// The standard method, for a Gemini API key.
pub const API_KEY_PATH: &str = "/interactions";
/// Gemini's validator-skip sentinel for a call with no signed thought ahead of it.
pub const SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

/// Whether `signature` is well-formed base64, the only form Google accepts back.
pub fn valid_signature(signature: &str) -> bool {
    !signature.is_empty()
        && signature.len().is_multiple_of(4)
        && signature
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

pub(crate) fn wire_id(id: &str) -> String {
    if valid_wire_identifier(id) {
        id.to_string()
    } else {
        format!("call_{}", short_hash(id))
    }
}

pub(crate) fn signature_of<'a>(item: &'a Item, provider: &str, model: &str) -> Option<&'a str> {
    item.own_opaque(provider, model)
        .and_then(|value| value["signature"].as_str())
        .filter(|signature| valid_signature(signature))
}

/// The request body for one turn. `thinking_level` is the wire level, already
/// checked against the model; `None` leaves the server's default. `summaries`
/// asks for thought summaries, which are off by default.
pub fn request_body(
    req: &Request<'_>,
    provider: &str,
    thinking_level: Option<&str>,
    summaries: bool,
) -> Value {
    let mut body = json!({
        "model": req.model,
        "store": false,
        "stream": true,
        "input": input_steps(req.items, provider, req.model),
    });
    if !req.system.trim().is_empty() {
        body["system_instruction"] = json!(req.system);
    }
    let mut config = Map::new();
    if let Some(level) = thinking_level {
        config.insert("thinking_level".into(), json!(level));
    }
    if summaries {
        config.insert("thinking_summaries".into(), json!("auto"));
    }
    if !req.tools.is_empty() {
        body["tools"] = Value::Array(
            req.tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "name": wire_tool_name(&tool.name),
                        "description": tool.description,
                        "parameters": parameters(&tool.parameters),
                    })
                })
                .collect(),
        );
        if req.output.tool_choice == ToolChoice::None {
            config.insert("tool_choice".into(), json!("none"));
        }
    }
    body["generation_config"] = Value::Object(config);
    body
}

/// Neutral history to Interactions steps.
///
/// This model's own signed thoughts replay as `thought` steps; other models'
/// reasoning degrades to prose. A function call with no signed thought ahead
/// of it in its turn (a foreign call, or one whose thought was lost) carries
/// the validator-skip sentinel: Gemini rejects an unsigned call outright.
pub fn input_steps(items: &[Item], provider: &str, model: &str) -> Vec<Value> {
    let mut steps = Vec::new();
    let mut call_names: HashMap<String, String> = HashMap::new();
    let mut signed = false;
    for item in items {
        match item {
            Item::Message {
                role: Role::User,
                text,
                ..
            } => {
                signed = false;
                if !text.trim().is_empty() {
                    steps.push(json!({
                        "type": "user_input",
                        "content": [{ "type": "text", "text": text }],
                    }));
                }
            }
            Item::Message {
                role: Role::Assistant,
                text,
                ..
            } => {
                if !text.trim().is_empty() {
                    steps.push(json!({
                        "type": "model_output",
                        "content": [{ "type": "text", "text": text }],
                    }));
                }
            }
            Item::Reasoning { text, opaque } => {
                let mine = opaque.as_ref().is_some_and(|o| o.is_mine(provider, model));
                if let Some(signature) = signature_of(item, provider, model) {
                    signed = true;
                    let mut step = json!({ "type": "thought", "signature": signature });
                    if !text.trim().is_empty() {
                        step["summary"] = json!([{ "type": "text", "text": text }]);
                    }
                    steps.push(step);
                } else if !mine && !text.trim().is_empty() {
                    // Another model's reasoning is still context.
                    steps.push(json!({
                        "type": "model_output",
                        "content": [{ "type": "text", "text": text }],
                    }));
                }
            }
            Item::ToolCall { id, name, args, .. } => {
                let id = wire_id(id);
                let name = wire_tool_name(name);
                call_names.insert(id.clone(), name.clone());
                let arguments = serde_json::from_str::<Value>(args)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                let mut step = json!({
                    "type": "function_call",
                    "id": id,
                    "name": name,
                    "arguments": arguments,
                });
                match signature_of(item, provider, model) {
                    Some(signature) => step["signature"] = json!(signature),
                    None if !signed => step["signature"] = json!(SKIP_THOUGHT_SIGNATURE),
                    None => {}
                }
                steps.push(step);
            }
            Item::ToolResult {
                id,
                output,
                is_error,
                images,
                ..
            } => {
                signed = false;
                let call_id = wire_id(id);
                // Matched by name; an orphan cannot be expressed.
                let Some(name) = call_names.get(&call_id) else {
                    continue;
                };
                let result = if images.is_empty() {
                    json!(output)
                } else {
                    let mut parts = Vec::new();
                    if !output.is_empty() {
                        parts.push(json!({ "type": "text", "text": output }));
                    }
                    for image in images {
                        parts.push(json!({
                            "type": "image",
                            "mime_type": image.media_type,
                            "data": image.data,
                        }));
                    }
                    Value::Array(parts)
                };
                steps.push(json!({
                    "type": "function_result",
                    "call_id": call_id,
                    "name": name,
                    "result": result,
                    "is_error": is_error,
                }));
            }
        }
    }
    steps
}

/// Keywords Gemini's function-declaration schema does not take.
const UNSUPPORTED_SCHEMA_KEYS: &[&str] = &[
    "$schema",
    "$id",
    "$comment",
    "$anchor",
    "$defs",
    "definitions",
    "additionalProperties",
    "patternProperties",
    "unevaluatedProperties",
    "unevaluatedItems",
    "propertyNames",
    "dependentSchemas",
    "dependentRequired",
    "if",
    "then",
    "else",
    "not",
    "contentEncoding",
    "contentMediaType",
    "examples",
];

/// Project a tool's JSON Schema onto what Gemini's function declarations take:
/// local `$ref`s inlined, `const` as a one-value `enum`, `["T", "null"]` as
/// `T` with `nullable`, string-only enums, objects with `properties`.
/// Only ever widens what the schema accepts; local validation stays exact.
pub fn parameters(schema: &Value) -> Value {
    let definitions = schema
        .get("$defs")
        .or_else(|| schema.get("definitions"))
        .cloned()
        .unwrap_or(Value::Null);
    normalize(schema, &definitions, 0)
}

fn normalize(schema: &Value, definitions: &Value, depth: usize) -> Value {
    let Some(object) = schema.as_object() else {
        return json!({});
    };
    if depth > 32 {
        return json!({});
    }
    if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
        let name = reference
            .strip_prefix("#/$defs/")
            .or_else(|| reference.strip_prefix("#/definitions/"));
        return match name.and_then(|name| definitions.get(name)) {
            Some(target) => normalize(target, definitions, depth + 1),
            None => json!({}),
        };
    }
    let mut out = Map::new();
    for (key, value) in object {
        if UNSUPPORTED_SCHEMA_KEYS.contains(&key.as_str()) {
            continue;
        }
        match key.as_str() {
            "properties" => {
                let properties = value
                    .as_object()
                    .map(|properties| {
                        properties
                            .iter()
                            .map(|(name, schema)| {
                                (name.clone(), normalize(schema, definitions, depth + 1))
                            })
                            .collect::<Map<_, _>>()
                    })
                    .unwrap_or_default();
                out.insert(key.clone(), Value::Object(properties));
            }
            "items" => {
                out.insert(key.clone(), normalize(value, definitions, depth + 1));
            }
            "anyOf" | "oneOf" | "allOf" => {
                let branches = value
                    .as_array()
                    .map(|branches| {
                        branches
                            .iter()
                            .map(|branch| normalize(branch, definitions, depth + 1))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let key = if key == "oneOf" {
                    "anyOf"
                } else {
                    key.as_str()
                };
                out.insert(key.into(), Value::Array(branches));
            }
            "const" => {
                if let Some(text) = value.as_str() {
                    out.insert("enum".into(), json!([text]));
                }
            }
            "enum" => {
                if let Some(values) = value.as_array()
                    && values.iter().all(Value::is_string)
                {
                    out.insert(key.clone(), value.clone());
                }
            }
            "type" => match value {
                Value::Array(types) => {
                    let concrete: Vec<&Value> = types
                        .iter()
                        .filter(|t| t.as_str() != Some("null"))
                        .collect();
                    if concrete.len() < types.len() {
                        out.insert("nullable".into(), json!(true));
                    }
                    match concrete.as_slice() {
                        [] => {}
                        [single] => {
                            out.insert("type".into(), (*single).clone());
                        }
                        many => {
                            out.insert(
                                "anyOf".into(),
                                Value::Array(many.iter().map(|t| json!({ "type": t })).collect()),
                            );
                        }
                    }
                }
                other => {
                    out.insert(key.clone(), other.clone());
                }
            },
            _ => {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    if out.get("type").and_then(Value::as_str) == Some("object") && !out.contains_key("properties")
    {
        out.insert("properties".into(), json!({}));
    }
    if out.contains_key("enum") && !out.contains_key("type") {
        out.insert("type".into(), json!("string"));
    }
    Value::Object(out)
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// `{"error":{message,code,details}}`, from a JSON body (or the one-element
/// array 401s and gateway 403s use) or from an SSE `event: error` frame.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ApiError {
    pub message: Option<String>,
    pub code: Option<String>,
    /// `google.rpc.ErrorInfo.reason`, e.g. `SERVICE_DISABLED`.
    pub reason: Option<String>,
    /// Allowance of the per-day `google.rpc.QuotaFailure` violation; `0` means
    /// the plan does not serve the model.
    pub per_day_limit: Option<f64>,
}

pub fn parse_error_body(body: &str) -> Option<ApiError> {
    let mut candidates = vec![body.trim()];
    candidates.extend(
        body.lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim),
    );
    for candidate in candidates {
        let Ok(parsed) = serde_json::from_str::<Value>(candidate) else {
            continue;
        };
        let status = match &parsed {
            Value::Array(items) => items.first().cloned().unwrap_or(Value::Null),
            other => other.clone(),
        };
        let Some(error) = status.get("error").and_then(Value::as_object) else {
            continue;
        };
        let code = match error.get("code") {
            Some(Value::String(code)) => Some(code.clone()),
            Some(Value::Number(code)) => Some(code.to_string()),
            _ => None,
        };
        let details: Vec<&Value> = error
            .get("details")
            .and_then(Value::as_array)
            .map(|details| details.iter().filter(|d| d.is_object()).collect())
            .unwrap_or_default();
        let typed = |suffix: &str| {
            details.iter().copied().find(|d| {
                d.get("@type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.ends_with(suffix))
            })
        };
        let reason = typed("google.rpc.ErrorInfo")
            .or_else(|| details.iter().copied().find(|d| d["reason"].is_string()))
            .and_then(|info| info["reason"].as_str())
            .map(str::to_string);
        let per_day_limit = typed("google.rpc.QuotaFailure")
            .and_then(|failure| failure["violations"].as_array())
            .and_then(|violations| {
                violations.iter().find(|v| {
                    v["quotaId"]
                        .as_str()
                        .is_some_and(|id| id.contains("PerDay"))
                })
            })
            .and_then(|violation| match &violation["quotaValue"] {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.trim().parse::<f64>().ok(),
                _ => None,
            });
        return Some(ApiError {
            message: error
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string),
            code,
            reason,
            per_day_limit,
        });
    }
    None
}

/// What a refused request means for this provider.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub message: String,
    pub retryable: bool,
    pub retry_after: Option<Duration>,
    /// The grant lacks the plan scope: only re-consent heals it.
    pub scope_insufficient: bool,
    /// A daily cap on this model's pool, with the reset when Google said.
    pub daily_cap: Option<Option<Duration>>,
    /// Google is still provisioning the user's project; retry shortly.
    pub propagating: bool,
    /// 401 `CREDENTIALS_MISSING`: the endpoint did not recognise the
    /// `Authorization` scheme. The grant is fine; no refresh, no new sign-in.
    pub scheme_refused: bool,
}

const GOOGLE_AI_PLANS_URL: &str = "https://one.google.com/ai";
const API_KEY_HINT: &str = "use a Gemini API key (provider type `gemini`)";
/// Server retry advice longer than this is a limit to report, not wait out.
const MAX_RETRY_ADVICE: Duration = Duration::from_secs(300);

fn contains(haystack: &str, needle: &str) -> bool {
    haystack.to_ascii_lowercase().contains(needle)
}

pub fn is_daily_cap_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("tokens per day")
        || lower.contains("requests per day")
        || (lower.contains("reached today's") && lower.contains("limit"))
}

/// `retry in 5h18m24s` / `retry in 30.5s` from Google's error text.
pub fn retry_in(text: &str) -> Option<Duration> {
    let lower = text.to_ascii_lowercase();
    let rest = &lower[lower.find("retry in ")? + "retry in ".len()..];
    let mut total = 0.0_f64;
    let mut number = String::new();
    let mut chars = rest.chars().peekable();
    let mut any = false;
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            number.push(c);
            continue;
        }
        let value: f64 = match number.parse() {
            Ok(value) => value,
            Err(_) => break,
        };
        number.clear();
        let seconds = match c {
            'h' => value * 3600.0,
            'm' if chars.peek() == Some(&'s') => {
                chars.next();
                value / 1000.0
            }
            'm' => value * 60.0,
            's' => value,
            _ => break,
        };
        total += seconds;
        any = true;
    }
    any.then(|| Duration::from_secs_f64(total))
}

pub fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    let (h, m) = (secs / 3600, (secs % 3600) / 60);
    match (h, m) {
        (0, 0) => format!("{secs}s"),
        (0, m) => format!("{m}m"),
        (h, m) => format!("{h}h{m}m"),
    }
}

/// Classify a non-2xx answer. Plan-only copy (scope, plan, client) applies to
/// the sign-in; an API key gets Google's own text.
pub fn classify(
    status: u16,
    body: &str,
    retry_after: Option<Duration>,
    model: &str,
    plan: bool,
) -> Refusal {
    let error = parse_error_body(body);
    let detail = error
        .as_ref()
        .and_then(|e| e.message.as_deref())
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| body.trim());
    let detail: String = if detail.is_empty() {
        "Unknown error".into()
    } else {
        detail.chars().take(600).collect()
    };
    let reason = error.as_ref().and_then(|e| e.reason.as_deref());
    let per_day = error.as_ref().and_then(|e| e.per_day_limit);
    let refusal = |message: String| Refusal {
        message,
        retryable: false,
        retry_after: None,
        scope_insufficient: false,
        daily_cap: None,
        propagating: false,
        scheme_refused: false,
    };

    if status == 429 && (per_day.is_some() || is_daily_cap_text(&detail)) {
        let zero = per_day == Some(0.0)
            || contains(&detail, "limit: 0 tokens per day")
            || contains(&detail, "limit: 0 requests per day")
            || (contains(&detail, "upgrade your tier")
                && !contains(&detail, "retry in")
                && retry_after.is_none());
        if zero {
            return refusal(format!(
                "Model {model} is not available on your per-user quota: your account has no daily allowance for it. \
Switch to another Gemini model or {API_KEY_HINT}."
            ));
        }
        let reset = retry_in(&detail).or(retry_after);
        let when = reset
            .filter(|reset| !reset.is_zero())
            .map(|reset| format!("; it resets in {}", format_duration(reset)))
            .unwrap_or_default();
        let mut refused = refusal(format!(
            "You've reached today's per-user quota limit for {model}{when}. Switch to another Gemini model, \
{API_KEY_HINT}, or wait for the daily reset."
        ));
        refused.daily_cap = Some(reset);
        return refused;
    }
    if plan && status == 401 && reason == Some("CREDENTIALS_MISSING") {
        let mut refused = refusal(format!(
            "Google did not accept this authentication scheme on this endpoint (401 CREDENTIALS_MISSING: {detail}); \
you stay signed in. Set this provider's `api_auth` (bearer or dpop) to the scheme the endpoint takes."
        ));
        refused.scheme_refused = true;
        return refused;
    }
    if plan
        && ((status == 404 && contains(&detail, "method not found"))
            || (status == 403
                && reason == Some("ACCESS_DENIED")
                && contains(&detail, "permission denied on the service")))
    {
        return refusal(crate::oauth::client_not_approved_message());
    }
    if plan
        && status == 403
        && (reason == Some("SERVICE_DISABLED")
            || contains(&detail, "oauth client is not authorized"))
    {
        return refusal(crate::oauth::client_disabled_message());
    }
    if plan
        && status == 403
        && (reason == Some("ACCESS_TOKEN_SCOPE_INSUFFICIENT")
            || contains(&detail, "insufficient authentication scopes"))
    {
        let mut refused = refusal(crate::oauth::plan_off_message());
        refused.scope_insufficient = true;
        return refused;
    }
    if status == 403
        && contains(
            &detail,
            "propagation of the new permission may take a few minutes",
        )
    {
        let mut refused = refusal(format!("Gemini API error (403): {detail}"));
        refused.propagating = true;
        return refused;
    }
    if plan && status == 403 && {
        let lower = detail.to_ascii_lowercase();
        lower.contains("requires an active google ai") && lower.contains("subscription")
    } {
        let url = detail
            .find("https://one.google.com/")
            .map(|at| {
                detail[at..]
                    .split_whitespace()
                    .next()
                    .unwrap_or(GOOGLE_AI_PLANS_URL)
                    .trim_end_matches(['.', ',', ')'])
                    .to_string()
            })
            .unwrap_or_else(|| GOOGLE_AI_PLANS_URL.into());
        return refusal(format!(
            "Using your Google AI Ultra plan in bruh requires an active Google AI Ultra subscription. \
Upgrade to Google AI Ultra at {url}, or {API_KEY_HINT}."
        ));
    }
    if status == 400
        && (contains(&detail, "location is not supported")
            || contains(&detail, "not available in your current location"))
    {
        return refusal(format!(
            "Gemini API access is not available in your region ({detail})"
        ));
    }
    let code = error
        .as_ref()
        .and_then(|e| e.code.as_deref())
        .filter(|code| *code != status.to_string())
        .map(|code| format!(" {code}"))
        .unwrap_or_default();
    let advice = retry_after.filter(|advice| *advice <= MAX_RETRY_ADVICE);
    let retryable = status == 408
        || status >= 500
        || (status == 429 && retry_after.is_none_or(|advice| advice <= MAX_RETRY_ADVICE));
    Refusal {
        message: format!("Gemini API error ({status}{code}): {detail}"),
        retryable,
        retry_after: advice,
        scope_insufficient: false,
        daily_cap: None,
        propagating: false,
        scheme_refused: false,
    }
}

// ---------------------------------------------------------------------------
// Stream
// ---------------------------------------------------------------------------

/// Both Gemini APIs can omit the argument object, but an explicitly supplied
/// non-object must never be treated as an empty argument object.
pub(crate) fn function_call_fields<'a>(
    call: &'a Value,
    args_key: &str,
    provider: &str,
) -> Result<(&'a str, Option<&'a Value>)> {
    let name = call["name"]
        .as_str()
        .filter(|name| !name.trim().is_empty())
        .with_context(|| format!("{provider}: malformed function_call: expected nonempty name"))?;
    let args = call.get(args_key);
    if args.is_some_and(|args| !args.is_object()) {
        bail!("{provider}: malformed function_call: expected object arguments");
    }
    Ok((name, args))
}

/// Compare completed calls: an Interactions replay may split the same JSON
/// across different deltas or write it with different whitespace.
pub(crate) fn deduplicate_tool_calls<T>(
    values: &mut Vec<T>,
    provider: &str,
    call: impl Fn(&T) -> Option<(&str, &str, &str)>,
    signature: impl Fn(&mut T) -> &mut Option<String>,
) -> Result<()> {
    fn nonempty_args(args: &str) -> &str {
        if args.trim().is_empty() { "{}" } else { args }
    }

    let mut seen = HashMap::new();
    let mut duplicates = Vec::new();
    for (index, value) in values.iter().enumerate() {
        let Some((id, name, args)) = call(value) else { continue };
        let args = nonempty_args(args);
        if let Some(&(first, prev_name, prev_args)) = seen.get(id) {
            let same_args = args == prev_args
                || serde_json::from_str::<Value>(args).ok()
                    .zip(serde_json::from_str::<Value>(prev_args).ok())
                    .is_some_and(|(a, b)| a == b);
            if name != prev_name || !same_args {
                anyhow::bail!("{provider}: conflicting reuse of function_call id {id:?}");
            }
            duplicates.push((index, first));
        } else {
            seen.insert(id, (index, name, args));
        }
    }
    if !duplicates.is_empty() {
        for &(duplicate, first) in &duplicates {
            let (before, replay) = values.split_at_mut(duplicate);
            let original = signature(&mut before[first]);
            let replayed = signature(&mut replay[0]);
            if !original.as_deref().is_some_and(valid_signature)
                && replayed.as_deref().is_some_and(valid_signature)
            {
                *original = replayed.take();
            }
        }
        let mut duplicates = duplicates.into_iter().map(|(index, _)| index).peekable();
        let mut index = 0;
        values.retain(|_| {
            let keep = duplicates.next_if_eq(&index).is_none();
            index += 1;
            keep
        });
    }
    Ok(())
}

enum Step {
    Thought {
        summary: String,
        signature: Option<String>,
    },
    Text(String),
    Call {
        id: String,
        name: String,
        args: String,
        signature: Option<String>,
    },
}

/// Folds Interactions stream events into items, step by step.
pub struct Fold {
    provider: String,
    model: String,
    names: BTreeMap<String, String>,
    steps: Vec<Step>,
    open: HashMap<i64, usize>,
    started: Instant,
    /// The nonce and count of the call ids this response minted.
    call_nonce: String,
    next_call: usize,
    /// The final `interaction.status`, once `interaction.completed` arrived.
    pub completed: Option<String>,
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
            steps: Vec::new(),
            open: HashMap::new(),
            started,
            call_nonce: crate::generate::call_nonce(req.model),
            next_call: 0,
            completed: None,
            usage: Usage::default(),
            measured_usage: false,
            malformed_call: None,
            ttft: None,
        }
    }

    fn progress(&mut self) {
        self.ttft.get_or_insert_with(|| self.started.elapsed());
    }

    pub fn event(&mut self, event: &Value, tx: &EventTx) -> Result<()> {
        self.event_for_accounting(event, tx)?;
        self.malformed_call.take().map_or(Ok(()), Err)
    }

    /// After a malformed call, keep reading only for final accounting.
    pub(crate) fn event_for_accounting(&mut self, event: &Value, tx: &EventTx) -> Result<()> {
        let index = event["index"].as_i64();
        match event["event_type"].as_str() {
            Some("step.start") if self.malformed_call.is_none() => {
                self.malformed_call = if let Some(index) = index {
                    self.start(index, &event["step"], tx).err()
                } else if event["step"]["type"] == "function_call" {
                    Some(anyhow::anyhow!("{}: malformed function_call: missing step index", self.provider))
                } else {
                    None
                };
            }
            Some("step.delta") if self.malformed_call.is_none() => {
                self.malformed_call = if let Some(index) = index {
                    self.delta(index, &event["delta"], tx).err()
                } else if event["delta"]["type"] == "arguments_delta" {
                    Some(anyhow::anyhow!("{}: malformed function_call: missing delta index", self.provider))
                } else {
                    None
                };
            }
            Some("step.stop") => {
                if let Some(index) = index {
                    self.open.remove(&index);
                }
            }
            Some("interaction.completed") => {
                self.open.clear();
                let interaction = &event["interaction"];
                self.completed = Some(
                    interaction["status"]
                        .as_str()
                        .unwrap_or("unknown")
                        .to_string(),
                );
                let usage = &interaction["usage"];
                if usage.is_object() {
                    self.usage = map_usage(usage);
                    self.measured_usage = ["total_tokens", "total_input_tokens", "total_output_tokens", "total_thought_tokens"]
                        .iter()
                        .any(|key| usage[key].is_u64());
                }
            }
            Some("error") => return Err(stream_error(&event["error"])),
            // interaction.created / interaction.status_update carry nothing.
            _ => {}
        }
        Ok(())
    }

    fn open_step(&mut self, index: i64, kind: &str, step: &Value) -> Result<Option<usize>> {
        let created = match kind {
            "thought" => Step::Thought {
                summary: String::new(),
                signature: None,
            },
            "model_output" => Step::Text(String::new()),
            "function_call" => {
                let (name, args) = function_call_fields(step, "arguments", &self.provider)?;
                let provided = step["id"].as_str().filter(|id| !id.is_empty());
                let name = name.to_string();
                let id = match provided {
                    Some(id) => id.to_string(),
                    _ => {
                        self.next_call += 1;
                        format!("call_{}_{}", self.call_nonce, self.next_call)
                    }
                };
                let args = args.filter(|a| a.as_object().is_some_and(|obj| !obj.is_empty()))
                    .map(Value::to_string)
                    .unwrap_or_default();
                if !args.is_empty() {
                    self.progress();
                }
                Step::Call {
                    id,
                    name,
                    args,
                    signature: None,
                }
            }
            // Server-side tool steps are never requested.
            _ => return Ok(None),
        };
        self.steps.push(created);
        let at = self.steps.len() - 1;
        self.open.insert(index, at);
        Ok(Some(at))
    }

    fn start(&mut self, index: i64, step: &Value, tx: &EventTx) -> Result<()> {
        if self.open.contains_key(&index) {
            return Ok(());
        }
        let kind = step["type"].as_str().unwrap_or_default();
        let Some(at) = self.open_step(index, kind, step)? else {
            return Ok(());
        };
        let signature = step["signature"].as_str().map(str::to_string);
        match &mut self.steps[at] {
            Step::Thought { signature: s, .. } => *s = signature,
            Step::Call { signature: s, .. } => *s = signature,
            Step::Text(_) => {}
        }
        let texts: Vec<String> = step[if kind == "thought" {
            "summary"
        } else {
            "content"
        }]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str().map(str::to_string))
        .collect();
        for text in texts {
            self.append(at, &text, tx);
        }
        Ok(())
    }

    fn append(&mut self, at: usize, text: &str, tx: &EventTx) {
        if text.is_empty() {
            return;
        }
        self.progress();
        match &mut self.steps[at] {
            Step::Thought { summary, .. } => {
                summary.push_str(text);
                let _ = tx.send(Event::ReasoningDelta(text.into()));
            }
            Step::Text(body) => {
                body.push_str(text);
                let _ = tx.send(Event::TextDelta(text.into()));
            }
            Step::Call { .. } => {}
        }
    }

    fn delta(&mut self, index: i64, delta: &Value, tx: &EventTx) -> Result<()> {
        let kind = delta["type"].as_str().unwrap_or_default();
        let at = match self.open.get(&index) {
            Some(at) => *at,
            None => {
                // A delta before its step.start: infer the step from the delta.
                let step_kind = match kind {
                    "text" => "model_output",
                    "arguments_delta" => bail!(
                        "{}: malformed function_call: arguments delta without an open call",
                        self.provider
                    ),
                    "thought_summary" | "thought_signature" => "thought",
                    _ => return Ok(()),
                };
                match self.open_step(index, step_kind, &Value::Null)? {
                    Some(at) => at,
                    None => return Ok(()),
                }
            }
        };
        match kind {
            "thought_summary" => {
                if matches!(self.steps[at], Step::Thought { .. })
                    && let Some(text) = delta["content"]["text"].as_str()
                {
                    self.append(at, text, tx);
                }
            }
            "thought_signature" => {
                if let Some(signature) = delta["signature"].as_str().filter(|s| !s.is_empty()) {
                    match &mut self.steps[at] {
                        Step::Thought { signature: s, .. } | Step::Call { signature: s, .. } => {
                            *s = Some(signature.into())
                        }
                        Step::Text(_) => {}
                    }
                }
            }
            "text" => {
                if matches!(self.steps[at], Step::Text(_))
                    && let Some(text) = delta["text"].as_str()
                {
                    self.append(at, text, tx);
                }
            }
            "arguments_delta" => {
                let part = delta["arguments"].as_str().with_context(|| {
                    format!("{}: malformed function_call: expected string arguments delta", self.provider)
                })?;
                let Step::Call { args, .. } = &mut self.steps[at] else {
                    bail!("{}: malformed function_call: arguments delta on a non-call step", self.provider);
                };
                if !part.is_empty() {
                    args.push_str(part);
                    self.progress();
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn deduplicate_calls(&mut self) -> Result<()> {
        deduplicate_tool_calls(
            &mut self.steps,
            &self.provider,
            |step| match step {
                Step::Call { id, name, args, .. } => Some((id, name, args)),
                _ => None,
            },
            |step| match step {
                Step::Call { signature, .. } => signature,
                _ => unreachable!("only call steps can be duplicates"),
            },
        )
    }

    pub fn has_tool_calls(&self) -> bool {
        self.steps.iter().any(|s| matches!(s, Step::Call { .. }))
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
        for step in self.steps {
            match step {
                Step::Thought { summary, signature } => {
                    if summary.is_empty() && signature.is_none() {
                        continue;
                    }
                    items.push(Item::Reasoning {
                        text: summary,
                        opaque: opaque(signature),
                    });
                }
                Step::Text(text) => {
                    if !text.is_empty() {
                        items.push(Item::Message {
                            role: Role::Assistant,
                            text,
                            origin: None,
                            opaque: None,
                        });
                    }
                }
                Step::Call {
                    id,
                    name,
                    args,
                    signature,
                } => {
                    let args = if args.trim().is_empty() {
                        "{}".to_string()
                    } else {
                        args
                    };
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

/// Interactions usage to bruh's: `input` is the whole prompt including the
/// cached part, `output` includes thinking.
pub fn map_usage(usage: &Value) -> Usage {
    let count = |key: &str| usage[key].as_u64().unwrap_or(0);
    let output = count("total_output_tokens");
    let thought = count("total_thought_tokens");
    let total = count("total_tokens");
    let input = match count("total_input_tokens") {
        0 => total.saturating_sub(output + thought),
        input => input,
    };
    Usage {
        input,
        cached_input: count("total_cached_tokens").min(input),
        cache_write: 0,
        output: output + thought,
        reasoning: thought,
    }
}

pub(crate) fn stream_error(error: &Value) -> anyhow::Error {
    let message = error["message"]
        .as_str()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or("unknown error");
    let code = match &error["code"] {
        Value::String(code) => format!(" ({code})"),
        Value::Number(code) => format!(" ({code})"),
        _ => String::new(),
    };
    let text = format!("Gemini stream error{code}: {message}");
    let status = error["code"].as_u64();
    let retryable = status.is_some_and(|s| s == 429 || s >= 500) || error["code"] == "unavailable";
    if retryable {
        anyhow::Error::new(Interrupted::new(
            "google-ai: stream interrupted",
            anyhow::anyhow!(text),
            true,
        ))
    } else {
        anyhow::anyhow!(text)
    }
}
