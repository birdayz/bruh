//! Official Claude Agent SDK inference with bruh-owned history and tools.
//!
//! See the crate README for the deliberately private transcript-import seam,
//! native-auth boundary, runtime isolation, and measured compatibility limits.

mod gateway;
mod installation;
mod native;
mod process;
mod quota;
mod sys;
mod wire;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use bruh_core::event::EventTx;
use bruh_core::item::{Item, Role};
use bruh_core::provider::quota::{QuotaCache, QuotaRefresh, QuotaReport};
use bruh_core::provider::{EffortOptions, Provider, Request, RequestLimits, Response};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::task::JoinHandle;

use native::{Checkpoint, Fingerprint, Record};
use process::Actor;

pub use installation::{Requirement, requirements};

pub const NAME: &str = "claude-code-sdk";

/// Per-instance native CLI configuration. An explicit directory selects the
/// account in child processes only and takes precedence over ambient tokens.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Absolute native Claude configuration directory. `None` preserves the
    /// CLI's normal environment and authentication selection.
    pub config_dir: Option<PathBuf>,
    /// Explicit HTTP(S) gateway route, retaining native Claude login.
    pub base_url: Option<String>,
    /// Direct argv helper printing the gateway's key on actor startup, which
    /// `extra_headers` names as `{api_key}`.
    #[serde(default)]
    pub api_key_command: Vec<String>,
    /// Extra headers on the CLI's API requests: header name to value template
    /// ([`bruh_core::headers::HeaderTemplates`]).
    #[serde(default)]
    pub extra_headers: std::collections::BTreeMap<String, String>,
    /// Encoded request bytes the route admits, when a gateway admits fewer
    /// than Anthropic's 32 MiB. Compaction and image fitting aim under it.
    pub max_request_bytes: Option<u64>,
    /// Prompt cache lifetime the CLI asks for. `None` keeps the CLI's choice.
    pub cache_ttl: Option<CacheTtl>,
}

/// Anthropic prompt cache lifetime. A one-hour write bills at twice base
/// input, a five-minute one at 1.25 times; reads cost the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}

impl CacheTtl {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::FiveMinutes => "5m",
            Self::OneHour => "1h",
        }
    }
}

const MAX_ACTIVE: usize = 8;
const MAX_PARKED: usize = 8;
/// A runtime idle after a final answer is cheap to resume natively.
const IDLE: Duration = Duration::from_secs(300);
/// One waiting for bruh's tools is kept for a long tool run: resuming it
/// natively must add a synthetic continuation prompt.
const TOOL_IDLE: Duration = Duration::from_secs(1800);
/// Native checkpoint records are small; their transcripts are not kept forever.
const NATIVE_TTL: Duration = Duration::from_secs(24 * 3600);
const MAX_NATIVE: usize = 64;
/// Time a just-parked CLI gets to persist its last entries before being
/// stopped so that its transcript can be resumed. Claude Code 2.1.292 wrote its
/// transcript every 100 ms; a tool call's entry was measured ~45 ms after its
/// boundary, a final answer's before it.
const SETTLE: Duration = Duration::from_millis(500);
const CATALOG_TTL: Duration = Duration::from_secs(60);
const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
const INACTIVITY_TIMEOUT: Duration = Duration::from_secs(600);

/// Explicit dependency installation. Never called by readiness, catalog lookup,
/// a model request, or a cargo build/test.
pub async fn setup() -> Result<PathBuf> {
    installation::setup().await
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Model {
    value: String,
    #[serde(default, deserialize_with = "deserialize_display_name")]
    display_name: Option<String>,
    #[serde(default)]
    resolved_model: Option<String>,
    #[serde(default)]
    supported_effort_levels: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_context_window")]
    context_window: Option<u64>,
}

fn deserialize_context_window<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    // The bridge obtains a JS safe integer from a prompt-free summary control.
    // Bad optional metadata must not make the native model catalog unusable.
    Ok(Value::deserialize(deserializer)?
        .as_u64()
        .filter(|size| *size > 0 && *size <= 9_007_199_254_740_991))
}

fn catalog_models(frame: &Value) -> Result<Vec<Model>> {
    let models: Vec<Model> = serde_json::from_value(frame["models"].clone())
        .context("claude-code-sdk: invalid model catalog")?;
    ensure!(
        !models.is_empty() && models.iter().all(|model| !model.value.is_empty()),
        "{NAME}: empty model catalog"
    );
    Ok(models)
}

fn deserialize_display_name<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Value::deserialize(deserializer)?
        .as_str()
        .map(str::to_owned))
}

struct Catalog {
    at: Instant,
    models: Vec<Model>,
}

#[derive(PartialEq)]
struct Snapshot {
    config: Value,
    selected_model: String,
    // Keep even definitions withheld by ToolChoice::None in the snapshot.
    tools: Vec<Value>,
}

impl Snapshot {
    fn new(req: &Request<'_>, config: &Value) -> Self {
        Self {
            config: config.clone(),
            selected_model: req.model.into(),
            tools: req
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "name":tool.name,"description":tool.description,"parameters":tool.parameters
                    })
                })
                .collect(),
        }
    }

    fn print(&self) -> Result<Fingerprint> {
        let bytes = serde_json::to_vec(&json!([self.config, self.selected_model, self.tools]))?;
        Ok(Sha256::digest(bytes).into())
    }
}

struct Parked {
    actor: Actor,
    /// The native transcript this runtime writes, if it persists one.
    session: Option<String>,
    snapshot: Snapshot,
    // Do NOT serialize this comparison: Item's journal representation omits
    // image payloads, and a same-length edited prefix is not the same history.
    history: Vec<Item>,
    pending: HashSet<String>,
    at: Instant,
}

impl Parked {
    fn expired(&self) -> bool {
        self.at.elapsed()
            >= if self.pending.is_empty() {
                IDLE
            } else {
                TOOL_IDLE
            }
    }

    fn matches(&self, req: &Request<'_>, snapshot: &Snapshot) -> bool {
        if self.expired() || &self.snapshot != snapshot || !req.items.starts_with(&self.history) {
            return false;
        }
        if req.items.len() == self.history.len() {
            return false;
        }
        let mut remaining = self.pending.clone();
        for item in &req.items[self.history.len()..] {
            match item {
                Item::ToolResult {
                    id,
                    output,
                    is_error,
                    ..
                } if output.len() <= if *is_error { 10_000 } else { 500_000 }
                    && remaining.remove(id) => {}
                // The native MCP client clips errors and persists large success
                // results. Import the authoritative history instead of sending
                // such results through its lossy MCP response path.
                Item::Message {
                    role: Role::User, ..
                } if remaining.is_empty() => {}
                _ => return false,
            }
        }
        remaining.is_empty()
    }
}

/// Naming and other auxiliary requests share the conversation ID but use
/// their own system prompt. Keep their actors and checkpoints separate.
fn history_key(conversation: &str, system: &str) -> String {
    format!("{conversation}:{:x}", Sha256::digest(system))
}

#[derive(Default)]
struct State {
    parked: HashMap<String, Parked>,
    native: HashMap<String, Record>,
    busy: HashSet<String>,
    catalog_error: Option<String>,
    windows: HashMap<String, u64>,
    serial: u64,
}

struct Shared {
    state: Mutex<State>,
    reaper: Mutex<Option<JoinHandle<()>>>,
    /// Whether this instance already swept stale records from disk.
    swept: std::sync::atomic::AtomicBool,
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Some(reaper) = self.reaper.get_mut().unwrap().take() {
            reaper.abort();
        }
        // State drops its actors, each owning its whole subprocess group.
    }
}

struct Busy {
    shared: Arc<Shared>,
    key: Option<String>,
}

impl Drop for Busy {
    fn drop(&mut self) {
        if let Some(key) = &self.key {
            self.shared.state.lock().unwrap().busy.remove(key);
        }
    }
}

/// The installed bridge is a derived runtime, never a second conversation
/// authority. Tool boundaries and explicitly reusable final replies are cached.
/// At most eight requests, eight parked actors, one catalog actor and one
/// quota actor coexist.
pub struct ClaudeCodeSdk {
    shared: Arc<Shared>,
    catalog: AsyncMutex<Option<Catalog>>,
    quota: QuotaCache<[u8; 32]>,
    active: Semaphore,
    node: PathBuf,
    config_dir: Option<PathBuf>,
    gateway: Arc<gateway::Gateway>,
    // Tests use local mock processes, not the network or installed SDK.
    bridge: Option<PathBuf>,
    claude: Option<PathBuf>,
    runtime_root: Option<PathBuf>,
    workspace: Option<PathBuf>,
    native_root: Option<PathBuf>,
    setup_timeout: Duration,
    inactivity_timeout: Duration,
    request_bytes: u64,
    cache_ttl: Option<CacheTtl>,
}

impl Default for ClaudeCodeSdk {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeCodeSdk {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State::default()),
                reaper: Mutex::new(None),
                swept: Default::default(),
            }),
            catalog: AsyncMutex::new(None),
            quota: QuotaCache::new(),
            active: Semaphore::new(MAX_ACTIVE),
            node: PathBuf::from("node"),
            config_dir: None,
            gateway: Arc::default(),
            bridge: None,
            claude: None,
            runtime_root: None,
            workspace: None,
            native_root: None,
            setup_timeout: SETUP_TIMEOUT,
            inactivity_timeout: INACTIVITY_TIMEOUT,
            request_bytes: process::MAX_REQUEST_BYTES as u64,
            cache_ttl: None,
        }
    }

    /// Construct an independent SDK runtime using the native CLI account in
    /// `config_dir`, if supplied. Does not inspect credentials or change the
    /// process environment. Explicit directories must be absolute.
    pub fn from_settings(settings: Settings) -> Result<Self> {
        if let Some(path) = &settings.config_dir {
            ensure!(path.is_absolute(), "{NAME}: config_dir must be absolute");
        }
        let max = process::MAX_REQUEST_BYTES as u64;
        let request_bytes = settings.max_request_bytes.unwrap_or(max);
        ensure!(
            (1..=max).contains(&request_bytes),
            "{NAME}: max_request_bytes must be between 1 and {max}"
        );
        Ok(Self {
            request_bytes,
            cache_ttl: settings.cache_ttl,
            gateway: Arc::new(gateway::Gateway::new(
                settings.base_url,
                settings.api_key_command,
                &settings.extra_headers,
            )?),
            config_dir: settings.config_dir,
            ..Self::new()
        })
    }

    fn begin(
        &self,
        key: Option<&str>,
        history: Option<&str>,
    ) -> Result<(Busy, Option<Parked>, String)> {
        let mut state = self.shared.state.lock().unwrap();
        let serial = state
            .serial
            .checked_add(1)
            .context("SDK request ID exhausted")?;
        if let Some(key) = key {
            ensure!(
                !state.busy.contains(key),
                "{NAME}: conversation already has an active request"
            );
            state.busy.insert(key.into());
        }
        state.parked.retain(|_, parked| !parked.expired());
        let parked = history.and_then(|key| state.parked.remove(key));
        state.serial = serial;
        let id = state.serial.to_string();
        let (expired, mut stale) = sweep_native(&mut state);
        if let Some(parked) = &parked {
            stale.retain(|session| parked.session.as_deref() != Some(session));
        }
        drop(state);
        if !expired.is_empty()
            && let Some(store) = self.store()
        {
            for key in expired {
                store.remove(&key);
            }
        }
        self.remove_sessions(stale);
        Ok((
            Busy {
                shared: self.shared.clone(),
                key: key.map(str::to_owned),
            },
            parked,
            id,
        ))
    }

    fn start_reaper(&self) {
        let mut reaper = self.shared.reaper.lock().unwrap();
        if reaper.is_some() {
            return;
        }
        let shared: Weak<Shared> = Arc::downgrade(&self.shared);
        let config = native::config_dir(self.config_dir.as_deref());
        let store = self.store();
        *reaper = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                let (expired, stale) = {
                    let mut state = shared.state.lock().unwrap();
                    state.parked.retain(|_, parked| !parked.expired());
                    sweep_native(&mut state)
                };
                if expired.is_empty() {
                    continue;
                }
                let (config, store) = (config.clone(), store.clone());
                tokio::task::spawn_blocking(move || {
                    if let Some(store) = store {
                        for key in expired {
                            store.remove(&key);
                        }
                    }
                    if let Some(config) = config {
                        native::remove_sessions(&config, &stale);
                    }
                });
            }
        }));
    }

    /// Checkpoint records outlive this process; `None` if unavailable.
    fn store(&self) -> Option<native::Store> {
        let root = match &self.native_root {
            Some(path) => path.clone(),
            None => installation::native_root().ok()?,
        };
        Some(native::Store::new(root, self.config_dir.as_deref()))
    }

    /// The record for `key`, loaded from disk after a restart.
    fn load(&self, key: &str) {
        if self.shared.state.lock().unwrap().native.contains_key(key) {
            return;
        }
        if let Some(record) = self.store().and_then(|store| store.load(key, NATIVE_TTL)) {
            self.shared
                .state
                .lock()
                .unwrap()
                .native
                .entry(key.to_owned())
                .or_insert(record);
        }
    }

    /// Once per instance, delete expired records and transcripts left behind
    /// by earlier processes.
    fn sweep_disk(&self) {
        if self
            .shared
            .swept
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let store = self.store();
        let config = native::config_dir(self.config_dir.as_deref());
        let workspace = match &self.workspace {
            Some(path) => Some(path.clone()),
            None => installation::workspace_root().ok(),
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn_blocking(move || {
            let sessions = store
                .map(|store| store.sweep(NATIVE_TTL))
                .unwrap_or_default();
            if let Some(config) = config {
                native::remove_sessions(&config, &sessions);
                if let Some(workspace) = workspace {
                    native::sweep_workspace(&config, &workspace, NATIVE_TTL);
                }
            }
        });
    }

    /// Delete transcripts no checkpoint or cached runtime references.
    fn remove_sessions(&self, sessions: HashSet<String>) {
        if sessions.is_empty() {
            return;
        }
        let Some(config) = native::config_dir(self.config_dir.as_deref()) else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(move || native::remove_sessions(&config, &sessions));
        }
    }

    /// Advance a conversation's native checkpoints after a successful response.
    fn record(
        &self,
        key: &str,
        snapshot: Fingerprint,
        prints: &[Fingerprint],
        next: Option<Checkpoint>,
        running: Option<&str>,
    ) {
        let (dropped, saved) = {
            let mut state = self.shared.state.lock().unwrap();
            if !state.native.contains_key(key)
                && state.native.len() >= MAX_NATIVE
                && let Some(oldest) = state
                    .native
                    .iter()
                    .min_by_key(|(_, record)| record.at)
                    .map(|(key, _)| key.clone())
            {
                state.native.remove(&oldest);
            }
            let record = state
                .native
                .entry(key.to_owned())
                .or_insert_with(|| Record::new(snapshot));
            let mut dropped = record.advance(snapshot, prints, next);
            let saved = record.clone();
            dropped.retain(|session| {
                Some(session.as_str()) != running && !referenced(&state, session)
            });
            (dropped, saved)
        };
        if let Some(store) = self.store() {
            let _ = store.save(key, &saved);
        }
        self.remove_sessions(dropped);
    }

    async fn spawn(&self, conversation_id: Option<&str>) -> Result<Actor> {
        self.launcher().spawn(conversation_id).await
    }

    fn launcher(&self) -> Launcher {
        Launcher {
            node: self.node.clone(),
            bridge: self.bridge.clone(),
            runtime_root: self.runtime_root.clone(),
            workspace: self.workspace.clone(),
            config_dir: self.config_dir.clone(),
            gateway: self.gateway.clone(),
            cache_ttl: self.cache_ttl,
        }
    }

    async fn catalog(&self) -> Result<Vec<Model>> {
        let mut cache = self.catalog.lock().await;
        if let Some(catalog) = &*cache
            && catalog.at.elapsed() < CATALOG_TTL
        {
            return Ok(catalog.models.clone());
        }
        let mut preliminary = None;
        let outcome = tokio::time::timeout(self.setup_timeout, async {
            let mut actor = self.spawn(None).await?;
            actor
                .send(&json!({"v":1,"id":"catalog","op":"catalog"}))
                .await?;
            let mut frame = actor.receive().await?;
            check_frame(&frame, "catalog")?;
            if frame["type"] == "catalog_ready" {
                let mut models = catalog_models(&frame)?;
                // Only completed discovery can supply capacity. An enrichment
                // failure must not make a valid native model list unavailable.
                for model in &mut models {
                    model.context_window = None;
                }
                preliminary = Some(models);
                frame = actor.receive().await?;
                check_frame(&frame, "catalog")?;
            }
            ensure!(
                frame["type"] == "catalog",
                "{NAME}: model catalog unavailable"
            );
            let models = catalog_models(&frame)?;
            actor.shutdown().await?;
            Ok::<_, anyhow::Error>(models)
        })
        .await;
        let result = match (outcome, preliminary) {
            (Ok(Ok(models)), _) | (_, Some(models)) => Ok(models),
            (Ok(Err(error)), None) => Err(error),
            (Err(error), None) => Err(error).context("claude-code-sdk: model catalog timed out"),
        };
        // Update the synchronous diagnostic while still holding the catalog lock.
        self.shared.state.lock().unwrap().catalog_error =
            result.as_ref().err().map(ToString::to_string);
        let models = result?;
        *cache = Some(Catalog {
            at: Instant::now(),
            models: models.clone(),
        });
        Ok(models)
    }

    fn park(&self, key: String, parked: Parked) {
        let mut state = self.shared.state.lock().unwrap();
        if state.parked.len() >= MAX_PARKED
            && let Some(oldest) = state
                .parked
                .iter()
                .min_by_key(|(_, value)| value.at)
                .map(|(key, _)| key.clone())
        {
            state.parked.remove(&oldest);
        }
        state.parked.insert(key, parked);
    }
}

/// What starting an actor needs, without the provider that owns it: quota
/// work must not keep its own cache's owner alive.
#[derive(Clone)]
struct Launcher {
    node: PathBuf,
    bridge: Option<PathBuf>,
    runtime_root: Option<PathBuf>,
    workspace: Option<PathBuf>,
    config_dir: Option<PathBuf>,
    gateway: Arc<gateway::Gateway>,
    cache_ttl: Option<CacheTtl>,
}

impl Launcher {
    fn workspace(&self) -> Result<PathBuf> {
        match &self.workspace {
            Some(path) => Ok(path.clone()),
            None => installation::workspace_root(),
        }
    }

    async fn spawn(&self, conversation_id: Option<&str>) -> Result<Actor> {
        let bridge = match &self.bridge {
            Some(path) => path.clone(),
            None => installation::bridge_path()?,
        };
        let root = match &self.runtime_root {
            Some(path) => path.clone(),
            None => installation::runtime_root()?,
        };
        let workspace = self.workspace()?;
        Actor::spawn(
            &self.node,
            &bridge,
            &root,
            &workspace,
            self.config_dir.as_deref(),
            self.gateway.route(conversation_id),
            self.cache_ttl,
        )
        .await
    }
}

/// Expire idle native records. Returns their keys and now unreferenced
/// transcripts.
fn sweep_native(state: &mut State) -> (Vec<String>, HashSet<String>) {
    let mut expired = Vec::new();
    let mut stale = HashSet::new();
    state.native.retain(|key, record| {
        let keep = record.at.elapsed() < NATIVE_TTL;
        if !keep {
            expired.push(key.clone());
            stale.extend(record.sessions());
        }
        keep
    });
    stale.retain(|session| !referenced(state, session));
    (expired, stale)
}

fn referenced(state: &State, session: &str) -> bool {
    state
        .native
        .values()
        .any(|record| record.sessions().contains(session))
        || state
            .parked
            .values()
            .any(|parked| parked.session.as_deref() == Some(session))
}

/// A resumed CLI takes the input after `checkpoint` as at most one prompt
/// message, plus, at a tool boundary, the result batch it appends to its own
/// transcript. `None` if the encoded suffix does not have that shape.
fn resume_command(
    id: &str,
    config: &Value,
    messages: &[Value],
    checkpoint: &Checkpoint,
) -> Option<Value> {
    let boundary = messages
        .iter()
        .rposition(|message| message["role"] == "assistant")?
        + 1;
    let suffix = &messages[boundary..];
    if suffix.is_empty() || suffix.iter().any(|message| message["role"] != "user") {
        return None;
    }
    let mut native = json!({
        "session": checkpoint.session, "at": checkpoint.at, "message": checkpoint.message
    });
    let prompt = if checkpoint.pending.is_empty() {
        suffix
    } else {
        native["results"] = suffix[0]["content"].clone();
        &suffix[1..]
    };
    if prompt.len() > 1 || (checkpoint.pending.is_empty() && prompt.is_empty()) {
        return None;
    }
    Some(json!({"v":1,"id":id,"op":"start","config":config,"messages":prompt,"native":native}))
}

/// The checkpoint a boundary frame reports for this runtime's own session.
fn reported_checkpoint(
    frame: &Value,
    session: Option<&str>,
    len: usize,
    print: Fingerprint,
    pending: &HashSet<String>,
) -> Option<Checkpoint> {
    let native = frame.get("native")?;
    let session = session.filter(|session| native["session"] == *session)?;
    let at = native["at"]
        .as_str()
        .filter(|at| native::is_session_id(at))?;
    let message = native["message"]
        .as_str()
        .filter(|message| !message.is_empty() && message.len() <= 256)?;
    Some(Checkpoint {
        len,
        print,
        session: session.into(),
        at: at.into(),
        message: message.into(),
        pending: pending.clone(),
    })
}

/// A cache-health check delivers no result and cannot advance inference. A
/// stale error/EOF here is a safe cache miss, not a replay of the new step. Once
/// `continue` is sent, failures are terminal even if no text has arrived yet.
async fn probe(parked: &mut Parked, id: &str) -> Result<()> {
    let id = format!("{id}-probe");
    parked
        .actor
        .send(&json!({"v":1,"id":id,"op":"probe"}))
        .await?;
    let frame = parked.actor.receive().await?;
    check_frame(&frame, &id)?;
    ensure!(
        frame["type"] == "ready"
            && frame["kind"]
                == if parked.pending.is_empty() {
                    "final"
                } else {
                    "tools"
                },
        "{NAME}: cached runtime is not parked"
    );
    let ids = frame["pending"]
        .as_array()
        .context("missing pending tool IDs")?;
    let pending: HashSet<String> = ids
        .iter()
        .map(|id| {
            id.as_str()
                .map(str::to_owned)
                .context("invalid pending tool ID")
        })
        .collect::<Result<_>>()?;
    ensure!(
        pending.len() == ids.len() && pending == parked.pending,
        "{NAME}: cached tool batch diverged"
    );
    Ok(())
}

fn check_frame(frame: &Value, id: &str) -> Result<()> {
    ensure!(
        frame["v"] == 1 && frame["id"].as_str() == Some(id),
        "{NAME}: bridge protocol version or request ID mismatch"
    );
    if frame["type"] == "error" {
        // The bridge restricts these to authored diagnostics; never forward its
        // raw SDK exception, stderr, request JSON or native credential paths.
        let message = frame["message"].as_str().unwrap_or("SDK query failed");
        ensure!(
            message.len() <= 512 && !message.chars().any(char::is_control),
            "{NAME}: malformed bridge diagnostic"
        );
        bail!("{NAME}: {message}");
    }
    Ok(())
}

#[async_trait]
impl Provider for ClaudeCodeSdk {
    fn name(&self) -> &str {
        NAME
    }
    fn default_model(&self) -> &str {
        "default"
    }

    fn ready(&self) -> Result<()> {
        installation::ready()
    }

    async fn quota(&self, refresh: QuotaRefresh) -> QuotaReport {
        self.plan_quota(refresh).await
    }

    async fn models(&self) -> Vec<String> {
        self.catalog()
            .await
            .map(|models| models.into_iter().map(|m| m.value).collect())
            .unwrap_or_else(|_| vec![self.default_model().into()])
    }

    fn catalog_error(&self) -> Option<String> {
        self.shared.state.lock().unwrap().catalog_error.clone()
    }

    async fn model_display_name(&self, model: &str) -> Option<String> {
        self.catalog()
            .await
            .ok()?
            .into_iter()
            .find(|m| m.value == model)?
            .display_name
            .filter(|name| !name.trim().is_empty())
    }

    async fn context_window(&self, model: &str) -> Option<u64> {
        // Capacity belongs to the exact advertised selector. A resolved ID may
        // be shared by variants with different windows; never merge them.
        let discovered = self.catalog().await.ok().and_then(|models| {
            models
                .into_iter()
                .find(|entry| entry.value == model)
                .and_then(|entry| entry.context_window)
        });
        discovered.or_else(|| {
            self.shared
                .state
                .lock()
                .unwrap()
                .windows
                .get(model)
                .copied()
        })
    }

    async fn request_limits(&self, _model: &str) -> RequestLimits {
        RequestLimits {
            bytes: Some(self.request_bytes),
            // Pinned CLI image processing was measured scaling wider inputs to
            // 2000 pixels. Let core fit its copy before the runtime does.
            image_edge: Some(2000),
            images: Some(wire::MAX_IMAGES),
            ..Default::default()
        }
    }

    async fn effort_options(&self, model: &str) -> EffortOptions {
        let levels = self
            .catalog()
            .await
            .ok()
            .and_then(|models| {
                models
                    .into_iter()
                    .find(|m| m.value == model || m.resolved_model.as_deref() == Some(model))
            })
            .map(|m| m.supported_effort_levels)
            .unwrap_or_default();
        EffortOptions {
            levels,
            default: None,
        }
    }

    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        let started = Instant::now();
        self.validate_output(&req.output)?;
        self.start_reaper();
        self.sweep_disk();
        // Take the old actor before any await: cancellation of this new request
        // must also kill the parked query it would have continued.
        let history = req.conversation_id.map(|id| history_key(id, req.system));
        let (_busy, mut parked, id) = self.begin(req.conversation_id, history.as_deref())?;
        let _permit = match self.active.try_acquire() {
            Ok(permit) => permit,
            Err(_) => {
                // Queued requests must not accumulate removed cached actors
                // outside the cache's bound. Resume once capacity is available.
                drop(parked.take());
                self.active.acquire().await?
            }
        };
        let models = self.catalog().await?;
        let model = models
            .iter()
            .find(|m| m.value == req.model)
            .and_then(|m| m.resolved_model.as_deref())
            .unwrap_or(req.model);
        let mut encoded = wire::encode(&req, model)?;
        // Apply the history bound to retained continuations too, not just the
        // much smaller result-batch frame sent to an already parked actor.
        ensure!(
            serde_json::to_vec(&(&encoded.config, &encoded.messages))?.len()
                <= process::MAX_REQUEST_BYTES - 1024,
            "{NAME}: encoded history exceeds 32 MiB"
        );
        let snapshot = Snapshot::new(&req, &encoded.config);
        let print = snapshot.print()?;
        let mut prints = native::fingerprints(req.items)?;
        let mut stale = None;
        if let Some(candidate) = parked.as_mut() {
            let reusable = candidate.matches(&req, &snapshot)
                && candidate.actor.is_alive()
                && tokio::time::timeout(self.setup_timeout, probe(candidate, &id))
                    .await
                    .is_ok_and(|result| result.is_ok());
            if !reusable {
                stale = parked.take();
            }
        }
        let checkpoint = match (&parked, history.as_deref()) {
            (None, Some(key)) => {
                self.load(key);
                self.shared
                    .state
                    .lock()
                    .unwrap()
                    .native
                    .get(key)
                    .and_then(|record| record.find(&print, req.items, &prints))
            }
            _ => None,
        };
        if let Some(stale) = stale {
            // Give a just-parked CLI time to persist the entries we resume, and
            // reap it before another process continues its transcript.
            if let Some(checkpoint) = &checkpoint
                && stale.session.as_deref() == Some(checkpoint.session.as_str())
            {
                tokio::time::sleep(SETTLE.saturating_sub(stale.at.elapsed())).await;
            }
            let mut actor = stale.actor;
            let _ = actor.shutdown().await;
        }
        // Every inference runtime with a conversation identity persists its
        // native transcript, so later requests can resume instead of rebuild.
        let fresh = req
            .conversation_id
            .map(|_| uuid::Uuid::new_v4().to_string());
        let (mut actor, command, mut session, mut rebuild) = match parked {
            Some(parked) => {
                let messages = if parked.pending.is_empty() {
                    let suffix = Request {
                        items: &req.items[parked.history.len()..],
                        ..req
                    };
                    wire::encode(&suffix, model)?.messages
                } else {
                    // Tool results and user steering merge into one user message.
                    let message = encoded.messages.last().context("missing tool results")?;
                    ensure!(message["role"] == "user", "{NAME}: invalid continuation");
                    vec![message.clone()]
                };
                (
                    parked.actor,
                    json!({"v":1,"id":id,"op":"continue","messages":messages}),
                    parked.session,
                    None,
                )
            }
            None => {
                let messages = encoded.start_messages();
                let rebuild = json!({"v":1,"id":id,"op":"start","config":encoded.config,
                    "messages":messages,"native":fresh.as_ref().map(|session| json!({"session":session}))});
                let resume = checkpoint.and_then(|checkpoint| {
                    resume_command(&id, &encoded.config, &messages, &checkpoint)
                        .map(|command| (command, checkpoint.session))
                });
                let actor = self.spawn(req.conversation_id).await?;
                match resume {
                    Some((command, session)) => (actor, command, Some(session), Some(rebuild)),
                    None => (actor, rebuild, fresh.clone(), None),
                }
            }
        };
        let mut accumulator = wire::Accumulator::new(model, &encoded.names).since(started);
        tokio::time::timeout(self.setup_timeout, actor.send(&command))
            .await
            .context("claude-code-sdk: sending request timed out")??;
        let mut received_bytes = 0usize;
        loop {
            let frame = tokio::time::timeout(self.inactivity_timeout, actor.receive())
                .await
                .context("claude-code-sdk: response inactivity timeout")
                .and_then(|result| result)
                .map_err(|error| accumulator.failure(error))?;
            received_bytes = received_bytes.saturating_add(serde_json::to_vec(&frame)?.len());
            if received_bytes > 64 * 1024 * 1024 {
                return Err(accumulator.failure("SDK response exceeds 64 MiB"));
            }
            if frame["type"] == "error"
                && frame["recoverable"] == true
                && frame["id"] == id.as_str()
                && accumulator.is_pristine()
                && let Some(command) = rebuild.take()
            {
                // The checkpoint could not be resumed and nothing was inferred:
                // rebuild from authoritative history instead.
                let _ = actor.shutdown().await;
                actor = self.spawn(req.conversation_id).await?;
                session = fresh.clone();
                tokio::time::timeout(self.setup_timeout, actor.send(&command))
                    .await
                    .context("claude-code-sdk: sending request timed out")??;
                continue;
            }
            check_frame(&frame, &id).map_err(|error| accumulator.failure(error))?;
            match frame["type"].as_str() {
                Some("event") => accumulator.push(&frame["event"], tx)?,
                Some("boundary") => {
                    let tools = accumulator.has_tool_calls();
                    if !accumulator.is_complete() || frame["kind"] != accumulator.boundary() {
                        return Err(accumulator.failure("invalid SDK response boundary"));
                    }
                    let response = accumulator.finish()?;
                    if let Some(windows) = frame["context_windows"].as_object() {
                        let mut state = self.shared.state.lock().unwrap();
                        for (name, value) in windows {
                            if let Some(size) = value.as_u64().filter(|size| *size > 0) {
                                state.windows.insert(name.clone(), size);
                                if name == model {
                                    state.windows.insert(req.model.into(), size);
                                }
                            }
                        }
                    }
                    let replayable_calls = response.items.iter().all(|item| match item {
                        Item::ToolCall { args, .. } => {
                            args.is_empty()
                                || serde_json::from_str::<Value>(args)
                                    .is_ok_and(|value| value.is_object())
                        }
                        _ => true,
                    });
                    let pending: HashSet<String> = response
                        .items
                        .iter()
                        .filter_map(|item| match item {
                            Item::ToolCall { id, .. } => Some(id.clone()),
                            _ => None,
                        })
                        .collect();
                    if let Some(key) = history.as_deref() {
                        native::extend(&mut prints, &response.items)?;
                        let next = replayable_calls
                            .then(|| {
                                reported_checkpoint(
                                    &frame,
                                    session.as_deref(),
                                    prints.len() - 1,
                                    prints[prints.len() - 1],
                                    &pending,
                                )
                            })
                            .flatten();
                        self.record(key, print, &prints, next, session.as_deref());
                    }
                    if ((tools && frame["reusable"] != false) || frame["reusable"] == true)
                        && replayable_calls
                        && let Some(key) = history
                    {
                        let mut history = req.items.to_vec();
                        history.extend(response.items.iter().cloned());
                        self.park(
                            key,
                            Parked {
                                actor,
                                session,
                                snapshot,
                                history,
                                pending,
                                at: Instant::now(),
                            },
                        );
                    } else {
                        actor.shutdown().await.map_err(|error| {
                            bruh_core::provider::ResponseFailure::new(
                                format!("{NAME}: runtime cleanup failed: {error}"),
                                response.usage,
                                response.ttft,
                            )
                        })?;
                    }
                    return Ok(response);
                }
                _ => return Err(accumulator.failure("unknown SDK bridge frame")),
            }
        }
    }
}

#[cfg(test)]
mod tests;
