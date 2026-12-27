//! The neutral conversation model.
//!
//! Everything that crosses a boundary — provider, session file, UI — is a
//! sequence of `Item`. Providers translate their wire format into this and
//! back; nothing outside a provider crate is allowed to know what OpenAI or
//! Anthropic call things.

use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

/// A provider-minted blob that cannot be made neutral, tagged with who minted it.
///
/// OpenAI reasoning items carry `encrypted_content`, Anthropic thinking blocks
/// carry a `signature`, Gemini puts a `thoughtSignature` on function calls. Each
/// is meaningless to anyone else and each must go back verbatim to its author.
///
/// Tagged by **model**, not just provider: Anthropic's own instruction is to
/// strip thinking blocks when switching between *any two* models, Sonnet to Opus
/// included, because the blocks are tied to the model that produced them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Opaque {
    pub provider: String,
    pub model: String,
    pub value: serde_json::Value,
}

impl Opaque {
    pub fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
        value: serde_json::Value,
    ) -> Self {
        Opaque {
            provider: provider.into(),
            model: model.into(),
            value,
        }
    }

    /// Whether this blob may be replayed to the given target.
    pub fn is_mine(&self, provider: &str, model: &str) -> bool {
        self.provider == provider && self.model == model
    }
}

/// Why a tool result exists without a tool having reported one.
///
/// The distinction a UI needs is not "was this invented" but "might this have
/// touched the disk". A tool that never started is safe to retry; one that was
/// cut off halfway is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Synthetic {
    /// Certain it never started.
    NeverRan,
    /// It was dispatched, or we are reading a log and cannot know. Assume it
    /// changed something.
    MayHaveRun,
}

/// An image a tool produced, on its way to the model.
///
/// `data` is base64 because that is the shape every provider wants and the
/// shape producers such as browser screenshots and MCP image results already
/// hand over. Decoding here to re-encode at the wire would be work done twice
/// to arrive at the same string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    /// An IANA media type: `image/png`, `image/jpeg`.
    pub media_type: String,
    /// The bytes, base64-encoded. No `data:` prefix, no newlines.
    pub data: String,
}

/// Why a user-role message was not authored by a human.
///
/// An absent origin preserves legacy human input. This is journal/display
/// provenance only; providers translate the ordinary role and text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageOrigin {
    Runtime,
    Compaction,
    /// Non-human messaging from in-session agents, cross-session peers or
    /// external CLI sources. Implies neither tree ancestry nor an obligation
    /// to answer; producers mark requests versus informational notes/replies.
    /// Gates and compaction look past it for the human's request.
    Agent,
}

/// Shared authoritative tool-result text. Model history, journal records and
/// the remote transcript can refer to these bytes without copying them.
#[derive(Clone, Debug, Default)]
pub struct ResultBody(Option<Arc<Body>>);

#[derive(Clone, Debug, Default)]
struct Body {
    text: String,
    json_bytes: OnceLock<usize>,
}

impl ResultBody {
    pub fn as_str(&self) -> &str {
        self.0.as_ref().map_or("", |body| body.text.as_str())
    }

    /// Modify a derived view without changing other holders of this body.
    pub(crate) fn make_mut(&mut self) -> &mut String {
        let body = Arc::make_mut(self.0.get_or_insert_with(Default::default));
        body.json_bytes.take();
        &mut body.text
    }

    #[cfg(test)]
    pub(crate) fn cached_json_bytes(&self) -> Option<usize> {
        self.0
            .as_ref()
            .and_then(|body| body.json_bytes.get().copied())
    }

    /// JSON string size, including its quotes, computed once per payload.
    pub(crate) fn json_bytes(&self) -> usize {
        self.0
            .as_ref()
            .map_or(2, |body| *body.json_bytes.get_or_init(|| json_bytes(self)))
    }
}

#[cfg(test)]
#[test]
fn result_body_clones_share_bytes_until_changed_and_measure_their_current_text() {
    let body = ResultBody::from("line\n\"quotes\"\\\u{001f}→");
    let size = serde_json::to_vec(body.as_str()).unwrap().len();
    assert_eq!(body.json_bytes(), size);
    let mut derived = body.clone();
    assert!(std::ptr::eq(derived.as_str(), body.as_str()));
    derived.push('\n');
    assert_eq!(derived.cached_json_bytes(), None);
    assert_eq!(body.cached_json_bytes(), Some(size));
    assert_eq!(derived.json_bytes(), size + 2);
    assert_eq!(body.json_bytes(), size);
    derived.clear();
    assert_eq!(derived.json_bytes(), 2);
    assert_eq!(derived, ResultBody::default());
}

impl std::ops::Deref for ResultBody {
    type Target = String;

    fn deref(&self) -> &String {
        static EMPTY: String = String::new();
        self.0.as_ref().map_or(&EMPTY, |body| &body.text)
    }
}

impl std::ops::DerefMut for ResultBody {
    fn deref_mut(&mut self) -> &mut String {
        self.make_mut()
    }
}

impl From<String> for ResultBody {
    fn from(text: String) -> Self {
        Self((!text.is_empty()).then(|| {
            Arc::new(Body {
                text,
                json_bytes: OnceLock::new(),
            })
        }))
    }
}

impl From<ResultBody> for String {
    fn from(body: ResultBody) -> Self {
        body.0.map_or_else(String::new, |body| {
            Arc::try_unwrap(body).map_or_else(|shared| shared.text.clone(), |owned| owned.text)
        })
    }
}

impl From<&str> for ResultBody {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl PartialEq for ResultBody {
    fn eq(&self, other: &Self) -> bool {
        matches!((&self.0, &other.0), (Some(a), Some(b)) if Arc::ptr_eq(a, b))
            || self.as_str() == other.as_str()
    }
}

impl PartialEq<str> for ResultBody {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for ResultBody {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl std::fmt::Display for ResultBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_str().fmt(f)
    }
}

impl Serialize for ResultBody {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

pub(crate) fn json_bytes(value: &impl Serialize) -> usize {
    #[derive(Default)]
    struct Count(usize);
    impl Write for Count {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0 += data.len();
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count::default();
    serde_json::to_writer(&mut count, value).expect("conversation value serializes");
    count.0
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Item {
    /// Plain text from either side.
    ///
    /// Carries an `opaque` because assistant text is not always inert: OpenAI
    /// Responses messages have an `id` and a `phase`, and dropping `phase` makes
    /// a preamble get treated as a final answer. That is a correctness loss.
    Message {
        role: Role,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<MessageOrigin>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opaque: Option<Opaque>,
    },

    /// A thinking block. `text` is the human-readable summary and may be empty;
    /// `opaque` is the provider's own representation, kept verbatim so it can be
    /// handed back. Reasoning models lose the thread if their prior reasoning is
    /// dropped, and with server-side storage disabled this is the only copy.
    Reasoning {
        #[serde(default)]
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opaque: Option<Opaque>,
    },

    /// The model asking for a tool. `args` stays a string because that is what
    /// arrives on the wire, and re-serializing it risks changing it.
    ///
    /// `opaque` because Gemini hangs its `thoughtSignature` here rather than on
    /// a reasoning item; omitting it is a hard failure on Gemini 3.
    ToolCall {
        id: String,
        name: String,
        args: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opaque: Option<Opaque>,
    },

    ToolResult {
        id: String,
        output: ResultBody,
        /// Declares how to decode the one authoritative output body.
        #[serde(default, skip_serializing_if = "crate::tool::OutputKind::is_text")]
        output_kind: crate::tool::OutputKind,
        #[serde(default, skip_serializing_if = "crate::tool::ResultMetadata::is_empty")]
        metadata: crate::tool::ResultMetadata,
        /// Runtime timing, retained for display on resume. Absent in old logs
        /// and synthetic results; provider encoders do not send it to the model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elapsed: Option<std::time::Duration>,
        #[serde(default)]
        is_error: bool,
        /// Optional semantic presentation supplied by the tool. Rebuilt from
        /// the durable call and result on resume rather than serialized twice,
        /// or restored from the call's execution record when that keeps one
        /// (a script's, or a command's commits or test runs).
        #[serde(skip)]
        presentation: Option<crate::tool::ToolPresentation>,
        /// Set when nothing actually reported this result. `None` means a tool
        /// ran and this is what it said.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        synthetic: Option<Synthetic>,
        /// What the tool drew, for the providers that can carry it.
        ///
        /// Deliberately not serialized: a screenshot is a megabyte of base64,
        /// and the session log is read by humans and replayed by `--resume`,
        /// where a stale screenshot is worth less than the line it ruins. A
        /// tool that produces images says on disk where it put them, and that
        /// reference is what survives a resume.
        #[serde(skip)]
        images: Vec<Image>,
    },
}

// Decode the wire shape directly, without materializing a second JSON Value tree.
// This mirrors Item's field defaults and skipped transient fields; conversion moves
// the sole result body and validates its explicit encoding before accepting it.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum UncheckedItem {
    Message {
        role: Role,
        text: String,
        #[serde(default)]
        origin: Option<MessageOrigin>,
        #[serde(default)]
        opaque: Option<Opaque>,
    },
    Reasoning {
        #[serde(default)]
        text: String,
        #[serde(default)]
        opaque: Option<Opaque>,
    },
    ToolCall {
        id: String,
        name: String,
        args: String,
        #[serde(default)]
        opaque: Option<Opaque>,
    },
    ToolResult {
        id: String,
        output: String,
        #[serde(default)]
        output_kind: crate::tool::OutputKind,
        #[serde(default)]
        metadata: crate::tool::ResultMetadata,
        #[serde(default)]
        elapsed: Option<std::time::Duration>,
        #[serde(default)]
        is_error: bool,
        #[serde(default)]
        synthetic: Option<Synthetic>,
    },
}

impl<'de> Deserialize<'de> for Item {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match UncheckedItem::deserialize(deserializer)? {
            UncheckedItem::Message {
                role,
                text,
                origin,
                opaque,
            } => Self::Message {
                role,
                text,
                origin,
                opaque,
            },
            UncheckedItem::Reasoning { text, opaque } => Self::Reasoning { text, opaque },
            UncheckedItem::ToolCall {
                id,
                name,
                args,
                opaque,
            } => Self::ToolCall {
                id,
                name,
                args,
                opaque,
            },
            UncheckedItem::ToolResult {
                id,
                output,
                output_kind,
                metadata,
                elapsed,
                is_error,
                synthetic,
            } => {
                crate::tool::validate_result_body(output_kind, &output, &metadata)
                    .map_err(serde::de::Error::custom)?;
                Self::ToolResult {
                    id,
                    output: output.into(),
                    output_kind,
                    metadata,
                    elapsed,
                    is_error,
                    synthetic,
                    presentation: None,
                    images: Vec::new(),
                }
            }
        })
    }
}

impl Item {
    /// What the model or a tool produced, as opposed to input it was given.
    /// Durable execution counts only this as a turn's progress.
    pub fn is_progress(&self) -> bool {
        match self {
            Item::Message { role, .. } => *role == Role::Assistant,
            Item::Reasoning { .. } | Item::ToolCall { .. } | Item::ToolResult { .. } => true,
        }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self::user_from(text, None)
    }

    pub fn user_from(text: impl Into<String>, origin: Option<MessageOrigin>) -> Self {
        Item::Message {
            role: Role::User,
            text: text.into(),
            origin,
            opaque: None,
        }
    }

    pub fn is_human_input(&self) -> bool {
        matches!(
            self,
            Self::Message {
                role: Role::User,
                origin: None,
                ..
            }
        )
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Item::Message {
            role: Role::Assistant,
            text: text.into(),
            origin: None,
            opaque: None,
        }
    }

    pub fn opaque(&self) -> Option<&Opaque> {
        match self {
            Item::Message { opaque, .. }
            | Item::Reasoning { opaque, .. }
            | Item::ToolCall { opaque, .. } => opaque.as_ref(),
            Item::ToolResult { .. } => None,
        }
    }

    /// The blob's payload, but only if this target minted it.
    ///
    /// The single gate every provider goes through, so that reading a foreign
    /// blob is not something a provider can do by forgetting to check. Sniffing
    /// a blob's contents to work out whose it is — which is what the untagged
    /// version forced — broke replay in one direction and worked by accident in
    /// the other.
    pub fn own_opaque(&self, provider: &str, model: &str) -> Option<&serde_json::Value> {
        self.opaque()
            .filter(|o| o.is_mine(provider, model))
            .map(|o| &o.value)
    }
}

/// A short, stable, alphanumeric digest of a string.
///
/// For rewriting tool call ids into a target's accepted shape. FNV-1a because
/// the requirement is determinism and a bounded alphabet, not collision
/// resistance: a `tool_call` and its `tool_result` must land on the same id or
/// the pair is rejected, and that is all this has to guarantee.
pub fn short_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    let alphabet = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut out = String::with_capacity(13);
    while h > 0 {
        out.push(alphabet[(h % 36) as usize] as char);
        h /= 36;
    }
    if out.is_empty() {
        out.push('0');
    }
    out
}
/// Token counts for one provider round trip, exactly as measured.
///
/// Levels, not flows. `output` happens to be a flow, but `input` is the size of
/// the prompt at one instant, and a struct that adds both is a struct that
/// reports a 26-step turn as holding 700k tokens of context. Accumulating is
/// [`Cost`]'s job, which is why there is deliberately no `AddAssign` here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    /// Total prompt size, INCLUDING the cached and cache-write portions.
    ///
    /// Providers disagree about what their own `input_tokens` field counts —
    /// OpenAI means the whole prompt, Anthropic means only the part that missed
    /// the cache — so a provider whose API reports the pieces separately must
    /// add them up before assigning here. Everything downstream reads this as
    /// "how big is the context", and a provider that maps `input_tokens`
    /// straight through without checking reports 5k where the truth is 65k.
    pub input: u64,
    /// Subset of `input` served from the prompt cache, billed cheap.
    pub cached_input: u64,
    /// Subset of `input` written into the prompt cache, billed at a premium.
    pub cache_write: u64,
    pub output: u64,
    /// Subset of `output` spent thinking.
    ///
    /// Zero means the model did not think. Every backend reports this, each
    /// under its own name and on its own event, and a provider crate that does
    /// not go and find it reports a thinking model as `reasoning: 0` —
    /// indistinguishable from one that answered straight out. Not reporting is
    /// not a value: a provider that genuinely cannot get the number says so in
    /// `docs/specs/token-accounting.md` rather than leaving this at zero.
    pub reasoning: u64,
}

impl Usage {
    /// The part of the prompt that neither hit nor filled the cache — what the
    /// full input price applies to. Saturating because the three numbers come
    /// off a wire we do not control and a negative context helps nobody.
    pub fn fresh_input(&self) -> u64 {
        self.input
            .saturating_sub(self.cached_input.saturating_add(self.cache_write))
    }
}

/// What a run has cost so far.
///
/// The one place in the codebase where level-versus-flow is decided: every
/// field is a running total except `context`, which is the last prompt size
/// seen. Nobody downstream gets to make that call again.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Cost {
    pub steps: u32,
    pub fresh_input: u64,
    pub cached_input: u64,
    pub cache_write: u64,
    pub output: u64,
    /// The most recent `Usage::input`, assigned rather than summed. Summing
    /// prompt sizes answers no question anyone has: a turn does not accumulate
    /// context, it re-sends a growing one.
    pub context: u64,
}

impl Cost {
    /// Every whole prompt sent in this run, including cached and cache-write
    /// portions. This is cumulative spend; `context` remains the current level.
    pub fn input(&self) -> u64 {
        self.fresh_input
            .saturating_add(self.cached_input)
            .saturating_add(self.cache_write)
    }

    pub fn record(&mut self, u: Usage) {
        self.steps += 1;
        self.fresh_input = self.fresh_input.saturating_add(u.fresh_input());
        self.cached_input = self.cached_input.saturating_add(u.cached_input);
        self.cache_write = self.cache_write.saturating_add(u.cache_write);
        self.output = self.output.saturating_add(u.output);
        self.context = u.input;
    }

    /// Record interceptor-owned work without replacing the conversation's
    /// context level with the auxiliary prompt's unrelated size.
    pub fn record_auxiliary(&mut self, u: Usage) {
        let context = self.context;
        self.record(u);
        self.context = context;
    }
}

/// The [`Usage`] contract, as an assertion a provider crate can run over its
/// own recorded fixtures.
///
/// It lives here so there is one statement of what `input` means rather than
/// one per provider drifting apart. `#[doc(hidden)]`: test scaffolding that
/// happens to need to cross a crate boundary, not API.
#[doc(hidden)]
pub fn assert_usage_contract(what: &str, u: &Usage) {
    assert!(
        u.input > 0,
        "{what}: no input tokens at all — a real response was measured against an empty prompt?"
    );
    assert!(
        u.input >= u.cached_input.saturating_add(u.cache_write),
        "{what}: input ({}) is smaller than its own cached ({}) plus cache-write ({}) parts. \
         `input` is the WHOLE prompt; this provider mapped the fresh remainder into it.",
        u.input,
        u.cached_input,
        u.cache_write,
    );
    assert!(
        u.reasoning <= u.output,
        "{what}: reasoning ({}) exceeds output ({}), but it is a subset of it",
        u.reasoning,
        u.output,
    );
}

#[cfg(test)]
mod image_tests {
    use super::*;

    fn drawn() -> Item {
        Item::ToolResult {
            id: "c1".into(),
            output: "clicked (1, 2)".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            is_error: false,
            presentation: Some(crate::tool::ToolPresentation::Diff(crate::tool::Diff {
                added: 1,
                removed: 0,
                lines: vec![crate::tool::PresentationLine {
                    kind: crate::tool::PresentationKind::Added,
                    text: "large duplicate".into(),
                    line: Some(1),
                }],
                path: Some("a.rs".into()),
            })),
            synthetic: None,
            elapsed: None,
            images: vec![Image {
                media_type: "image/png".into(),
                data: "QUJD".into(),
            }],
        }
    }

    /// The log is read by humans and replayed by `--resume`. A megabyte of
    /// base64 per screenshot would ruin both, and a stale screenshot is worth
    /// less than the line it ruins — so the bytes are deliberately not written.
    #[test]
    fn images_never_reach_the_session_log() {
        let line = serde_json::to_string(&drawn()).unwrap();

        assert!(
            !line.contains("QUJD"),
            "the image was written to the log: {line}"
        );
        assert!(!line.contains("images"), "{line}");
        assert!(!line.contains("presentation"), "{line}");
        assert!(!line.contains("large duplicate"), "{line}");
        // What survives is the text, which is what names the file on disk.
        assert!(line.contains("clicked (1, 2)"));
    }

    #[test]
    fn a_result_read_back_from_a_log_has_no_images_and_is_otherwise_intact() {
        let line = serde_json::to_string(&drawn()).unwrap();
        let back: Item = serde_json::from_str(&line).unwrap();

        match back {
            Item::ToolResult {
                id,
                output,
                is_error,
                presentation,
                images,
                ..
            } => {
                assert_eq!(id, "c1");
                assert_eq!(output, "clicked (1, 2)");
                assert!(!is_error);
                assert!(presentation.is_none());
                assert!(images.is_empty());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn result_deserialization_validates_declared_body_not_text_contents() {
        for body in ["{}", "null", "{broken"] {
            let line =
                serde_json::json!({"type":"tool_result", "id":"c", "output":body}).to_string();
            assert!(serde_json::from_str::<Item>(&line).is_ok());
        }
        for line in [
            r#"{"type":"tool_result","id":"c","output":"{broken","output_kind":"json"}"#,
            r#"{"type":"tool_result","id":"c","output":"x","output_kind":"raw_text"}"#,
            r#"{"type":"tool_result","id":"c","output":"x","output_kind":"raw_text","metadata":{"read":{"path":"a","file_bytes":2,"total_lines":1,"start_line":1,"start_byte":0,"end_byte":2,"selected_end_byte":2,"truncated":false}}}"#,
        ] {
            assert!(serde_json::from_str::<Item>(line).is_err(), "{line}");
        }
    }

    #[test]
    fn typed_result_roundtrips_one_raw_body_and_metadata() {
        let content = "\u{feff}first\r\nlast";
        let mut result = drawn();
        let Item::ToolResult {
            output,
            output_kind,
            metadata,
            images,
            presentation,
            ..
        } = &mut result
        else {
            unreachable!();
        };
        *output = content.into();
        *output_kind = crate::tool::OutputKind::RawText;
        metadata.computer = Some("devbox".into());
        metadata.read = Some(Box::new(crate::tool::ReadMetadata {
            path: "/work/a.txt".into(),
            file_bytes: content.len(),
            total_lines: 2,
            start_line: 1,
            start_byte: 0,
            end_byte: content.len(),
            selected_end_byte: content.len(),
            truncated: false,
        }));
        images.clear();
        *presentation = None;
        let encoded = serde_json::to_string(&result).unwrap();
        let restored: Item = serde_json::from_str(&encoded).unwrap();
        assert_eq!(restored, result);
        assert_eq!(
            encoded.matches("first").count(),
            1,
            "duplicate durable body"
        );
    }

    /// Logs written before images existed must still load.
    #[test]
    fn a_log_line_from_before_images_still_loads() {
        let old = r#"{"type":"tool_result","id":"c1","output":"contents","is_error":false}"#;
        let back: Item = serde_json::from_str(old).unwrap();
        assert!(
            matches!(&back, Item::ToolResult { images, elapsed: None, .. } if images.is_empty())
        );
        let Item::ToolResult {
            output_kind,
            metadata,
            ..
        } = &back
        else {
            unreachable!()
        };
        assert_eq!(*output_kind, crate::tool::OutputKind::Text);
        assert!(metadata.is_empty());
        let encoded = serde_json::to_string(&back).unwrap();
        assert!(!encoded.contains("elapsed"));
        assert!(!encoded.contains("output_kind"));
        assert!(!encoded.contains("metadata"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_origins_round_trip_without_changing_legacy_human_items() {
        let legacy = serde_json::json!({"type":"message", "role":"user", "text":"hello"});
        let human: Item = serde_json::from_value(legacy.clone()).unwrap();
        assert!(human.is_human_input());
        assert_eq!(serde_json::to_value(&human).unwrap(), legacy);
        for (origin, tag) in [
            (MessageOrigin::Runtime, "runtime"),
            (MessageOrigin::Compaction, "compaction"),
            (MessageOrigin::Agent, "agent"),
        ] {
            let item = Item::user_from("hello", Some(origin));
            let value = serde_json::to_value(&item).unwrap();
            assert_eq!(value["origin"], tag);
            assert_eq!(value["text"], "hello");
            assert!(!item.is_human_input());
            assert_eq!(serde_json::from_value::<Item>(value).unwrap(), item);
        }
        assert!(!Item::assistant("hello").is_human_input());
    }

    fn reasoning(provider: &str, model: &str) -> Item {
        Item::Reasoning {
            text: "t".into(),
            opaque: Some(Opaque::new(provider, model, serde_json::json!({ "a": 1 }))),
        }
    }

    #[test]
    fn a_blob_is_readable_only_by_the_exact_model_that_minted_it() {
        let it = reasoning("openai-compat", "gpt-5.6-sol");

        assert!(it.own_opaque("openai-compat", "gpt-5.6-sol").is_some());
        // Another provider: obviously foreign.
        assert!(it.own_opaque("anthropic", "gpt-5.6-sol").is_none());
        // Same provider, another model: still foreign. Anthropic says to strip
        // thinking when switching between ANY two models, Sonnet to Opus
        // included.
        assert!(it.own_opaque("openai-compat", "gpt-5.4").is_none());
    }

    #[test]
    fn an_item_with_no_blob_has_nothing_to_offer_anyone() {
        assert!(
            Item::assistant("hi")
                .own_opaque("openai-compat", "gpt-5.6-sol")
                .is_none()
        );
        assert!(
            Item::ToolResult {
                id: "c".into(),
                output: "o".into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            }
            .own_opaque("openai-compat", "gpt-5.6-sol")
            .is_none()
        );
    }

    #[test]
    fn short_hash_is_deterministic_and_alphanumeric() {
        // Determinism is the whole contract: a tool call and its result are
        // rewritten independently and must land on the same id.
        assert_eq!(short_hash("toolu_abc"), short_hash("toolu_abc"));
        assert_ne!(short_hash("toolu_abc"), short_hash("toolu_abd"));
        assert!(short_hash("").chars().all(|c| c.is_ascii_alphanumeric()));
        assert!(!short_hash("x").is_empty());
        assert!(short_hash(&"z".repeat(500)).len() <= 13);
    }

    fn usage(input: u64, cached: u64, write: u64, output: u64) -> Usage {
        Usage {
            input,
            cached_input: cached,
            cache_write: write,
            output,
            reasoning: 0,
        }
    }

    #[test]
    fn fresh_input_is_what_neither_hit_nor_filled_the_cache() {
        assert_eq!(usage(100, 60, 10, 0).fresh_input(), 30);
    }

    #[test]
    fn fresh_input_saturates_rather_than_wrapping() {
        // A provider that got the contract wrong must produce a wrong number,
        // not a number near u64::MAX.
        assert_eq!(usage(10, 60, 0, 0).fresh_input(), 0);
    }

    #[test]
    fn context_is_the_last_prompt_size_not_their_sum() {
        let mut c = Cost::default();
        c.record(usage(1_000, 0, 0, 10));
        c.record(usage(2_000, 900, 0, 20));
        c.record(usage(3_000, 2_800, 0, 30));

        // The bug this type exists to prevent: 6000 is not a context size.
        assert_eq!(c.context, 3_000);
        assert_eq!(c.steps, 3);
        assert_eq!(c.output, 60);
        assert_eq!(c.input(), 6_000);
        assert_eq!(c.cached_input, 3_700);
        assert_eq!(c.fresh_input, 1_000 + 1_100 + 200);
    }

    #[test]
    fn auxiliary_usage_adds_cost_without_replacing_conversation_context() {
        let mut c = Cost::default();
        c.record(usage(218_000, 217_000, 0, 400));
        c.record_auxiliary(usage(35_000, 0, 0, 4));

        assert_eq!(c.context, 218_000);
        assert_eq!(c.steps, 2);
        assert_eq!(c.output, 404);
        assert_eq!(c.fresh_input, 1_000 + 35_000);
    }

    #[test]
    fn cache_writes_are_summed_and_kept_out_of_fresh_input() {
        let mut c = Cost::default();
        c.record(usage(500, 0, 400, 5));
        c.record(usage(900, 400, 100, 5));

        assert_eq!(c.cache_write, 500);
        assert_eq!(c.fresh_input, 100 + 400);
    }

    #[test]
    fn a_usage_that_lies_about_input_fails_the_contract() {
        let bad = usage(10, 60, 0, 5);
        assert!(std::panic::catch_unwind(|| assert_usage_contract("bad", &bad)).is_err());
    }
}
