//! Native plugin installation and event-sourced session projection.
//!
//! Execution registrations are independent objects. A record handler is never
//! borrowed across a tool/model await; it can be replayed without running work.

use std::cell::{Cell, OnceCell};
use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::compaction::{Compactor, SharedCompactor};
use crate::diagnostics::model_error;
use crate::gate::ToolGate;
use crate::interceptor::ModelInterceptor;
use crate::item::Item;
use crate::session::SessionRecord;
use crate::snapshot::{SessionSnapshot, SnapshotHandle, SnapshotMetadata};
use crate::tool::{Async, Done, Registry, Tool, ToolCtx, ToolDef, ToolOut};

pub const MAX_CONTEXT_BYTES: usize = 64 * 1024;
pub const MAX_RECORD_BYTES: usize = 128 * 1024;

/// A fact owned by a plugin, never decoded from ordinary conversation text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginRecord {
    pub plugin: String,
    pub version: u32,
    pub payload: serde_json::Value,
}

impl PluginRecord {
    pub fn new(plugin: impl Into<String>, version: u32, payload: serde_json::Value) -> Self {
        Self {
            plugin: plugin.into(),
            version,
            payload,
        }
    }

    pub fn validate(&self) -> Result<()> {
        valid_name(&self.plugin)?;
        ensure!(self.version > 0, "plugin record version must be positive");
        ensure!(
            serde_json::to_vec(self)?.len() <= MAX_RECORD_BYTES,
            "plugin record exceeds {MAX_RECORD_BYTES} bytes"
        );
        Ok(())
    }
}

/// Validate the namespace used for process and session plugin registration.
pub fn validate_namespace(name: &str) -> Result<()> {
    valid_name(name)
}

fn valid_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 128
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
        "invalid plugin/command name `{name}`"
    );
    Ok(())
}

/// Invoked in log order, both live and on fresh-instance replay. No external
/// work or source-record emission belongs here. State can be ordinary fields.
pub trait SessionPlugin: Send {
    fn on_record(&mut self, record: &SessionRecord, cx: &mut SessionCx<'_>) -> Result<()>;
}

/// One plugin-owned, frontend-neutral status contribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginStatus {
    pub label: String,
    pub description: String,
    pub state: PluginStatusState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginStatusState {
    Working,
    Completed,
    Blocked,
    Paused,
    Failed,
}

impl PluginStatusState {
    pub fn name(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Completed => "completed",
            Self::Blocked => "blocked",
            Self::Paused => "paused",
            Self::Failed => "failed",
        }
    }
}

/// All reads cover the committed logical prefix through the current record.
/// Context output is buffered and scoped to the currently executing plugin.
pub struct SessionCx<'a> {
    log: &'a [SessionRecord],
    history: History<'a>,
    output: Option<BTreeMap<String, String>>,
    status: Option<Option<PluginStatus>>,
    user_request: Option<Option<(usize, String)>>,
}

/// The base conversation through the current record.
#[derive(Clone, Copy)]
enum History<'a> {
    Built(&'a [Item]),
    /// Replay builds it only if a handler asks.
    Lazy(&'a LazyHistory<'a>),
}

impl SessionCx<'_> {
    pub fn log(&self) -> &[SessionRecord] {
        self.log
    }
    pub fn history(&self) -> &[Item] {
        match self.history {
            History::Built(items) => items,
            History::Lazy(lazy) => lazy.get(),
        }
    }
    pub fn position(&self) -> usize {
        self.log.len()
    }

    /// Replace this owner's presentation status; None removes it. Publication
    /// happens only after acceptance, never while replaying an admission preview.
    pub fn set_status(&mut self, status: Option<PluginStatus>) -> Result<()> {
        if let Some(status) = &status {
            ensure!(
                !status.label.trim().is_empty() && status.label.len() <= 128,
                "invalid status label"
            );
            ensure!(
                status.description.len() <= 16 * 1024,
                "status description exceeds 16 KiB"
            );
        }
        self.status = Some(status);
        Ok(())
    }

    /// Explicit user intent carried by a control, not model-generated feedback.
    /// Its source journal position (1-based) competes with ordinary human input
    /// for tool gates. Reactivation must not supersede later human restrictions.
    pub fn set_user_request(&mut self, request: Option<(usize, String)>) -> Result<()> {
        if let Some((position, text)) = &request {
            ensure!(
                *position > 0 && *position <= self.log.len(),
                "invalid user request position"
            );
            ensure!(
                !text.trim().is_empty() && text.len() <= 16 * 1024,
                "invalid user request"
            );
        }
        self.user_request = Some(request);
        Ok(())
    }

    /// Replace this plugin's entire generated user-context set. Stable keys and
    /// unchanged text preserve their original anchors. Empty clears the set.
    pub fn set_user_context(
        &mut self,
        entries: impl IntoIterator<Item = (String, String)>,
    ) -> Result<()> {
        let mut output = BTreeMap::new();
        for (key, text) in entries {
            ensure!(!key.is_empty() && key.len() <= 4096, "invalid context key");
            ensure!(output.insert(key, text).is_none(), "duplicate context key");
        }
        self.output = Some(output);
        Ok(())
    }
}

/// Prepared input is inert until the owning session accepts it from its inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInput {
    /// None accepts records only, without starting a provider request.
    pub text: Option<String>,
    pub origin: Option<crate::item::MessageOrigin>,
    /// The text asks for no answer: another agent's reply or note. A model
    /// may answer it with silence (`docs/specs/input.md#answers`). False for
    /// anything a person asked; neither value rejects a normal empty completion.
    pub answer_optional: bool,
    /// True when this input originated from a `sessions.switch` handoff.
    /// Enforces the 1-hop handoff chain limit without trusting message text.
    pub is_handoff: bool,
    pub records: Vec<PluginRecord>,
    pub(crate) generation: Option<u64>,
}

impl PluginInput {
    pub fn new(text: impl Into<String>, records: Vec<PluginRecord>) -> Self {
        Self {
            text: Some(text.into()),
            origin: None,
            answer_optional: false,
            is_handoff: false,
            records,
            generation: None,
        }
    }

    /// An owed agent-origin handoff delivered into the destination of `sessions.switch`.
    pub fn handoff(text: impl Into<String>) -> Self {
        Self {
            text: Some(text.into()),
            origin: Some(crate::item::MessageOrigin::Agent),
            answer_optional: false,
            is_handoff: true,
            records: Vec::new(),
            generation: None,
        }
    }

    pub fn records(records: Vec<PluginRecord>) -> Self {
        Self {
            text: None,
            origin: None,
            answer_optional: false,
            is_handoff: false,
            records,
            generation: None,
        }
    }

    pub fn runtime(text: impl Into<String>, records: Vec<PluginRecord>) -> Self {
        Self {
            origin: Some(crate::item::MessageOrigin::Runtime),
            ..Self::new(text, records)
        }
    }
}

/// Immediate session facts, separate from conversation input. Core acknowledges
/// them only after commit and coalesces the optional next-step wakeup per owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginControl {
    pub records: Vec<PluginRecord>,
    pub wake: bool,
    pub message: String,
    pub(crate) owner: String,
    pub(crate) generation: u64,
}

impl PluginControl {
    pub fn new(records: Vec<PluginRecord>, wake: bool, message: impl Into<String>) -> Self {
        Self {
            records,
            wake,
            message: message.into(),
            owner: String::new(),
            generation: 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CommandOutput {
    pub message: String,
    pub input: Option<PluginInput>,
    pub control: Option<PluginControl>,
    pub table: Option<CommandTable>,
}

/// Optional structured presentation; frontends choose layout and styling.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandTable {
    pub title: String,
    pub subtitle: String,
    pub columns: Vec<String>,
    pub rows: Vec<CommandRow>,
    pub notice: String,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandRow {
    pub id: String,
    pub cells: Vec<String>,
    pub details: Vec<(String, String)>,
}

pub trait Command: Send + Sync {
    fn run(&self, arguments: &str, log: &[SessionRecord]) -> Result<CommandOutput>;
}

impl<F> Command for F
where
    F: Fn(&str, &[SessionRecord]) -> Result<CommandOutput> + Send + Sync,
{
    fn run(&self, arguments: &str, log: &[SessionRecord]) -> Result<CommandOutput> {
        self(arguments, log)
    }
}

#[derive(Clone)]
pub struct Commands {
    registrations: BTreeMap<String, (String, Arc<dyn Command>)>,
    session: Arc<RwLock<CommandSession>>,
    updates: tokio::sync::watch::Sender<u64>,
}
#[derive(Default)]
pub(crate) struct CommandSession {
    /// The publishing runtime's log, shared until that runtime next appends and
    /// then extended separately, so that no publication copies it whole.
    log: Arc<Vec<SessionRecord>>,
    /// The runtime `log` belongs to.
    source: Option<LogId>,
    statuses: BTreeMap<String, PluginStatus>,
    generation: u64,
    metadata: Option<SnapshotMetadata>,
    publication: u64,
}

impl CommandSession {
    pub(crate) fn capture(&self) -> Result<SessionSnapshot> {
        let metadata = self.metadata.as_ref().context("session not published")?;
        Ok(SessionSnapshot {
            records: Arc::clone(&self.log),
            settings: metadata.settings.clone(),
            cwd: metadata.cwd.clone(),
            session_path: metadata.session_path.clone(),
            generation: self.generation,
            incarnation: self.source.context("session not published")?.0.to_string(),
            publication: self.publication,
        })
    }
}

/// Identifies one runtime's append-only record log.
#[derive(Clone, Copy, PartialEq, Eq)]
struct LogId(uuid::Uuid);

impl Default for LogId {
    fn default() -> Self {
        Self(uuid::Uuid::new_v4())
    }
}

impl Default for Commands {
    fn default() -> Self {
        Self {
            registrations: BTreeMap::new(),
            session: Arc::default(),
            updates: tokio::sync::watch::channel(0).0,
        }
    }
}
impl Commands {
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.updates.subscribe()
    }
    pub fn statuses(&self) -> Vec<PluginStatus> {
        self.session
            .read()
            .unwrap()
            .statuses
            .values()
            .cloned()
            .collect()
    }

    pub(crate) fn snapshots(&self) -> SnapshotHandle {
        SnapshotHandle::new(self.session.clone())
    }

    fn publish_metadata(&self, metadata: SnapshotMetadata) {
        let mut session = self.session.write().unwrap();
        session.generation = metadata.generation;
        let retired = session.metadata.replace(metadata);
        session.publication = session.publication.wrapping_add(1);
        drop(session);
        drop(retired);
        self.updates
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    /// Returns the old log so its destruction also stays outside the capture
    /// lock. Only the publishing agent writes this session; readers may retain
    /// its immutable log for any length of time.
    fn publish(
        &self,
        source: LogId,
        records: &Arc<Vec<SessionRecord>>,
        statuses: &BTreeMap<String, PluginStatus>,
        metadata: Option<SnapshotMetadata>,
    ) -> Option<Arc<Vec<SessionRecord>>> {
        let additional = {
            let session = self.session.read().unwrap();
            (session.source == Some(source) && session.log.len() < records.len())
                .then_some(session.log.len())
        }
        .map(|from| records[from..].to_vec());
        let statuses = statuses.clone();
        let mut session = self.session.write().unwrap();
        let mut replaced = None;
        let mut unused_suffix = None;
        if session.source != Some(source) || session.log.len() > records.len() {
            replaced = Some(std::mem::replace(&mut session.log, Arc::clone(records)));
            session.source = Some(source);
        } else if let Some(additional) = additional {
            if let Some(log) =
                Arc::get_mut(&mut session.log).filter(|log| log.capacity() >= records.len())
            {
                // The usual two-log case: move the prepared suffix, not a
                // whole-log clone or reallocation under this lock.
                log.extend(additional);
            } else {
                // A retained capture or exhausted capacity needs a replacement.
                // Share the prepared runtime log rather than cloning/reallocating
                // here; the next append copies outside this lock. Unretained
                // publications with capacity keep extending separately.
                replaced = Some(std::mem::replace(&mut session.log, Arc::clone(records)));
                unused_suffix = Some(additional);
            }
        }
        let retired_statuses = std::mem::replace(&mut session.statuses, statuses);
        let retired_metadata = metadata.and_then(|metadata| {
            session.generation = metadata.generation;
            session.metadata.replace(metadata)
        });
        session.publication = session.publication.wrapping_add(1);
        drop(session);
        drop((unused_suffix, retired_statuses, retired_metadata));
        self.updates
            .send_modify(|version| *version = version.wrapping_add(1));
        replaced
    }
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.registrations.keys().map(String::as_str)
    }
    pub fn contains(&self, name: &str) -> bool {
        self.registrations.contains_key(name)
    }
    /// Whether `line` names a registered command, which `prepare` would run
    /// rather than pass on as a message. Runs nothing.
    pub fn is_command(&self, line: &str) -> bool {
        command_line(line).is_some_and(|(name, _)| self.registrations.contains_key(name))
    }
    /// Only single-line colon commands are recognized. No implicit chat rewrite.
    pub fn prepare(&self, line: &str) -> Result<Option<CommandOutput>> {
        let Some((name, args)) = command_line(line) else {
            return Ok(None);
        };
        let Some((owner, command)) = self.registrations.get(name) else {
            return Ok(None);
        };
        let (log, generation) = {
            let session = self.session.read().unwrap();
            (session.log.clone(), session.generation)
        };
        let mut output = command.run(args.trim(), &log)?;
        if let Some(input) = &mut output.input {
            validate_owned(owner, &input.records)?;
            input.generation = Some(generation);
        }
        ensure!(
            output.input.is_none() || output.control.is_none(),
            "command cannot submit both input and control"
        );
        if let Some(control) = &mut output.control {
            validate_owned(owner, &control.records)?;
            ensure!(
                control.message.len() <= 16 * 1024,
                "control message exceeds 16 KiB"
            );
            control.owner = owner.clone();
            control.generation = generation;
        }
        Ok(Some(output))
    }
}

/// A single line `:name args`, as its name and arguments.
fn command_line(line: &str) -> Option<(&str, &str)> {
    if line.contains(['\n', '\r']) {
        return None;
    }
    let rest = line.strip_prefix(':')?;
    Some(
        rest.trim()
            .split_once(char::is_whitespace)
            .unwrap_or((rest.trim(), "")),
    )
}

pub(crate) fn validate_owned(owner: &str, records: &[PluginRecord]) -> Result<()> {
    for record in records {
        ensure!(
            record.plugin == owner,
            "plugin `{owner}` cannot write records for `{}`",
            record.plugin
        );
        record.validate()?;
    }
    Ok(())
}

type Factory = Arc<dyn Fn() -> Box<dyn SessionPlugin> + Send + Sync>;

/// Frontend composition for a plugin tool that requires the local machine.
/// The wrapper must fail closed if the selected computer cannot run the tool.
pub type MachineToolRouter =
    Arc<dyn Fn(Arc<dyn Tool>, ToolDef) -> (Arc<dyn Tool>, ToolDef) + Send + Sync>;

/// Frontend composition for all bindings of an installed plugin, including
/// every reactive replacement. None omits a binding from the publication.
pub type ToolProjection =
    Arc<dyn Fn(&str, Arc<dyn Tool>, ToolDef) -> Option<(Arc<dyn Tool>, ToolDef)> + Send + Sync>;

fn project_tool(
    projection: Option<&ToolProjection>,
    owner: &str,
    tool: Arc<dyn Tool>,
    def: ToolDef,
) -> Option<(Arc<dyn Tool>, ToolDef)> {
    match projection {
        Some(project) => project(owner, tool, def),
        None => Some((tool, def)),
    }
}

/// The sole plugin registration surface. Installations are startup-only. Runtime
/// handlers, tools, and middleware are separate objects, not a shared &mut lock.
pub struct PluginHost {
    pub(crate) owner: String,
    pub(crate) tools: Vec<(Arc<dyn Tool>, ToolDef)>,
    declared_tools: BTreeSet<String>,
    pub(crate) machine_tool_router: Option<MachineToolRouter>,
    pub(crate) tool_projection: Option<ToolProjection>,
    reactive_tools: Option<PluginTools>,
    pub(crate) commands: BTreeMap<String, Arc<dyn Command>>,
    pub(crate) factory: Option<Factory>,
    pub(crate) interceptors: Vec<Box<dyn ModelInterceptor>>,
    pub(crate) gates: Vec<Arc<dyn ToolGate>>,
    pub(crate) compactor: Option<SharedCompactor>,
    pub(crate) stop_policy: Option<Box<dyn crate::stop::StopPolicy>>,
}

impl PluginHost {
    pub(crate) fn new(owner: &str) -> Result<Self> {
        valid_name(owner)?;
        Ok(Self {
            owner: owner.into(),
            tools: Vec::new(),
            declared_tools: BTreeSet::new(),
            machine_tool_router: None,
            tool_projection: None,
            reactive_tools: None,
            commands: BTreeMap::new(),
            factory: None,
            interceptors: Vec::new(),
            gates: Vec::new(),
            compactor: None,
            stop_policy: None,
        })
    }
    pub fn namespace(&self) -> &str {
        &self.owner
    }
    pub fn tool(&mut self, tool: Arc<dyn Tool>, definition: ToolDef) -> Result<()> {
        self.register_tool(tool, definition, false)
    }

    fn register_tool(
        &mut self,
        tool: Arc<dyn Tool>,
        definition: ToolDef,
        reject_machine_arg: bool,
    ) -> Result<()> {
        ensure!(
            self.reactive_tools.is_none(),
            "use the plugin tool-set publisher for further tools"
        );
        ensure!(
            self.declared_tools.insert(definition.name.clone()),
            "duplicate plugin tool `{}`",
            definition.name
        );
        let Some((tool, definition)) =
            project_tool(self.tool_projection.as_ref(), &self.owner, tool, definition)
        else {
            return Ok(());
        };
        self.tools.push((
            Arc::new(OwnedTool {
                owner: self.owner.clone(),
                inner: tool,
                immediate: definition.asyncness == Async::Never,
                reject_machine_arg,
            }),
            definition,
        ));
        Ok(())
    }
    /// Register a tool that uses local machine resources. When the frontend
    /// routes machine tools, its selected computer and no-fallback policy
    /// apply before the executor runs. The routing layer owns the `computer`
    /// argument; the implementation never receives it.
    pub fn machine_tool(&mut self, tool: Arc<dyn Tool>, definition: ToolDef) -> Result<()> {
        ensure!(
            tool.coordinator().is_none(),
            "machine tool `{}` cannot be a coordinator; register coordinators with PluginHost::tool",
            definition.name
        );
        let properties = definition.parameters.get("properties");
        ensure!(
            definition.parameters.is_object()
                && definition
                    .parameters
                    .get("type")
                    .is_none_or(|value| value == "object")
                && properties.is_none_or(serde_json::Value::is_object),
            "machine tool `{}` requires an object argument schema",
            definition.name,
        );
        ensure!(
            properties.and_then(|value| value.get("computer")).is_none()
                && !definition
                    .parameters
                    .get("required")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|required| required.iter().any(|name| name == "computer")),
            "machine tool `{}` declares the reserved argument `computer`",
            definition.name,
        );
        if let Some(route) = &self.machine_tool_router {
            let (tool, definition) = route(tool, definition);
            self.register_tool(tool, definition, false)
        } else {
            self.register_tool(tool, definition, true)
        }
    }

    /// One owner-scoped source whose immutable schema/executor bindings can change.
    pub fn tools(&mut self, initial: crate::tool::ToolSet) -> Result<PluginTools> {
        ensure!(
            self.declared_tools.is_empty() && self.reactive_tools.is_none(),
            "plugin already registered a tool source"
        );
        let publisher = PluginTools {
            owner: self.owner.clone(),
            tool_projection: self.tool_projection.clone(),
            state: Arc::new(Mutex::new(Publication::default())),
        };
        publisher.set(initial)?;
        self.reactive_tools = Some(publisher.clone());
        Ok(publisher)
    }
    pub fn command(&mut self, name: &str, command: impl Command + 'static) -> Result<()> {
        valid_name(name)?;
        ensure!(
            !self.commands.contains_key(name),
            "duplicate plugin command `{name}`"
        );
        self.commands.insert(name.into(), Arc::new(command));
        Ok(())
    }
    pub fn on_record<P: SessionPlugin + 'static>(
        &mut self,
        factory: impl Fn() -> P + Send + Sync + 'static,
    ) -> Result<()> {
        ensure!(
            self.factory.is_none(),
            "plugin already registered a record handler"
        );
        self.factory = Some(Arc::new(move || Box::new(factory())));
        Ok(())
    }
    pub fn model_interceptor(&mut self, interceptor: impl ModelInterceptor + 'static) {
        self.interceptors.push(Box::new(interceptor));
    }
    pub fn stop_policy(&mut self, policy: impl crate::stop::StopPolicy + 'static) -> Result<()> {
        ensure!(
            self.stop_policy.is_none(),
            "plugin already registered a stop policy"
        );
        self.stop_policy = Some(Box::new(policy));
        Ok(())
    }

    pub fn tool_gate(&mut self, gate: impl ToolGate + 'static) {
        self.gates.push(Arc::new(gate));
    }
    pub fn managed_compactor(
        &mut self,
        compactor: crate::managed::Managed<crate::compaction::Instance>,
    ) -> Result<()> {
        ensure!(
            self.compactor.is_none(),
            "plugin already registered a compactor"
        );
        self.compactor = Some(SharedCompactor::managed(compactor));
        Ok(())
    }
    pub fn compactor(&mut self, compactor: impl Compactor + 'static) -> Result<()> {
        self.compactor_at_percent(compactor, crate::compaction::DEFAULT_TRIGGER_PERCENT)
    }
    pub fn compactor_at_percent(
        &mut self,
        compactor: impl Compactor + 'static,
        percent: u64,
    ) -> Result<()> {
        let trigger = crate::compaction::Trigger::Percent(percent);
        trigger.validate()?;
        ensure!(
            self.compactor.is_none(),
            "plugin already registered a compactor"
        );
        self.compactor = Some(SharedCompactor::new(compactor, trigger));
        Ok(())
    }
}

/// Reactive publication remains a PluginHost capability, including ownership
/// checks for facts returned by replacement executors.
#[derive(Clone)]
pub struct PluginTools {
    owner: String,
    tool_projection: Option<ToolProjection>,
    state: Arc<Mutex<Publication>>,
}
#[derive(Default)]
struct Publication {
    initial: crate::tool::ToolSet,
    published: Option<crate::tool::Definitions>,
    updates: Option<tokio::sync::watch::Sender<u64>>,
}
impl PluginTools {
    pub fn set(&self, tools: crate::tool::ToolSet) -> Result<()> {
        let mut wrapped = crate::tool::ToolSet::new();
        for binding in tools.bindings {
            if let Some((tool, def)) = project_tool(
                self.tool_projection.as_ref(),
                &self.owner,
                binding.tool,
                binding.def,
            ) {
                wrapped.push(
                    Arc::new(OwnedTool {
                        owner: self.owner.clone(),
                        inner: tool,
                        immediate: def.asyncness == Async::Never,
                        reject_machine_arg: false,
                    }),
                    def,
                );
            }
        }
        let mut state = self.state.lock().unwrap();
        if let Some(published) = &state.published {
            published.set(wrapped)?;
        } else {
            state.initial = wrapped;
        }
        if let Some(updates) = &state.updates {
            updates.send_modify(|version| *version = version.wrapping_add(1));
        }
        Ok(())
    }
    fn publish(&self, registry: &Registry, updates: tokio::sync::watch::Sender<u64>) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        state.published = Some(registry.register_set(std::mem::take(&mut state.initial))?);
        state.updates = Some(updates);
        Ok(())
    }
}

struct OwnedTool {
    owner: String,
    inner: Arc<dyn Tool>,
    immediate: bool,
    reject_machine_arg: bool,
}

#[async_trait]
impl Tool for OwnedTool {
    fn effect(&self) -> crate::tool::Effect {
        self.inner.effect()
    }

    fn plugin_namespace(&self) -> Option<&str> {
        Some(&self.owner)
    }

    fn fork_for_agent(&self, agent: &str) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(Self {
            owner: self.owner.clone(),
            inner: self.inner.fork_for_agent(agent)?,
            immediate: self.immediate,
            reject_machine_arg: self.reject_machine_arg,
        }))
    }
    fn scoped_to_computer(&self, computer: &str, cwd: &std::path::Path) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(Self {
            owner: self.owner.clone(),
            inner: self.inner.scoped_to_computer(computer, cwd)?,
            immediate: self.immediate,
            reject_machine_arg: self.reject_machine_arg,
        }))
    }
    fn attached_computer(&self) -> Option<String> {
        self.inner.attached_computer()
    }
    fn restore_attachment(&self, computer: &str) -> bool {
        self.inner.restore_attachment(computer)
    }
    fn local_executor(&self) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(Self {
            owner: self.owner.clone(),
            inner: self.inner.local_executor()?,
            immediate: self.immediate,
            reject_machine_arg: self.reject_machine_arg,
        }))
    }
    fn supports_nested(&self) -> bool {
        self.inner.supports_nested()
    }
    fn coordinator(&self) -> Option<&dyn crate::execution::Coordinator> {
        if self.reject_machine_arg {
            None
        } else {
            self.inner.coordinator()
        }
    }
    fn output_schema(&self) -> Option<serde_json::Value> {
        self.inner.output_schema()
    }
    fn renderer(&self) -> Option<&dyn crate::tool::ToolRenderer> {
        self.inner.renderer()
    }
    fn mcp_origin(&self) -> Option<(&str, &str)> {
        self.inner.mcp_origin()
    }
    fn configure(
        &self,
        settings: &crate::tool::BuiltinSettings,
        def: &ToolDef,
    ) -> Option<(Arc<dyn Tool>, ToolDef)> {
        let (inner, def) = self.inner.configure(settings, def)?;
        Some((
            Arc::new(Self {
                owner: self.owner.clone(),
                inner,
                immediate: def.asyncness == Async::Never,
                reject_machine_arg: self.reject_machine_arg,
            }),
            def,
        ))
    }
    async fn run(&self, args: serde_json::Value, ctx: &ToolCtx) -> ToolOut {
        if self.reject_machine_arg && args.get("computer").is_some() {
            return ToolOut::err(
                "this session does not route machine tools; explicit computer refused, no local fallback",
            );
        }
        match self.inner.run(args, ctx).await {
            ToolOut::Done(mut done) => {
                if !done.records.is_empty() {
                    if !self.immediate || done.is_error {
                        return ToolOut::err(
                            "plugin facts require a successful immediate tool result",
                        );
                    }
                    if let Err(error) = validate_owned(&self.owner, &done.records) {
                        return ToolOut::err(model_error(&error));
                    }
                    done.records_owner = Some(self.owner.clone());
                }
                ToolOut::Done(done)
            }
            ToolOut::Deferred(work) => ToolOut::Deferred(work.map(|done| async move {
                if !done.records.is_empty() {
                    Done::err("deferred results cannot append plugin records")
                } else {
                    done
                }
            })),
        }
    }
}

#[derive(Clone)]
struct ContextEntry {
    text: String,
    anchor: usize,
}

#[derive(Default)]
pub(crate) struct PluginRuntime {
    /// Shared with the published command snapshot until the next append.
    pub(crate) records: Arc<Vec<SessionRecord>>,
    pub(crate) history: Vec<Item>,
    log: LogId,
    factories: BTreeMap<String, Factory>,
    handlers: BTreeMap<String, Box<dyn SessionPlugin>>,
    contexts: BTreeMap<(String, String), ContextEntry>,
    statuses: BTreeMap<String, PluginStatus>,
    user_requests: BTreeMap<String, (usize, String)>,
    installed: BTreeSet<String>,
    pub(crate) commands: Commands,
    failed: Option<String>,
}

impl PluginRuntime {
    /// Returns the log another runtime published, which this one replaces.
    pub(crate) fn publish(
        &self,
        metadata: Option<SnapshotMetadata>,
    ) -> Option<Arc<Vec<SessionRecord>>> {
        if self.failed.is_some() {
            // A callback can fail halfway through a durable group. Later idle
            // settings changes remain legal, but must not expose that private
            // partially applied log or its status projections.
            if let Some(metadata) = metadata {
                self.commands.publish_metadata(metadata);
            }
            return None;
        }
        self.commands
            .publish(self.log, &self.records, &self.statuses, metadata)
    }

    /// A writer may canonicalize its identity on the first successful append.
    /// Retain effective settings/cwd but publish that identity with the group.
    pub(crate) fn publish_committed(
        &self,
        session_path: Option<std::path::PathBuf>,
    ) -> Option<Arc<Vec<SessionRecord>>> {
        let metadata = self.commands.session.read().unwrap().metadata.clone();
        self.publish(metadata.map(|mut metadata| {
            metadata.session_path = session_path;
            metadata
        }))
    }

    pub(crate) fn install(&mut self, host: &mut PluginHost, registry: &Registry) -> Result<()> {
        ensure!(
            self.records.is_empty(),
            "plugins must be installed before session replay/execution"
        );
        ensure!(
            !self.installed.contains(&host.owner),
            "duplicate plugin `{}`",
            host.owner
        );
        for name in host.commands.keys() {
            ensure!(!self.commands.contains(name), "duplicate command `{name}`");
        }
        let handler = host
            .factory
            .as_ref()
            .map(|factory| {
                catch_unwind(AssertUnwindSafe(|| factory()))
                    .map_err(|_| anyhow::anyhow!("plugin `{}` factory panicked", host.owner))
            })
            .transpose()?;
        // Registry publishes a set atomically and rejects collisions.
        let mut set = crate::tool::ToolSet::new();
        for (tool, def) in &host.tools {
            set.push(tool.clone(), def.clone());
        }
        if let Some(publisher) = &host.reactive_tools {
            publisher.publish(registry, self.commands.updates.clone())?;
        } else if !set.is_empty() {
            registry.register_set(set)?;
        }
        self.installed.insert(host.owner.clone());
        if let Some(factory) = host.factory.take() {
            self.handlers.insert(
                host.owner.clone(),
                handler.expect("factory constructed before publication"),
            );
            self.factories.insert(host.owner.clone(), factory);
        }
        for (name, command) in std::mem::take(&mut host.commands) {
            self.commands
                .registrations
                .insert(name, (host.owner.clone(), command));
        }
        Ok(())
    }
    pub(crate) fn ensure_ready(&self) -> Result<()> {
        if let Some(error) = &self.failed {
            bail!("session stopped; reopen/replay before continuing: {error}");
        }
        Ok(())
    }
    pub(crate) fn poison(&mut self, error: impl ToString) {
        self.failed = Some(error.to_string());
    }
    fn fresh(&self) -> Result<Self> {
        let mut fresh = Self {
            factories: self.factories.clone(),
            installed: self.installed.clone(),
            commands: self.commands.clone(),
            ..Self::default()
        };
        fresh.handlers = fresh
            .factories
            .iter()
            .map(|(id, factory)| {
                let handler = catch_unwind(AssertUnwindSafe(|| factory()))
                    .map_err(|_| anyhow::anyhow!("plugin `{id}` factory panicked"))?;
                Ok((id.clone(), handler))
            })
            .collect::<Result<_>>()?;
        Ok(fresh)
    }
    /// Fresh handlers that have processed `records`, which become this log.
    pub(crate) fn replay(&self, records: Vec<SessionRecord>) -> Result<Self> {
        let mut fresh = self.fresh()?;
        fresh.replay_log(&records, records.len())?;
        fresh.records = Arc::new(records);
        Ok(fresh)
    }
    pub(crate) fn preflight(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.ensure_ready()?;
        let mut preview = self.fresh()?;
        // Replay the proposal after the committed log in place rather than
        // copying the log: extend it for the preview, then take that back.
        let committed = self.records.len();
        owned(&mut self.records).extend_from_slice(records);
        let proposed = Proposed(&mut self.records, committed);
        preview.replay_log(proposed.0, committed)
    }
    pub(crate) fn apply(&mut self, record: SessionRecord) -> Result<()> {
        self.ensure_ready()?;
        let result = self.apply_inner(record);
        if let Err(error) = &result {
            self.poison(model_error(error));
        }
        result
    }
    fn apply_inner(&mut self, record: SessionRecord) -> Result<()> {
        self.admit(&record)?;
        let compacted = match &record {
            SessionRecord::Item(item) => {
                self.history.push(item.clone());
                None
            }
            SessionRecord::Compacted(history) => {
                self.history = history.clone();
                Some(human_anchor(&self.history))
            }
            _ => None,
        };
        owned(&mut self.records).push(record);
        // Handlers borrow the log and history while the rest of `self` changes.
        let log = Arc::clone(&self.records);
        let history = std::mem::take(&mut self.history);
        let result = self.react(
            &log,
            History::Built(&history),
            history.len(),
            compacted,
            false,
        );
        self.history = history;
        result
    }
    /// Process every record as `apply` would, without copying `log` or
    /// building the base conversation for each record. A record failing
    /// here would have failed `apply` too, except that the first `committed`
    /// records are exempt from the context budget: they passed it when they were
    /// accepted, and a handler may since word the same facts at greater length.
    fn replay_log(&mut self, log: &[SessionRecord], committed: usize) -> Result<()> {
        let mut built = None;
        let mut history_len = 0;
        for at in 0..log.len() {
            let record = &log[at];
            self.admit(record)?;
            let compacted = match record {
                SessionRecord::Item(_) => {
                    history_len += 1;
                    None
                }
                SessionRecord::Compacted(history) => {
                    history_len = history.len();
                    Some(human_anchor(history))
                }
                _ => None,
            };
            let lazy = LazyHistory {
                log: &log[..=at],
                built: OnceCell::new(),
                earlier: Cell::new(built.take()),
            };
            let result = self.react(
                &log[..=at],
                History::Lazy(&lazy),
                history_len,
                compacted,
                at < committed,
            );
            built = lazy.into_built();
            if let Err(error) = result {
                self.poison(model_error(&error));
                return Err(error);
            }
        }
        self.history = advance(built, log);
        Ok(())
    }
    fn admit(&self, record: &SessionRecord) -> Result<()> {
        if let SessionRecord::Plugin(record) = record {
            record.validate()?;
            ensure!(
                self.handlers.contains_key(&record.plugin),
                "session requires unavailable plugin `{}`",
                record.plugin
            );
        }
        Ok(())
    }
    /// Run every handler on the last record of `log`, then install what they
    /// changed, all of it or none. `compacted` is where context moves when
    /// that record replaced the base conversation, which is `history_len` long.
    fn react(
        &mut self,
        log: &[SessionRecord],
        history: History<'_>,
        history_len: usize,
        compacted: Option<usize>,
        committed: bool,
    ) -> Result<()> {
        if let Some(anchor) = compacted {
            for entry in self.contexts.values_mut() {
                entry.anchor = anchor;
            }
        }
        let record = log.last().expect("a record to react to");
        let mut outputs = Vec::new();
        // Copied only when a handler changes them, so that the usual record,
        // which changes nothing, costs nothing.
        let mut statuses = None;
        let mut user_requests = None;
        for (owner, handler) in &mut self.handlers {
            let mut cx = SessionCx {
                log,
                history,
                output: None,
                status: None,
                user_request: None,
            };
            catch_unwind(AssertUnwindSafe(|| handler.on_record(record, &mut cx)))
                .map_err(|_| anyhow::anyhow!("plugin `{owner}` record handler panicked"))?
                .with_context(|| format!("plugin `{owner}` record handler failed"))?;
            if let Some(output) = cx.output {
                outputs.push((owner.clone(), output));
            }
            if let Some(request) = cx.user_request {
                let user_requests = user_requests.get_or_insert_with(|| self.user_requests.clone());
                if let Some(request) = request {
                    user_requests.insert(owner.clone(), request);
                } else {
                    user_requests.remove(owner);
                }
            }
            if let Some(status) = cx.status {
                let statuses = statuses.get_or_insert_with(|| self.statuses.clone());
                if let Some(status) = status {
                    statuses.insert(owner.clone(), status);
                } else {
                    statuses.remove(owner);
                }
            }
        }
        // Unchanged context was within its budget when it last changed.
        if !outputs.is_empty() {
            let size = |contexts: &BTreeMap<_, ContextEntry>| -> usize {
                contexts.values().map(|entry| entry.text.len()).sum()
            };
            let before = size(&self.contexts);
            let anchor = compacted.unwrap_or(history_len);
            let mut contexts = self.contexts.clone();
            for (owner, output) in outputs {
                contexts.retain(|(id, key), _| id != &owner || output.contains_key(key));
                for (key, text) in output {
                    let identity = (owner.clone(), key);
                    if contexts
                        .get(&identity)
                        .is_some_and(|entry| entry.text == text)
                    {
                        continue;
                    }
                    contexts.insert(identity, ContextEntry { text, anchor });
                }
            }
            // A resumed session may already be over the budget. It must still be
            // able to compact and unload, so only growth is refused.
            ensure!(
                committed || size(&contexts) <= before.max(MAX_CONTEXT_BYTES),
                "plugin context exceeds {MAX_CONTEXT_BYTES} bytes; unload a skill before loading more"
            );
            self.contexts = contexts;
        }
        if let Some(statuses) = statuses {
            self.statuses = statuses;
        }
        if let Some(user_requests) = user_requests {
            self.user_requests = user_requests;
        }
        Ok(())
    }
    /// Move `owners`' context to the end of the base conversation: the boundary
    /// where work a control woke resumes. Anything appended since the control
    /// committed — a response it arrived during — was produced without it.
    pub(crate) fn reanchor(&mut self, owners: &[String]) {
        let end = self.history.len();
        for ((owner, _), entry) in &mut self.contexts {
            if owners.contains(owner) {
                entry.anchor = end;
            }
        }
    }
    pub(crate) fn user_request(&self) -> String {
        let human = self
            .records
            .iter()
            .enumerate()
            .rev()
            .find_map(|(at, record)| match record {
                SessionRecord::Item(Item::Message {
                    text,
                    origin: None,
                    role: crate::item::Role::User,
                    ..
                }) => Some((at + 1, text.as_str())),
                _ => None,
            });
        human
            .into_iter()
            .chain(
                self.user_requests
                    .values()
                    .map(|(at, text)| (*at, text.as_str())),
            )
            .max_by_key(|(at, _)| *at)
            .map_or_else(String::new, |(_, text)| text.to_owned())
    }
    pub(crate) fn materialize(&self) -> Result<Vec<Item>> {
        self.ensure_ready()?;
        // True boundaries only: never insert a user message between a call and
        // its result, including parallel batches with several outstanding calls.
        let mut open: Vec<&str> = Vec::new();
        let mut safe = vec![true];
        for item in &self.history {
            match item {
                Item::ToolCall { id, .. } => open.push(id),
                Item::ToolResult { id, .. } => {
                    if let Some(at) = open.iter().position(|pending| *pending == id) {
                        open.remove(at);
                    }
                }
                _ => {}
            }
            safe.push(open.is_empty());
        }
        let mut insertions: BTreeMap<usize, Vec<Item>> = BTreeMap::new();
        for entry in self.contexts.values() {
            let start = entry.anchor.min(self.history.len());
            let at = (start..safe.len())
                .find(|at| safe[*at])
                .context("cannot assemble plugin context during an incomplete tool exchange")?;
            insertions
                .entry(at)
                .or_default()
                .push(Item::user(&entry.text));
        }
        let mut items = Vec::new();
        for at in 0..=self.history.len() {
            if let Some(context) = insertions.remove(&at) {
                items.extend(context);
            }
            if let Some(item) = self.history.get(at) {
                items.push(item.clone());
            }
        }
        Ok(items)
    }
}

/// Where context added at a compaction is anchored: before the latest human
/// input it retained.
fn human_anchor(history: &[Item]) -> usize {
    history
        .iter()
        .rposition(Item::is_human_input)
        .unwrap_or(history.len())
}

/// A log to append to. A published snapshot still sharing it gets the old one.
fn owned(records: &mut Arc<Vec<SessionRecord>>) -> &mut Vec<SessionRecord> {
    if Arc::get_mut(records).is_none() {
        *records = Arc::new(copy_log(records));
    }
    Arc::get_mut(records).expect("unshared after copying")
}

/// A copy of a whole log, which for a long session is hundreds of megabytes
/// of strings: across threads when there is enough of it.
fn copy_log(records: &[SessionRecord]) -> Vec<SessionRecord> {
    const PER_THREAD: usize = 4096;
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(records.len() / PER_THREAD);
    if threads < 2 {
        return records.to_vec();
    }
    std::thread::scope(|scope| {
        let parts: Vec<_> = records
            .chunks(records.len().div_ceil(threads))
            .map(|part| scope.spawn(move || part.to_vec()))
            .collect();
        let mut copy = Vec::with_capacity(records.len());
        for part in parts {
            copy.extend(
                part.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            );
        }
        copy
    })
}

/// A log extended by proposed records, cut back to `.1` records when dropped.
struct Proposed<'a>(&'a mut Arc<Vec<SessionRecord>>, usize);

impl Drop for Proposed<'_> {
    fn drop(&mut self) {
        owned(self.0).truncate(self.1);
    }
}

/// The base conversation through the end of `log` for a replaying handler,
/// built on first use from whatever an earlier record's handlers built.
struct LazyHistory<'a> {
    log: &'a [SessionRecord],
    built: OnceCell<Vec<Item>>,
    /// The base conversation through a prefix of `log`, and its length.
    earlier: Cell<Option<(Vec<Item>, usize)>>,
}

impl LazyHistory<'_> {
    fn get(&self) -> &[Item] {
        self.built
            .get_or_init(|| advance(self.earlier.take(), self.log))
    }
    /// What the next record's history can start from.
    fn into_built(self) -> Option<(Vec<Item>, usize)> {
        let len = self.log.len();
        match self.built.into_inner() {
            Some(items) => Some((items, len)),
            None => self.earlier.into_inner(),
        }
    }
}

/// The base conversation through `log`, continued from the one through a
/// prefix of it. Only the latest replacement and what follows it are copied.
fn advance(earlier: Option<(Vec<Item>, usize)>, log: &[SessionRecord]) -> Vec<Item> {
    let (mut items, from) = earlier.unwrap_or_default();
    let rest = &log[from..];
    let mut start = 0;
    if let Some(at) = rest
        .iter()
        .rposition(|record| matches!(record, SessionRecord::Compacted(_)))
        && let SessionRecord::Compacted(replacement) = &rest[at]
    {
        items = replacement.clone();
        start = at + 1;
    }
    items.extend(rest[start..].iter().filter_map(|record| match record {
        SessionRecord::Item(item) => Some(item.clone()),
        _ => None,
    }));
    items
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod pending_tests {
    use super::*;
    use crate::tool::{Pending, WaitMode};

    struct Once(Mutex<Option<Pending>>);

    #[async_trait]
    impl Tool for Once {
        async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
            ToolOut::Deferred(self.0.lock().unwrap().take().unwrap())
        }
    }

    #[test]
    fn an_owned_tool_keeps_the_effect_of_its_tool() {
        struct Observer;
        #[async_trait]
        impl Tool for Observer {
            fn effect(&self) -> crate::tool::Effect {
                crate::tool::Effect::ReadOnly
            }
            async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
                ToolOut::ok("seen")
            }
        }
        let owned = |inner: Arc<dyn Tool>| OwnedTool {
            owner: "test".into(),
            inner,
            immediate: false,
            reject_machine_arg: false,
        };
        assert_eq!(
            owned(Arc::new(Observer)).effect(),
            crate::tool::Effect::ReadOnly
        );
        assert_eq!(
            owned(Arc::new(Once(Mutex::new(None)))).effect(),
            crate::tool::Effect::Effectful
        );
    }

    #[test]
    fn owned_wrapper_forwards_the_attachment() {
        crate::mock::assert_forwards_the_attachment(&OwnedTool {
            owner: "test".into(),
            inner: Arc::new(crate::mock::Attached),
            immediate: false,
            reject_machine_arg: false,
        });
    }

    async fn wrapped(out: ToolOut) -> Pending {
        let ToolOut::Deferred(work) = out else {
            panic!("owned work required");
        };
        let started = work.started;
        let tool = OwnedTool {
            owner: "test".into(),
            inner: Arc::new(Once(Mutex::new(Some(work)))),
            immediate: false,
            reject_machine_arg: false,
        };
        let ToolOut::Deferred(work) = tool
            .run(serde_json::json!({}), &ToolCtx { cwd: "/tmp".into() })
            .await
        else {
            panic!("wrapper must preserve owned work");
        };
        assert_eq!(work.started, started, "wrapping must not reset the clock");
        work
    }

    #[test]
    fn machine_tool_rejects_coordinator_executors() {
        struct Program;
        #[async_trait]
        impl crate::execution::Coordinator for Program {
            async fn execute(
                &self,
                _: serde_json::Value,
                _: Arc<dyn crate::execution::Host>,
            ) -> Result<serde_json::Value, String> {
                unreachable!("registration test cannot execute the coordinator");
            }
        }
        #[async_trait]
        impl Tool for Program {
            fn coordinator(&self) -> Option<&dyn crate::execution::Coordinator> {
                Some(self)
            }
            async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
                unreachable!("registration test cannot run the tool");
            }
        }
        let mut host = PluginHost::new("coordinator-fixture").unwrap();
        let definition = ToolDef {
            name: "program".into(),
            description: "Fixture".into(),
            parameters: serde_json::json!({"type":"object"}),
            asyncness: Async::Never,
            concurrency: Default::default(),
        };
        let error = host
            .machine_tool(Arc::new(Program), definition.clone())
            .unwrap_err();
        assert!(error.to_string().contains("cannot be a coordinator"));
        assert!(host.tool(Arc::new(Program), definition).is_ok());
    }

    #[tokio::test]
    async fn unrouted_machine_tool_refuses_explicit_computer_even_with_open_schema() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Probe(AtomicUsize);
        #[async_trait]
        impl Tool for Probe {
            async fn run(&self, args: serde_json::Value, _: &ToolCtx) -> ToolOut {
                assert!(args.get("computer").is_none());
                self.0.fetch_add(1, Ordering::SeqCst);
                ToolOut::ok("local execution")
            }
        }

        let mut host = PluginHost::new("machine-fixture").unwrap();
        let probe = Arc::new(Probe(AtomicUsize::new(0)));
        let mut def = ToolDef {
            name: "machine_probe".into(),
            description: "Fixture".into(),
            parameters: serde_json::json!({"type":"string"}),
            asyncness: Async::Never,
            concurrency: Default::default(),
        };
        assert!(host.machine_tool(probe.clone(), def.clone()).is_err());
        def.parameters = serde_json::json!({"type":"object"});
        host.machine_tool(probe.clone(), def).unwrap();
        let ctx = ToolCtx { cwd: ".".into() };
        let tool = &host.tools[0].0;
        for args in [
            serde_json::json!({"computer":"remote"}),
            serde_json::json!({"computer":null}),
        ] {
            let ToolOut::Done(result) = tool.run(args, &ctx).await else {
                panic!("expected refusal")
            };
            assert!(result.is_error);
            assert_eq!(probe.0.load(Ordering::SeqCst), 0);
        }
        let ToolOut::Done(result) = tool.run(serde_json::json!({}), &ctx).await else {
            panic!("expected result")
        };
        assert!(!result.is_error);
        assert_eq!(probe.0.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn owned_wrapper_preserves_foreground_admission() {
        let work = wrapped(ToolOut::foreground(async { Done::ok("foreground") })).await;
        assert!(matches!(work.mode, WaitMode::New { background: false }));
        assert_eq!(work.await, Done::ok("foreground"));
    }

    #[tokio::test]
    async fn owned_wrapper_preserves_collect_subject() {
        let tasks = crate::task::Tasks::new();
        let id = tasks.spawn("test", "{}", async { Done::ok("collected") });
        let work = wrapped(ToolOut::collect(tasks.clone(), id, None)).await;
        assert!(matches!(&work.mode, WaitMode::Collect { id: subject, .. } if *subject == id));
        assert_eq!(work.await.text, "collected");
        assert!(tasks.take(id).is_none(), "the same task was collected once");
    }

    #[tokio::test]
    async fn owned_background_results_still_reject_plugin_records() {
        let work = wrapped(ToolOut::deferred(async {
            Done {
                records: vec![PluginRecord::new("test", 1, serde_json::json!({}))],
                ..Done::ok("invalid fact")
            }
        }))
        .await;
        assert!(matches!(
            work.mode,
            WaitMode::New {
                background: true,
                ..
            }
        ));
        assert_eq!(
            work.await,
            Done::err("deferred results cannot append plugin records")
        );
    }
}
