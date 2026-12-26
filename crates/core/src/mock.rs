//! A provider that answers from a script instead of from a model.
//!
//! Everything else in this system can be tested without one: the state machine
//! takes items, the tools take arguments, the view takes events. The frontend
//! cannot. What it renders is the product of a whole turn — deltas arriving in
//! pieces, tools starting together and finishing out of order, usage landing
//! between round trips — and there was no way to produce that sequence twice
//! the same way. So the rendering was checked by running it and looking, which
//! is how two cursor bugs shipped.
//!
//! This closes that. A script names the round trips; the provider replays them,
//! including how the text is broken into deltas, because *where* a delta splits
//! is exactly what a line-at-a-time renderer gets wrong.
//!
//! It ships in the binary rather than behind a feature flag, and is reachable
//! only by naming a script file. That is deliberate: a test seam that is not
//! compiled into the thing being tested is testing something else, and the same
//! seam is what lets a rendering bug be reproduced by hand.

use crate::event::{Event, EventTx};
use crate::item::{Item, Opaque, Role, Usage};
use crate::provider::quota::{QuotaError, QuotaErrorKind, QuotaRefresh, QuotaReport};
use crate::provider::{Provider, Request, Response};
use crate::tool::{Registry, Rejected};
use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The environment variable that turns the provider on, holding the path to a
/// script. Absent, `mock` is not registered at all and naming it is an error
/// listing the real providers.
pub const SCRIPT_ENV: &str = "BRUH_MOCK_SCRIPT";

pub use crate::tools::sleep::Sleep;

/// A computer-routed tool's stand-in: its calls run on `remote`, it accepts
/// being restored there, and its local executor is detached. For testing that
/// wrappers forward the attachment (RFC 0035, `Fact::Attached`).
pub struct Attached;

/// [`Attached`]'s local executor.
struct AttachedLocal;

#[async_trait]
impl crate::tool::Tool for AttachedLocal {
    fn effect(&self) -> crate::tool::Effect {
        crate::tool::Effect::Detached
    }
    async fn run(&self, _: serde_json::Value, _: &crate::tool::ToolCtx) -> crate::tool::ToolOut {
        crate::tool::ToolOut::ok("local")
    }
}

#[async_trait]
impl crate::tool::Tool for Attached {
    fn attached_computer(&self) -> Option<String> {
        Some("remote".into())
    }
    fn restore_attachment(&self, computer: &str) -> bool {
        computer == "remote"
    }
    fn local_executor(&self) -> Option<Arc<dyn crate::tool::Tool>> {
        Some(Arc::new(AttachedLocal))
    }
    async fn run(&self, _: serde_json::Value, _: &crate::tool::ToolCtx) -> crate::tool::ToolOut {
        crate::tool::ToolOut::err("routed")
    }
}

/// Panics unless `wrapped`, a wrapper around [`Attached`], forwards where
/// its calls run, restoring it, and its local executor: recovery finds the
/// attachment only through these (issue #96).
pub fn assert_forwards_the_attachment(wrapped: &dyn crate::tool::Tool) {
    assert_eq!(wrapped.attached_computer().as_deref(), Some("remote"));
    assert!(wrapped.restore_attachment("remote"));
    assert_eq!(
        wrapped
            .local_executor()
            .expect("the local executor")
            .effect(),
        crate::tool::Effect::Detached
    );
}

/// Whether this process was started with a mock script.
pub fn active() -> bool {
    std::env::var_os(SCRIPT_ENV).is_some()
}

/// Explicit fixture opt-in, independent of ordinary scripted model steps.
/// Invalid scripts remain disabled here; provider loading reports their error.
/// No environment mutation or global queue is involved in this policy check.
pub fn automatic_names_enabled() -> bool {
    Mock::from_env().is_ok_and(|mock| mock.is_some_and(|mock| mock.script.auto_names.is_some()))
}

/// Register the fixture tools a script calls and no real session is offered.
///
/// Only `sleep`: a `Parallel`, `Sometimes` tool that holds no resource, so a
/// script can drive slow, concurrent and background calls deterministically.
/// Frontends call this when [`active`], for the same reason the provider ships
/// in the binary: the seam under test has to be the one that is compiled in.
pub fn register_tools(registry: &Registry) -> Result<(), Rejected> {
    let sleep = Arc::new(Sleep);
    registry.register(sleep.clone(), sleep.definition())?;
    Ok(())
}

/// The built-in tools plus the fixtures, for in-process tests.
/// The agent a system prompt was written for, from the preamble agents get.
fn agent_name(system: &str) -> Option<&str> {
    let rest = &system[system.find("You are the agent `")? + "You are the agent `".len()..];
    Some(&rest[..rest.find('`')?])
}

/// `pattern` with at most one `*`, standing for any run of characters.
fn agent_matches(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        Some((head, tail)) => {
            name.len() >= head.len() + tail.len() && name.starts_with(head) && name.ends_with(tail)
        }
        None => pattern == name,
    }
}

pub fn tools() -> Registry {
    let registry = crate::tools::builtin();
    register_tools(&registry).expect("fixture tool names collide with built-ins");
    registry
}

/// Chunk size when a step does not say how to break its text up.
const DELTA: usize = 8;

#[derive(Debug, Deserialize)]
pub struct Script {
    #[serde(default = "default_model")]
    pub model: String,
    /// Extra models, so the picker has something to show.
    #[serde(default)]
    pub models: Vec<String>,
    /// Selectable effort levels; the first is the default.
    #[serde(default)]
    pub efforts: Vec<String>,
    /// `None` renders as a bare token count rather than a percentage, which is
    /// its own case worth being able to reproduce.
    #[serde(default)]
    pub window: Option<u64>,
    #[serde(default)]
    pub metadata_delay_ms: u64,
    /// Literal human quota reports, independent of inference steps. Omission is
    /// unsupported. Entries are consumed in order, then the last is repeated.
    /// Script-only timestamps use serde's explicit secs_since_epoch/nanos_since_epoch
    /// objects; durations use secs/nanos, amounts canonical decimal strings.
    #[serde(default, deserialize_with = "quota_script::reports")]
    pub quota: Vec<QuotaReport>,
    /// Optional catalog names keyed by exact selectable ids.
    #[serde(default)]
    pub display_names: std::collections::BTreeMap<String, String>,
    /// Listed but not selectable: `{"name", "reason"}`, for the greyed-out rows.
    #[serde(default)]
    pub unavailable: Vec<UnavailableEntry>,
    /// Separate automatic-title replies. Omission disables the policy; `[]`
    /// opts in and replies with `{"name":null}` without consuming main steps.
    /// A string is a title and `null` declines. Objects can set `name`, `usage`,
    /// `delay_ms` or `error`.
    #[serde(default)]
    pub auto_names: Option<Vec<AutomaticName>>,
    /// Register under this provider type instead of `mock`, replacing that
    /// type's default instance, so a recording shows the labels a real session
    /// would. Only for demos and documentation; the replies are still scripted.
    #[serde(default)]
    pub present_as: Option<String>,
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum AutomaticName {
    Title(String),
    Reply(AutomaticNameReply),
    Decline(()),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileGate {
    pub entered: PathBuf,
    pub release: PathBuf,
}

impl FileGate {
    async fn wait(&self) -> Result<()> {
        std::fs::write(&self.entered, "entered")?;
        while !self.release.try_exists()? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomaticNameReply {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub delay_ms: u64,
    #[serde(default)]
    pub gate: Option<FileGate>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UnavailableEntry {
    pub name: String,
    pub reason: String,
}

fn default_model() -> String {
    "mock-1".into()
}

/// One provider round trip.
///
/// A step with neither text nor calls is the model saying nothing. Like a real
/// provider's, it fails as a silent measured `ResponseFailure` carrying `usage`.
#[derive(Debug, Deserialize)]
pub struct Step {
    /// Fixture-only exact provider tool names for this step, ignoring order.
    /// A mismatch fails before emitting the scripted response.
    #[serde(default)]
    pub expected_tools: Option<Vec<String>>,
    /// Streamed as `ReasoningDelta`, then returned as a `Reasoning` item.
    #[serde(default)]
    pub reasoning: String,
    /// Streamed as `TextDelta`, then returned as an assistant message.
    #[serde(default)]
    pub text: String,
    /// Characters per delta. The point of being able to set it is that a
    /// renderer which only works when deltas land on line boundaries is a
    /// renderer that works by luck.
    #[serde(default)]
    pub chunk: Option<usize>,
    /// Tool calls this step asks for. Several means they run together.
    #[serde(default)]
    pub calls: Vec<Call>,
    /// Held before anything is emitted, so a test can act while a turn is in
    /// flight without depending on how long a real tool takes.
    #[serde(default)]
    pub delay_ms: u64,
    /// Delay between deltas, for observing actual terminal frames rather than
    /// delivering the entire response before its first scheduled repaint.
    #[serde(default)]
    pub delta_delay_ms: u64,
    /// The time to first token this step reports. Fixed, never measured, so
    /// frames stay repeatable; zero unless a recording wants a real-looking one.
    #[serde(default)]
    pub ttft_ms: u64,
    /// Hold completion after all deltas until the fixture releases the gate.
    #[serde(default)]
    pub finish_gate: Option<FileGate>,
    #[serde(default)]
    pub usage: Usage,
    /// Fail after any scripted deltas, without returning items or measured usage.
    #[serde(default)]
    pub error: Option<String>,
    /// Classify that failure for core's retry policy; never retries here.
    #[serde(default)]
    pub retryable: bool,
    /// Fail after any scripted deltas as a measured resample `ResponseFailure`
    /// carrying `usage`: a tool call the service rejected, with this reason.
    #[serde(default)]
    pub resample: Option<String>,
    /// Which agent this round trip belongs to, for a session running several
    /// (`docs/rfcs/0016-agents.md`). Each agent takes its own steps in order,
    /// recognised by its system prompt; absent means the root. One `*` matches
    /// any run of characters, for agents whose names are made at run time
    /// (`cr*-core` for a review's reviewer).
    #[serde(default)]
    pub agent: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Call {
    pub id: String,
    pub name: String,
    /// Verbatim, because that is how it arrives on a real wire.
    pub args: String,
    /// Fixture-only collection/cancellation: copy the structured `future_id`
    /// from a previous tool result into `args.id`. Runtime owner scopes cannot
    /// be predicted by static scripts. No transcript text or local IDs change.
    #[serde(default)]
    pub future_id_from: Option<String>,
}

impl Call {
    fn arguments(&self, items: &[Item]) -> Result<String> {
        let Some(source) = &self.future_id_from else {
            return Ok(self.args.clone());
        };
        anyhow::ensure!(
            self.name == "tasks",
            "future_id_from is only for tasks fixtures"
        );
        let output = items
            .iter()
            .rev()
            .find_map(|item| match item {
                Item::ToolResult {
                    id,
                    output,
                    is_error: false,
                    ..
                } if id == source => Some(output),
                _ => None,
            })
            .with_context(|| format!("future_id_from: no successful result for call {source}"))?;
        let receipt: serde_json::Value = serde_json::from_str(output).with_context(|| {
            format!("future_id_from: result for call {source} is not a JSON receipt")
        })?;
        let handle = receipt["future_id"].as_str().with_context(|| {
            format!("future_id_from: result for call {source} has no string future_id")
        })?;
        let mut args: serde_json::Value = serde_json::from_str(&self.args)?;
        let args_object = args
            .as_object_mut()
            .context("future_id_from: args must be an object")?;
        anyhow::ensure!(
            matches!(
                args_object.get("action").and_then(|value| value.as_str()),
                Some("collect" | "cancel")
            ),
            "future_id_from is only for collect/cancel fixtures"
        );
        anyhow::ensure!(
            !args_object.contains_key("id"),
            "future_id_from: omit literal id"
        );
        args_object.insert("id".into(), serde_json::Value::String(handle.into()));
        Ok(args.to_string())
    }
}

pub struct Mock {
    script: Script,
    /// Which steps have been answered. A turn is several round trips, and the
    /// agent calls back in until the model stops asking for tools; several
    /// agents each take the next step that is theirs.
    used: Mutex<Vec<bool>>,
    quota_next: Mutex<usize>,
    auto_name_next: Mutex<usize>,
}

#[derive(Debug)]
struct Failure {
    message: String,
    retryable: bool,
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Failure {}

impl Mock {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading mock script {}", path.display()))?;
        let script: Script = serde_json::from_str(&raw)
            .with_context(|| format!("parsing mock script {}", path.display()))?;
        if let Some(kind) = &script.present_as {
            crate::provider::ProviderId::default_instance(kind.clone())
                .validate()
                .with_context(|| format!("mock script {}: present_as", path.display()))?;
        }
        Ok(Mock::new(script))
    }

    pub fn new(script: Script) -> Self {
        let used = Mutex::new(vec![false; script.steps.len()]);
        Mock {
            script,
            used,
            quota_next: Mutex::new(0),
            auto_name_next: Mutex::new(0),
        }
    }

    /// Register one if `BRUH_MOCK_SCRIPT` names a readable script.
    ///
    /// Returns `Ok(None)` when the variable is unset, which is the normal case
    /// and not a problem. A variable that *is* set and does not work is an
    /// error: silently running against a real provider because a test's script
    /// path was wrong would be a very confusing afternoon.
    pub fn from_env() -> Result<Option<Self>> {
        match std::env::var(SCRIPT_ENV) {
            Err(_) => Ok(None),
            Ok(path) => Mock::load(path).map(Some),
        }
    }
}

#[async_trait]
impl Provider for Mock {
    fn name(&self) -> &str {
        self.script.present_as.as_deref().unwrap_or("mock")
    }

    fn default_model(&self) -> &str {
        &self.script.model
    }

    async fn quota(&self, _refresh: QuotaRefresh) -> QuotaReport {
        let report = {
            let mut next = self.quota_next.lock().unwrap();
            let report = self
                .script
                .quota
                .get(*next)
                .or_else(|| self.script.quota.last())
                .cloned();
            *next = next.saturating_add(1);
            report.unwrap_or_else(QuotaReport::unsupported)
        };
        // `new` accepts a typed Script too, so malformed manually built reports
        // cannot bypass the same data contract used by file scripts.
        if report.validate().is_err() {
            QuotaReport::failed(QuotaError::new(QuotaErrorKind::InvalidResponse), None)
        } else {
            report
        }
    }

    async fn models(&self) -> Vec<String> {
        let mut all = vec![self.script.model.clone()];
        all.extend(self.script.models.iter().cloned());
        all
    }

    async fn model_display_name(&self, model: &str) -> Option<String> {
        self.script
            .display_names
            .get(model)
            .filter(|name| !name.trim().is_empty())
            .cloned()
    }

    async fn unavailable_models(&self) -> Vec<crate::provider::UnavailableModel> {
        self.script
            .unavailable
            .iter()
            .map(|entry| crate::provider::UnavailableModel {
                name: entry.name.clone(),
                reason: entry.reason.clone(),
            })
            .collect()
    }

    async fn effort_options(&self, _model: &str) -> crate::provider::EffortOptions {
        if self.script.metadata_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.script.metadata_delay_ms)).await;
        }
        crate::provider::EffortOptions {
            levels: self.script.efforts.clone(),
            default: self.script.efforts.first().cloned(),
        }
    }

    async fn context_window(&self, _model: &str) -> Option<u64> {
        if self.script.metadata_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.script.metadata_delay_ms)).await;
        }
        self.script.window
    }

    fn is_retryable(&self, error: &anyhow::Error) -> bool {
        error
            .downcast_ref::<Failure>()
            .is_some_and(|error| error.retryable)
    }

    fn supports_json_schema(&self) -> bool {
        // Scripted output also exercises callers' strict verdict validation.
        true
    }

    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        self.validate_output(&req.output)?;
        let automatic_name = req
            .items
            .iter()
            .rev()
            .find_map(|item| match item {
                Item::Message {
                    role: Role::User,
                    text,
                    ..
                } => Some(text),
                _ => None,
            })
            .is_some_and(|text| text.starts_with(crate::agent::AUTOMATIC_NAME_PROMPT_PREFIX));
        if automatic_name {
            let replies =
                self.script.auto_names.as_ref().context(
                    "automatic naming is not enabled in this mock script (set auto_names)",
                )?;
            let reply = {
                let mut next = self.auto_name_next.lock().unwrap();
                let reply = replies.get(*next).cloned();
                *next = next.saturating_add(1);
                match reply {
                    Some(AutomaticName::Title(name)) => AutomaticNameReply {
                        name: Some(name),
                        ..AutomaticNameReply::default()
                    },
                    Some(AutomaticName::Reply(reply)) => reply,
                    Some(AutomaticName::Decline(())) | None => AutomaticNameReply::default(),
                }
            };
            if let Some(gate) = &reply.gate {
                gate.wait().await?;
            }
            if reply.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(reply.delay_ms)).await;
            }
            if let Some(message) = reply.error {
                return Err(Failure {
                    message,
                    retryable: false,
                }
                .into());
            }
            let text = serde_json::json!({"name": reply.name}).to_string();
            let _ = tx.send(Event::TextDelta(text.clone()));
            return Ok(Response {
                items: vec![Item::assistant(text)],
                usage: reply.usage,
                ttft: Some(Duration::ZERO),
            });
        }
        let caller = agent_name(req.system);
        let (at, round) = {
            let mut used = self.used.lock().unwrap();
            let mine = |at: &usize| match (self.script.steps[*at].agent.as_deref(), caller) {
                (None, None) => true,
                (Some(pattern), Some(name)) => agent_matches(pattern, name),
                _ => false,
            };
            let round = (0..used.len()).filter(|at| used[*at] && mine(at)).count() + 1;
            let at = (0..used.len()).find(|at| !used[*at] && mine(at));
            if let Some(at) = at {
                used[at] = true;
            }
            (at, round)
        };
        let step = at
            .and_then(|at| self.script.steps.get(at))
            .with_context(|| {
                let whose = caller.map_or(String::new(), |name| format!(" for agent `{name}`"));
                format!(
                    "mock script ran out at round trip {round}{whose}: the agent asked \
                 for more than the script answers, which usually means a step \
                 returned tool calls it did not mean to"
                )
            })?;

        if let Some(expected) = &step.expected_tools {
            let mut expected = expected.clone();
            expected.sort();
            let mut actual: Vec<_> = req.tools.iter().map(|tool| tool.name.clone()).collect();
            actual.sort();
            anyhow::ensure!(
                actual == expected,
                "mock tool catalog mismatch: expected {expected:?}, got {actual:?}"
            );
        }
        if step.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(step.delay_ms)).await;
        }

        let chunk = step.chunk.unwrap_or(DELTA).max(1);
        let mut items = Vec::new();

        if !step.reasoning.is_empty() {
            for part in split(&step.reasoning, chunk) {
                let _ = tx.send(Event::ReasoningDelta(part));
                if step.delta_delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(step.delta_delay_ms)).await;
                }
            }
            items.push(Item::Reasoning {
                text: step.reasoning.clone(),
                opaque: None,
            });
        }

        if !step.text.is_empty() {
            for part in split(&step.text, chunk) {
                let _ = tx.send(Event::TextDelta(part));
                if step.delta_delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(step.delta_delay_ms)).await;
                }
            }
            items.push(Item::assistant(&step.text));
        }

        if let Some(gate) = &step.finish_gate {
            gate.wait().await?;
        }

        if let Some(error) = &step.error {
            return Err(Failure {
                message: error.clone(),
                retryable: step.retryable,
            }
            .into());
        }

        if let Some(reason) = &step.resample {
            return Err(crate::provider::ResponseFailure::resample(
                format!("mock: round trip {round} rejected a tool call ({reason})"),
                step.usage,
                Some(Duration::ZERO),
            )
            .into());
        }

        // Reasoning alone answers nothing either.
        if step.text.trim().is_empty() && step.calls.is_empty() {
            return Err(crate::provider::ResponseFailure::silent(
                format!("mock: round trip {round} completed without usable output"),
                step.usage,
                Some(Duration::ZERO),
            )
            .into());
        }

        for call in &step.calls {
            items.push(Item::ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                args: call.arguments(req.items)?,
                // Tagged as ours so the round trip survives being written to a
                // session and read back, the same as any other provider's.
                opaque: Some(Opaque::new(self.name(), req.model, serde_json::json!({}))),
            });
        }

        Ok(Response {
            items,
            usage: step.usage,
            // Fixed rather than measured. A provider that reports its own
            // timing makes every frame it appears in unrepeatable, and this one
            // exists so that frames repeat.
            ttft: Some(Duration::from_millis(step.ttft_ms)),
        })
    }
}

/// Break text into `n`-character pieces, on character boundaries.
///
/// Characters, not bytes: a delta that splits a multi-byte character is a panic
/// in the renderer, and a mock that cannot produce one cannot prove the
/// renderer survives it. Splitting between them is the honest worst case a
/// provider actually produces.
fn split(text: &str, n: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars.chunks(n).map(|c| c.iter().collect()).collect()
}

/// Script-only deserialization. The public quota DTOs deliberately implement no
/// serde traits: this cannot become automatic prompt/session/wire serialization.
mod quota_script {
    use crate::provider::quota::*;
    use serde::{Deserialize, Deserializer};
    use std::time::{Duration, SystemTime};

    #[derive(Deserialize)]
    #[serde(transparent)]
    struct ReportInput(#[serde(with = "Report")] QuotaReport);

    pub(super) fn reports<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<QuotaReport>, D::Error> {
        let reports = Vec::<ReportInput>::deserialize(d)?;
        reports
            .into_iter()
            .map(|ReportInput(report)| {
                report.validate().map_err(serde::de::Error::custom)?;
                Ok(report)
            })
            .collect()
    }

    #[derive(Deserialize)]
    #[serde(remote = "QuotaReport")]
    struct Report {
        #[serde(default, deserialize_with = "snapshot")]
        snapshot: Option<QuotaSnapshot>,
        #[serde(with = "Status")]
        status: QuotaStatus,
        age: Option<Duration>,
        fresh_for: Option<Duration>,
    }

    #[derive(Deserialize)]
    #[serde(transparent)]
    struct SnapshotInput(#[serde(with = "Snapshot")] QuotaSnapshot);
    fn snapshot<'de, D: Deserializer<'de>>(d: D) -> Result<Option<QuotaSnapshot>, D::Error> {
        Ok(Option::<SnapshotInput>::deserialize(d)?.map(|SnapshotInput(value)| value))
    }

    #[derive(Deserialize)]
    #[serde(remote = "QuotaSnapshot")]
    struct Snapshot {
        observed_at: SystemTime,
        #[serde(deserialize_with = "meters")]
        meters: Vec<QuotaMeter>,
    }

    #[derive(Deserialize)]
    #[serde(remote = "QuotaStatus")]
    enum Status {
        Ready,
        Unsupported,
        Unavailable(#[serde(with = "Error")] QuotaError),
        Failed(#[serde(with = "Error")] QuotaError),
    }

    #[derive(Deserialize)]
    #[serde(remote = "QuotaError")]
    struct Error {
        #[serde(with = "Kind")]
        kind: QuotaErrorKind,
        detail: Option<String>,
        retry_at: Option<SystemTime>,
    }

    #[derive(Deserialize)]
    #[serde(remote = "QuotaErrorKind")]
    enum Kind {
        AuthenticationRequired,
        PermissionDenied,
        NoData,
        RateLimited,
        Timeout,
        Transport,
        InvalidResponse,
    }

    #[derive(Deserialize)]
    #[serde(transparent)]
    struct MeterInput(#[serde(with = "Meter")] QuotaMeter);
    fn meters<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<QuotaMeter>, D::Error> {
        Ok(Vec::<MeterInput>::deserialize(d)?
            .into_iter()
            .map(|MeterInput(value)| value)
            .collect())
    }

    #[derive(Deserialize)]
    #[serde(remote = "QuotaMeter")]
    struct Meter {
        id: Option<String>,
        source_label: Option<String>,
        source_group_label: Option<String>,
        #[serde(default)]
        source_scope_labels: Vec<String>,
        #[serde(default = "unspecified", with = "Applicability")]
        applicability: QuotaApplicability,
        source_window_label: Option<String>,
        duration: Option<Duration>,
        resets_at: Option<SystemTime>,
        #[serde(default = "unknown", with = "Measure")]
        measure: QuotaMeasure,
        allowed: Option<bool>,
        limit_reached: Option<bool>,
        disabled: Option<bool>,
        source_primary: Option<bool>,
        #[serde(default, deserialize_with = "severity")]
        source_severity: Option<QuotaSourceSeverity>,
    }
    fn unspecified() -> QuotaApplicability {
        QuotaApplicability::Unspecified
    }
    fn unknown() -> QuotaMeasure {
        QuotaMeasure::Unknown
    }

    #[derive(Deserialize)]
    #[serde(remote = "QuotaApplicability")]
    enum Applicability {
        Unspecified,
        AllModels,
        Models(Vec<String>),
    }

    #[derive(Deserialize)]
    #[serde(remote = "QuotaMeasure")]
    enum Measure {
        Unknown,
        UsedFraction(f64),
        RemainingAmount {
            #[serde(deserialize_with = "amount")]
            value: i64,
            unit: Option<String>,
        },
        Unlimited,
    }
    fn amount<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
        let raw = String::deserialize(d)?;
        let value = raw
            .parse::<i64>()
            .map_err(|_| serde::de::Error::custom("invalid quota int64 amount"))?;
        if value.to_string() != raw {
            return Err(serde::de::Error::custom(
                "quota amount must be a canonical decimal string",
            ));
        }
        Ok(value)
    }

    #[derive(Deserialize)]
    #[serde(transparent)]
    struct SeverityInput(#[serde(with = "Severity")] QuotaSourceSeverity);
    fn severity<'de, D: Deserializer<'de>>(d: D) -> Result<Option<QuotaSourceSeverity>, D::Error> {
        Ok(Option::<SeverityInput>::deserialize(d)?.map(|SeverityInput(value)| value))
    }
    #[derive(Deserialize)]
    #[serde(remote = "QuotaSourceSeverity")]
    enum Severity {
        Normal,
        Warning,
        Critical,
        Other(String),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn present_as_registers_under_another_providers_name() {
        let script: super::Script = serde_json::from_value(serde_json::json!({
            "present_as": "anthropic",
            "steps": []
        }))
        .unwrap();
        let mock = std::sync::Arc::new(super::Mock::new(script));
        let mut providers = crate::provider::Providers::new();
        providers.register(mock);
        let id = crate::provider::ProviderId::default_instance("anthropic");
        assert!(providers.get(&id).is_some());
        assert_eq!(id.label(), "anthropic");
    }

    use super::*;
    use crate::event;

    fn script(json: &str) -> Mock {
        Mock::new(serde_json::from_str(json).unwrap())
    }

    async fn request_with_items(mock: &Mock, items: &[Item]) -> Result<Response> {
        let (tx, _) = event::channel();
        mock.stream(
            Request {
                conversation_id: None,
                output: Default::default(),
                model: "mock-1",
                effort: None,
                system: "",
                items,
                tools: &[],
            },
            &tx,
        )
        .await
    }

    fn automatic_prompt() -> Item {
        Item::user(format!(
            "{} Pick a concise title.",
            crate::agent::AUTOMATIC_NAME_PROMPT_PREFIX
        ))
    }

    #[tokio::test]
    async fn automatic_names_are_opt_in_without_changing_existing_main_or_manual_steps() {
        let mock = script(
            r#"{"steps":[
            {"text":"normal answer","usage":{"input":100,"output":5}},
            {"text":"{\"name\":\"manual title\"}"}
        ]}"#,
        );
        assert!(mock.script.auto_names.is_none());
        let error = request_with_items(&mock, &[automatic_prompt()])
            .await
            .err()
            .expect("title request should fail");
        assert!(
            error
                .to_string()
                .contains("automatic naming is not enabled")
        );
        let (_, ordinary) = run(&mock, "mock-1").await;
        assert_eq!(ordinary.items, [Item::assistant("normal answer")]);
        assert_eq!(ordinary.usage.input, 100);
        let manual = request_with_items(
            &mock,
            &[Item::user(
                "Name this conversation for a list of saved sessions.",
            )],
        )
        .await
        .unwrap();
        assert_eq!(
            manual.items,
            [Item::assistant(r#"{"name":"manual title"}"#)]
        );
    }

    #[tokio::test]
    async fn automatic_title_replies_have_a_separate_queue_and_zero_default_usage() {
        let mock = script(
            r#"{"auto_names":[
            "First title", {"name":"Second title","usage":{"input":7,"output":2}}
        ],"steps":[
            {"text":"main first","usage":{"input":100}},
            {"text":"main second","usage":{"input":200}}
        ]}"#,
        );
        assert!(mock.script.auto_names.is_some());
        // A historical marker is not a title request if the latest user asks
        // for ordinary inference. Detection is scoped to the current prompt.
        let first = request_with_items(&mock, &[automatic_prompt(), Item::user("normal request")])
            .await
            .unwrap();
        assert_eq!(first.items, [Item::assistant("main first")]);
        assert_eq!(first.usage.input, 100);
        let title = request_with_items(&mock, &[automatic_prompt()])
            .await
            .unwrap();
        assert_eq!(title.items, [Item::assistant(r#"{"name":"First title"}"#)]);
        assert_eq!(title.usage, Usage::default());
        let (_, second) = run(&mock, "mock-1").await;
        assert_eq!(second.items, [Item::assistant("main second")]);
        assert_eq!(second.usage.input, 200);
        let title = request_with_items(&mock, &[automatic_prompt()])
            .await
            .unwrap();
        assert_eq!(title.items, [Item::assistant(r#"{"name":"Second title"}"#)]);
        assert_eq!(
            title.usage,
            Usage {
                input: 7,
                output: 2,
                ..Usage::default()
            }
        );
        for _ in 0..2 {
            let exhausted = request_with_items(&mock, &[automatic_prompt()])
                .await
                .unwrap();
            assert_eq!(exhausted.items, [Item::assistant(r#"{"name":null}"#)]);
            assert_eq!(exhausted.usage, Usage::default());
        }
    }

    #[tokio::test]
    async fn an_empty_enabled_title_queue_declines_without_using_the_main_step() {
        let mock = script(r#"{"auto_names":[],"steps":[{"text":"still available"}]}"#);
        let declined = request_with_items(&mock, &[automatic_prompt()])
            .await
            .unwrap();
        assert_eq!(declined.items, [Item::assistant(r#"{"name":null}"#)]);
        assert_eq!(declined.usage, Usage::default());
        let (_, ordinary) = run(&mock, "mock-1").await;
        assert_eq!(ordinary.items, [Item::assistant("still available")]);
    }

    #[tokio::test(start_paused = true)]
    async fn automatic_title_object_delay_and_null_reply_are_independent_of_main_steps() {
        let mock = script(
            r#"{"auto_names":[null,{"name":"Delayed title","delay_ms":1500}],"steps":[{"text":"not delayed"}]}"#,
        );
        let started = tokio::time::Instant::now();
        let declined = request_with_items(&mock, &[automatic_prompt()])
            .await
            .unwrap();
        assert_eq!(declined.items, [Item::assistant(r#"{"name":null}"#)]);
        assert_eq!(started.elapsed(), Duration::ZERO);
        let delayed = request_with_items(&mock, &[automatic_prompt()])
            .await
            .unwrap();
        assert_eq!(
            delayed.items,
            [Item::assistant(r#"{"name":"Delayed title"}"#)]
        );
        assert_eq!(delayed.usage, Usage::default());
        assert_eq!(started.elapsed(), Duration::from_millis(1500));
        let main_started = tokio::time::Instant::now();
        let (_, ordinary) = run(&mock, "mock-1").await;
        assert_eq!(ordinary.items, [Item::assistant("not delayed")]);
        assert_eq!(main_started.elapsed(), Duration::ZERO);
    }

    #[tokio::test]
    async fn title_fixture_errors_do_not_consume_main_inference() {
        let mock = script(
            r#"{"auto_names":[{"error":"title unavailable"},"Recovered title"],"steps":[{"text":"main available"}]}"#,
        );
        let error = request_with_items(&mock, &[automatic_prompt()])
            .await
            .err()
            .expect("title request should fail");
        assert_eq!(error.to_string(), "title unavailable");
        let (_, ordinary) = run(&mock, "mock-1").await;
        assert_eq!(ordinary.items, [Item::assistant("main available")]);
        let recovered = request_with_items(&mock, &[automatic_prompt()])
            .await
            .unwrap();
        assert_eq!(
            recovered.items,
            [Item::assistant(r#"{"name":"Recovered title"}"#)]
        );
    }

    #[tokio::test]
    async fn quota_omission_is_unsupported_and_does_not_consume_inference() {
        let mock = script(r#"{"steps":[{"text":"unchanged inference"}]}"#);
        assert_eq!(mock.models().await, ["mock-1"]);
        assert_eq!(
            mock.quota(QuotaRefresh::IfStale).await,
            QuotaReport::unsupported()
        );
        assert_eq!(
            mock.quota(QuotaRefresh::Refresh).await,
            QuotaReport::unsupported()
        );
        let (_, response) = run(&mock, "mock-1").await;
        assert_eq!(response.items[0], Item::assistant("unchanged inference"));
    }

    fn quota_script_value() -> serde_json::Value {
        serde_json::json!({
            "steps": [{"text": "unchanged inference"}],
            "quota": [{
                "status": "Ready",
                "age": {"secs": 7, "nanos": 0},
                "fresh_for": {"secs": 53, "nanos": 0},
                "snapshot": {
                    "observed_at": {"secs_since_epoch": 1800000000, "nanos_since_epoch": 123456789},
                    "meters": [
                        {"allowed": false, "limit_reached": true},
                        {"source_scope_labels": ["Model label", "Surface label"],
                         "source_label": "<script>\u{1b}[31m&", "duration": {"secs": 18001, "nanos": 0},
                         "measure": {"UsedFraction": 0.25}, "source_primary": false,
                         "source_severity": {"Other": "new severity"}},
                        {"applicability": {"Models": ["mock-1", "alias-1"]},
                         "measure": {"RemainingAmount": {"value": "9007199254740993", "unit": null}}}
                    ]
                }
            }]
        })
    }

    #[tokio::test]
    async fn literal_quota_reports_preserve_exact_data_and_repeat_last() {
        use crate::provider::quota::*;
        use crate::provider::quota_test_support::assert_report_contract;
        let mut value = quota_script_value();
        let snapshot = value["quota"][0]["snapshot"].clone();
        value["quota"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "status": {"Failed": {"kind": "Transport"}}, "snapshot": snapshot,
                "age": {"secs": 90, "nanos": 0}, "fresh_for": {"secs": 0, "nanos": 0}
            }));
        let mock = Mock::new(serde_json::from_value(value).unwrap());
        let _ = mock.models().await;
        let ready = mock.quota(QuotaRefresh::IfStale).await;
        assert_report_contract(&ready);
        assert_eq!(ready.status, QuotaStatus::Ready);
        assert_eq!(ready.age, Some(Duration::from_secs(7)));
        assert_eq!(ready.fresh_for, Some(Duration::from_secs(53)));
        let snapshot = ready.snapshot.unwrap();
        assert_eq!(
            snapshot.observed_at,
            std::time::SystemTime::UNIX_EPOCH + Duration::new(1800000000, 123456789)
        );
        assert_eq!(snapshot.meters.len(), 3);
        assert_eq!(snapshot.meters[0].measure, QuotaMeasure::Unknown);
        assert_eq!(snapshot.meters[0].allowed, Some(false));
        assert_eq!(snapshot.meters[0].limit_reached, Some(true));
        assert_eq!(snapshot.meters[1].allowed, None);
        assert_eq!(snapshot.meters[1].limit_reached, None);
        assert_eq!(
            snapshot.meters[1].source_scope_labels,
            ["Model label", "Surface label"]
        );
        assert_eq!(
            snapshot.meters[1].duration,
            Some(Duration::from_secs(18001))
        );
        assert_eq!(
            snapshot.meters[1].source_label.as_deref(),
            Some("<script>\u{1b}[31m&")
        );
        assert_eq!(snapshot.meters[1].measure, QuotaMeasure::UsedFraction(0.25));
        assert_eq!(snapshot.meters[1].source_primary, Some(false));
        assert_eq!(
            snapshot.meters[1].source_severity,
            Some(QuotaSourceSeverity::Other("new severity".into()))
        );
        assert_eq!(
            snapshot.meters[2].measure,
            QuotaMeasure::RemainingAmount {
                value: 9007199254740993,
                unit: None
            }
        );
        assert_eq!(
            snapshot.meters[2].applicability,
            QuotaApplicability::Models(vec!["mock-1".into(), "alias-1".into()])
        );
        let failed = mock.quota(QuotaRefresh::Refresh).await;
        assert_report_contract(&failed);
        assert_eq!(
            failed.status,
            QuotaStatus::Failed(QuotaError::new(QuotaErrorKind::Transport))
        );
        assert_eq!(failed.snapshot, Some(snapshot));
        assert_eq!(failed.age, Some(Duration::from_secs(90)));
        assert_eq!(failed.fresh_for, Some(Duration::ZERO));
        assert_eq!(mock.quota(QuotaRefresh::IfStale).await, failed);
        let (_, response) = run(&mock, "mock-1").await;
        assert_eq!(response.items[0], Item::assistant("unchanged inference"));
    }

    #[test]
    fn literal_quota_validation_and_amount_string_contract() {
        let mut value = quota_script_value();
        for amount in ["-9223372036854775808", "9223372036854775807"] {
            value["quota"][0]["snapshot"]["meters"][2]["measure"]["RemainingAmount"]["value"] =
                serde_json::json!(amount);
            assert!(serde_json::from_value::<Script>(value.clone()).is_ok());
        }
        for amount in [
            serde_json::json!(9007199254740993_i64),
            serde_json::json!("01"),
            serde_json::json!("+1"),
            serde_json::json!("-0"),
            serde_json::json!("9223372036854775808"),
        ] {
            value["quota"][0]["snapshot"]["meters"][2]["measure"]["RemainingAmount"]["value"] =
                amount;
            assert!(serde_json::from_value::<Script>(value.clone()).is_err());
        }
        let mut value = quota_script_value();
        value["quota"][0]["status"] = serde_json::json!("Unsupported");
        assert!(serde_json::from_value::<Script>(value).is_err());
        let mut value = quota_script_value();
        value["quota"][0]["status"] = serde_json::json!({"Failed": {"kind": "Transport"}});
        assert!(serde_json::from_value::<Script>(value).is_err());
        let mut value = quota_script_value();
        value["quota"][0]["snapshot"]["meters"][1]["source_scope_labels"] =
            serde_json::json!(vec!["s"; 17]);
        assert!(serde_json::from_value::<Script>(value).is_err());
    }

    #[tokio::test]
    async fn typed_mock_script_cannot_publish_invalid_quota() {
        let mut script: Script = serde_json::from_str(r#"{"steps":[]}"#).unwrap();
        let mut report = QuotaReport::unsupported();
        report.age = Some(Duration::ZERO);
        script.quota.push(report);
        assert_eq!(
            Mock::new(script).quota(QuotaRefresh::IfStale).await,
            QuotaReport::failed(QuotaError::new(QuotaErrorKind::InvalidResponse), None)
        );
    }

    async fn run(mock: &Mock, model: &str) -> (Vec<Event>, Response) {
        let (tx, mut rx) = event::channel();
        let res = mock
            .stream(
                Request {
                    conversation_id: None,
                    output: Default::default(),
                    model,
                    effort: None,
                    system: "",
                    items: &[],
                    tools: &[],
                },
                &tx,
            )
            .await
            .unwrap();
        drop(tx);
        let mut evs = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            evs.push(ev);
        }
        (evs, res)
    }

    #[tokio::test]
    async fn metadata_delay_defaults_to_zero_and_preserves_metadata() {
        let mock = script(r#"{"window":123000,"efforts":["medium"],"steps":[]}"#);
        assert_eq!(mock.script.metadata_delay_ms, 0);
        assert_eq!(mock.context_window("mock-1").await, Some(123000));
        let options = mock.effort_options("mock-1").await;
        assert_eq!(options.levels, ["medium"]);
        assert_eq!(options.default.as_deref(), Some("medium"));
    }

    #[tokio::test]
    async fn metadata_delay_applies_to_both_queries() {
        let mock = script(r#"{"metadata_delay_ms":1000,"steps":[]}"#);
        let limit = Duration::from_millis(10);
        assert!(
            tokio::time::timeout(limit, mock.context_window("mock-1"))
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(limit, mock.effort_options("mock-1"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn text_arrives_as_deltas_and_again_as_an_item() {
        let mock = script(r#"{"steps":[{"text":"hello there","chunk":4}]}"#);

        let (evs, res) = run(&mock, "mock-1").await;

        let deltas: Vec<String> = evs
            .iter()
            .filter_map(|e| match e {
                Event::TextDelta(d) => Some(d.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, ["hell", "o th", "ere"]);
        assert_eq!(res.items.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn finish_gate_keeps_response_pending_after_all_deltas_until_release() {
        let dir = tempfile::tempdir().unwrap();
        let entered = dir.path().join("entered");
        let release = dir.path().join("release");
        let mock = script(
            &serde_json::json!({"steps": [{
                "text": "hello", "chunk": 2,
                "finish_gate": {"entered": entered, "release": release}
            }]})
            .to_string(),
        );
        let (tx, mut rx) = event::channel();
        let response = mock.stream(
            Request {
                conversation_id: None,
                output: Default::default(),
                model: "mock-1",
                effort: None,
                system: "",
                items: &[],
                tools: &[],
            },
            &tx,
        );
        tokio::pin!(response);
        assert!(futures_util::FutureExt::now_or_never(response.as_mut()).is_none());
        assert_eq!(std::fs::read_to_string(&entered).unwrap(), "entered");
        assert!(!release.exists());
        let deltas: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|event| match event {
                Event::TextDelta(text) => text,
                other => panic!("unexpected event: {other:?}"),
            })
            .collect();
        assert_eq!(deltas, ["he", "ll", "o"]);
        tokio::time::advance(Duration::from_millis(10)).await;
        assert!(futures_util::FutureExt::now_or_never(response.as_mut()).is_none());
        std::fs::write(release, "release").unwrap();
        tokio::time::advance(Duration::from_millis(10)).await;
        let response = response.await.unwrap();
        assert_eq!(response.items, [Item::assistant("hello")]);
        assert!(rx.try_recv().is_err());
    }

    /// The whole reason the chunk size is settable: a renderer that only works
    /// when deltas land on line boundaries works by luck, and this is how that
    /// luck is taken away from it.
    #[test]
    fn deltas_split_between_characters_never_inside_one() {
        for n in 1..6 {
            let parts = split("héllo 🦀 wörld", n);
            assert_eq!(parts.concat(), "héllo 🦀 wörld");
            for part in &parts {
                assert!(part.chars().count() <= n, "{part:?} is longer than {n}");
            }
        }
    }

    #[tokio::test]
    async fn round_trips_are_answered_in_order() {
        let mock = script(r#"{"steps":[{"text":"one"},{"text":"two"}]}"#);

        let (_, first) = run(&mock, "mock-1").await;
        let (_, second) = run(&mock, "mock-1").await;

        assert_eq!(first.items.len(), 1);
        assert!(matches!(&second.items[0], Item::Message { text, .. } if text == "two"));
    }

    /// Running off the end means the script and the agent disagree about how
    /// many round trips the turn takes. Saying so beats hanging or inventing an
    /// empty answer that looks like the model stopped.
    #[tokio::test]
    async fn running_out_of_script_says_which_round_trip() {
        let mock = script(r#"{"steps":[{"text":"only one"}]}"#);
        let _ = run(&mock, "mock-1").await;

        let (tx, _rx) = event::channel();
        let err = mock
            .stream(
                Request {
                    conversation_id: None,
                    output: Default::default(),
                    model: "mock-1",
                    effort: None,
                    system: "",
                    items: &[],
                    tools: &[],
                },
                &tx,
            )
            .await;

        let Err(err) = err else {
            panic!("answered a round trip the script does not have")
        };
        assert!(format!("{err}").contains("round trip 2"), "{err}");
    }

    #[tokio::test]
    async fn tool_calls_come_back_as_items_verbatim() {
        let mock = script(
            r#"{"steps":[{"calls":[
                 {"id":"c1","name":"sleep","args":"{\"ms\":10}"},
                 {"id":"c2","name":"read","args":"{\"path\":\"a\"}"}]}]}"#,
        );

        let (_, res) = run(&mock, "mock-1").await;

        assert_eq!(res.items.len(), 2);
        match &res.items[0] {
            Item::ToolCall { id, name, args, .. } => {
                assert_eq!((id.as_str(), name.as_str()), ("c1", "sleep"));
                // Not re-serialized: what the script wrote is what the tool sees.
                assert_eq!(args, r#"{"ms":10}"#);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_agent_pattern_has_one_wildcard() {
        assert!(agent_matches("cr*-core", "cr51d6-core"));
        assert!(agent_matches("cr*", "cr"));
        assert!(agent_matches("helper", "helper"));
        assert!(!agent_matches("cr*-core", "cr51d6-tests"));
        assert!(!agent_matches("cr*-core", "x-core"));
        assert!(
            !agent_matches("ab*ba", "aba"),
            "head and tail may not overlap"
        );
        assert!(!agent_matches("helper", "helper2"));
    }

    #[test]
    fn task_fixtures_copy_scoped_handles_from_structured_receipts_only() {
        let tasks = crate::task::Tasks::new();
        let handle = tasks.public_id(1);
        let call: Call = serde_json::from_value(serde_json::json!({
            "id": "collect", "name": "tasks", "args": "{\"action\":\"collect\"}",
            "future_id_from": "background"
        }))
        .unwrap();
        let result = |output: String| Item::ToolResult {
            id: "background".into(),
            output: output.into(),
            is_error: false,
            images: Vec::new(),
            synthetic: None,
            elapsed: None,
            presentation: None,
            output_kind: Default::default(),
            metadata: Default::default(),
        };
        let receipt = result(serde_json::json!({"future_id": handle}).to_string());
        let before = receipt.clone();
        let args: serde_json::Value =
            serde_json::from_str(&call.arguments(std::slice::from_ref(&receipt)).unwrap()).unwrap();
        assert_eq!(args, serde_json::json!({"action": "collect", "id": handle}));
        assert_eq!(receipt, before, "fixture extraction rewrote source history");
        assert!(call.arguments(&[]).is_err());
        assert!(
            call.arguments(&[result("task 1 is running".into())])
                .is_err()
        );
        assert!(
            call.arguments(&[result("{\"future_id\":1}".into())])
                .is_err()
        );
    }

    #[tokio::test]
    async fn expected_tools_assert_the_provider_catalog_before_emitting_a_step() {
        let mock = script(r#"{"steps":[{"expected_tools":[],"text":"catalog matched"}]}"#);
        let response = request_with_items(&mock, &[Item::user("inspect tools")])
            .await
            .unwrap();
        assert_eq!(response.items, [Item::assistant("catalog matched")]);
        let mock = script(r#"{"steps":[{"expected_tools":["script"],"text":"must not emit"}]}"#);
        let error = request_with_items(&mock, &[Item::user("inspect tools")])
            .await
            .err()
            .expect("a different catalog must fail the fixture");
        assert!(
            error.to_string().contains("mock tool catalog mismatch"),
            "{error}"
        );
    }

    /// Timing is the one thing a frontend renders that a provider could make
    /// unrepeatable, so this one does not measure anything.
    #[tokio::test]
    async fn ttft_is_fixed_rather_than_measured() {
        let mock = script(r#"{"steps":[{"text":"x","delay_ms":20}]}"#);
        let (_, res) = run(&mock, "mock-1").await;
        assert_eq!(res.ttft, Some(Duration::from_millis(0)));
    }
}
