//! The loop.
//!
//! Send the conversation to the provider, append whatever comes back, run any
//! tools it asked for, repeat until it stops asking. That is the entire agent;
//! everything else in this crate exists to keep this function short.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;

use crate::action::{
    Action, Directory, Outcome as ActionOutcome, PendingAction, Resumed, Selection, Settings,
};
use crate::compaction::{CompactorInterceptor, Outcome as CompactionOutcome, SharedCompactor};
use crate::diagnostics::{diagnostic_error, model_error};
use crate::encode::{Change, encode};
use crate::event::{Event, EventTx};
use crate::gate::ToolGate;
#[cfg(test)]
use crate::gate::{GateDecision, ToolGateCall};
use crate::inbox::{Entry as InboxEntry, Inbox};
use crate::interceptor::{
    AuxiliaryRequest, InterceptorCx, ModelCall, ModelInfo, ModelInterceptor, ModelNext,
};
use crate::item::{Cost, Item, Role, Usage};
use crate::plugin::{Commands, PluginHost, PluginRuntime};
use crate::provider::{
    EffortOptions, EffortRefusal, Provider, ProviderId, Providers, Request, ResampleReason,
    Response, ResponseFailure,
};
use crate::session::{
    AuxiliaryCall, AuxiliaryOutcome, ItemShape, PostCommitError, SessionRecord, SessionWriter,
    UsageSample,
};
use crate::snapshot::{SnapshotHandle, SnapshotMetadata};
use crate::state::{PendingCall, Phase, Rejected, State};
use crate::stop::{StopDecision, StopPolicy, StopProposal, StopSnapshot};
use crate::task;
#[cfg(test)]
use crate::tool::ToolOut;
use crate::tool::{CatalogSnapshot, Concurrency, Done, Registry, ToolCtx};
use futures_util::stream::{FuturesUnordered, StreamExt};

mod automatic_name;
pub use automatic_name::AUTOMATIC_NAME_PROMPT_PREFIX;

/// A claimed command remains visible while its future is suspended. Dropping
/// that future clears the running marker and reports cancellation exactly once.
struct RunningAction {
    inbox: Inbox,
    action: PendingAction,
    tx: EventTx,
    started: std::time::Instant,
    finished: bool,
}

impl RunningAction {
    fn new(inbox: Inbox, action: PendingAction, tx: EventTx) -> Self {
        let _ = tx.send(Event::ActionStarted(action.clone()));
        Self {
            inbox,
            action,
            tx,
            started: std::time::Instant::now(),
            finished: false,
        }
    }

    fn finish(mut self, result: Result<ActionOutcome, String>) {
        self.finished = true;
        self.inbox.finish_action(self.action.id);
        let _ = self.tx.send(Event::ActionFinished {
            action: self.action.clone(),
            result,
            elapsed: self.started.elapsed(),
        });
    }
}

impl Drop for RunningAction {
    fn drop(&mut self) {
        if !self.finished {
            self.inbox.finish_action(self.action.id);
            let _ = self.tx.send(Event::ActionFinished {
                action: self.action.clone(),
                result: Err(
                    if matches!(self.action.action, Action::Name(_) | Action::GenerateName) {
                        "action cancelled; started session metadata IO may still complete".into()
                    } else {
                        "action cancelled".into()
                    },
                ),
                elapsed: self.started.elapsed(),
            });
        }
    }
}

const NAME_PROMPT: &str = "Name this conversation for a list of saved sessions. Do not \
    continue the task. Reply with only a JSON object of the form \
    {\"name\": \"...\"}, where name is a short, specific title of at most six words, \
    without quotes or trailing punctuation.";

/// Accept exactly `{"name": "..."}` as the assistant's text, allowing only a
/// Markdown code fence around it, and nothing but prose or reasoning beside it.
fn parse_generated_name(items: &[Item]) -> Result<String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Named {
        name: String,
    }
    let mut text = String::new();
    for item in items {
        match item {
            Item::Message {
                role: crate::item::Role::Assistant,
                text: part,
                ..
            } => text.push_str(part),
            Item::Reasoning { .. } => {}
            _ => bail!("the model did not answer with a name; nothing was saved"),
        }
    }
    let text = text.trim();
    let json = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .and_then(|rest| rest.strip_suffix("```"))
        .unwrap_or(text)
        .trim();
    let named: Named = serde_json::from_str(json)
        .with_context(|| format!("the model's name was not the requested JSON: {text:?}"))?;
    Ok(crate::session_store::validate_name(&named.name)?.to_owned())
}

/// The loop, plus the IO the machine deliberately has none of.
///
/// Everything that is state lives in [`State`]. What is left here is a
/// provider client, a tool registry, a system prompt and a log file — handles
/// and config, not state. If a field wants to change during a run it belongs
/// in `State`, where the phase can have an opinion about it.
pub struct Agent {
    provider: Arc<dyn Provider>,
    retry: crate::managed::Managed<crate::retry::RetryPolicy>,
    providers: Providers,
    tools: Registry,
    /// The request's system prompt, composed from the parts below whenever one
    /// of them changes, so every request sends identical bytes in between.
    system: String,
    /// The same prompt for a request whose only direct tool is `script`;
    /// differs from `system` only with `tool_guidance`.
    system_script: String,
    /// What `with_system` was given.
    base_system: String,
    /// Follow the base prompt with how to use the tools, which depends on
    /// whether they are direct or reached through `script` (`with_tool_guidance`).
    tool_guidance: bool,
    context: crate::context::ContextFiles,
    context_files: Vec<PathBuf>,
    /// Discover context files again on `ChangeDirectory`, from this home's
    /// global file and the new directory's ancestors. `None`: discovery is
    /// off and the files given at startup stay.
    context_discovery: Option<Option<PathBuf>>,
    ctx: ToolCtx,
    session: Option<Box<dyn SessionWriter>>,
    session_detached: bool,
    scratchpad: Option<PathBuf>,
    scratchpad_error: Option<String>,
    scratchpad_notice_pending: bool,
    local_scratchpad_enabled: bool,
    session_store: Option<Arc<dyn crate::session_store::SessionStore>>,
    automatic_names: bool,
    plugins: PluginRuntime,
    plugin_tool_projection: Option<crate::plugin::ToolProjection>,
    state: State,
    startup_effort: Option<(ProviderId, String, String, bool)>,
    inbox: Inbox,
    tasks: task::Tasks,
    execution_host: Option<Arc<dyn crate::execution::Host>>,
    execution_audit: crate::execution::AuditQueue,
    /// Nested calls of this agent's scripts on their way to the session's
    /// call log, flushed with the audit.
    execution_calls: crate::call_log::CallQueue,
    model_interceptors: Vec<Box<dyn ModelInterceptor>>,
    tool_gates: Vec<Arc<dyn ToolGate>>,
    compactor: Option<SharedCompactor>,
    /// Files the tools touched, kept for a compactor that grounds its
    /// checkpoint in them, and how many records it has read.
    grounding: (usize, Arc<crate::compaction::Grounding>),
    stop_policy: Option<(String, Box<dyn StopPolicy>)>,
    // Outlives a dropped turn/compaction future. Cancellation must not erase
    // already completed auxiliary work or charge it to a later session.
    auxiliary: Arc<Mutex<Vec<AuxiliaryRecord>>>,
    /// Completed attempts survive cancellation while middleware is suspended.
    invoked: Vec<ModelInvocation>,
    /// Repairs already reported for the current encoded view. History remains
    /// append-only, so the same old damage otherwise produces the same warning
    /// before every provider round trip forever.
    announced_repairs: Vec<Change>,
    /// The journal's turn is running: a `TurnStarted` without its
    /// `TurnEnded` (RFC 0035). Kept in step with every commit.
    working: bool,
    /// A host shutdown suspended this agent: its turn stays running in the
    /// journal for the next executor, and nothing more is committed here.
    suspended: bool,
    /// Whether a running turn is listed in the store's working index, where
    /// executors look for work. A one-shot run turns off adding markers;
    /// outstanding work may still need a marker inherited from replay.
    index_working: bool,
    /// What this agent last told the working index about its journal;
    /// `None` when unknown (a replayed journal may have left a marker), so
    /// the next sync writes whatever the journal needs.
    listed: Option<bool>,
    /// Requests whose reply this journal still owes (`RequestAccepted`
    /// without `Replied` after any copy boundary). Kept in step with every
    /// commit; while any is owed
    /// the journal stays in the working index (RFC 0035).
    owed: std::collections::BTreeSet<String>,
    /// Replayed task notices not yet committed as notified or settled. They
    /// keep the marker even when replay could not rebuild the live task table.
    replayed_notices: std::collections::BTreeSet<String>,
    /// Calls a recovered turn runs before its next model step.
    recovering: Option<Vec<crate::state::PendingCall>>,
    /// Where the journal last said this agent's calls run (its last
    /// `Attached` fact; `None` is `local`). A commit that finds the routed
    /// tools elsewhere journals where (RFC 0035).
    journaled_computer: Option<String>,
    /// Why queued input could not be restored, reported on the next drive.
    durable_error: Option<String>,
}

/// What [`Agent::recover`] did with a journal (RFC 0035).
#[derive(Debug, Clone, Default)]
pub struct Recovery {
    /// This resume's attempt number; 0 when nothing was running.
    pub attempt: u32,
    /// Calls that run again before the next model step.
    pub rerun: Vec<crate::state::PendingCall>,
    /// Calls answered as lost: they may have partly run.
    pub lost: Vec<crate::state::PendingCall>,
    /// The computer the journal had this agent attached to, now restored
    /// without a connection: its machine calls are refused.
    pub disconnected: Option<String>,
    /// Results invented by a replay that did not continue the turn.
    pub repairs: Vec<Item>,
    /// The turn was not resumed, and why.
    pub gave_up: Option<String>,
    /// Nothing is left to drive.
    pub finished: bool,
}

impl Recovery {
    /// Whether a turn was resumed and a driver will continue it.
    pub fn resumed(&self) -> bool {
        !self.finished
    }

    /// The runtime note the resumed turn starts with.
    pub fn note(&self) -> String {
        let calls = |calls: &[crate::state::PendingCall]| {
            calls
                .iter()
                .map(|c| format!("{} ({})", c.name, c.id))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut note = format!(
            "[bruh restarted] The process running this conversation stopped while you were working, and your turn was resumed (attempt {} of {}).",
            self.attempt,
            crate::durable::MAX_ATTEMPTS
        );
        if !self.lost.is_empty() {
            note.push_str(&format!(
                "\n- Cut off while running, and may have partly run: {}. Check their effects before repeating them.",
                calls(&self.lost)
            ));
        }
        if !self.rerun.is_empty() {
            note.push_str(&format!(
                "\n- Run again, because they had not started or are safe to repeat: {}.",
                calls(&self.rerun)
            ));
        }
        if let Some(computer) = &self.disconnected {
            note.push_str(&format!(
                "\n- You are attached to computer {computer}, which is not connected after the restart: your calls of tools that run on a computer (bash, read, write, edit, …) are refused, and none runs on the controller in their place, until you call compute.attach({{computer:'{computer}'}}) or compute.detach({{}}) inside script."
            ));
        }
        note.push_str("\nContinue where you left off.");
        note
    }
}

/// What the system prompt says about where tools run. Models told nothing
/// copy a context file's path into a `cd` before their commands.
fn working_directory_line(cwd: &Path) -> String {
    format!(
        "Working directory: {}. Every `bash` call on this computer starts here, so \
         commands need no `cd` to it; a `cd` inside a command lasts only for that command.",
        cwd.display()
    )
}

/// `path` against `cwd`, with `.` and `..` resolved by name as a shell's `cd`
/// does, not through symlinks.
fn resolve_directory(cwd: &Path, path: &Path) -> PathBuf {
    crate::execution::normalize_path(&cwd.join(path))
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.inbox.close_messages();
        self.tasks.cancel_all();
    }
}

impl Agent {
    pub fn new(provider: Arc<dyn Provider>, tools: Registry, ctx: ToolCtx) -> Self {
        let state = State::new(provider.default_model());
        let inbox = Inbox::new();
        let tasks = task::Tasks::with_inbox(inbox.clone());
        // Registered here rather than in `tools::builtin` because it needs this
        // agent's table. It remains available under a startup tool selection,
        // as it did when selection was a one-time edit. A caller who already
        // registered a `tasks` keeps theirs.
        tools.include_in_retain("tasks");
        let tasks_tool = Arc::new(crate::tools::TasksTool(tasks.clone()));
        let _ = tools.register(tasks_tool.clone(), tasks_tool.definition());
        let mut providers = Providers::new();
        providers.register(provider.clone());
        let mut agent = Agent {
            provider,
            retry: crate::managed::Managed::fixed(crate::retry::RetryPolicy::default()),
            providers,
            tools,
            system: String::new(),
            system_script: String::new(),
            base_system: String::new(),
            tool_guidance: false,
            context: crate::context::ContextFiles::default(),
            context_files: Vec::new(),
            context_discovery: None,
            ctx,
            session: None,
            session_detached: false,
            scratchpad: None,
            scratchpad_error: None,
            scratchpad_notice_pending: false,
            local_scratchpad_enabled: true,
            session_store: None,
            automatic_names: false,
            plugins: PluginRuntime::default(),
            plugin_tool_projection: None,
            state,
            startup_effort: None,
            inbox,
            tasks,
            execution_host: None,
            execution_audit: crate::execution::AuditQueue::default(),
            execution_calls: crate::call_log::CallQueue::default(),
            model_interceptors: Vec::new(),
            tool_gates: Vec::new(),
            compactor: None,
            grounding: Default::default(),
            stop_policy: None,
            auxiliary: Arc::new(Mutex::new(Vec::new())),
            invoked: Vec::new(),
            announced_repairs: Vec::new(),
            working: false,
            listed: Some(false),
            owed: Default::default(),
            replayed_notices: Default::default(),
            suspended: false,
            index_working: true,
            recovering: None,
            journaled_computer: None,
            durable_error: None,
        };
        agent.compose_system();
        // Settings are observable from the first moment, not only after a
        // switch: another agent created from this one inherits them.
        agent.inbox.set_settings(agent.settings());
        agent.publish_snapshot();
        agent
    }

    /// Add agent-scoped harness operations to coordinator hosts. Tool names take
    /// precedence over extensions; each operation is gated on its final arguments.
    pub fn with_execution_host(mut self, host: Arc<dyn crate::execution::Host>) -> Self {
        self.set_execution_host(host);
        self
    }

    pub fn set_execution_host(&mut self, host: Arc<dyn crate::execution::Host>) {
        self.execution_host = Some(host);
    }

    pub fn with_retry_policy(mut self, retry: crate::retry::RetryPolicy) -> Result<Self> {
        retry.validate()?;
        self.retry = crate::managed::Managed::fixed(retry);
        Ok(self)
    }

    pub fn with_managed_retry(
        mut self,
        retry: crate::managed::Managed<crate::retry::RetryPolicy>,
    ) -> Result<Self> {
        retry.pin()?.validate()?;
        self.retry = retry;
        Ok(self)
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        // Idle by construction, so this cannot be rejected.
        let _ = self.switch_model(model);
        self
    }

    pub fn with_system(mut self, system: impl Into<String>) -> Self {
        self.base_system = system.into();
        self.compose_system();
        self
    }

    /// Follow the system prompt with the default guidance on using the tools:
    /// [`crate::DIRECT_TOOLS_PROMPT`], or [`crate::SCRIPT_TOOLS_PROMPT`] for a
    /// request whose only direct tool is `script`. Chosen per request, so a
    /// tool mode changed by a configuration reload takes effect on the next step.
    pub fn with_tool_guidance(mut self) -> Self {
        self.tool_guidance = true;
        self.compose_system();
        self
    }

    /// The system prompt for a request offering `tools`.
    fn system_for(&self, tools: &[crate::provider::ToolSpec]) -> String {
        let named = |name: &str| tools.iter().any(|tool| tool.name == name);
        if named("script") && !named("bash") {
            self.system_script.clone()
        } else {
            self.system.clone()
        }
    }

    /// The agent's actual registration catalog, including reactive publications.
    pub fn tool_registry(&self) -> &Registry {
        &self.tools
    }

    /// Apply a frontend projection to later plugin installations and their
    /// reactive tool publications. Already installed plugins are unchanged.
    pub fn with_plugin_tool_projection(
        mut self,
        projection: crate::plugin::ToolProjection,
    ) -> Self {
        self.plugin_tool_projection = Some(projection);
        self
    }

    /// Install a native plugin before replay or execution. This is the only
    /// registration path for model middleware, gates, and compaction strategies.
    pub fn with_plugin(
        self,
        namespace: &str,
        install: impl FnOnce(&mut PluginHost) -> Result<()>,
    ) -> Result<Self> {
        self.with_plugin_tool_routing(namespace, None, install)
    }

    /// Install a native plugin using the frontend's ordinary machine tool router.
    pub fn with_plugin_tool_routing(
        mut self,
        namespace: &str,
        machine_tool_router: Option<crate::plugin::MachineToolRouter>,
        install: impl FnOnce(&mut PluginHost) -> Result<()>,
    ) -> Result<Self> {
        let mut host = PluginHost::new(namespace)?;
        host.machine_tool_router = machine_tool_router;
        host.tool_projection = self.plugin_tool_projection.clone();
        install(&mut host)?;
        anyhow::ensure!(
            host.compactor.is_none() || self.compactor.is_none(),
            "a compaction strategy is already installed"
        );
        anyhow::ensure!(
            host.stop_policy.is_none() || self.stop_policy.is_none(),
            "a stop policy is already installed"
        );
        self.plugins.install(&mut host, &self.tools)?;
        if let Some(policy) = host.stop_policy {
            self.stop_policy = Some((namespace.into(), policy));
        }
        self.model_interceptors.extend(host.interceptors);
        self.tool_gates.extend(host.gates);
        if let Some(compactor) = host.compactor {
            self.model_interceptors
                .push(Box::new(CompactorInterceptor::shared(compactor.clone())));
            self.compactor = Some(compactor);
        }
        Ok(self)
    }

    pub fn commands(&self) -> Commands {
        self.plugins.commands.clone()
    }

    /// Read the last fully applied committed prefix without borrowing this
    /// agent while a provider, tool, or compactor owns its execution borrow.
    pub fn snapshots(&self) -> SnapshotHandle {
        self.plugins.commands.snapshots()
    }
    pub fn records(&self) -> &[SessionRecord] {
        &self.plugins.records
    }

    /// The file ledger for the compactor, read incrementally from the
    /// records; `None` unless the configured compactor uses it.
    fn compaction_grounding(&mut self) -> Option<Arc<crate::compaction::Grounding>> {
        if !self.compactor.as_ref().is_some_and(|c| c.wants_grounding()) {
            return None;
        }
        let cwd = self.cwd().to_path_buf();
        let records = &self.plugins.records;
        let (scanned, grounding) = &mut self.grounding;
        if *scanned > records.len() {
            *scanned = 0;
            *grounding = Default::default();
        }
        if *scanned < records.len() {
            crate::compaction::Grounding::scan(
                Arc::make_mut(grounding),
                &records[*scanned..],
                &cwd,
            );
            *scanned = records.len();
        }
        let mut grounding = (*self.grounding.1).clone();
        grounding.scratchpad = self.scratchpad.clone();
        Some(Arc::new(grounding))
    }

    /// Latest nonblank final from a committed tool-free main response, not a
    /// reconstruction of whole-turn completion or compacted conversation text.
    pub fn last_final_response(&self) -> Option<&str> {
        self.records()
            .split_inclusive(|record| matches!(record, SessionRecord::Usage(_)))
            .rev()
            .find_map(|response| {
                if !matches!(response.last(), Some(SessionRecord::Usage(_)))
                    || response
                        .iter()
                        .any(|record| matches!(record, SessionRecord::Item(Item::ToolCall { .. })))
                {
                    return None;
                }
                self.final_response_text(response)
                    .filter(|text| !text.trim().is_empty())
            })
    }

    fn final_response_text<'a>(&self, records: &'a [SessionRecord]) -> Option<&'a str> {
        records.iter().rev().find_map(|record| match record {
            SessionRecord::Item(
                item @ Item::Message {
                    role: Role::Assistant,
                    text,
                    ..
                },
            ) if self.provider.is_final_message(self.model(), item) => Some(text.as_str()),
            _ => None,
        })
    }

    /// Complete request projection; generated context is never source history.
    pub fn context_items(&self) -> Result<Vec<Item>> {
        self.plugins.materialize()
    }

    /// Append startup context files to the system prompt and retain their paths
    /// so frontends can report what was loaded.
    pub fn with_context_files(mut self, context: &crate::context::ContextFiles) -> Self {
        self.set_context(context.clone());
        self
    }

    /// Discover context files from the working directory now, and again
    /// whenever the session changes directory. `home` supplies the global file.
    pub fn with_context_discovery(mut self, home: Option<PathBuf>) -> Result<Self> {
        let context = crate::context::ContextFiles::load(&self.ctx.cwd, home.as_deref())?;
        self.set_context(context);
        self.context_discovery = Some(home);
        Ok(self)
    }

    fn set_context(&mut self, context: crate::context::ContextFiles) {
        self.context_files = context.paths().map(Path::to_path_buf).collect();
        self.context = context;
        self.compose_system();
    }

    /// The default prompt, how to use the tools, the working directory, then
    /// context files.
    fn compose_system(&mut self) {
        let directory = working_directory_line(&self.ctx.cwd);
        let base = |guidance: &str| {
            [self.base_system.as_str(), guidance, directory.as_str()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        let (direct, script) = if self.tool_guidance {
            (crate::DIRECT_TOOLS_PROMPT, crate::SCRIPT_TOOLS_PROMPT)
        } else {
            ("", "")
        };
        let (base, base_script) = (base(direct), base(script));
        let scratch = match &self.scratchpad {
            Some(path) => format!(
                "Session scratchpad (local/controller): {}. Use ordinary filesystem tools for \
                 intermediate files, helper scripts and notes. This does not change the working \
                 directory. Local child processes receive BRUH_SCRATCH. Files persist indefinitely \
                 across resume, compaction and shutdown; sensitive files remain until explicitly \
                 removed. Scratch files are not automatically read or restored as model context. \
                 Each session and fork owns a separate writable root: inherited absolute paths \
                 still name the source's shared mutable files, not cutoff-time snapshots. Share \
                 explicit paths deliberately and preserve wanted deliverables elsewhere.",
                path.display()
            ),
            None => match &self.scratchpad_error {
                Some(error) => format!("Session scratchpad unavailable: {error}. No usable local scratch path or BRUH_SCRATCH is provided."),
                None => "Session scratchpad unavailable. No usable local scratch path or BRUH_SCRATCH is provided.".into(),
            },
        };
        self.system = self.context.system_prompt(&format!("{base}\n\n{scratch}"));
        self.system_script = self
            .context
            .system_prompt(&format!("{base_script}\n\n{scratch}"));
    }

    /// Disable controller-local storage for remotely pinned agents. This never
    /// deletes storage or changes descriptors already captured by invocations.
    pub fn set_local_scratchpad_enabled(&mut self, enabled: bool) {
        self.local_scratchpad_enabled = enabled;
        self.refresh_scratchpad(None);
    }

    /// Prepared local session storage. Its contents are never read by core.
    pub fn scratchpad(&self) -> Option<&Path> {
        self.scratchpad.as_deref()
    }

    fn refresh_scratchpad(&mut self, tx: Option<&EventTx>) {
        let result = if self.local_scratchpad_enabled {
            self.session
                .as_ref()
                .map_or(Ok(None), |writer| writer.scratchpad())
        } else {
            Ok(None)
        };
        let (path, error) = match result {
            Ok(path) => (path, None),
            Err(error) => (None, Some(format!("{error:#}"))),
        };
        if error != self.scratchpad_error {
            self.scratchpad_notice_pending = error.is_some();
        }
        if path != self.scratchpad || error != self.scratchpad_error {
            self.scratchpad = path;
            self.scratchpad_error = error;
            self.compose_system();
        }
        if self.scratchpad_notice_pending
            && let Some(tx) = tx
        {
            let _ = tx.send(Event::Notice {
                source: "scratchpad".into(),
                message: format!(
                    "Session scratchpad unavailable: {}",
                    self.scratchpad_error
                        .as_deref()
                        .unwrap_or("allocation failed")
                ),
            });
            self.scratchpad_notice_pending = false;
        }
    }

    /// The session's working directory: where tools run and relative paths
    /// resolve.
    pub fn cwd(&self) -> &Path {
        &self.ctx.cwd
    }

    pub fn context_files(&self) -> &[PathBuf] {
        &self.context_files
    }

    pub fn with_session(mut self, session: Box<dyn SessionWriter>) -> Self {
        let path = Some(session.path().to_path_buf());
        if self.session.is_some() || self.session_detached {
            self.inbox.new_session_at(path, session.durable_inbox());
            self.session_detached = false;
        } else {
            self.inbox.set_session_path(path);
            self.inbox.set_durable_inbox(session.durable_inbox());
        }
        self.session = Some(session);
        self.journaled_computer = None;
        self.refresh_scratchpad(None);
        self.attach_call_log();
        self.publish_snapshot();
        self
    }

    /// Install the provider catalog used by queued picker selections.
    pub fn set_providers(&mut self, providers: Providers) {
        self.providers = providers;
    }

    /// Install the metadata service used by queued naming commands.
    pub fn set_session_store(
        &mut self,
        store: Option<Arc<dyn crate::session_store::SessionStore>>,
    ) {
        self.session_store = store;
    }

    /// Replay a loaded journal into fresh projections, durably committing any
    /// interrupted-call repairs before installing it. Returned repairs are for
    /// presentation only; callers must not append them again.
    pub fn resume(&mut self, mut records: Vec<SessionRecord>) -> Result<Vec<Item>> {
        self.state.require_idle("resume session")?;
        let reload_current = records.as_slice() == self.records();
        accept_settlements(
            &mut self.session,
            &mut self.plugins,
            &self.inbox,
            &crate::event::channel().0,
            (&mut self.listed, self.index_working),
        )?;
        // A caller may have captured this session just before native work
        // submitted facts. Keep the accepted tail in its replacement projection.
        if reload_current && records.len() != self.records().len() {
            records = self.records().to_vec();
        }
        anyhow::ensure!(
            self.auxiliary.lock().unwrap().is_empty()
                && self.invoked.iter().all(|attempt| attempt.usage.is_none()),
            "interrupt cancelled auxiliary work before loading a session"
        );
        // Resume replaces the state wholesale, but process configuration still
        // applies to the next turn.
        let model = self.state.model().to_owned();
        let effort = self.state.effort().map(String::from);
        let (plugins, state, repairs) = self.replay_session(records, &mut None, model, effort)?;
        self.install_replayed(plugins, state);
        Ok(repairs)
    }

    /// Replay a journal and continue the turn it was running when its last
    /// executor went away (RFC 0035), instead of repairing it as interrupted.
    ///
    /// A journal with no running turn replays exactly as [`resume`](Self::resume)
    /// does. A running turn resumed [`MAX_ATTEMPTS`](crate::durable::MAX_ATTEMPTS)
    /// times without progress is ended as failed instead. Otherwise calls that
    /// never started, or are safe to repeat, run again at the start of the next
    /// drive; effectful calls that may have run are answered as lost; and a
    /// runtime note tells the model what happened. The note is queued input, so
    /// a driver picks the turn up on its own.
    pub fn recover(&mut self, records: Vec<SessionRecord>) -> Result<Recovery> {
        use crate::durable::{Durable, MAX_ATTEMPTS, Outcome};
        let fold = Durable::fold(&records);
        if !fold.working {
            let repairs = self.resume(records)?;
            return Ok(Recovery {
                repairs,
                finished: true,
                ..Recovery::default()
            });
        }
        if !fold.may_resume() {
            self.state.require_idle("resume session")?;
            let model = self.state.model().to_owned();
            let effort = self.state.effort().map(String::from);
            let reason =
                format!("not resumed after a restart: {MAX_ATTEMPTS} attempts made no progress");
            let (plugins, state, repairs) = self.replay_ending(
                records,
                &mut None,
                model,
                effort,
                Outcome::Failed {
                    reason: reason.clone(),
                },
            )?;
            self.install_replayed(plugins, state);
            return Ok(Recovery {
                attempt: fold.attempts,
                repairs,
                gave_up: Some(reason),
                finished: true,
                ..Recovery::default()
            });
        }
        self.state.require_idle("resume session")?;
        accept_settlements(
            &mut self.session,
            &mut self.plugins,
            &self.inbox,
            &crate::event::channel().0,
            (&mut self.listed, self.index_working),
        )?;
        let model = self.state.model().to_owned();
        let effort = self.state.effort().map(String::from);
        let (plugins, state, recovery) = self.replay_continuing(records, model, effort)?;
        self.install_replayed(plugins, state);
        if recovery.finished {
            return Ok(recovery);
        }
        self.recovering = Some(recovery.rerun.clone());
        let mut note = crate::plugin::PluginInput::new(recovery.note(), Vec::new());
        note.origin = Some(crate::item::MessageOrigin::Runtime);
        self.inbox.push_plugin(note);
        Ok(recovery)
    }

    /// Take what the working index follows from the replayed journal. What
    /// the index holds for it is unknown: the next sync, under this agent's
    /// lease, writes what the journal needs, removing a marker a crash left
    /// stale or restoring one that is missing.
    fn adopt_fold(&mut self) -> crate::durable::Durable {
        let fold = crate::durable::Durable::fold(self.records());
        self.working = fold.working;
        self.owed = fold.owed.keys().cloned().collect();
        self.replayed_notices = self.session_path().map_or_else(Default::default, |path| {
            fold.owed_task_notices_at(path)
                .map(|open| open.task.id.clone())
                .collect()
        });
        self.listed = None;
        fold
    }

    /// Install projections a replay built, as `resume` does.
    fn install_replayed(&mut self, plugins: PluginRuntime, state: State) {
        self.plugins = plugins;
        self.grounding = Default::default();
        self.state = state;
        self.startup_effort = None;
        let fold = self.adopt_fold();
        self.restore_attachment(&fold, false);
        // Keep pending durable input already queued for this journal. The
        // restore skips accepted and discarded IDs, locally blocked requests,
        // live stages and entries already queued or owned by a producer.
        let mut suppressed = fold.accepted.clone();
        suppressed.extend(fold.discarded_inputs.iter().cloned());
        self.inbox.reload_session(&suppressed);
        self.inbox.set_settings(self.settings());
        self.restore_inbox();
        self.publish_snapshot();
        self.announced_repairs.clear();
        self.refresh_scratchpad(None);
        self.attach_call_log();
        self.reattach_tasks(&fold);
        self.reconcile_working_index(&fold);
    }

    /// Put this agent back where its journal last recorded its calls ran
    /// (docs/specs/computers.md): on a computer, attached and not connected,
    /// since history never connects and nothing runs on the controller in
    /// that computer's place; on `local`, detached from whatever this process
    /// had attached. A journal that records nothing (new, or older than the
    /// fact) leaves the agent where it is, and its next commit records that,
    /// except that a turn being continued (`continuing`) runs where it was
    /// issued: `local`. Returns the computer when the agent is on it without
    /// a connection.
    fn restore_attachment(
        &mut self,
        fold: &crate::durable::Durable,
        continuing: bool,
    ) -> Option<String> {
        self.journaled_computer = fold.computer.clone();
        let computer = match fold.computer.as_deref() {
            Some(computer) => computer,
            None if continuing => "local",
            None => return None,
        };
        self.tools
            .snapshot()
            .restore_attachment(computer)
            .then(|| computer.to_owned())
    }

    /// Take back the background tasks this session's journal recorded and did
    /// not settle, under the handles they were issued with
    /// (docs/specs/lifecycle.md, background tasks across a restart). A task of
    /// a detached tool started by one of this agent's calls runs that call
    /// again, which reattaches to its supervised command; any other task ran
    /// inside a process that is gone and is reported lost.
    fn reattach_tasks(&mut self, fold: &crate::durable::Durable) {
        let Some(path) = self.session_path().map(Path::to_path_buf) else {
            return;
        };
        let issued = fold.issued_by(&path);
        self.tasks
            .restore_issued(issued.iter().map(|task| task.id.clone()));
        // Settled tasks' spools that could not be removed when they settled
        // (their command was still being stopped) go now.
        let settled: Vec<String> = issued
            .iter()
            .filter(|task| !fold.tasks.iter().any(|open| open.task.id == task.id))
            .flat_map(crate::durable::StartedTask::spool_dirs)
            .collect();
        if !settled.is_empty() {
            crate::spool::collect_dirs(&path, &settled);
        }
        let open = fold.tasks_of(&path);
        // Spawning needs a runtime; a journal replayed without one (a test,
        // a listing) only learns which handles it issued.
        if open.is_empty() || tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let catalog = self.tools.snapshot();
        let base = crate::process::Journal::new(Some(&path)).with_scratchpad(self.scratchpad());
        for open in open {
            // This live table already owns it: a reload of its own history.
            if self.tasks.parse_public_id(&open.task.id).is_ok() {
                continue;
            }
            // Reattached only when it provably ran here, under a supervisor:
            // its spool is in this journal's `.calls`. A tool that is
            // detached now may have run elsewhere then (a computer the agent
            // was attached to, or one its arguments named), and a spool that
            // never existed proves nothing about a remote run. Running such a
            // call again could run its command twice: it is reported lost.
            let mut args: serde_json::Value =
                serde_json::from_str(&open.task.args).unwrap_or(serde_json::Value::Null);
            let nested = open.task.nested_job.is_some();
            // Only a supervised local executor can have supplied a job key.
            // The local router stripped its selector on the original call.
            if nested && args["computer"] == "local" {
                args.as_object_mut().unwrap().remove("computer");
            }
            let ran_here = (!nested || crate::spool::NESTED_RECOVERY)
                && args.get("computer").is_none()
                && open
                    .task
                    .spool_dirs()
                    .iter()
                    .any(|dir| crate::spool::calls_dir(&path).join(dir).exists());
            // It ran here, so it is reattached here: through the tool's local
            // executor, not wherever the agent is attached now (a computer
            // restored from the journal, not connected, would refuse it).
            // Only with `ran_here` as the evidence: the local executor is
            // never a fallback for a call that may have run elsewhere.
            let tool = catalog
                .get(&open.task.tool)
                .map(|tool| tool.local_executor().unwrap_or(tool))
                .filter(|tool| tool.effect() == crate::tool::Effect::Detached)
                .filter(|_| ran_here);
            let journal = if let Some(job) = &open.task.nested_job {
                base.clone().with_nested_job(job)
            } else if let Some(call) = &open.task.call {
                base.clone().with_call(call)
            } else {
                base.clone()
            };
            match tool {
                Some(tool) => {
                    let ctx = ToolCtx {
                        cwd: self.ctx.cwd.clone(),
                    };
                    let background = args["background"] == true;
                    let work = async move {
                        match tool.run(args, &ctx).await {
                            crate::tool::ToolOut::Done(done) => done,
                            crate::tool::ToolOut::Deferred(pending) => {
                                crate::scheduling::apply_maps(pending.future.await, pending.maps)
                                    .await
                            }
                        }
                    };
                    let spool = if background {
                        crate::spool::Spool::for_task(&journal)
                    } else {
                        crate::spool::Spool::for_call(&journal)
                    };
                    let supervisor = spool.and_then(|spool| match spool.found() {
                        crate::spool::Found::Alive(pid) => u32::try_from(pid).ok(),
                        _ => None,
                    });
                    let work =
                        crate::process::Group::watching(self.tasks.scope(), supervisor, work);
                    self.tasks.reattach(&open, journal.reattaching(), work);
                }
                None => {
                    self.tasks.restore_lost(&open, journal);
                }
            }
        }
    }

    /// Queue what the journal's durable inbox still holds (RFC 0035).
    fn restore_inbox(&mut self) {
        let Some(store) = self
            .session
            .as_ref()
            .and_then(|session| session.durable_inbox())
        else {
            return;
        };
        let fold = crate::durable::Durable::fold(self.records());
        let mut accepted = fold.accepted;
        accepted.extend(fold.discarded_inputs);
        self.inbox.replace_taken_replies(accepted.iter().filter(|id| id.starts_with("agent-reply:")).cloned().collect());
        if let Err(error) = self.inbox.restore_durable(store, &accepted) {
            self.durable_error = Some(format!(
                "queued input from before the restart could not be restored: {}",
                diagnostic_error(&error)
            ));
        }
    }

    /// Suspend for a host shutdown (RFC 0035): drop whatever is in flight
    /// without repairing anything, so the journal still says the turn is
    /// running and the next executor continues it. The one record is
    /// `Suspended`, so the next executor's resume is not counted as a crash
    /// attempt: a long detached command survives any number of graceful
    /// restarts. Nothing more is committed through this agent.
    pub fn suspend(&mut self) {
        if self.working && !self.suspended {
            // Best effort: without it the next resume counts as an attempt,
            // which is the conservative side.
            let _ = commit_records(
                &mut self.session,
                &mut self.plugins,
                &[SessionRecord::Durable(crate::durable::Fact::Suspended)],
                &crate::event::channel().0,
            );
        }
        self.suspended = true;
        self.recovering = None;
        self.state.abandon();
        self.inbox.recipient().revoke();
    }

    /// List (the default) or do not list this agent's running turn in the
    /// store's working index. Opting out does not remove a marker for work
    /// the journal already owes. It still records every durable fact and
    /// can be continued by name.
    pub fn set_working_index(&mut self, on: bool) {
        self.index_working = on;
    }

    /// Whether a host shutdown suspended this agent.
    pub fn is_suspended(&self) -> bool {
        self.suspended
    }

    /// Whether the journal's turn is running: some executor must drive it.
    pub fn is_working(&self) -> bool {
        self.working
    }

    /// Commit one durable fact, for state that is not a turn's own: an agent
    /// host recording that a reply it owed was delivered (RFC 0035). Refused
    /// while suspended, like every commit.
    pub fn record_fact(&mut self, fact: crate::durable::Fact) -> Result<()> {
        anyhow::ensure!(
            !self.suspended,
            "this agent was suspended for a restart; its journal belongs to the next executor"
        );
        let (tx, _rx) = crate::event::channel();
        // Not through `commit_state`: this is no part of a turn and must never
        // start or end one.
        if matches!(fact, crate::durable::Fact::RequestAccepted { .. } | crate::durable::Fact::RequestDiscarded { .. }) {
            self.require_working_marker()?;
        }
        let check_discard = matches!(fact, crate::durable::Fact::RequestDiscarded { .. });
        let records = [SessionRecord::Durable(fact)];
        if check_discard { self.plugins.preflight(&records)?; }
        commit_records(&mut self.session, &mut self.plugins, &records, &tx)?;
        // A recorded `Replied` may be the last thing keeping the journal
        // in the working index.
        self.track_working(&records);
        self.reconcile_listing_without_events(self.wants_working_marker());
        Ok(())
    }

    /// End the journal's running turn as failed without interrupting
    /// anything, for a turn that failed after it came to rest.
    pub fn fail_turn(&mut self, reason: &str) -> Result<()> {
        self.end_turn(
            crate::durable::Outcome::Failed {
                reason: reason.into(),
            },
            &crate::event::channel().0,
        )
    }

    /// Unload the current conversation and continue another session in place.
    ///
    /// Unlike startup `resume`, accounting belongs to the selected log rather
    /// than to the session being left. Repairs are appended before the new
    /// session is installed so the on-disk transcript and state stay aligned.
    pub fn switch_session(
        &mut self,
        records: Vec<SessionRecord>,
        session: Box<dyn SessionWriter>,
    ) -> anyhow::Result<Vec<Item>> {
        self.install_session(
            records,
            Some(session),
            self.provider.clone(),
            self.model().to_owned(),
            self.effort().map(str::to_owned),
            0,
        )
    }

    /// Build both projections before replacing any current provider, history or
    /// writer. `None` keeps the current writer's lease when reloading that path.
    fn install_session(
        &mut self,
        mut records: Vec<SessionRecord>,
        mut writer: Option<Box<dyn SessionWriter>>,
        provider: Arc<dyn Provider>,
        model: String,
        effort: Option<String>,
        context_measurement_start: usize,
    ) -> anyhow::Result<Vec<Item>> {
        self.state.require_idle("switch session")?;
        // A supplied writer is a destination, even when its records happen to
        // match the outgoing session. Never copy outgoing facts into that log.
        let reload_current = writer.is_none() && records.as_slice() == self.records();
        accept_settlements(
            &mut self.session,
            &mut self.plugins,
            &self.inbox,
            &crate::event::channel().0,
            (&mut self.listed, self.index_working),
        )?;
        // A caller may have captured this session just before native work
        // submitted facts. Keep the accepted tail in its replacement projection.
        if reload_current && records.len() != self.records().len() {
            records = self.records().to_vec();
        }
        anyhow::ensure!(
            self.auxiliary.lock().unwrap().is_empty()
                && self.invoked.iter().all(|attempt| attempt.usage.is_none()),
            "interrupt cancelled auxiliary work before loading a session"
        );
        anyhow::ensure!(
            context_measurement_start <= records.len(),
            "saved context measurement cutoff exceeds the session history"
        );
        let measured_here = records[context_measurement_start..]
            .iter()
            .any(|record| matches!(record, SessionRecord::Usage(_)));
        let (plugins, mut state, repairs) =
            self.replay_session(records, &mut writer, model, effort)?;
        if !measured_here {
            state.invalidate_context_measurement();
        }
        self.provider = provider;
        let left = (
            std::mem::replace(&mut self.plugins, plugins),
            std::mem::replace(&mut self.state, state),
        );
        self.startup_effort = None;
        if writer.is_some() {
            self.session = writer;
            self.session_detached = false;
        }
        let fold = self.adopt_fold();
        // The live attachment is this process's; the journal says where its
        // history ran. The agent goes where the journal says.
        self.restore_attachment(&fold, false);
        self.inbox
            .finish_message_turn(crate::messaging::OutcomeStatus::Completed, "");
        if reload_current {
            let mut suppressed = fold.accepted.clone();
            suppressed.extend(fold.discarded_inputs.iter().cloned());
            self.inbox.reload_session(&suppressed);
        } else {
            self.inbox.new_session_at(
                self.session_path().map(Path::to_path_buf),
                self.session
                    .as_ref()
                    .and_then(|session| session.durable_inbox()),
            );
        }
        self.inbox.set_settings(self.settings());
        self.restore_inbox();
        let unpublished = self.publish_snapshot();
        // Freeing a long session's log takes as long as a good part of loading
        // the next one, and nothing needs to wait for it.
        std::thread::spawn(move || drop((left, unpublished)));
        self.announced_repairs.clear();
        self.refresh_scratchpad(None);
        self.attach_call_log();
        self.reconcile_working_index(&fold);
        Ok(repairs)
    }

    /// Replay `records` into fresh projections and durably commit the repairs
    /// they need, to `writer` or else the current session. Installs nothing.
    fn replay_session(
        &mut self,
        records: Vec<SessionRecord>,
        writer: &mut Option<Box<dyn SessionWriter>>,
        model: String,
        effort: Option<String>,
    ) -> Result<(PluginRuntime, State, Vec<Item>)> {
        self.replay_ending(
            records,
            writer,
            model,
            effort,
            crate::durable::Outcome::Stopped,
        )
    }

    /// Replay, repairing a cut-off turn and ending it in the journal with
    /// `outcome`: whoever replays this way has decided not to continue it.
    fn replay_ending(
        &mut self,
        records: Vec<SessionRecord>,
        writer: &mut Option<Box<dyn SessionWriter>>,
        model: String,
        effort: Option<String>,
        outcome: crate::durable::Outcome,
    ) -> Result<(PluginRuntime, State, Vec<Item>)> {
        let mut plugins = self.plugins.replay(records)?;
        let mut items = plugins.history.clone();
        self.restore_tool_presentations(&mut items, &plugins.records);
        let working = crate::durable::Durable::fold(&plugins.records).working;
        let (mut state, repairs) = State::resumed(model, items);
        let _ = state.set_effort(effort);
        for record in plugins.records.iter() {
            match record {
                SessionRecord::Usage(sample) => state.record_usage(sample.usage),
                SessionRecord::AuxiliaryUsage(sample) => state.record_auxiliary_usage(sample.usage),
                SessionRecord::Compacted(_) => state.invalidate_context_measurement(),
                _ => {}
            }
        }
        let mut repair_records: Vec<_> = repairs.iter().cloned().map(SessionRecord::Item).collect();
        repair_records.extend(self.stop_pause_records(
            &plugins.records,
            "session restored; explicit resume required",
        )?);
        if working {
            repair_records.push(SessionRecord::Durable(crate::durable::Fact::TurnEnded(
                outcome,
            )));
        }
        let target = if writer.is_some() {
            writer
        } else {
            &mut self.session
        };
        // The installer reconciles the marker against the whole repaired
        // fold. Ending a turn alone is not enough to clear it: a reply or
        // task notice may still be owed.
        commit_replayed(target, &mut plugins, &repair_records)?;
        Ok((plugins, state, repairs))
    }

    /// Replay a cut-off turn to continue it: nothing is repaired as
    /// interrupted. Calls that never started or are safe to repeat are
    /// returned to run again; effectful calls that may have run are answered
    /// as lost; the attempt is recorded.
    fn replay_continuing(
        &mut self,
        records: Vec<SessionRecord>,
        model: String,
        effort: Option<String>,
    ) -> Result<(PluginRuntime, State, Recovery)> {
        use crate::durable::{Durable, Fact, LOST, Recover};
        let mut plugins = self.plugins.replay(records)?;
        let mut items = plugins.history.clone();
        self.restore_tool_presentations(&mut items, &plugins.records);
        let fold = Durable::fold(&plugins.records);
        let mut state = State::recovered(model, items);
        let _ = state.set_effort(effort);
        for record in plugins.records.iter() {
            match record {
                SessionRecord::Usage(sample) => state.record_usage(sample.usage),
                SessionRecord::AuxiliaryUsage(sample) => state.record_auxiliary_usage(sample.usage),
                SessionRecord::Compacted(_) => state.invalidate_context_measurement(),
                _ => {}
            }
        }
        let attempt = fold.attempts + 1;
        // Where the calls ran first: a tool's effect class is its class on
        // that target, and a call cut off on a computer is never local.
        let disconnected = self.restore_attachment(&fold, true);
        let mut recovery = Recovery {
            attempt,
            disconnected,
            ..Recovery::default()
        };
        let catalog = self.tools.snapshot();
        // The call's own spool, or its task's (`background: true`), whose
        // receipt may not be journaled yet: either proves it ran here.
        let journal = self.session_path().map(Path::to_path_buf);
        let spooled = |id: &str| {
            journal
                .as_deref()
                .is_some_and(|journal| crate::spool::ran_here(journal, id))
        };
        let mut out = Vec::new();
        for call in state.pending() {
            let started = fold.started.contains(&call.id);
            match Recover::of(started, catalog.effect(&call.name), spooled(&call.id)) {
                Recover::Run => recovery.rerun.push(call),
                Recover::Lost => {
                    let mut done = Done::err(LOST);
                    done.synthetic = Some(crate::item::Synthetic::MayHaveRun);
                    let at = state.tool_finished(call.id.clone(), done)?;
                    out.extend(state.items()[at..].iter().cloned().map(SessionRecord::Item));
                    recovery.lost.push(call);
                }
            }
        }
        if recovery.rerun.is_empty() && state.phase() == Phase::Idle {
            // The model had answered; only the end of the turn was lost.
            out.push(SessionRecord::Durable(Fact::TurnEnded(
                crate::durable::Outcome::Done,
            )));
            recovery.finished = true;
        } else {
            out.insert(0, SessionRecord::Durable(Fact::Resumed { attempt }));
        }
        commit_replayed(&mut self.session, &mut plugins, &out)?;
        Ok((plugins, state, recovery))
    }

    /// Transfer an idle session's writer without releasing its storage lease.
    pub fn take_session(&mut self) -> Result<Option<Box<dyn SessionWriter>>> {
        self.state.require_idle("detach session")?;
        self.flush_main_usage(&crate::event::channel().0)?;
        self.flush_auxiliary(&crate::event::channel().0)?;
        if self.session.is_some() {
            self.inbox.recipient().revoke();
        }
        let session = self.session.take();
        self.session_detached |= session.is_some();
        self.refresh_scratchpad(None);
        self.attach_call_log();
        self.inbox.set_session_path(None);
        self.inbox.set_durable_inbox(None);
        self.publish_snapshot();
        Ok(session)
    }

    pub fn session_path(&self) -> Option<&Path> {
        self.session.as_ref().map(|session| session.path())
    }

    fn conversation_id(&self) -> String {
        use sha2::{Digest, Sha256};
        match self.session_path() {
            // Writers supply canonical paths: the existing local session identity.
            // Hash it so filesystem paths never become provider routing metadata.
            Some(path) => format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes())),
            None => self.state.conversation_id().to_owned(),
        }
    }

    fn restore_tool_presentations(&self, items: &mut [Item], records: &[SessionRecord]) {
        let mut pending: Vec<(String, String, String)> = Vec::new();
        for item in items.iter_mut() {
            match item {
                Item::ToolCall { id, name, args, .. } => {
                    pending.push((id.clone(), name.clone(), args.clone()));
                }
                Item::ToolResult {
                    id,
                    output,
                    output_kind,
                    metadata,
                    is_error,
                    elapsed,
                    presentation,
                    images,
                    ..
                } => {
                    let Some(at) = pending.iter().position(|(call_id, ..)| call_id == id) else {
                        continue;
                    };
                    let (_, name, args) = pending.remove(at);
                    if presentation.is_some() {
                        continue;
                    }
                    if let Some(saved) = records.iter().rev().find_map(|record| match record {
                        SessionRecord::Execution(trace) if trace.call_id == *id => {
                            trace.presentation.clone()
                        }
                        _ => None,
                    }) {
                        *presentation = Some(saved);
                        continue;
                    }
                    let Some(tool) = self.tools.get(&name) else {
                        continue;
                    };
                    let Some(renderer) = tool.renderer() else {
                        continue;
                    };
                    let parsed = if args.trim().is_empty() {
                        serde_json::json!({})
                    } else if let Ok(parsed) = serde_json::from_str(&args) {
                        parsed
                    } else {
                        continue;
                    };
                    let (execution_trace, execution_omitted) = records
                        .iter()
                        .rev()
                        .find_map(|record| match record {
                            SessionRecord::Execution(trace) if trace.call_id == *id => {
                                Some((trace.calls.clone(), trace.omitted))
                            }
                            _ => None,
                        })
                        .unwrap_or_default();
                    let done = Done {
                        text: output.to_string(),
                        output_kind: *output_kind,
                        metadata: metadata.clone(),
                        records: Vec::new(),
                        records_owner: None,
                        taken_reply_keys: Vec::new(),
                        protocol_error: None,
                        execution_trace,
                        execution_omitted,
                        effects: None,
                        value: None,
                        shell_exit: None,
                        is_error: *is_error,
                        images: images.clone(),
                        presentation: None,
                        synthetic: None,
                        elapsed: *elapsed,
                    };
                    *presentation = renderer.render(&parsed, &done);
                }
                _ => {}
            }
        }
        // Journals from before presentations were bounded can hold any size.
        for item in items {
            if let Item::ToolResult { presentation, .. } = item {
                *presentation = presentation
                    .take()
                    .map(crate::tool::ToolPresentation::bounded);
            }
        }
    }

    pub fn model(&self) -> &str {
        self.state.model()
    }

    pub fn effort(&self) -> Option<&str> {
        self.state.effort()
    }

    pub fn phase(&self) -> Phase {
        self.state.phase()
    }

    /// Talk to a different model of the same provider. `Idle` only.
    pub fn switch_model(&mut self, model: impl Into<String>) -> Result<(), Rejected> {
        self.state.switch_model(model)?;
        self.startup_effort = None;
        self.inbox.set_settings(self.settings());
        self.publish_snapshot();
        Ok(())
    }

    pub fn set_effort(&mut self, effort: Option<String>) -> Result<(), Rejected> {
        self.state.set_effort(effort)?;
        self.startup_effort = None;
        self.inbox.set_settings(self.settings());
        self.publish_snapshot();
        Ok(())
    }

    pub fn set_startup_effort(&mut self, effort: String, explicit: bool) -> Result<(), Rejected> {
        self.set_effort(Some(effort.clone()))?;
        self.startup_effort = Some((
            self.provider_id(),
            self.model().to_string(),
            effort,
            explicit,
        ));
        Ok(())
    }

    async fn validate_startup_effort(&mut self, tx: &EventTx) -> Result<()> {
        let Some((provider_id, model, effort, explicit)) = self.startup_effort.clone() else {
            return Ok(());
        };
        if provider_id != self.provider_id()
            || model != self.model()
            || self.state.effort() != Some(effort.as_str())
        {
            self.startup_effort = None;
            return Ok(());
        }
        let provider = self.provider.clone();
        let options = self
            .during_controls(provider.effort_options(&model), tx)
            .await?;
        self.inbox
            .observe_effort_options(&provider_id, &model, options.clone());
        if !options.levels.contains(&effort) {
            let refusal = self
                .during_controls(
                    EffortRefusal::explain(provider.as_ref(), &model, &options),
                    tx,
                )
                .await?;
            let subject = if explicit {
                format!("effort `{effort}`")
            } else {
                format!("saved effort `{effort}`")
            };
            let message = refusal.message(&subject, &provider_id, &model);
            anyhow::ensure!(!explicit, "{message}");
            self.state.set_effort(None)?;
            self.inbox.set_settings(self.settings());
            self.publish_snapshot();
            let _ = tx.send(Event::Notice {
                source: "startup".into(),
                message: format!("warning: {message}; using the model default"),
            });
        }
        self.startup_effort = None;
        Ok(())
    }

    /// Talk to a different provider. `Idle` only.
    ///
    /// The model goes with it: the one we were using names nothing the new
    /// provider serves, and asking Anthropic for `gpt-5.6-sol` is a 404 rather
    /// than a fallback.
    ///
    /// Returns `anyhow` rather than `Rejected` because there are now two ways to
    /// refuse and only one of them is about the phase. A provider with no
    /// credentials has to be caught here, before anything is mutated: startup
    /// only called `ready` for the provider it started with, so a switch is the
    /// first time anyone asks the new one, and reporting success and then
    /// failing on the next prompt gives the user two events to connect with
    /// nothing linking them.
    pub fn switch_provider(&mut self, provider: Arc<dyn Provider>) -> anyhow::Result<()> {
        self.state.require_idle("switch provider")?;
        provider.ready()?;
        self.state.switch_model(provider.default_model())?;
        self.provider = provider;
        self.startup_effort = None;
        self.inbox.set_settings(self.settings());
        self.publish_snapshot();
        Ok(())
    }

    /// The models the current provider offers, for cycling.
    pub async fn models(&self) -> Vec<String> {
        self.provider.models().await
    }

    /// How much context the current model takes, when the provider knows.
    pub async fn context_window(&self) -> Option<u64> {
        self.provider.context_window(self.state.model()).await
    }

    pub async fn effort_options(&self) -> EffortOptions {
        let options = self.provider.effort_options(self.state.model()).await;
        self.inbox
            .observe_effort_options(&self.provider_id(), self.model(), options.clone());
        options
    }

    /// Why `options`, read by [`Self::effort_options`], lack a requested
    /// effort for the current model. See [`EffortRefusal::explain`].
    pub async fn effort_refusal(&self, options: &EffortOptions) -> EffortRefusal {
        EffortRefusal::explain(self.provider.as_ref(), self.state.model(), options).await
    }

    /// Abandon whatever is in flight, leaving history sendable. Returns the
    /// synthetic results it had to append.
    pub fn interrupt(&mut self, why: &str) -> Result<Vec<Item>> {
        self.interrupt_with(why, crate::durable::Outcome::Stopped)
    }

    /// Repair the journal, then close message admission and settle requests.
    /// A conversation that is idle has no turn to stop.
    pub fn close_conversation(&mut self, why: &str) -> Result<Vec<Item>> {
        use crate::messaging::OutcomeStatus;
        let status = if self.working || self.phase() != Phase::Idle {
            OutcomeStatus::Stopped
        } else {
            OutcomeStatus::Interrupted
        };
        let result = self.repair_interrupt(why, crate::durable::Outcome::Stopped);
        match &result {
            Ok(_) => self.inbox.close_messages_with(status, why),
            Err(error) => self.inbox.close_messages_with(
                OutcomeStatus::Failed,
                &format!("interruption repair failed: {}", model_error(error)),
            ),
        }
        result
    }

    /// [`interrupt`](Self::interrupt), ending the journal's turn with `outcome`.
    pub fn interrupt_with(
        &mut self,
        why: &str,
        outcome: crate::durable::Outcome,
    ) -> Result<Vec<Item>> {
        // Requesters learn what ended the turn: a failure is not a stop.
        let status = match &outcome {
            crate::durable::Outcome::Failed { .. } => crate::messaging::OutcomeStatus::Failed,
            crate::durable::Outcome::Stopped | crate::durable::Outcome::Done => {
                crate::messaging::OutcomeStatus::Stopped
            }
        };
        let result = self.repair_interrupt(why, outcome);
        match &result {
            Ok(_) => self.inbox.finish_message_turn(status, why),
            Err(error) => self.inbox.finish_message_turn(
                crate::messaging::OutcomeStatus::Failed,
                &format!("interruption repair failed: {}", model_error(error)),
            ),
        }
        result
    }

    fn repair_interrupt(
        &mut self,
        why: &str,
        outcome: crate::durable::Outcome,
    ) -> Result<Vec<Item>> {
        let (tx, _rx) = crate::event::channel();
        self.flush_main_usage(&tx)?;
        self.flush_auxiliary(&tx)?;
        self.recovering = None;
        let mut next = self.state.clone();
        let repairs = next.interrupt(why);
        let mut records: Vec<_> = repairs.iter().cloned().map(SessionRecord::Item).collect();
        records.extend(self.stop_pause_records(self.records(), why)?);
        if self.working {
            records.push(SessionRecord::Durable(crate::durable::Fact::TurnEnded(
                outcome,
            )));
        }
        if !records.is_empty() {
            self.plugins.preflight(&records)?;
        }
        self.commit_state(next, &records, &tx)?;
        self.inbox.take_control_work();
        Ok(repairs)
    }
    /// The selected configured instance, distinct from provider-owned wire tags.
    pub fn provider_id(&self) -> ProviderId {
        self.provider.id()
    }
    pub fn items(&self) -> &[Item] {
        self.state.items()
    }
    /// Durable human inputs, including those superseded by compaction.
    /// Runtime notifications and generated checkpoints are not human turns.
    pub fn human_turns(&self) -> usize {
        self.records()
            .iter()
            .filter(|record| matches!(record, SessionRecord::Item(item) if item.is_human_input()))
            .count()
    }

    /// Most recent input measured for this session's current context/model.
    /// None after compaction, a model change, or replay of only inherited usage;
    /// historical costs remain available separately through `cost`.
    pub fn last_input_tokens(&self) -> Option<u64> {
        self.state.last_input_tokens()
    }

    /// What this session has spent so far, accumulated across every turn.
    pub fn cost(&self) -> Cost {
        self.state.cost()
    }

    /// Compact completed history now, regardless of the automatic threshold.
    pub async fn compact(&mut self, tx: &EventTx) -> Result<CompactionOutcome> {
        self.state.require_idle("compact history")?;
        self.compact_completed_history(tx).await
    }

    /// The same compaction operation at rest or after all tool results have
    /// committed, without changing the phase or the answer already owed.
    async fn compact_completed_history(&mut self, tx: &EventTx) -> Result<CompactionOutcome> {
        debug_assert!(matches!(
            self.state.phase(),
            Phase::Idle | Phase::AwaitingProvider
        ));
        self.validate_startup_effort(tx).await?;
        self.plugins.ensure_ready()?;
        self.flush_main_usage(tx)?;
        self.flush_auxiliary(tx)?;
        let grounding = self.compaction_grounding();
        // One catalog for the summary request's system prompt and its tools,
        // as for a model step: a reload meanwhile belongs to the next request.
        let tools = self.tools.snapshot().specs();
        let mut cx = NativeInterceptorCx {
            grounding,
            conversation_id: self.conversation_id(),
            provider: Arc::clone(&self.provider),
            default_model: self.state.model().to_string(),
            conversation: Some(Arc::new(AuxiliaryRequest {
                model: Some(self.state.model().to_string()),
                effort: self.state.effort().map(String::from),
                system: self.system_for(&tools),
                items: self.plugins.materialize()?,
                tools,
                ..Default::default()
            })),
            retry: *self.retry.pin()?,
            records: Arc::clone(&self.auxiliary),
            turn: None,
            tx: tx.clone(),
        };
        let compactor = self
            .compactor
            .clone()
            .ok_or_else(|| anyhow::anyhow!("no compactor configured"))?;
        let before = self.state.len();
        let history = self.state.items().to_vec();
        let provider = self.provider.id();
        let model = self.state.model().to_string();
        let result = self
            .during_controls(compactor.compact(&history, &provider, &model, &mut cx), tx)
            .await?
            .context("compaction failed");
        self.flush_auxiliary(tx)?;

        let Some(history) = result? else {
            return Ok(CompactionOutcome::NothingToCompact);
        };
        if !encode(&history).is_unchanged() {
            bail!("compaction produced malformed history");
        }
        let retained = history
            .iter()
            .rev()
            .zip(self.state.items().iter().rev())
            .take_while(|(new, old)| new == old)
            .count();
        let introduced = history[..history.len() - retained].to_vec();
        self.commit_history(history, tx)?;
        Ok(CompactionOutcome::Compacted {
            before,
            after: self.state.len(),
            introduced,
        })
    }

    /// Ask the current model for a session name and save it as the manual name.
    ///
    /// The request is bounded whatever the session's length: current model at
    /// its least advertised effort, the naming system prompt, no tools, and one
    /// user message with the instruction and the naming excerpt of the logical
    /// journal. Not every
    /// provider takes a response schema, so the JSON shape is requested in the
    /// instruction and validated strictly here instead. Nothing enters history.
    pub async fn generate_name(&mut self, tx: &EventTx) -> Result<String> {
        self.state.require_idle("name the session")?;
        let path = self
            .session_path()
            .map(Path::to_path_buf)
            .ok_or_else(|| anyhow::anyhow!("no session to name"))?;
        let store = self
            .session_store
            .clone()
            .ok_or_else(|| anyhow::anyhow!("session storage is disabled"))?;
        let excerpt = automatic_name::naming_excerpt(self.records())
            .context("nothing to name yet; say something first or use :name <text>")?;
        self.plugins.ensure_ready()?;
        self.flush_main_usage(tx)?;
        self.flush_auxiliary(tx)?;
        let read_store = store.clone();
        let read_path = path.clone();
        let metadata = tokio::task::spawn_blocking(move || read_store.metadata(&read_path));
        let revision = self.during_controls(metadata, tx).await???.revision;
        self.validate_startup_effort(tx).await?;
        let effort = self.naming_effort();
        let effort = self.during_controls(effort, tx).await?;
        let request = AuxiliaryRequest {
            purpose: "session_name".into(),
            model: Some(self.state.model().to_string()),
            system: automatic_name::NAMING_SYSTEM.into(),
            items: vec![Item::user(format!(
                "{NAME_PROMPT}\n\n{}\n\n{excerpt}",
                automatic_name::EXCERPT_INTRO
            ))],
            effort,
            tools: Vec::new(),
            output: Default::default(),
        };
        let mut cx = NativeInterceptorCx {
            grounding: None,
            conversation_id: self.conversation_id(),
            provider: Arc::clone(&self.provider),
            default_model: self.state.model().to_string(),
            conversation: None,
            retry: *self.retry.pin()?,
            records: Arc::clone(&self.auxiliary),
            turn: None,
            tx: tx.clone(),
        };
        let response = self.during_controls(cx.complete(request), tx).await?;
        self.flush_auxiliary(tx)?;
        let name = parse_generated_name(&response?.items)?;
        let save = tokio::task::spawn_blocking(move || -> Result<Option<String>> {
            Ok(store.rename(&path, revision, Some(&name))?.name)
        });
        self.during_controls(save, tx)
            .await???
            .context("session name was not saved")
    }

    /// Start with one user message and drive until neither the model nor the
    /// input inbox has more work.
    pub async fn run(&mut self, user_message: impl Into<String>, tx: &EventTx) -> Result<()> {
        self.state.require_idle("start a turn")?;
        let text = user_message.into();
        if let Some(output) = self.commands().prepare(&text)? {
            if !output.message.is_empty() {
                let _ = tx.send(Event::Notice {
                    source: "command".into(),
                    message: output.message,
                });
            }
            if let Some(input) = output.input {
                self.inbox.push_plugin(input);
            }
            if let Some(control) = output.control {
                self.inbox.push_control(control);
            }
        } else {
            self.inbox.push_user(text);
        }
        self.drive(tx).await.map(|_| ())
    }

    /// Wake an idle agent for input already queued by any producer.
    ///
    /// Returns whether at least one provider request ran. A stale task marker
    /// whose result was collected before delivery is harmless and returns
    /// `false` rather than manufacturing an empty turn.
    pub async fn run_pending(&mut self, tx: &EventTx) -> Result<bool> {
        // A recovered turn continues where it was cut off, not at rest.
        if self.recovering.is_none() {
            self.state.require_idle("run queued input")?;
        }
        self.drive(tx).await
    }

    /// Whether a driver may start another input turn after settlement or repair.
    /// This does not attempt recovery: a failed repair or poisoned session must
    /// be reopened/replayed by its owner, not retried when more input arrives.
    pub fn ensure_ready_for_input(&self) -> Result<()> {
        self.plugins.ensure_ready()?;
        // A recovered turn waits, mid-conversation, for its driver.
        if self.recovering.is_none() {
            self.state.require_idle("run queued input")?;
        }
        Ok(())
    }

    /// Every mutation of history goes through [`State`], which is also the only
    /// thing that decides what phase we are in. This function contributes the
    /// network and the tools; it owns no turn state of its own.
    async fn drive(&mut self, tx: &EventTx) -> Result<bool> {
        let result = self.drive_inner(tx).await;
        match &result {
            Ok(_) => self
                .inbox
                .finish_message_turn(crate::messaging::OutcomeStatus::Completed, ""),
            Err(error) => self.inbox.finish_message_turn(
                crate::messaging::OutcomeStatus::Failed,
                &crate::diagnostics::model_error(error),
            ),
        }
        result
    }

    async fn drive_inner(&mut self, tx: &EventTx) -> Result<bool> {
        let _delivery = self.inbox.report_delivery(tx.clone());
        let turn = crate::provider::Turn::default();
        self.plugins.ensure_ready()?;
        self.flush_main_usage(tx)?;
        self.flush_auxiliary(tx)?;
        let mut requested = false;
        let mut candidate: Option<CandidateStop> = None;
        let mut step_retry: Option<(crate::retry::RetryPolicy, u32, u64)> = None;
        let mut cut_offs = 0u32;
        if let Some(error) = self.durable_error.take() {
            let _ = tx.send(Event::Error(error));
        }
        if let Some(calls) = self.recovering.take()
            && !calls.is_empty()
        {
            let catalog = self.tools.snapshot();
            self.run_calls(&catalog, calls, tx).await?;
        }
        loop {
            accept_controls(
                &mut self.session,
                &mut self.plugins,
                &self.inbox,
                tx,
                (&mut self.listed, self.index_working),
            )?;
            if let Some(action) = self.inbox.start_context_compaction() {
                let running = RunningAction::new(self.inbox.clone(), action, tx.clone());
                let result = self
                    .compact_completed_history(tx)
                    .await
                    .map(ActionOutcome::Compact)
                    .map_err(|error| diagnostic_error(&error));
                running.finish(result);
                tokio::task::yield_now().await;
            }
            if self.state.phase() == Phase::Idle {
                // Commands never enter an assistant tool loop or overtake input.
                // Await IO here, while the frontend independently polls events/keys.
                while let Some(action) = self.inbox.start_action() {
                    let running =
                        RunningAction::new(self.inbox.clone(), action.clone(), tx.clone());
                    let result = self
                        .apply_action(&action, tx)
                        .await
                        .map_err(|error| diagnostic_error(&error));
                    if matches!(result, Ok(ActionOutcome::Resumed(_))) {
                        // Never evaluate the outgoing session's stop policy on the resumed one.
                        candidate = None;
                    }
                    running.finish(result);
                    // A producer can continuously queue commands. Yield so even
                    // immediate failures cannot monopolize the frontend executor.
                    tokio::task::yield_now().await;
                }
            }
            if self.state.phase() == Phase::Idle && self.inbox.is_empty() {
                if let Some(stop) = candidate.take()
                    && self.stop_enabled()?
                {
                    // An input racing this await invalidates the result; only
                    // synchronous acceptance under the inbox lock can continue.
                    candidate = self.check_stop(stop, tx).await?;
                    continue;
                }
                self.end_turn(crate::durable::Outcome::Done, tx)?;
                if requested {
                    let _ = tx.send(Event::TurnEnd);
                }
                return Ok(requested);
            }

            // Fetch model metadata before acquiring the boundary's inbox slice.
            // The provider request starts at the interceptor chain below; input
            // that lands while catalog IO waits still belongs in this request.
            let provider_wait = self.inbox.wait_delivery(None, "request preparation");
            self.validate_startup_effort(tx).await?;
            let model = self.state.model().to_string();
            let provider = self.provider.clone();
            let (context_window, request_limits) = self
                .during_controls(
                    async {
                        tokio::join!(
                            provider.context_window(&model),
                            provider.request_limits(&model)
                        )
                    },
                    tx,
                )
                .await?;
            // A control committed during a request is anchored before the
            // response that request returns. The work it woke carries it here,
            // after that response and before newer input: a wakeup with no new
            // input must not end in an assistant message (an invalid prefill).
            self.plugins.reanchor(&self.inbox.control_owners());
            let accepted = self.accept_inbox(tx)?;
            self.refresh_scratchpad(Some(tx));
            if self.state.phase() == Phase::Idle && accepted == 0 && self.inbox.action_is_next() {
                continue;
            }
            if self.state.phase() == Phase::Idle && self.inbox.has_control_work() {
                self.state.begin_work()?;
                self.announce(tx);
            }
            if self.state.phase() == Phase::Idle && accepted == 0 {
                // Record-only plugin input and stale task markers do not
                // manufacture a request or skip a remaining inbox tail.
                continue;
            }
            // Sources whose definitions may have gone stale republish before
            // every model step, so the snapshot below holds them.
            let tools = self.tools.clone();
            let notices = self
                .during_controls(async move { tools.refresh().await }, tx)
                .await?;
            for (source, message) in notices {
                let _ = tx.send(Event::Notice { source, message });
            }

            candidate = None;
            // Total, so there is nothing to assert. History is an honest log
            // of what happened; this is the view of it a provider will accept,
            // whatever shape the log is in.
            let sendable = encode(self.state.items());
            for (index, change) in sendable.changes.iter().enumerate() {
                if self.announced_repairs.get(index) != Some(change) {
                    let _ = tx.send(Event::Repaired(format!("{change:?}")));
                }
            }
            self.announced_repairs = sendable.changes.clone();
            // One immutable catalog for the request and every call it returns.
            // A source may publish while the provider is in flight; that value
            // belongs to the next model step, never half of this one.
            let catalog = self.tools.snapshot();
            let call = ModelCall {
                provider: provider.id(),
                model_info: ModelInfo {
                    context_window,
                    last_input_tokens: self.state.last_input_tokens(),
                    request_limits,
                },
                model,
                effort: self.state.effort().map(String::from),
                system: self.system_for(&catalog.specs()),
                history: self.state.items().to_vec(),
                tools: catalog.specs(),
            };
            let retry = *self.retry.pin()?;
            let grounding = self.compaction_grounding();
            let cx = NativeInterceptorCx {
                grounding,
                conversation_id: self.conversation_id(),
                provider: Arc::clone(&self.provider),
                default_model: self.state.model().to_string(),
                conversation: None,
                retry,
                records: Arc::clone(&self.auxiliary),
                turn: Some(turn.clone()),
                tx: tx.clone(),
            };
            self.invoked.clear();
            let started = std::time::Instant::now();
            requested = true;
            let capture_stop = self.stop_enabled()?;
            // Work a control woke asks for an answer, whatever else came with it.
            // Controls accepted while middleware prepares the request are marked
            // at its leaf.
            if self.inbox.take_control_work() {
                self.state.mark_owed();
            }
            let result = {
                // Synchronous journal/projection access only. Middleware and
                // provider awaits never hold this lock, so controls can commit
                // without cancelling or borrowing their in-flight request.
                let host = Mutex::new(ModelHost {
                    state: &mut self.state,
                    session: &mut self.session,
                    plugins: &mut self.plugins,
                    invoked: &mut self.invoked,
                    stop_policy: &mut self.stop_policy,
                });
                let mut chain = ModelChain {
                    interceptors: &mut self.model_interceptors,
                    provider: &self.provider,
                    tx,
                    host: &host,
                    inbox: &self.inbox,
                    waiting: &provider_wait,
                    retry_after_truncation: cut_offs > 0,
                    cx,
                };
                poll_controls(chain.run(call), &self.inbox, || {
                    let mut host = host.lock().unwrap();
                    let ModelHost {
                        session, plugins, ..
                    } = &mut *host;
                    accept_controls(
                        session,
                        plugins,
                        &self.inbox,
                        tx,
                        (&mut self.listed, self.index_working),
                    )
                })
                .await?
            };

            drop(provider_wait);
            // An auxiliary completion happened even if the interceptor later
            // refused or failed the guarded call, so its accounting survives.
            self.flush_auxiliary(tx)?;

            let elapsed = self
                .invoked
                .last()
                .map_or_else(|| started.elapsed(), |invocation| invocation.elapsed);
            let measurement = self
                .invoked
                .last_mut()
                .and_then(|invocation| invocation.usage.take());
            let leaf_silent = self
                .invoked
                .last()
                .is_some_and(|invocation| invocation.silent);
            let leaf_resample = self
                .invoked
                .last()
                .and_then(|invocation| invocation.resample);
            let result = result.and_then(|resp| {
                if let Some(id) = repeated_call_id(resp.items.iter().filter_map(|item| match item {
                    Item::ToolCall { id, .. } => Some(id.as_str()),
                    _ => None,
                })) {
                    anyhow::bail!("tool call ID {id:?} appears more than once in the response");
                }
                Ok(resp)
            });
            let resp = match result {
                Ok(resp) => {
                    step_retry = None;
                    cut_offs = 0;
                    resp
                }
                Err(err) => {
                    // Account the actual leaf, even if middleware replaces its
                    // error or rejects a completed response. Auxiliary usage is
                    // already accounted separately and must not be counted twice.
                    if let Some(measurement) = measurement {
                        self.record_usage(measurement, tx)?;
                    }
                    // When nothing owed an answer (such as one agent reply while
                    // others are still due), silence ends the step quietly. When
                    // an answer is owed (human input, requests, tool results, or
                    // waking controls), discard the empty turn, retry boundedly,
                    // and fail explicitly if every attempt stays empty. A
                    // rejected call or truncated response is resampled within
                    // the same bound, owed or not.
                    let silent = leaf_silent && silent_failure(&err);
                    let resample =
                        leaf_resample.filter(|reason| resample_failure(&err) == Some(*reason));
                    let err = if silent || resample.is_some() {
                        if silent && !self.state.answer_owed() {
                            step_retry = None;
                            cut_offs = 0;
                            self.state.provider_silent()?;
                            // Silence answers nothing new: a final already
                            // given in this turn stays its answer.
                            self.announce(tx);
                            continue;
                        }
                        cut_offs += u32::from(resample == Some(ResampleReason::Truncated));
                        const MAX_STEP_RETRIES: u32 = 2;
                        let (policy, retried, base_ms) =
                            step_retry.unwrap_or((retry, 0, retry.initial_backoff_ms));
                        let step_budget = policy.max_retries.min(MAX_STEP_RETRIES);
                        if retried < step_budget {
                            let attempt = retried + 1;
                            let delay =
                                crate::retry::jittered_delay(base_ms, policy.max_backoff_ms);
                            let next_base = base_ms.saturating_mul(2).min(policy.max_backoff_ms);
                            step_retry = Some((policy, attempt, next_base));
                            let _ = tx.send(Event::Retry {
                                attempt,
                                max_retries: step_budget,
                                delay,
                                error: diagnostic_error(&err),
                                reset_output: true,
                            });
                            self.during_controls(tokio::time::sleep(delay), tx).await?;
                            continue;
                        }
                        if resample == Some(ResampleReason::Truncated) {
                            let count = match cut_offs {
                                1 => "once".to_owned(),
                                n => format!("{n} times"),
                            };
                            err.context(format!("the reply hit the output limit {count}"))
                        } else if retried > 0 {
                            err.context(format!(
                                "model returned {} after {retried} {}",
                                if silent { "an empty response" } else { "a rejected tool call" },
                                if retried == 1 { "retry" } else { "retries" }
                            ))
                        } else {
                            err
                        }
                    } else {
                        err
                    };
                    // A failed request appends no provider items, so the user
                    // message is still valid history. It must nevertheless
                    // leave the machine at rest: callers such as the REPL
                    // report the error and accept another prompt.
                    self.repair_interrupt(
                        "provider request failed",
                        crate::durable::Outcome::Failed {
                            reason: "provider request failed".into(),
                        },
                    )?;
                    self.announce(tx);
                    return Err(err);
                }
            };

            let UsageRecord {
                usage,
                ttft,
                elapsed,
                thinking,
            } = measurement.unwrap_or(UsageRecord {
                usage: resp.usage,
                ttft: resp.ttft,
                elapsed,
                thinking: Vec::new(),
            });
            let mut conversation = self
                .invoked
                .last_mut()
                .and_then(|call| call.conversation.take());
            // Middleware may supply a successful response without dispatching
            // a leaf. It still owes the same stop decision as a provider.
            if capture_stop && conversation.is_none() {
                conversation = Some(AuxiliaryRequest {
                    model: Some(self.model().into()),
                    system: self.system_for(&catalog.specs()),
                    items: self.plugins.materialize()?,
                    tools: catalog.specs(),
                    ..Default::default()
                });
            }
            if let Some(prefix) = &mut conversation {
                prefix.items.extend(resp.items.clone());
            }
            let position = self.records().len();
            let mut next = self.state.clone();
            next.record_usage(usage);
            let (at, calls) = next.provider_returned(resp.items)?;
            let mut records: Vec<_> = next.items()[at..]
                .iter()
                .cloned()
                .map(SessionRecord::Item)
                .collect();
            records.push(SessionRecord::Usage(
                UsageSample::timed(usage, elapsed, ttft).thinking(thinking.clone()),
            ));
            let final_text = calls
                .is_empty()
                .then(|| self.final_response_text(&records).map(str::to_owned));
            let inbox = self.inbox.clone();
            inbox.commit_message_response(&records, final_text.clone(), || {
                self.commit_state(next, &records, tx)
            })?;
            if let Some(text) = final_text {
                let _ = tx.send(Event::FinalResponse { text });
            }
            let _ = tx.send(Event::Usage {
                usage,
                elapsed,
                ttft,
                thinking,
            });
            // Do not advertise rest between the candidate and its check.
            if !calls.is_empty() || conversation.is_none() || !self.stop_enabled()? {
                self.announce(tx);
            }

            if calls.is_empty() {
                candidate = conversation.map(|conversation| CandidateStop {
                    position,
                    conversation,
                    provider: self.provider.clone(),
                });
                // A final response is final only if no producer queued more
                // input while this request was in flight. The loop drains it
                // before either the next request or the transition to rest.
                continue;
            }

            // Run neighbours together where every tool in the run said it is
            // safe to. Order is still the model's: a run of parallel-safe calls
            // goes at once, and an exclusive call goes alone. Each result is
            // committed when it returns, before advancing to the next batch.
            //
            // This orders direct calls within this response, not continuing
            // operations or nested calls. Tool I/O remains optimistic; a pending
            // receipt does not retain an execution lock against later batches.
            self.run_calls(&catalog, calls, tx).await?;
        }
    }

    fn reject_repeated_call_id(&mut self, id: &str, tx: &EventTx) -> Result<()> {
        let reason = format!("tool call ID {id:?} appears more than once in the response");
        self.repair_interrupt(&reason, crate::durable::Outcome::Failed { reason: reason.clone() })?;
        self.announce(tx);
        Err(anyhow::anyhow!(reason))
    }

    /// Run calls the model asked for, or that a recovered turn left open, and
    /// record their results.
    async fn run_calls(
        &mut self,
        catalog: &CatalogSnapshot,
        calls: Vec<crate::state::PendingCall>,
        tx: &EventTx,
    ) -> Result<()> {
        // A journal written before response validation may still contain
        // ambiguous pending calls. Repair that turn instead of invoking them.
        if let Some(id) = repeated_call_id(calls.iter().map(|call| call.id.as_str())) {
            return self.reject_repeated_call_id(id, tx);
        }
        for group in batches(catalog, calls) {
            // Written ahead: a call without this fact provably never ran,
            // so recovery may run it; one with it may have (RFC 0035).
            let started = crate::durable::Fact::CallsStarted {
                ids: group.iter().map(|c| c.id.clone()).collect(),
            };
            self.commit_state(self.state.clone(), &[SessionRecord::Durable(started)], tx)?;
            for c in &group {
                let _ = tx.send(Event::ToolStart {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    args: c.args.clone(),
                    of: group.len(),
                });
            }

            // Commit each result before showing it, even while slower calls
            // in the group are still running.
            {
                // Each invocation owns only its execution inputs. Keeping
                // &Agent across these awaits would require every mutable
                // session plugin to be Sync, although none is shared here.
                let batch = crate::scheduling::Batch::new(
                    group.len(),
                    self.inbox.clone(),
                    self.tasks.clone(),
                );
                let mut running: FuturesUnordered<_> = group
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let invoke = self.invoke_in_batch(
                            catalog,
                            &c.id,
                            &c.name,
                            &c.args,
                            Some(tx.clone()),
                            batch.clone(),
                        );
                        async move {
                            let started = tokio::time::Instant::now();
                            // Every image is checked as it enters history,
                            // whichever tool drew it; see `crate::images`.
                            let mut out = crate::images::admit(invoke.await).await;
                            if out.synthetic.is_none() {
                                // `tasks collect` already carries the background
                                // work's duration. Do not replace it with lookup time.
                                out.elapsed.get_or_insert_with(|| started.elapsed());
                            }
                            (i, out)
                        }
                    })
                    .collect();

                while let Some((i, out)) = self.during_controls(running.next(), tx).await? {
                    self.commit_result(&group[i], out, tx)?;
                }
            }
        }
        Ok(())
    }

    /// Commit the result of call `c`, the moment it lands.
    fn commit_result(
        &mut self,
        c: &crate::state::PendingCall,
        mut out: Done,
        tx: &EventTx,
    ) -> Result<()> {
        let trace_presentation = out.presentation.clone();
        // A presentation built from what the call did (the commits
        // it made, the tests it ran) cannot be rebuilt from its call
        // and result on resume, so it is kept, as a script's is.
        let unrebuildable = !out.commits().is_empty()
            || !out.pushes().is_empty()
            || !out.tests().is_empty()
            || !out.skills().is_empty()
            || !out.messages().is_empty();
        let trace = std::mem::take(&mut out.execution_trace);
        let omitted = std::mem::take(&mut out.execution_omitted);
        let facts = std::mem::take(&mut out.records);
        let owner = out.records_owner.take();
        let taken_reply_keys = std::mem::take(&mut out.taken_reply_keys);
        let mut next = self.state.clone();
        let at = next.tool_finished(c.id.clone(), out)?;
        let mut records: Vec<_> = next.items()[at..]
            .iter()
            .cloned()
            .map(SessionRecord::Item)
            .collect();
        if !trace.is_empty() || !omitted.is_empty() || unrebuildable {
            records.push(SessionRecord::Execution(crate::session::ExecutionTrace {
                call_id: c.id.clone(),
                calls: trace,
                omitted,
                presentation: trace_presentation,
            }));
        }
        records.extend(facts.iter().cloned().map(SessionRecord::Plugin));
        if !taken_reply_keys.is_empty() {
            records.push(SessionRecord::Durable(crate::durable::Fact::InputAccepted { ids: taken_reply_keys }));
        }
        if !facts.is_empty() {
            let admitted = owner
                .as_deref()
                .ok_or_else(|| {
                    anyhow::anyhow!("tool is not registered to emit plugin records")
                })
                .and_then(|owner| crate::plugin::validate_owned(owner, &facts))
                .and_then(|()| self.plugins.preflight(&records));
            if let Err(error) = admitted {
                let _ = tx.send(Event::Error(diagnostic_error(&error)));
                next = self.state.clone();
                let at = next.tool_finished(
                    c.id.clone(),
                    Done::err(format!("plugin load rejected: {}", model_error(&error))),
                )?;
                records = next.items()[at..]
                    .iter()
                    .cloned()
                    .map(SessionRecord::Item)
                    .collect();
            }
        }
        self.commit_state(next, &records, tx)?;
        // Report the committed result, not a proposal plugin preflight refused.
        let committed = records.iter().find_map(|record| match record {
            SessionRecord::Item(Item::ToolResult {
                id,
                output,
                output_kind,
                metadata,
                elapsed,
                is_error,
                presentation,
                ..
            }) if *id == c.id => Some(Event::ToolEnd {
                id: id.clone(),
                output: output.clone(),
                output_kind: *output_kind,
                metadata: Box::new(metadata.clone()),
                elapsed: *elapsed,
                is_error: *is_error,
                presentation: presentation.clone(),
            }),
            _ => None,
        });
        if let Some(end) = committed {
            let _ = tx.send(end);
        }
        if records
            .iter()
            .any(|record| matches!(record, SessionRecord::Execution(_)))
        {
            self.execution_audit.remove(self.inbox.generation(), &c.id);
        }
        // The journal has the result now: a detached command's spool
        // has nothing left to tell a later executor.
        // Not while a background task this call became still runs
        // in it: only settling the task may remove it.
        if let Some(journal) = self.session_path()
            && !self.tasks.holds_spool(&c.id)
        {
            crate::spool::collect(journal, std::slice::from_ref(&c.id));
        }
        self.announce(tx);
        Ok(())
    }

    fn stop_enabled(&self) -> Result<bool> {
        self.stop_policy
            .as_ref()
            .map_or(Ok(false), |(_, policy)| policy.enabled(self.records()))
    }

    fn stop_pause_records(
        &self,
        records: &[SessionRecord],
        reason: &str,
    ) -> Result<Vec<SessionRecord>> {
        let Some((owner, policy)) = &self.stop_policy else {
            return Ok(Vec::new());
        };
        let facts = policy.pause(records, reason)?;
        crate::plugin::validate_owned(owner, &facts)?;
        Ok(facts.into_iter().map(SessionRecord::Plugin).collect())
    }

    async fn check_stop(
        &mut self,
        stop: CandidateStop,
        tx: &EventTx,
    ) -> Result<Option<CandidateStop>> {
        let Some(revision) = self.inbox.quiet_revision() else {
            return Ok(Some(stop));
        };
        let snapshot = StopSnapshot {
            records: self.records().to_vec(),
            candidate: stop.position,
            conversation: stop.conversation.clone(),
        };
        let mut cx = NativeInterceptorCx {
            grounding: None,
            conversation_id: self.conversation_id(),
            provider: stop.provider.clone(),
            default_model: stop
                .conversation
                .model
                .clone()
                .unwrap_or_else(|| self.model().into()),
            conversation: Some(Arc::new(stop.conversation.clone())),
            retry: *self.retry.pin()?,
            records: self.auxiliary.clone(),
            turn: None,
            tx: tx.clone(),
        };
        self.state.begin_stop_check()?;
        self.announce(tx);
        let (owner, policy) = self.stop_policy.as_mut().expect("enabled policy");
        let owner = owner.clone();
        let _ = tx.send(Event::Notice {
            source: owner.clone(),
            message: "checking".into(),
        });
        let inbox = self.inbox.clone();
        let result = {
            let check = policy.check(snapshot, &mut cx);
            tokio::pin!(check);
            loop {
                tokio::select! {
                    biased;
                    _ = inbox.notified() => {
                        if inbox.quiet_revision() != Some(revision) {
                            break None;
                        }
                    }
                    result = &mut check => break Some(result),
                }
            }
        };
        self.flush_auxiliary(tx)?;
        self.state.finish_stop_check()?;
        let Some(result) = result else {
            self.announce(tx);
            return Ok(Some(stop));
        };
        let accepted = inbox.accept_if_quiet(revision, || {
            let failed = result.is_err();
            let proposal = match result {
                Ok(proposal) => proposal,
                Err(error) => {
                    let _ = tx.send(Event::Error(diagnostic_error(&error)));
                    let reason: String = format!("checker failed: {}", model_error(&error))
                        .chars()
                        .take(2048)
                        .collect();
                    let records = self
                        .stop_policy
                        .as_ref()
                        .unwrap()
                        .1
                        .pause(self.records(), &reason)?;
                    StopProposal {
                        records,
                        message: format!("paused — {reason}"),
                        decision: StopDecision::Pause { reason },
                    }
                }
            };
            crate::plugin::validate_owned(&owner, &proposal.records)?;
            anyhow::ensure!(
                proposal.message.len() <= 16 * 1024,
                "stop status exceeds 16 KiB"
            );
            let mut next = self.state.clone();
            let mut records: Vec<_> = proposal
                .records
                .into_iter()
                .map(SessionRecord::Plugin)
                .collect();
            let outcome = if failed {
                crate::stop::StopOutcome::Failed
            } else {
                match &proposal.decision {
                    StopDecision::Finish => crate::stop::StopOutcome::Completed,
                    StopDecision::Continue { .. } => crate::stop::StopOutcome::Continued,
                    StopDecision::Pause { .. } => crate::stop::StopOutcome::Paused,
                }
            };
            match proposal.decision {
                StopDecision::Continue { feedback } => {
                    anyhow::ensure!(
                        !feedback.trim().is_empty() && feedback.len() <= 16 * 1024,
                        "invalid stop feedback"
                    );
                    let at = next
                        .accept_input_from(feedback, Some(crate::item::MessageOrigin::Runtime))?;
                    records.extend(next.items()[at..].iter().cloned().map(SessionRecord::Item));
                }
                StopDecision::Pause { reason } => {
                    anyhow::ensure!(
                        !reason.trim().is_empty() && reason.len() <= 16 * 1024,
                        "invalid stop pause reason"
                    );
                }
                StopDecision::Finish => {}
            }
            self.plugins.preflight(&records)?;
            self.commit_state(next, &records, tx)?;
            let _ = tx.send(Event::StopEvaluated {
                source: owner,
                outcome,
                message: proposal.message,
            });
            Ok(())
        })?;
        self.announce(tx);
        Ok(if accepted.is_some() { None } else { Some(stop) })
    }

    /// Run a tool and settle what it returned into an answer for the model.
    ///
    /// A tool hands back a value or the rest of the work. If it deferred, the
    /// work goes into the task set and the model is told the id instead — which
    /// answers the pending call immediately, so the phase machine never notices
    /// that anything is still running.
    #[cfg(test)]
    fn invoke(
        &self,
        catalog: &CatalogSnapshot,
        name: &str,
        args: &str,
    ) -> impl std::future::Future<Output = Done> + Send + use<> {
        self.invoke_in_batch(
            catalog,
            "test-call",
            name,
            args,
            None,
            crate::scheduling::Batch::new(1, self.inbox.clone(), self.tasks.clone()),
        )
    }

    fn invoke_in_batch(
        &self,
        catalog: &CatalogSnapshot,
        call_id: &str,
        name: &str,
        args: &str,
        progress: Option<EventTx>,
        batch: crate::scheduling::Batch,
    ) -> impl std::future::Future<Output = Done> + Send + use<> {
        let waiting = self.inbox.wait_delivery(Some(call_id), name);
        let extension = self
            .execution_host
            .as_ref()
            .map(|host| host.snapshot().unwrap_or_else(|| host.clone()));
        let extension_operations = extension
            .as_ref()
            .map_or_else(Vec::new, |host| host.operations());
        let invocation = crate::execution::Invocation {
            progress,
            call_id: call_id.to_owned(),
            audit: self.execution_audit.clone(),
            catalog: catalog.clone(),
            gates: self.tool_gates.clone(),
            cwd: self.ctx.cwd.clone(),
            inbox: self.inbox.clone(),
            tasks: self.tasks.clone(),
            generation: self.inbox.generation(),
            user_request: self.plugins.user_request(),
            extension,
            extension_operations,
            // The script's own calls inherit its gate without its spool ID.
            journal: crate::process::Journal::new(self.session_path())
                .with_scratchpad(self.scratchpad())
                .with_result_gate(self.session.as_ref().map(|_| self.tasks.begin_result(call_id))),
            handoffs: None,
            background: None,
            calls: self.execution_calls.clone(),
        };
        let name = name.to_owned();
        let args = args.to_owned();
        // The commands this call starts are told this agent's journal,
        // wherever its work ends up running, and a tool that reattaches
        // learns which call it is.
        let journal = invocation.journal.clone().with_call(call_id);
        journal.enter(async move {
            let out = invocation.admit(&name, &args, false).await;
            batch
                .resolve_observed(
                    &name,
                    &args,
                    out,
                    waiting,
                    (invocation.generation, &invocation.call_id),
                )
                .await
        })
    }

    /// The tasks this agent is still finishing.
    pub fn tasks(&self) -> &task::Tasks {
        &self.tasks
    }

    /// The one input path shared by frontends and runtime notifications.
    ///
    /// Clone before calling [`run`](Self::run): the handle remains usable while
    /// the run future holds the mutable agent borrow.
    pub fn inbox(&self) -> Inbox {
        self.inbox.set_settings(self.settings());
        self.inbox
            .set_session_path(self.session_path().map(Path::to_path_buf));
        self.inbox.clone()
    }

    /// Inherited usage remains historical accounting, not a measurement of a
    /// newly constructed session's next request. Legal without altering costs
    /// or journal facts; the next measured main request establishes the level.
    pub fn invalidate_context_measurement(&mut self) {
        self.state.invalidate_context_measurement();
    }

    fn publish_snapshot(&self) -> Option<Arc<Vec<SessionRecord>>> {
        self.plugins.publish(Some(SnapshotMetadata {
            settings: self.settings(),
            cwd: self.cwd().to_path_buf(),
            session_path: self.session_path().map(Path::to_path_buf),
            generation: self.inbox.generation(),
        }))
    }

    fn settings(&self) -> Settings {
        Settings {
            provider: self.provider_id(),
            model: self.model().to_owned(),
            effort: self.effort().map(str::to_owned),
        }
    }

    async fn apply_action(
        &mut self,
        pending: &PendingAction,
        tx: &EventTx,
    ) -> Result<ActionOutcome> {
        anyhow::ensure!(
            pending.generation == self.inbox.generation(),
            "session changed"
        );
        self.state.require_idle("apply queued action")?;
        match &pending.action {
            Action::Effort(_) | Action::CycleEffort => {
                // Keep the owned turn Send without borrowing all of Agent
                // through the shared-reference convenience method.
                let provider = self.provider.clone();
                let model = self.model().to_owned();
                let options = self
                    .during_controls(provider.effort_options(&model), tx)
                    .await?;
                self.inbox
                    .observe_effort_options(&provider.id(), &model, options.clone());
                let changed = matches!(
                    &pending.action,
                    Action::CycleEffort | Action::Effort(Some(_))
                );
                if changed {
                    anyhow::ensure!(
                        !options.levels.is_empty(),
                        "{} has no selectable effort",
                        self.model()
                    );
                    let selected = if matches!(&pending.action, Action::CycleEffort) {
                        let current = self.effort().or(options.default.as_deref());
                        let next = current
                            .and_then(|value| {
                                options.levels.iter().position(|level| level == value)
                            })
                            .map_or(0, |at| (at + 1) % options.levels.len());
                        options.levels[next].clone()
                    } else {
                        let Action::Effort(Some(selected)) = &pending.action else {
                            unreachable!()
                        };
                        selected.clone()
                    };
                    anyhow::ensure!(
                        options.levels.contains(&selected),
                        "effort `{selected}` is not available for {} (have: {})",
                        self.model(),
                        options.levels.join("|")
                    );
                    self.set_effort(Some(selected))?;
                    let _ = tx.send(Event::SettingsChanged(self.settings()));
                }
                Ok(ActionOutcome::Effort {
                    settings: self.settings(),
                    options,
                    changed,
                })
            }
            Action::InspectName | Action::Name(_) => {
                let path = self
                    .session_path()
                    .map(Path::to_path_buf)
                    .ok_or_else(|| anyhow::anyhow!("no session to name"))?;
                let store = self
                    .session_store
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("session storage is disabled"))?;
                let action = pending.action.clone();
                let save = tokio::task::spawn_blocking(move || -> Result<Option<String>> {
                    let current = store.metadata(&path)?;
                    let Action::Name(name) = action else {
                        return Ok(current.name);
                    };
                    let name = name
                        .as_deref()
                        .map(crate::session_store::validate_name)
                        .transpose()?;
                    Ok(store.rename(&path, current.revision, name)?.name)
                });
                let name = self.during_controls(save, tx).await???;
                Ok(ActionOutcome::Name(name))
            }
            Action::GenerateName => self
                .generate_name(tx)
                .await
                .map(Some)
                .map(ActionOutcome::Name),
            Action::Compact => self.compact(tx).await.map(ActionOutcome::Compact),
            Action::Select {
                provider,
                model,
                effort,
            } => {
                let provider = self
                    .providers
                    .get(provider)
                    .ok_or_else(|| anyhow::anyhow!("provider `{provider}` is unavailable"))?;
                provider.ready()?;
                anyhow::ensure!(
                    self.during_controls(provider.models(), tx)
                        .await?
                        .iter()
                        .any(|available| available == model),
                    "model `{model}` is not available for {}",
                    provider.id()
                );
                let (options, window) = self
                    .during_controls(
                        async {
                            tokio::join!(
                                provider.effort_options(model),
                                provider.context_window(model)
                            )
                        },
                        tx,
                    )
                    .await?;
                self.inbox
                    .observe_effort_options(&provider.id(), model, options.clone());
                if let Some(effort) = effort {
                    anyhow::ensure!(
                        options.levels.contains(effort),
                        "effort `{effort}` is not available for {model}"
                    );
                }
                // Validate everything first. No awaited work between mutation
                // and notification; an invalid selection cannot partly apply.
                let mut next = self.state.clone();
                next.switch_model(model)?;
                next.set_effort(effort.clone())?;
                self.state = next;
                self.provider = provider;
                self.startup_effort = None;
                let settings = self.settings();
                self.inbox.set_settings(settings.clone());
                self.publish_snapshot();
                let _ = tx.send(Event::SettingsChanged(settings.clone()));
                Ok(ActionOutcome::Selection(Selection {
                    settings,
                    options,
                    window,
                }))
            }
            Action::Resume(path) => {
                let store = self
                    .session_store
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("session storage is disabled"))?;
                let current = self.session_path() == Some(path.as_path());
                let load_path = path.clone();
                let load = tokio::task::spawn_blocking(move || -> Result<_> {
                    let (writer, meta, records) = if current {
                        // Its records are already here; only the header is needed.
                        let meta = match store.metadata(&load_path) {
                            Ok(info) => info.meta,
                            Err(_) => store.load(&load_path)?.meta,
                        };
                        (None, meta, None)
                    } else {
                        let (writer, loaded) =
                            store.open_and_load(&load_path).map_err(|error| {
                                if error
                                    .chain()
                                    .any(|cause| cause.is::<crate::session::InUse>())
                                {
                                    anyhow::anyhow!("it is open in another bruh process")
                                } else {
                                    error
                                }
                            })?;
                        (Some(writer), loaded.meta, Some(loaded.records))
                    };
                    let name = store
                        .metadata(&load_path)
                        .ok()
                        .and_then(|meta| meta.name)
                        .filter(|name| crate::session_store::validate_name(name).is_ok());
                    let effort = store.saved_effort(&load_path)?;
                    let context_measurement_start = store.context_measurement_start(&load_path)?;
                    Ok((
                        meta,
                        records,
                        writer,
                        name,
                        effort,
                        context_measurement_start,
                    ))
                });
                let (meta, records, writer, name, effort, context_measurement_start) =
                    self.during_controls(load, tx).await???;
                let provider = self.providers.get(&meta.provider).ok_or_else(|| {
                    anyhow::anyhow!("session needs unavailable provider `{}`", meta.provider)
                })?;
                provider.ready()?;
                let model = meta.model;
                let (options, window) = self
                    .during_controls(
                        async {
                            tokio::join!(
                                provider.effort_options(&model),
                                provider.context_window(&model)
                            )
                        },
                        tx,
                    )
                    .await?;
                self.inbox
                    .observe_effort_options(&provider.id(), &model, options.clone());
                // A same-session reload must retain controls accepted while
                // its storage/catalog reads were in flight.
                let records = records.unwrap_or_else(|| self.records().to_vec());
                self.install_session(
                    records,
                    writer,
                    provider,
                    model,
                    effort,
                    context_measurement_start,
                )?;
                Ok(ActionOutcome::Resumed(Box::new(Resumed {
                    path: path.clone(),
                    name,
                    cost: self.cost(),
                    context_measured: self.last_input_tokens().is_some(),
                    items: self.items().to_vec(),
                    human_turns: self.human_turns(),
                    selection: Selection {
                        settings: self.settings(),
                        options,
                        window,
                    },
                })))
            }
            Action::ChangeDirectory(path) => self
                .change_directory(path, tx)
                .await
                .map(ActionOutcome::Directory),
        }
    }

    /// Validate everything a move needs before changing anything, so a
    /// refused move leaves the session where it was.
    async fn change_directory(&mut self, path: &Path, tx: &EventTx) -> Result<Directory> {
        let target = resolve_directory(&self.ctx.cwd, path);
        let discovery = self.context_discovery.clone();
        let check = target.clone();
        let load = tokio::task::spawn_blocking(move || -> Result<_> {
            let metadata = match std::fs::metadata(&check) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    bail!("cd: {}: no such directory", check.display())
                }
                Err(error) => bail!("cd: {}: {error}", check.display()),
            };
            anyhow::ensure!(
                metadata.is_dir(),
                "cd: {}: not a directory",
                check.display()
            );
            discovery
                .map(|home| crate::context::ContextFiles::load(&check, home.as_deref()))
                .transpose()
        });
        let context = self.during_controls(load, tx).await???;
        let previous = std::mem::replace(&mut self.ctx.cwd, target.clone());
        match context {
            Some(context) => self.set_context(context),
            None => self.compose_system(),
        }
        self.publish_snapshot();
        Ok(Directory {
            cwd: target,
            previous,
            context_files: self.context_files.clone(),
        })
    }

    async fn during_controls<F: std::future::Future>(
        &mut self,
        future: F,
        tx: &EventTx,
    ) -> Result<F::Output> {
        poll_controls(future, &self.inbox, || {
            accept_controls(
                &mut self.session,
                &mut self.plugins,
                &self.inbox,
                tx,
                (&mut self.listed, self.index_working),
            )
        })
        .await
    }

    /// Turn one bounded FIFO slice into durable user conversation items.
    fn accept_inbox(&mut self, tx: &EventTx) -> Result<usize> {
        let mut entries = self.inbox.drain_tracked();
        let mut notifications = Vec::new();
        let mut appended = 0;

        while let Some(envelope) = entries.next() {
            if matches!(envelope.entry, InboxEntry::User(_) | InboxEntry::Plugin { .. }) {
                match self.append_task_notifications(&mut notifications, tx) {
                    Ok(count) => appended += count,
                    Err(error) => {
                        // The failed append belonged to the claimed task
                        // markers, not to the following text entry.
                        entries.retry(envelope);
                        return Err(error);
                    }
                }
            }
            let retry = envelope.clone();
            let result = (|| -> Result<()> {
                let ids: Vec<_> = envelope.input_id.into_iter().collect();
                match envelope.entry {
                    InboxEntry::User(text) => {
                        let mut next = self.state.clone();
                        let at = next.accept_input(text)?;
                        let record = self.records().len();
                        let mut records: Vec<_> = next.items()[at..]
                            .iter()
                            .cloned()
                            .map(SessionRecord::Item)
                            .collect();
                        records.extend(acceptance_facts(envelope.stored.as_ref()));
                        self.commit_state(next, &records, tx)?;
                        crate::inbox::Stored::forget(envelope.stored);
                        let record = self.input_record(record);
                        self.inbox.accepted_delivery(&ids, record);
                        self.inbox.set_turn_handoff(false);
                        if let Some(req) = self.inbox.cancel_pending_switch() {
                            let _ = tx.send(Event::Notice {
                                source: "session".into(),
                                message: format!(
                                    "cancelled switch to {} due to new user input",
                                    req.target.label()
                                ),
                            });
                        }
                        self.announce(tx);
                        appended += 1;
                    }
                    InboxEntry::Plugin { input, generation } => {
                        if generation != self.inbox.generation() {
                            crate::inbox::Stored::forget(envelope.stored);
                            self.inbox
                                .discard_unaccepted(&ids, "conversation replaced; not delivered");
                            let _ = tx.send(Event::Notice {
                            source: "input".into(),
                            message: "Queued input discarded: its conversation was replaced; it was not delivered.".into(),
                        });
                            return Ok(());
                        }
                        let mut next = self.state.clone();
                        let at = next.len();
                        let mut has_text = input.text.is_some();
                        let is_handoff = input.is_handoff;
                        if let Some(text) = input.text {
                            if input.answer_optional {
                                next.accept_unowed_input(text, input.origin)?;
                            } else {
                                next.accept_input_from(text, input.origin)?;
                            }
                        }
                        let mut records: Vec<_> = next.items()[at..]
                            .iter()
                            .cloned()
                            .map(SessionRecord::Item)
                            .collect();
                        records.extend(input.records.into_iter().map(SessionRecord::Plugin));
                        records.extend(acceptance_facts(envelope.stored.as_ref()));
                        let record = self.records().len();
                        if let Some(reply) = envelope.stored.as_ref()
                            .and_then(|stored| stored.id.strip_prefix("agent-reply:"))
                        {
                            if self.try_commit_preflighted_state(next, &records, tx)?.is_some() {
                                // The sender already transferred ownership. Replace the
                                // rejected payload only in the batch that accepts its key.
                                let mut refusal = self.state.clone();
                                let at = refusal.accept_unowed_input(
                                    format!("Saved reply {reply} was rejected by a session plugin."),
                                    Some(crate::item::MessageOrigin::Agent),
                                )?;
                                let mut records = vec![SessionRecord::Item(refusal.items()[at].clone())];
                                records.extend(acceptance_facts(envelope.stored.as_ref()));
                                if let Some(error) = self.try_commit_preflighted_state(refusal, &records, tx)
                                    .context("could not commit saved reply refusal")?
                                {
                                    let message = format!("Saved reply {reply} retained for reopen; refusal rejected: {}", diagnostic_error(&error));
                                    self.inbox.discard_unaccepted(&ids, &message);
                                    let _ = tx.send(Event::Error(message));
                                    return Ok(());
                                }
                                has_text = true;
                            }
                        } else {
                            if let Err(error) = self.plugins.preflight(&records) {
                                if let Some(stored) = envelope.stored.as_ref()
                                    && let Some(request) = stored.request.as_ref()
                                {
                                    let disposition = self.record_fact(crate::durable::Fact::RequestDiscarded {
                                        input: stored.id.clone(), from: request.from.clone(), id: request.id.clone(),
                                        reason: format!("request #{} was not delivered: {}", request.id, model_error(&error)),
                                    });
                                    if let Err(failure) = disposition {
                                        if let Some(delivery) = envelope.input_id {
                                            self.inbox.block_request_discard(delivery, stored.id.clone());
                                        }
                                        // Do not requeue this attempted input or let settlement
                                        // send a generic terminal outcome without its fence.
                                        return Err(failure.context("request disposition did not commit"));
                                    }
                                }
                                crate::inbox::Stored::forget(envelope.stored);
                                self.inbox.discard_unaccepted(
                                    &ids,
                                    &format!("plugin input rejected: {}", diagnostic_error(&error)),
                                );
                                let _ = tx.send(Event::Error(format!(
                                    "plugin input rejected: {}",
                                    diagnostic_error(&error)
                                )));
                                return Ok(());
                            }
                            self.commit_state(next, &records, tx)?;
                        }
                        crate::inbox::Stored::forget(envelope.stored);
                        let record = self.input_record(record);
                        self.inbox.accepted_delivery(&ids, record);
                        if is_handoff && appended == 0 {
                            self.inbox.set_turn_handoff(true);
                        }
                        self.announce(tx);
                        appended += usize::from(has_text);
                    }
                    InboxEntry::Action(_) => unreachable!("input drain stops at commands"),
                    InboxEntry::TaskFinished(id) => {
                        // Taking a notification mutates the task table. Do
                        // the fallible premark before taking the first one,
                        // not during the eventual coalesced message commit.
                        if !self.working && notifications.is_empty() {
                            self.require_working_marker()?;
                        }
                        if let Some(notification) = self.tasks.take_notification(id) {
                            notifications.push((
                                envelope
                                    .input_id
                                    .expect("task marker has an input identity"),
                                notification,
                            ));
                        } else {
                            if notifications.is_empty() {
                                self.reconcile_listing(self.wants_working_marker(), tx);
                            }
                            self.inbox.discard_unaccepted(
                                &ids,
                                "task result already collected or notification obsolete",
                            );
                        }
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                if error.is::<crate::session::IndexMarkError>()
                    && !retry.input_id.is_some_and(|id| self.inbox.request_discard_blocked(id))
                {
                    entries.retry(retry);
                }
                return Err(error);
            }
        }
        appended += self.append_task_notifications(&mut notifications, tx)?;
        Ok(appended)
    }

    /// Adjacent task markers become one trusted runtime-authored user message.
    fn append_task_notifications(
        &mut self,
        ready: &mut Vec<(u64, task::Notification)>,
        tx: &EventTx,
    ) -> Result<usize> {
        if ready.is_empty() {
            return Ok(0);
        }

        let mut message = String::from(
            "Background task notification. The following tasks you started have finished. \
             Collect a result by ID with the `tasks` action `collect` or `return await tasks.get(id).result()` \
             inside a script.\n",
        );
        for (_, task) in ready.iter() {
            use std::fmt::Write as _;
            if task.lost {
                let _ = write!(
                    message,
                    "\n- Task {} (`{}`) {}",
                    task.id,
                    task.tool,
                    crate::durable::TASK_LOST
                );
                continue;
            }
            let _ = write!(
                message,
                "\n- Task {} (`{}`) {}.",
                task.id, task.tool, task.state
            );
        }
        let mut next = self.state.clone();
        let at = next.accept_input_from(message, Some(crate::item::MessageOrigin::Runtime))?;
        let record = self.records().len();
        let records: Vec<_> = next.items()[at..]
            .iter()
            .cloned()
            .map(SessionRecord::Item)
            .collect();
        self.commit_state(next, &records, tx)?;
        let record = self.input_record(record);
        self.inbox
            .accepted_delivery(&ready.iter().map(|(id, _)| *id).collect::<Vec<_>>(), record);
        ready.clear();
        self.announce(tx);
        Ok(1)
    }

    /// Send background task changes here for the life of the session.
    ///
    /// Separate from the per-turn channel `run` takes, because a task outlives
    /// the turn that started it and usually lands when no turn is running at
    /// all — which is exactly when a frontend has nothing else to wake it.
    pub fn report_tasks_to(&self, tx: crate::event::EventTx) {
        self.tasks.report_to(tx);
    }

    fn flush_main_usage(&mut self, tx: &EventTx) -> Result<()> {
        for invocation in std::mem::take(&mut self.invoked) {
            if let Some(measured) = invocation.usage {
                self.record_usage(measured, tx)?;
            }
        }
        Ok(())
    }

    fn flush_auxiliary(&mut self, tx: &EventTx) -> Result<()> {
        accept_settlements(
            &mut self.session,
            &mut self.plugins,
            &self.inbox,
            tx,
            (&mut self.listed, self.index_working),
        )?;
        let records = std::mem::take(&mut *self.auxiliary.lock().unwrap());
        self.record_auxiliary(records, tx)?;
        let audit = self.execution_audit.drain(self.inbox.generation());
        commit_records(&mut self.session, &mut self.plugins, &audit, tx)?;
        self.execution_calls.flush();
        Ok(())
    }

    /// Point the call log at the current session's, after its generation
    /// changed: calls of the one left behind go nowhere else.
    fn attach_call_log(&self) {
        self.execution_calls.attach(
            self.inbox.generation(),
            self.session.as_ref().and_then(|session| session.call_log()),
        );
    }

    fn record_auxiliary(&mut self, records: Vec<AuxiliaryRecord>, tx: &EventTx) -> Result<()> {
        commit_auxiliary(
            &mut self.state,
            &mut self.session,
            &mut self.plugins,
            records,
            tx,
        )
    }

    fn commit_history(&mut self, history: Vec<Item>, tx: &EventTx) -> Result<bool> {
        let changed = commit_projection(
            &mut self.state,
            &mut self.session,
            &mut self.plugins,
            history,
            tx,
        )?;
        if changed {
            self.announced_repairs.clear();
        }
        Ok(changed)
    }

    /// Log the sample and pass it on untouched. Frontends get the measurement,
    /// not this agent's running total — they keep their own, over whatever
    /// window they are drawing.
    fn record_usage(&mut self, measured: UsageRecord, tx: &EventTx) -> Result<()> {
        let UsageRecord {
            usage,
            elapsed,
            ttft,
            thinking,
        } = measured;
        let mut next = self.state.clone();
        next.record_usage(usage);
        self.commit_state(
            next,
            &[SessionRecord::Usage(
                UsageSample::timed(usage, elapsed, ttft).thinking(thinking.clone()),
            )],
            tx,
        )?;
        let _ = tx.send(Event::Usage {
            usage,
            elapsed,
            ttft,
            thinking,
        });
        Ok(())
    }

    /// Tell whoever is listening where the machine is now.
    fn announce(&self, tx: &EventTx) {
        let _ = tx.send(Event::Phase(self.state.phase()));
    }

    /// Follow `TurnStarted`/`TurnEnded` in committed records, and keep the
    /// storage index of journals that may need work in step.
    fn track_working(&mut self, records: &[SessionRecord]) {
        use crate::durable::Fact;
        for record in records {
            match record {
                SessionRecord::Durable(Fact::TurnStarted) => self.working = true,
                SessionRecord::Durable(Fact::TurnEnded(_)) => self.working = false,
                SessionRecord::Durable(Fact::RequestAccepted { id, .. } | Fact::RequestDiscarded { id, .. }) => {
                    self.owed.insert(id.clone());
                }
                SessionRecord::Durable(Fact::Replied { id }) => {
                    self.owed.remove(id);
                }
                SessionRecord::Durable(Fact::CopiedHistory) => self.owed.clear(),
                SessionRecord::Durable(Fact::TaskNotified { ids } | Fact::TaskSettled { ids }) => {
                    for id in ids {
                        self.replayed_notices.remove(id);
                    }
                }
                _ => {}
            }
        }
    }

    /// List the journal in the store's working index while some executor has
    /// to act on it: a running turn, a reply still owed, or a background task
    /// open in it whose notice a later executor must still deliver
    /// (docs/specs/daemon.md): what `Durable::needs_work_at` counts.
    fn wants_working_marker(&self) -> bool {
        self.working
            || !self.owed.is_empty()
            || !self.replayed_notices.is_empty()
            || self.tasks.notice_owed()
    }

    /// On replay use the repaired fold, even when no task could be restored
    /// into a live table (for instance a replay without a runtime).
    fn reconcile_working_index(&mut self, fold: &crate::durable::Durable) {
        let want = self
            .session_path()
            .is_some_and(|path| fold.needs_work_at(path));
        self.reconcile_listing_without_events(want);
    }

    /// No driver event channel is available on these commit/replay paths.
    fn reconcile_listing_without_events(&mut self, want: bool) {
        if let Err(error) = self.set_listed(want) {
            let message = diagnostic_error(&error);
            self.durable_error = Some(match self.durable_error.take() {
                Some(previous) => format!("{previous}; {message}"),
                None => message,
            });
        }
    }

    /// Reconcile after commit/replay; failure cannot undo the journal.
    fn reconcile_listing(&mut self, want: bool, tx: &EventTx) {
        if let Err(error) = self.set_listed(want) {
            let _ = tx.send(Event::Error(diagnostic_error(&error)));
        }
    }

    /// Require a real marker before a commit/claim. A marker-only failure
    /// is retryable. If materializing the writer failed, it may already
    /// have published the header, so this executor must reopen instead.
    fn require_working_marker(&mut self) -> Result<()> {
        match self.set_listed(true) {
            Err(error) if !error.is::<crate::session::IndexMarkError>() => {
                self.plugins.poison(model_error(&error));
                Err(error).context("session preparation failed; reopen before continuing")
            }
            result => result,
        }
    }

    /// Tell the working index whether the journal needs work.
    fn set_listed(&mut self, want: bool) -> Result<()> {
        if Some(want) != self.listed
            // A one-shot must not add markers, but it can remove one it
            // inherited from an earlier interactive turn on this journal.
            && (!want || self.index_working)
            && let Some(session) = &mut self.session
        {
            let update = if want {
                session.prepare_working()
            } else {
                session.set_working(false)
            };
            update.context("could not update the index of running sessions")?;
            self.listed = Some(want);
        }
        Ok(())
    }

    /// Where the input committed at `record` landed: past the `TurnStarted`
    /// a commit may have put in front of it.
    fn input_record(&self, record: usize) -> usize {
        match self.records().get(record) {
            Some(SessionRecord::Durable(crate::durable::Fact::TurnStarted)) => record + 1,
            _ => record,
        }
    }

    /// End the running turn in the journal, if one is running.
    fn end_turn(&mut self, outcome: crate::durable::Outcome, tx: &EventTx) -> Result<()> {
        if !self.working || self.suspended {
            return Ok(());
        }
        let ended = [SessionRecord::Durable(crate::durable::Fact::TurnEnded(
            outcome,
        ))];
        self.commit_state(self.state.clone(), &ended, tx)
    }

    /// The proposed phase/history change is private until its facts are durable.
    fn commit_state(&mut self, next: State, records: &[SessionRecord], tx: &EventTx) -> Result<()> {
        self.commit_state_inner(next, records, tx, |_, _| Ok(()))
    }

    /// A veto did not attempt an append; its caller may keep draining input.
    fn try_commit_preflighted_state(
        &mut self,
        next: State,
        records: &[SessionRecord],
        tx: &EventTx,
    ) -> Result<Option<anyhow::Error>> {
        let mut vetoed = false;
        match self.commit_state_inner(next, records, tx, |plugins, batch| {
            plugins.preflight(batch).inspect_err(|_| vetoed = true)
        }) {
            Err(error) if vetoed => Ok(Some(error)),
            result => result.map(|()| None),
        }
    }

    fn commit_state_inner(
        &mut self,
        next: State,
        records: &[SessionRecord],
        tx: &EventTx,
        preflight: impl FnOnce(&mut PluginRuntime, &[SessionRecord]) -> Result<()>,
    ) -> Result<()> {
        anyhow::ensure!(
            !self.suspended,
            "this agent was suspended for a restart; its journal belongs to the next executor"
        );
        // A turn starts with the first commit that leaves rest, in that same
        // batch: there is no moment where the journal holds the turn's input
        // but not the fact that work began (RFC 0035).
        let starts = !self.working && next.phase() != Phase::Idle;
        // The marker before the fact that makes it necessary: a batch that
        // starts a turn or accepts a request is listed before it is durable,
        // so an exit right after the commit leaves the journal in the index.
        // A failed commit leaves a stale marker, which costs one load.
        let owes = records.iter().any(|record| {
            matches!(
                record,
                SessionRecord::Durable(crate::durable::Fact::RequestAccepted { .. })
            )
        });
        // What background tasks did since the last batch goes with this one:
        // a receipt in it is journaled together with its task.
        let results: Vec<&str> = records
            .iter()
            .filter_map(|record| match record {
                SessionRecord::Item(Item::ToolResult { id, .. }) => Some(id.as_str()),
                _ => None,
            })
            .collect();
        let mut tasks = self.tasks.prepare_facts(&results);
        // Where this agent's calls run goes with the first batch after it
        // changed: with the result of the call that attached or detached, so
        // nothing the model issues afterwards is journaled without it, and
        // a replay never runs on the controller what was meant for a computer.
        let attached = self.session.as_ref().and_then(|_| {
            let now = self.tools.snapshot().attached_computer()?;
            (now != self.journaled_computer.as_deref().unwrap_or("local")).then_some(now)
        });
        let started;
        let records = if starts || !tasks.facts.is_empty() || attached.is_some() {
            started = starts
                .then_some(SessionRecord::Durable(crate::durable::Fact::TurnStarted))
                .into_iter()
                .chain(records.iter().cloned())
                .chain(
                    std::mem::take(&mut tasks.facts)
                        .into_iter()
                        .map(SessionRecord::Durable),
                )
                // Last: a batch is atomic, so where in it does not matter to
                // the fold, and a turn's input stays right after TurnStarted
                // (`input_record`).
                .chain(attached.clone().map(|computer| {
                    SessionRecord::Durable(crate::durable::Fact::Attached { computer })
                }))
                .collect::<Vec<_>>();
            started.as_slice()
        } else {
            records
        };
        preflight(&mut self.plugins, records)?;
        if starts || owes {
            self.require_working_marker()?;
        }
        let task_table = &self.tasks;
        commit_records_with(
            &mut self.session,
            &mut self.plugins,
            records,
            tx,
            |journal| {
                task_table.confirm_facts(&tasks);
                if journal.is_some() {
                    self.inbox.confirm_taken_replies(records);
                }
                // Settled tasks are journaled now: their spools have nothing left
                // to tell a later executor, even if the projection fails below.
                if !tasks.spools.is_empty()
                    && let Some(journal) = journal
                {
                    let left = crate::spool::collect_dirs(journal, &tasks.spools);
                    if !left.is_empty() {
                        task_table.retry_spools(left);
                    }
                }
            },
        )?;
        if attached.is_some() {
            self.journaled_computer = attached;
        }
        self.track_working(records);
        self.reconcile_listing(self.wants_working_marker(), tx);
        self.state = next;
        if self.scratchpad.is_none() {
            self.refresh_scratchpad(Some(tx));
        }
        for record in records {
            if let SessionRecord::Item(item) = record {
                let _ = tx.send(Event::Item(item.clone()));
            }
        }
        Ok(())
    }
}

/// Records acceptance of input with an assigned inbox ID, whether its put
/// published a file or not, in the same batch as the input (RFC 0035).
fn acceptance_facts(stored: Option<&crate::inbox::Stored>) -> Vec<SessionRecord> {
    use crate::durable::Fact;
    let Some(stored) = stored else {
        return Vec::new();
    };
    let mut facts = vec![SessionRecord::Durable(Fact::InputAccepted {
        ids: vec![stored.id.clone()],
    })];
    if let Some(request) = &stored.request {
        facts.push(SessionRecord::Durable(Fact::RequestAccepted {
            from: request.from.clone(),
            id: request.id.clone(),
        }));
    }
    facts
}

/// Whether a provider error is the model saying nothing, however wrapped.
fn silent_failure(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ResponseFailure>()
        .is_some_and(ResponseFailure::is_silent)
        || error.chain().any(|cause| {
            cause
                .downcast_ref::<ResponseFailure>()
                .is_some_and(ResponseFailure::is_silent)
        })
}

/// Why a provider could resample a measured error, however wrapped.
fn resample_failure(error: &anyhow::Error) -> Option<ResampleReason> {
    error
        .downcast_ref::<ResponseFailure>()
        .and_then(ResponseFailure::resample_reason)
        .or_else(|| {
            error.chain().find_map(|cause| {
                cause
                    .downcast_ref::<ResponseFailure>()
                    .and_then(ResponseFailure::resample_reason)
            })
        })
}

/// Poll control requests alongside any independent async operation. Neither the
/// operation nor a journal commit is restarted when a control arrives.
async fn poll_controls<F: std::future::Future>(
    future: F,
    inbox: &Inbox,
    mut accept: impl FnMut() -> Result<()>,
) -> Result<F::Output> {
    tokio::pin!(future);
    loop {
        accept()?;
        tokio::select! {
            _ = inbox.control_notified() => {},
            result = &mut future => {
                accept()?;
                return Ok(result);
            }
        }
    }
}

fn accept_settlements(
    session: &mut Option<Box<dyn SessionWriter>>,
    plugins: &mut PluginRuntime,
    inbox: &Inbox,
    tx: &EventTx,
    (listed, index_working): (&mut Option<bool>, bool),
) -> Result<()> {
    // Bound each synchronous service pass even if other runtime threads keep
    // producing. Unprocessed requests remain owned by the mailbox on failure.
    for _ in 0..crate::execution::MAX_PENDING {
        let Some(settlement) = inbox.take_settlement() else {
            break;
        };
        if settlement.generation() != inbox.generation() {
            settlement.finish(Err("session changed".into()));
            continue;
        }
        let records = match settlement.proposal().and_then(|records| {
            plugins.preflight(&records)?;
            Ok(records)
        }) {
            Ok(records) => records,
            Err(error) => {
                settlement.finish(Err(format!(
                    "native fact settlement rejected: {}",
                    model_error(&error)
                )));
                continue;
            }
        };
        if let Some(journal) = settlement.task_journal() {
            let Some(writer) = session.as_mut().filter(|writer| writer.path() == journal) else {
                settlement.finish(Err("nested command's journal changed".into()));
                continue;
            };
            if index_working && *listed != Some(true) {
                if let Err(error) = writer.prepare_working() {
                    settlement.finish(Err(format!(
                        "nested command's working marker failed: {}",
                        model_error(&error)
                    )));
                    return Err(error);
                }
                *listed = Some(true);
            }
        }
        match commit_records_with(session, plugins, &records, tx, |_| settlement.committed()) {
            Ok(()) => settlement.finish(Ok(())),
            Err(error) => {
                settlement.finish(Err(format!(
                    "native fact settlement failed: {}",
                    model_error(&error)
                )));
                return Err(error);
            }
        }
    }
    Ok(())
}

fn accept_controls(
    session: &mut Option<Box<dyn SessionWriter>>,
    plugins: &mut PluginRuntime,
    inbox: &Inbox,
    tx: &EventTx,
    marker: (&mut Option<bool>, bool),
) -> Result<()> {
    accept_settlements(session, plugins, inbox, tx, marker)?;
    for control in inbox.drain_controls() {
        if control.generation != inbox.generation() {
            continue;
        }
        let records: Vec<_> = control
            .records
            .iter()
            .cloned()
            .map(SessionRecord::Plugin)
            .collect();
        let admitted = crate::plugin::validate_owned(&control.owner, &control.records)
            .and_then(|()| plugins.preflight(&records));
        if let Err(error) = admitted {
            let _ = tx.send(Event::Error(format!(
                "control rejected: {}",
                diagnostic_error(&error)
            )));
            continue;
        }
        commit_records(session, plugins, &records, tx)?;
        inbox.control_applied(control.owner.clone(), control.wake);
        if !control.message.is_empty() {
            let _ = tx.send(Event::Notice {
                source: control.owner,
                message: control.message,
            });
        }
    }
    Ok(())
}

fn commit_records(
    session: &mut Option<Box<dyn SessionWriter>>,
    plugins: &mut PluginRuntime,
    records: &[SessionRecord],
    tx: &EventTx,
) -> Result<()> {
    commit_records_with(session, plugins, records, tx, |_| {})
}

/// Run the hook before projection after a successful append (including
/// `PostCommitError`), or without an append for an in-memory or empty batch.
/// An empty batch can still retry spool cleanup for committed settlements.
fn commit_records_with(
    session: &mut Option<Box<dyn SessionWriter>>,
    plugins: &mut PluginRuntime,
    records: &[SessionRecord],
    tx: &EventTx,
    committed: impl FnOnce(Option<&Path>),
) -> Result<()> {
    plugins.ensure_ready()?;
    if !records.is_empty()
        && let Some(writer) = session
        && let Err(error) = writer.append_records(records)
    {
        if error.is::<crate::session::IndexMarkError>() {
            return Err(error);
        } else if error.downcast_ref::<PostCommitError>().is_some() {
            let _ = tx.send(Event::Error(diagnostic_error(&error)));
        } else {
            plugins.poison(model_error(&error));
            return Err(error).context("session append failed; reopen before continuing");
        }
    }
    let path = session.as_ref().map(|writer| writer.path());
    committed(path);
    if records.is_empty() {
        return Ok(());
    }
    for record in records {
        plugins.apply(record.clone())?;
    }
    plugins.publish_committed(path.map(Path::to_path_buf));
    Ok(())
}

/// Commit to a freshly replayed runtime that nothing has seen yet. Applying the
/// records first is the admission check a preflight would make by replaying the
/// whole log again; if anything fails, the runtime is discarded unpublished.
fn commit_replayed(
    session: &mut Option<Box<dyn SessionWriter>>,
    plugins: &mut PluginRuntime,
    records: &[SessionRecord],
) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    for record in records {
        plugins.apply(record.clone())?;
    }
    if let Some(writer) = session
        && let Err(error) = writer.append_records(records)
        && error.downcast_ref::<PostCommitError>().is_none()
    {
        return Err(error).context("session append failed; reopen before continuing");
    }
    Ok(())
}

fn commit_projection(
    state: &mut State,
    session: &mut Option<Box<dyn SessionWriter>>,
    plugins: &mut PluginRuntime,
    history: Vec<Item>,
    tx: &EventTx,
) -> Result<bool> {
    plugins.ensure_ready()?;
    if state.items() == history.as_slice() {
        return Ok(false);
    }
    anyhow::ensure!(
        encode(&history).is_unchanged(),
        "compaction produced malformed history"
    );
    // Keep the exact current instruction and newest exchange, not an unbounded
    // turn. Otherwise no strategy can checkpoint a long-running tool loop.
    if let Some(at) = crate::compaction::latest_user(state.items()) {
        anyhow::ensure!(
            crate::compaction::latest_user(&history)
                .is_some_and(|new_at| history[new_at] == state.items()[at]),
            "compaction must preserve the latest user input"
        );
    }
    let tail = crate::compaction::newest_exchange(state.items());
    anyhow::ensure!(
        history.ends_with(&state.items()[tail..]),
        "compaction must preserve the newest complete exchange"
    );
    let mut next = state.clone();
    next.replace_history(history.clone())?;
    commit_records(session, plugins, &[SessionRecord::Compacted(history)], tx)?;
    *state = next;
    Ok(true)
}

fn commit_auxiliary(
    state: &mut State,
    session: &mut Option<Box<dyn SessionWriter>>,
    plugins: &mut PluginRuntime,
    records: Vec<AuxiliaryRecord>,
    tx: &EventTx,
) -> Result<()> {
    for record in records {
        let mut facts = vec![SessionRecord::Auxiliary(record.call)];
        let mut next = state.clone();
        if let Some(usage) = &record.usage {
            next.record_auxiliary_usage(usage.usage);
            facts.push(SessionRecord::AuxiliaryUsage(UsageSample::timed(
                usage.usage,
                usage.elapsed,
                usage.ttft,
            )));
        }
        commit_records(session, plugins, &facts, tx)?;
        *state = next;
        if let Some(usage) = record.usage {
            let _ = tx.send(Event::AuxiliaryUsage {
                usage: usage.usage,
                elapsed: usage.elapsed,
                ttft: usage.ttft,
            });
        }
    }
    Ok(())
}

struct CandidateStop {
    position: usize,
    conversation: AuxiliaryRequest,
    provider: Arc<dyn Provider>,
}

struct ModelInvocation {
    conversation: Option<AuxiliaryRequest>,
    elapsed: std::time::Duration,
    usage: Option<UsageRecord>,
    /// The provider answered with a silent [`ResponseFailure`].
    silent: bool,
    /// The provider answered with a resample [`ResponseFailure`].
    resample: Option<ResampleReason>,
}

#[derive(Clone)]
struct UsageRecord {
    usage: Usage,
    elapsed: std::time::Duration,
    ttft: Option<std::time::Duration>,
    /// See [`UsageSample::thinking`]; only main requests measure it.
    thinking: Vec<Option<std::time::Duration>>,
}

struct AuxiliaryRecord {
    call: AuxiliaryCall,
    usage: Option<UsageRecord>,
}

/// Keep diagnostics even when timeout/Escape drops the provider future. No IO
/// happens in Drop; Agent commits these facts at the next safe boundary.
struct AuxiliaryAttempt {
    records: Arc<Mutex<Vec<AuxiliaryRecord>>>,
    started: std::time::Instant,
    record: Option<AuxiliaryRecord>,
}

impl AuxiliaryAttempt {
    fn finish(mut self, outcome: AuxiliaryOutcome, usage: Option<UsageRecord>) {
        let record = self.record.as_mut().unwrap();
        record.call.outcome = outcome;
        record.usage = usage;
    }
}

impl Drop for AuxiliaryAttempt {
    fn drop(&mut self) {
        let mut record = self.record.take().unwrap();
        record.call.elapsed_ms = self
            .started
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        self.records.lock().unwrap().push(record);
    }
}

#[derive(Clone)]
struct NativeInterceptorCx {
    grounding: Option<Arc<crate::compaction::Grounding>>,
    conversation_id: String,
    provider: Arc<dyn Provider>,
    default_model: String,
    conversation: Option<Arc<AuxiliaryRequest>>,
    retry: crate::retry::RetryPolicy,
    records: Arc<Mutex<Vec<AuxiliaryRecord>>>,
    /// Set only for the main drive; auxiliary requests never see a turn.
    turn: Option<crate::provider::Turn>,
    tx: EventTx,
}

#[async_trait]
impl InterceptorCx for NativeInterceptorCx {
    fn conversation(&self) -> Option<&AuxiliaryRequest> {
        self.conversation.as_deref()
    }

    fn supports_json_schema(&self) -> bool {
        self.provider.supports_json_schema()
    }

    fn grounding(&self) -> Option<&crate::compaction::Grounding> {
        self.grounding.as_deref()
    }

    fn progress(&self, purpose: &str, completed: usize, total: usize) {
        let _ = self.tx.send(Event::Progress {
            purpose: purpose.into(),
            completed,
            total,
        });
    }

    async fn complete(&mut self, request: AuxiliaryRequest) -> Result<Response> {
        let mut sendable = encode(&request.items);
        crate::result::project(&mut sendable.items);
        let (silent_tx, silent_rx) = crate::event::channel();
        // Providers are allowed to emit as much as they like. A closed channel
        // discards those deltas instead of buffering an invisible response.
        drop(silent_rx);
        let model = request.model.as_deref().unwrap_or(&self.default_model);
        let limits = self.provider.request_limits(model).await;
        sendable.items = crate::images::view(sendable.items, limits).await;
        sendable.items = crate::compaction::fit_auxiliary(
            sendable.items,
            model,
            &request.system,
            &request.tools,
            limits,
        );
        let started = std::time::Instant::now();
        let attempt = AuxiliaryAttempt {
            records: self.records.clone(),
            started,
            record: Some(AuxiliaryRecord {
                call: AuxiliaryCall {
                    purpose: request.purpose.clone(),
                    provider: self.provider.id(),
                    model: model.to_string(),
                    system_bytes: request.system.len(),
                    request: ItemShape::of(&sendable.items),
                    elapsed_ms: 0,
                    outcome: AuxiliaryOutcome::Failed {
                        error: "auxiliary request cancelled before completion".into(),
                    },
                },
                usage: None,
            }),
        };
        let result = self
            .retry
            .stream(
                self.provider.as_ref(),
                Request {
                    conversation_id: Some(&self.conversation_id),
                    model,
                    effort: request.effort.as_deref(),
                    system: &request.system,
                    items: &sendable.items,
                    tools: &request.tools,
                    output: request.output.clone(),
                },
                &silent_tx,
                &self.tx,
            )
            .await;
        let elapsed = started.elapsed();
        match result {
            Ok(response) => {
                let usage = UsageRecord {
                    usage: response.usage,
                    elapsed,
                    ttft: response.ttft,
                    thinking: Vec::new(),
                };
                attempt.finish(
                    AuxiliaryOutcome::Completed {
                        response: ItemShape::of(&response.items),
                        usage: response.usage,
                    },
                    Some(usage),
                );
                Ok(response)
            }
            Err(error) => {
                let usage = ResponseFailure::from_error(&error).map(|failure| UsageRecord {
                    usage: failure.usage(),
                    elapsed,
                    ttft: failure.ttft(),
                    thinking: Vec::new(),
                });
                attempt.finish(
                    AuxiliaryOutcome::Failed {
                        error: diagnostic_error(&error),
                    },
                    usage,
                );
                Err(error)
            }
        }
    }
}

struct ModelHost<'a> {
    state: &'a mut State,
    session: &'a mut Option<Box<dyn SessionWriter>>,
    plugins: &'a mut PluginRuntime,
    invoked: &'a mut Vec<ModelInvocation>,
    stop_policy: &'a mut Option<(String, Box<dyn StopPolicy>)>,
}

struct ModelChain<'a, 'host> {
    interceptors: &'a mut [Box<dyn ModelInterceptor>],
    provider: &'a Arc<dyn Provider>,
    tx: &'a EventTx,
    host: &'a Mutex<ModelHost<'host>>,
    inbox: &'a Inbox,
    waiting: &'a crate::delivery::Waiting,
    retry_after_truncation: bool,
    cx: NativeInterceptorCx,
}

#[async_trait]
impl ModelNext for ModelChain<'_, '_> {
    async fn run(&mut self, call: ModelCall) -> Result<Response> {
        if let Some((interceptor, rest)) = self.interceptors.split_first_mut() {
            // Generated context belongs in the request prefix, not in the
            // replacement history. A rewritten interceptor projection cannot
            // borrow the current projection's cache eligibility.
            let conversation = {
                let host = self.host.lock().unwrap();
                if call.history == host.state.items() {
                    Some(Arc::new(AuxiliaryRequest {
                        model: Some(call.model.clone()),
                        effort: call.effort.clone(),
                        system: call.system.clone(),
                        items: host.plugins.materialize()?,
                        tools: call.tools.clone(),
                        ..Default::default()
                    }))
                } else {
                    None
                }
            };
            let mut next = ModelChain {
                interceptors: rest,
                provider: self.provider,
                tx: self.tx,
                host: self.host,
                inbox: self.inbox,
                waiting: self.waiting,
                retry_after_truncation: self.retry_after_truncation,
                cx: self.cx.clone(),
            };
            let mut cx = self.cx.clone();
            cx.conversation = conversation;
            return interceptor.intercept(call, &mut next, &mut cx).await;
        }

        // Actual dispatch boundary, reached for every `next`. A previous leaf's
        // measured work survives even if middleware discarded its response.
        let (context, invocation) = {
            let mut host = self.host.lock().unwrap();
            let ModelHost {
                state,
                session,
                plugins,
                invoked,
                stop_policy,
            } = &mut *host;
            if let Some(usage) = invoked.last_mut().and_then(|call| call.usage.take()) {
                let mut next = (*state).clone();
                next.record_usage(usage.usage);
                commit_records(
                    session,
                    plugins,
                    &[SessionRecord::Usage(
                        UsageSample::timed(usage.usage, usage.elapsed, usage.ttft)
                            .thinking(usage.thinking.clone()),
                    )],
                    self.tx,
                )?;
                **state = next;
                let _ = self.tx.send(Event::Usage {
                    usage: usage.usage,
                    elapsed: usage.elapsed,
                    ttft: usage.ttft,
                    thinking: usage.thinking,
                });
            }
            let auxiliary = std::mem::take(&mut *self.cx.records.lock().unwrap());
            commit_auxiliary(state, session, plugins, auxiliary, self.tx)?;
            commit_projection(state, session, plugins, call.history, self.tx)?;
            let context = plugins.materialize()?;
            // This request carries all controls accepted before its snapshot,
            // and owes an answer to the work any of them woke.
            if self.inbox.take_control_work() {
                state.mark_owed();
            }
            let capture_stop = stop_policy
                .as_ref()
                .map_or(Ok(false), |(_, policy)| policy.enabled(&plugins.records))?;
            let invocation = invoked.len();
            invoked.push(ModelInvocation {
                elapsed: std::time::Duration::ZERO,
                usage: None,
                silent: false,
                resample: None,
                conversation: capture_stop.then(|| AuxiliaryRequest {
                    model: Some(call.model.clone()),
                    system: call.system.clone(),
                    items: context.clone(),
                    tools: call.tools.clone(),
                    ..Default::default()
                }),
            });
            (context, invocation)
        };
        let mut sendable = encode(&context);
        crate::result::project(&mut sendable.items);
        if self.retry_after_truncation {
            // Append to the request, not the projection committed above.
            sendable.items.push(Item::user_from(
                "[runtime] Your reply was cut off at the output limit and discarded \
                 without running any tool calls; think less and take smaller steps.",
                Some(crate::item::MessageOrigin::Runtime),
            ));
        }
        // Fitted to this provider, from the originals history keeps.
        sendable.items = crate::images::view(sendable.items, call.model_info.request_limits).await;
        let omitted = crate::compaction::fit_ordinary_request(
            &mut sendable.items,
            &call.model,
            &call.system,
            &call.tools,
            call.model_info.request_limits,
        )?;
        if omitted > 0 {
            let _ = self.tx.send(Event::Notice {
                source: "compaction".into(),
                message: format!("Omitted {omitted} tool images from this request to fit the provider limit; history is unchanged."),
            });
        }
        let started = std::time::Instant::now();
        let stream = self.cx.retry.stream_observed(
            self.provider.as_ref(),
            Request {
                conversation_id: Some(&self.cx.conversation_id),
                model: &call.model,
                effort: call.effort.as_deref(),
                system: &call.system,
                items: &sendable.items,
                tools: &call.tools,
                output: Default::default(),
            },
            self.tx,
            self.tx,
            || self.waiting.submit(&call.model),
        );
        let (response, thinking, committed) = match match self.cx.turn.clone() {
            Some(turn) => turn.scope(stream).await,
            None => stream.await,
        } {
            Ok((response, stretches)) => {
                let thinking = crate::retry::thinking_times(&response.items, &stretches);
                (Ok(response), thinking, false)
            }
            Err(failure) => (Err(failure.error), Vec::new(), failure.committed),
        };
        self.waiting.preparing();
        let elapsed = started.elapsed();
        let mut host = self.host.lock().unwrap();
        host.invoked[invocation].elapsed = elapsed;
        if !committed {
            host.invoked[invocation].silent = response.as_ref().is_err_and(silent_failure);
            host.invoked[invocation].resample = response.as_ref().err().and_then(resample_failure);
        }
        host.invoked[invocation].usage = match &response {
            Ok(response) => Some(UsageRecord {
                usage: response.usage,
                ttft: response.ttft,
                elapsed,
                thinking,
            }),
            Err(error) => ResponseFailure::from_error(error).map(|failure| UsageRecord {
                usage: failure.usage(),
                ttft: failure.ttft(),
                elapsed,
                thinking: Vec::new(),
            }),
        };
        response
    }
}

/// An ID may appear in later responses, but must be unique within this one.
fn repeated_call_id<'a>(mut ids: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let mut seen = std::collections::HashSet::new();
    ids.find(|id| !seen.insert(*id))
}

/// Split a tool batch into runs that may execute together.
///
/// A maximal run of consecutive `Parallel` calls becomes one group; every
/// `Exclusive` call becomes a group of its own. Consecutive rather than
/// gathered, because the model wrote them in an order and reordering its work is
/// not this function's business — `[read, read, edit, read]` runs the first two
/// together, then the edit alone, then the last one.
fn batches(tools: &CatalogSnapshot, calls: Vec<PendingCall>) -> Vec<Vec<PendingCall>> {
    let mut out: Vec<Vec<PendingCall>> = Vec::new();
    for c in calls {
        let parallel = tools.concurrency(&c.name) == Concurrency::Parallel;
        match out.last_mut() {
            // Extend the run only if this call and the run it would join are
            // both safe to share.
            Some(last)
                if parallel
                    && last
                        .last()
                        .is_some_and(|p| tools.concurrency(&p.name) == Concurrency::Parallel) =>
            {
                last.push(c);
            }
            _ => out.push(vec![c]),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Compactor;
    use crate::event::EventRx;
    use crate::item::Role;
    use crate::provider::{Response, ToolSpec};
    use crate::tool::{Async, Definitions, Tool, ToolDef, ToolSet};
    use async_trait::async_trait;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    mod compaction;
    mod context_compaction;
    mod delivery;
    mod diagnostics;
    mod durable;
    mod final_response;
    mod foreground_provider;
    mod human_queue;
    mod journal_env;
    mod native_facts;
    mod resample;
    mod saved_effort;
    mod scratchpad;
    mod silence;
    mod snapshots;
    mod task_reattach;
    mod thinking;
    mod turn_state;

    // Fixtures seed logical records through the same replay path as storage.
    impl Agent {
        fn seed_history(&mut self, items: Vec<Item>) {
            let records = self
                .records()
                .iter()
                .filter(|r| matches!(r, SessionRecord::Usage(_)))
                .cloned()
                .chain(items.into_iter().map(SessionRecord::Item))
                .collect();
            self.resume(records).unwrap();
        }
        fn seed_usage(mut self, usage: impl IntoIterator<Item = Usage>) -> Self {
            let records = self
                .records()
                .iter()
                .cloned()
                .chain(
                    usage
                        .into_iter()
                        .map(|usage| SessionRecord::Usage(usage.into())),
                )
                .collect();
            self.resume(records).unwrap();
            self
        }
    }

    /// A provider that replays a fixed script and records what it was asked.
    ///
    /// The point of the agent is control flow, and control flow is exactly what
    /// a live model will not reproduce twice. Scripting it makes the loop
    /// testable without a network or a subscription.
    struct Script {
        steps: Mutex<std::collections::VecDeque<Vec<Item>>>,
        seen: Mutex<Vec<Vec<Item>>>,
        /// The model named on each request, so a switch can be shown to reach
        /// the wire rather than just the struct.
        models: Mutex<Vec<String>>,
        efforts: Mutex<Vec<Option<String>>>,
        systems: Mutex<Vec<String>>,
        tools: Mutex<Vec<Vec<ToolSpec>>>,
        outputs: Mutex<Vec<crate::provider::OutputOptions>>,
        request_limits: Mutex<crate::provider::RequestLimits>,
    }

    impl Script {
        fn new(steps: Vec<Vec<Item>>) -> Arc<Self> {
            Arc::new(Script {
                steps: Mutex::new(steps.into()),
                seen: Mutex::new(Vec::new()),
                models: Mutex::new(Vec::new()),
                efforts: Mutex::new(Vec::new()),
                systems: Mutex::new(Vec::new()),
                tools: Mutex::new(Vec::new()),
                outputs: Mutex::new(Vec::new()),
                request_limits: Mutex::new(Default::default()),
            })
        }

        /// The item list sent on request `n`, zero-based.
        fn request(&self, n: usize) -> Vec<Item> {
            self.seen.lock().unwrap()[n].clone()
        }

        fn requests(&self) -> usize {
            self.seen.lock().unwrap().len()
        }

        fn system(&self, n: usize) -> String {
            self.systems.lock().unwrap()[n].clone()
        }
    }

    #[async_trait]
    impl Provider for Script {
        fn name(&self) -> &str {
            "script"
        }
        fn default_model(&self) -> &str {
            "test-model"
        }
        async fn context_window(&self, _model: &str) -> Option<u64> {
            Some(100)
        }
        async fn request_limits(&self, _model: &str) -> crate::provider::RequestLimits {
            *self.request_limits.lock().unwrap()
        }
        async fn stream(&self, req: Request<'_>, _tx: &EventTx) -> Result<Response> {
            self.models.lock().unwrap().push(req.model.to_string());
            self.efforts
                .lock()
                .unwrap()
                .push(req.effort.map(String::from));
            self.systems.lock().unwrap().push(req.system.to_string());
            self.tools.lock().unwrap().push(req.tools.to_vec());
            self.outputs.lock().unwrap().push(req.output);
            let step = {
                let mut seen = self.seen.lock().unwrap();
                seen.push(req.items.to_vec());
                seen.len() as u64
            };
            let Some(items) = self.steps.lock().unwrap().pop_front() else {
                anyhow::bail!("script exhausted");
            };
            Ok(Response {
                items,
                ttft: Some(std::time::Duration::from_millis(100)),
                // The prompt grows every step, as a real one does. A fixed
                // number would let a summing bug pass unnoticed.
                usage: Usage {
                    input: 10 * step,
                    output: 1,
                    ..Default::default()
                },
            })
        }
    }

    #[derive(Debug)]
    struct WrappedFailure(ResponseFailure);

    impl std::fmt::Display for WrappedFailure {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "provider error: {}", self.0)
        }
    }

    impl std::error::Error for WrappedFailure {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    const MEASURED_FAILURE_TTFT: std::time::Duration = std::time::Duration::from_millis(11);

    struct MeasuredFailureProvider {
        wrapped: bool,
    }

    #[async_trait]
    impl Provider for MeasuredFailureProvider {
        fn name(&self) -> &str {
            "measured-failure"
        }

        fn default_model(&self) -> &str {
            "test-model"
        }

        async fn context_window(&self, _model: &str) -> Option<u64> {
            Some(100)
        }

        async fn stream(&self, _req: Request<'_>, _tx: &EventTx) -> Result<Response> {
            let failure = ResponseFailure::new(
                "measured-failure: response completed without usable output",
                Usage {
                    input: 393_702,
                    cache_write: 393_698,
                    output: 1,
                    ..Default::default()
                },
                Some(MEASURED_FAILURE_TTFT),
            );
            if self.wrapped {
                Err(WrappedFailure(failure).into())
            } else {
                Err(failure.into())
            }
        }
    }

    /// A tool with no required arguments, for the empty-argument path.
    struct Ping;

    impl Ping {
        fn definition(&self) -> ToolDef {
            ToolDef {
                name: "ping".into(),
                description: "ping".into(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
                asyncness: Async::Never,
                concurrency: Concurrency::Parallel,
            }
        }
    }

    #[async_trait]
    impl Tool for Ping {
        async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
            ToolOut::ok("pong")
        }
    }

    struct DenyAll;

    #[async_trait]
    impl ToolGate for DenyAll {
        async fn check(&self, _call: &ToolGateCall) -> Result<GateDecision> {
            Ok(GateDecision::Deny {
                reason: "test policy".into(),
            })
        }
    }

    /// A real 1x1 PNG: a tool's image is decoded on its way into history, and
    /// one that is not an image is not sent.
    const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    /// A tool that draws rather than describes.
    struct Draw;

    impl Draw {
        fn definition(&self) -> ToolDef {
            ToolDef {
                name: "draw".into(),
                description: "draw".into(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
                asyncness: Async::Never,
                concurrency: Concurrency::Exclusive,
            }
        }
    }

    #[async_trait]
    impl Tool for Draw {
        async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
            ToolOut::Done(
                Done::ok("clicked (1, 2)").with_images(vec![crate::item::Image {
                    media_type: "image/png".into(),
                    data: PIXEL.into(),
                }]),
            )
        }
    }

    struct VersionedTool {
        version: &'static str,
        ran: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl Tool for VersionedTool {
        async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
            self.ran.lock().unwrap().push(self.version);
            ToolOut::ok(self.version)
        }
    }

    fn versioned_def(property: &str) -> ToolDef {
        ToolDef {
            name: "versioned".into(),
            description: format!("accepts {property}"),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { (property): { "type": "boolean" } },
                "required": [property],
                "additionalProperties": false
            }),
            asyncness: Async::Never,
            concurrency: Concurrency::Parallel,
        }
    }

    /// Publishes a replacement while its first request is in flight. That is
    /// the race the catalog boundary exists to make deterministic.
    struct UpdatingProvider {
        updates: Definitions,
        replacement: Arc<dyn Tool>,
        requests: AtomicUsize,
        schemas: Mutex<Vec<serde_json::Value>>,
    }

    #[async_trait]
    impl Provider for UpdatingProvider {
        fn name(&self) -> &str {
            "updating"
        }

        fn default_model(&self) -> &str {
            "test-model"
        }

        async fn stream(&self, req: Request<'_>, _tx: &EventTx) -> Result<Response> {
            let schema = req
                .tools
                .iter()
                .find(|tool| tool.name == "versioned")
                .expect("versioned tool was not advertised")
                .parameters
                .clone();
            self.schemas.lock().unwrap().push(schema);

            let request = self.requests.fetch_add(1, Ordering::SeqCst);
            let items = if request == 0 {
                self.updates
                    .set(ToolSet::one(self.replacement.clone(), versioned_def("new")))
                    .unwrap();
                vec![call("old-call", "versioned", r#"{"old":true}"#)]
            } else {
                vec![Item::assistant("done")]
            };
            Ok(Response {
                items,
                usage: Usage::default(),
                ttft: None,
            })
        }
    }

    fn call(id: &str, name: &str, args: &str) -> Item {
        Item::ToolCall {
            id: id.into(),
            name: name.into(),
            args: args.into(),
            opaque: None,
        }
    }

    fn agent(provider: Arc<Script>) -> Agent {
        let tools = crate::mock::tools();
        let ping = Arc::new(Ping);
        tools
            .register(ping.clone(), ping.definition())
            .expect("ping name is unique");
        let draw = Arc::new(Draw);
        tools
            .register(draw.clone(), draw.definition())
            .expect("draw name is unique");
        Agent::new(
            provider,
            tools,
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        )
    }

    fn drain(mut rx: EventRx) -> Vec<Event> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    fn kinds(items: &[Item]) -> Vec<&'static str> {
        items
            .iter()
            .map(|i| match i {
                Item::Message {
                    role: Role::User, ..
                } => "user",
                Item::Message { .. } => "assistant",
                Item::Reasoning { .. } => "reasoning",
                Item::ToolCall { .. } => "call",
                Item::ToolResult { .. } => "result",
            })
            .collect()
    }

    #[derive(Default, Clone)]
    struct RecordingSession(Arc<std::sync::Mutex<Recorded>>);

    #[derive(Default, Clone)]
    struct Recorded {
        items: Vec<Item>,
        usage: Vec<Usage>,
        auxiliary: Vec<AuxiliaryCall>,
        records: Vec<SessionRecord>,
    }

    impl SessionWriter for RecordingSession {
        fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
            let mut stored = self.0.lock().unwrap();
            for record in records {
                stored.records.push(record.clone());
                match record {
                    SessionRecord::Item(item) => stored.items.push(item.clone()),
                    SessionRecord::Usage(sample) | SessionRecord::AuxiliaryUsage(sample) => {
                        stored.usage.push(sample.usage)
                    }
                    SessionRecord::Auxiliary(call) => stored.auxiliary.push(call.clone()),
                    SessionRecord::Compacted(items) => stored.items = items.clone(),
                    SessionRecord::Plugin(_)
                    | SessionRecord::Execution(_)
                    | SessionRecord::Durable(_) => {}
                }
            }
            Ok(())
        }
        fn path(&self) -> &Path {
            Path::new("recording")
        }
        fn sync(&mut self) -> Result<()> {
            Ok(())
        }
        fn append(&mut self, item: &Item) -> Result<()> {
            self.0.lock().unwrap().items.push(item.clone());
            Ok(())
        }
        fn append_usage(&mut self, usage: &Usage) -> Result<()> {
            self.0.lock().unwrap().usage.push(*usage);
            Ok(())
        }
        fn append_auxiliary(&mut self, call: &AuxiliaryCall) -> Result<()> {
            self.0.lock().unwrap().auxiliary.push(call.clone());
            Ok(())
        }
        fn append_compaction(&mut self, items: &[Item]) -> Result<()> {
            self.0.lock().unwrap().items = items.to_vec();
            Ok(())
        }
    }

    #[test]
    fn owned_turn_operations_produce_send_futures() {
        fn assert_send<T: Send>(_: T) {}
        let mut a = agent(Script::new(vec![]));
        let (tx, _rx) = crate::event::channel();
        assert_send(a.run("hello", &tx));
        assert_send(a.run_pending(&tx));
        assert_send(a.compact(&tx));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_owned_agent_runs_on_tokio_with_send_but_not_sync_plugins() {
        // Cell is Send but not Sync. Requiring Sync on either plugin interface
        // would break this test at compilation, not merely change its timing.
        struct RecordCounter(std::cell::Cell<usize>);
        impl crate::plugin::SessionPlugin for RecordCounter {
            fn on_record(
                &mut self,
                _: &SessionRecord,
                _: &mut crate::plugin::SessionCx<'_>,
            ) -> Result<()> {
                self.0.set(self.0.get() + 1);
                Ok(())
            }
        }
        struct InterceptorCounter(std::cell::Cell<usize>);
        #[async_trait]
        impl ModelInterceptor for InterceptorCounter {
            async fn intercept(
                &mut self,
                call: ModelCall,
                next: &mut dyn ModelNext,
                _: &mut dyn InterceptorCx,
            ) -> Result<Response> {
                self.0.set(self.0.get() + 1);
                next.run(call).await
            }
        }
        let p = Script::new(vec![
            vec![call("one", "ping", "{}"), call("two", "ping", "{}")],
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p.clone())
            .with_plugin("local-state", |host| {
                host.on_record(|| RecordCounter(std::cell::Cell::new(0)))?;
                host.model_interceptor(InterceptorCounter(std::cell::Cell::new(0)));
                Ok(())
            })
            .unwrap();
        let (tx, _rx) = crate::event::channel();
        let a = tokio::spawn(async move {
            a.run("both", &tx).await.unwrap();
            a
        })
        .await
        .unwrap();
        assert_eq!(p.requests(), 2);
        let mut results: Vec<_> = a
            .items()
            .iter()
            .filter_map(|item| match item {
                Item::ToolResult { id, output, .. } => Some((id.as_str(), output.as_str())),
                _ => None,
            })
            .collect();
        results.sort_unstable();
        assert_eq!(results, [("one", "pong"), ("two", "pong")]);
    }

    #[tokio::test]
    async fn an_invocation_owns_its_inputs_without_borrowing_the_agent_or_catalog() {
        let mut a = agent(Script::new(vec![]));
        let catalog = a.tools.snapshot();
        let name = String::from("ping");
        let args = String::from("{}");
        let invoke = a.invoke(&catalog, &name, &args);
        let after_drop = a.invoke(&catalog, &name, &args);
        drop((catalog, name, args));
        // Exclusive access to `a` proves the futures hold no borrow of the agent.
        let owner = std::mem::replace(&mut a, agent(Script::new(vec![])));
        assert_eq!(tokio::spawn(invoke).await.unwrap().text, "pong");
        drop(owner);
        let cancelled = tokio::spawn(after_drop).await.unwrap();
        assert!(cancelled.is_error);
        assert_eq!(cancelled.text, "tool `ping` was cancelled");
    }

    #[tokio::test]
    async fn a_push_during_a_request_routes_old_then_advertises_new() {
        let tools = Registry::new();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let old: Arc<dyn Tool> = Arc::new(VersionedTool {
            version: "old",
            ran: ran.clone(),
        });
        let updates = tools
            .register_set(ToolSet::one(old, versioned_def("old")))
            .expect("initial definition is unique");
        let replacement: Arc<dyn Tool> = Arc::new(VersionedTool {
            version: "new",
            ran: ran.clone(),
        });
        let provider = Arc::new(UpdatingProvider {
            updates,
            replacement,
            requests: AtomicUsize::new(0),
            schemas: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::new(
            provider.clone(),
            tools,
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        );
        let (tx, _rx) = crate::event::channel();

        agent.run("go", &tx).await.unwrap();

        assert_eq!(*ran.lock().unwrap(), vec!["old"]);
        let schemas = provider.schemas.lock().unwrap();
        assert!(schemas[0]["properties"].get("old").is_some());
        assert!(schemas[0]["properties"].get("new").is_none());
        assert!(schemas[1]["properties"].get("old").is_none());
        assert!(schemas[1]["properties"].get("new").is_some());
    }

    /// Publishes one more tool per refresh, so each request shows which
    /// refreshes preceded it.
    struct CountingRefresher {
        definitions: Definitions,
        refreshes: AtomicUsize,
    }

    #[async_trait]
    impl crate::tool::CatalogRefresher for CountingRefresher {
        async fn refresh(&self) -> Vec<String> {
            let count = self.refreshes.fetch_add(1, Ordering::SeqCst) + 1;
            let mut set = ToolSet::new();
            for n in 1..=count {
                set.push(
                    Arc::new(Ping),
                    ToolDef {
                        name: format!("fresh{n}"),
                        ..Ping.definition()
                    },
                );
            }
            self.definitions.set(set).unwrap();
            vec![format!("refreshed {count}")]
        }
    }

    #[tokio::test]
    async fn refreshers_run_before_every_model_step() {
        let p = Script::new(vec![
            vec![call("c1", "ping", "{}")],
            vec![Item::assistant("first done")],
            vec![Item::assistant("second done")],
            vec![Item::assistant("third done")],
        ]);
        let mut a = agent(p.clone());
        let refresher = Arc::new(CountingRefresher {
            definitions: a.tools.register_set(ToolSet::new()).unwrap(),
            refreshes: AtomicUsize::new(0),
        });
        let weak: std::sync::Weak<dyn crate::tool::CatalogRefresher> =
            Arc::downgrade(&refresher) as _;
        a.tools.add_refresher("catalog", weak);
        let names = |n: usize| -> Vec<String> {
            p.tools.lock().unwrap()[n]
                .iter()
                .map(|spec| spec.name.clone())
                .filter(|name| name.starts_with("fresh"))
                .collect()
        };
        let (tx, rx) = crate::event::channel();

        a.run("first", &tx).await.unwrap();
        // The tool loop's second step refreshes too.
        assert_eq!(refresher.refreshes.load(Ordering::SeqCst), 2);
        assert_eq!(names(0), ["fresh1"], "the first request already holds it");
        assert_eq!(names(1), ["fresh1", "fresh2"]);
        let notices: Vec<_> = drain(rx)
            .into_iter()
            .filter_map(|event| match event {
                Event::Notice { source, message } => Some((source, message)),
                _ => None,
            })
            .collect();
        assert_eq!(
            notices,
            [
                ("catalog".to_string(), "refreshed 1".to_string()),
                ("catalog".to_string(), "refreshed 2".to_string())
            ]
        );

        a.run("second", &tx).await.unwrap();
        assert_eq!(refresher.refreshes.load(Ordering::SeqCst), 3);
        assert_eq!(names(2), ["fresh1", "fresh2", "fresh3"]);

        // Registration is weak: a dropped refresher is simply gone.
        drop(refresher);
        let (tx, rx) = crate::event::channel();
        a.run("third", &tx).await.unwrap();
        assert_eq!(p.requests(), 4);
        assert_eq!(names(3), ["fresh1", "fresh2", "fresh3"]);
        assert!(
            !drain(rx)
                .iter()
                .any(|event| matches!(event, Event::Notice { .. }))
        );
    }

    #[tokio::test]
    async fn denied_tool_call_never_runs_and_becomes_model_visible_data() {
        let p = Script::new(vec![
            vec![call("c1", "ping", "{}")],
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p.clone())
            .with_plugin("deny", |host| {
                host.tool_gate(DenyAll);
                Ok(())
            })
            .unwrap();
        let (tx, _rx) = crate::event::channel();

        a.run("run ping", &tx).await.unwrap();

        let Item::ToolResult {
            output,
            is_error,
            synthetic,
            ..
        } = &a.items()[2]
        else {
            panic!("expected tool result")
        };
        assert!(*is_error);
        assert!(output.contains("tool call blocked: test policy"));
        assert_eq!(*synthetic, Some(crate::item::Synthetic::NeverRan));
        assert_eq!(kinds(&p.request(1)), vec!["user", "call", "result"]);
    }

    #[tokio::test]
    async fn context_files_reach_the_wire_and_remain_visible_to_frontends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AGENTS.md");
        std::fs::write(&path, "project rule").unwrap();
        let context = crate::context::ContextFiles::load_from(None, [dir.path()]).unwrap();
        let p = Script::new(vec![vec![Item::assistant("done")]]);
        let mut a = agent(p.clone())
            .with_system("base prompt")
            .with_context_files(&context);
        let (tx, _rx) = crate::event::channel();

        a.run("hello", &tx).await.unwrap();

        assert_eq!(a.context_files(), std::slice::from_ref(&path));
        assert_eq!(
            p.system(0),
            format!(
                "base prompt\n\n{}\n\nSession scratchpad unavailable. No usable local scratch path or BRUH_SCRATCH is provided.\n\n## Instructions from `{}`\n\nproject rule",
                working_directory_line(&std::env::temp_dir()),
                path.display()
            )
        );
    }

    #[tokio::test]
    async fn usage_records_carry_the_measured_request_timing() {
        let mut a = agent(Script::new(vec![vec![Item::assistant("done")]]));
        let (tx, mut rx) = crate::event::channel();

        a.run("hello", &tx).await.unwrap();

        let measured = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|event| match event {
                Event::Usage { elapsed, ttft, .. } => Some((elapsed, ttft)),
                _ => None,
            })
            .expect("a usage event");
        let journaled: Vec<_> = a
            .records()
            .iter()
            .filter_map(|record| match record {
                SessionRecord::Usage(sample) => Some(sample.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(journaled.len(), 1);
        // The journal keeps what frontends were told, beside the counts, to the
        // millisecond it stores.
        let ms = |d: std::time::Duration| d.as_millis();
        assert_eq!(journaled[0].elapsed.map(ms), Some(ms(measured.0)));
        assert_eq!(journaled[0].ttft.map(ms), measured.1.map(ms));
    }

    /// Reports the directory it was run in.
    struct Where;

    #[async_trait]
    impl Tool for Where {
        async fn run(&self, _args: serde_json::Value, ctx: &ToolCtx) -> ToolOut {
            ToolOut::ok(ctx.cwd.display().to_string())
        }
    }

    fn located(p: Arc<Script>, cwd: &Path) -> Agent {
        let tools = crate::mock::tools();
        let def = ToolDef {
            name: "where".into(),
            description: "where".into(),
            parameters: serde_json::json!({ "type": "object", "properties": {} }),
            asyncness: Async::Never,
            concurrency: Concurrency::Parallel,
        };
        tools.register(Arc::new(Where), def).unwrap();
        Agent::new(p, tools, ToolCtx { cwd: cwd.into() })
            .with_system("base prompt")
            .with_context_discovery(None)
            .unwrap()
    }

    fn finished(events: Vec<Event>) -> Vec<Result<ActionOutcome, String>> {
        events
            .into_iter()
            .filter_map(|event| match event {
                Event::ActionFinished { result, .. } => Some(result),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn changing_directory_moves_tools_the_prompt_and_context_files() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(project.join("AGENTS.md"), "project rule").unwrap();
        let p = Script::new(vec![
            vec![call("c", "where", "{}")],
            vec![Item::assistant("done")],
        ]);
        let mut a = located(p.clone(), root.path());
        assert!(a.context_files().is_empty());
        let inbox = a.inbox();
        inbox.push_action(Action::ChangeDirectory("project/./sub/..".into()));
        inbox.push_user("where are you");
        let (tx, rx) = crate::event::channel();

        assert!(a.run_pending(&tx).await.unwrap());

        let outcomes = finished(drain(rx));
        let Ok(ActionOutcome::Directory(moved)) = &outcomes[0] else {
            panic!("{outcomes:?}");
        };
        assert_eq!(moved.cwd, project);
        assert_eq!(moved.previous, root.path());
        assert_eq!(moved.context_files, [project.join("AGENTS.md")]);
        assert_eq!(a.cwd(), project);
        let Item::ToolResult { output, .. } = &p.request(1)[2] else {
            panic!("{:?}", p.request(1));
        };
        assert_eq!(output.as_str(), project.display().to_string());
        let system = p.system(0);
        assert!(
            system.starts_with(&format!(
                "base prompt\n\nWorking directory: {}.",
                project.display()
            )),
            "{system}"
        );
        assert!(system.ends_with("project rule"), "{system}");
    }

    #[tokio::test]
    async fn a_move_that_cannot_happen_changes_nothing() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), "").unwrap();
        let p = Script::new(Vec::new());
        let mut a = located(p, root.path());
        let before = a.system.clone();
        let inbox = a.inbox();
        inbox.push_action(Action::ChangeDirectory("missing".into()));
        inbox.push_action(Action::ChangeDirectory("file".into()));
        let (tx, rx) = crate::event::channel();

        a.run_pending(&tx).await.unwrap();

        let outcomes = finished(drain(rx));
        assert_eq!(outcomes.len(), 2);
        assert!(
            outcomes[0]
                .as_ref()
                .unwrap_err()
                .ends_with("missing: no such directory")
        );
        assert!(
            outcomes[1]
                .as_ref()
                .unwrap_err()
                .contains("not a directory")
        );
        assert_eq!(a.cwd(), root.path());
        assert_eq!(a.system, before);
    }

    #[test]
    fn directories_resolve_against_the_current_one_and_dotdot_by_name() {
        let at = |cwd: &str, path: &str| resolve_directory(Path::new(cwd), Path::new(path));
        assert_eq!(at("/a/b", "c"), Path::new("/a/b/c"));
        assert_eq!(at("/a/b", ".."), Path::new("/a"));
        assert_eq!(at("/a/b", "./c/../d"), Path::new("/a/b/d"));
        assert_eq!(at("/a/b", "/x/y"), Path::new("/x/y"));
        assert_eq!(at("/", ".."), Path::new("/"));
    }

    struct StartupProvider {
        script: Arc<Script>,
        lookups: std::sync::atomic::AtomicUsize,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
        delayed: bool,
    }

    #[async_trait]
    impl Provider for StartupProvider {
        fn name(&self) -> &str {
            "startup"
        }
        fn default_model(&self) -> &str {
            "test-model"
        }
        async fn effort_options(&self, _: &str) -> EffortOptions {
            self.lookups
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.started.notify_one();
            if self.delayed {
                self.release.notified().await;
            }
            EffortOptions {
                levels: vec!["high".into()],
                default: Some("high".into()),
            }
        }
        async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
            self.script.stream(req, tx).await
        }
    }

    fn startup_agent(delayed: bool) -> (Agent, Arc<StartupProvider>) {
        let provider = Arc::new(StartupProvider {
            script: Script::new(vec![vec![Item::assistant("done")]]),
            lookups: Default::default(),
            started: Default::default(),
            release: Default::default(),
            delayed,
        });
        let agent = Agent::new(
            provider.clone(),
            crate::mock::tools(),
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        );
        (agent, provider)
    }

    #[tokio::test]
    async fn startup_effort_is_local_until_input_and_lookup_is_cancellable() {
        let (mut a, provider) = startup_agent(true);
        a.set_startup_effort("high".into(), true).unwrap();
        assert_eq!(
            a.inbox().snapshot().settings.unwrap().effort.as_deref(),
            Some("high")
        );
        let (tx, _rx) = crate::event::channel();
        assert!(!a.run_pending(&tx).await.unwrap());
        assert_eq!(
            provider.lookups.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        let mut run = Box::pin(a.run("hello", &tx));
        tokio::select! {
            result = &mut run => panic!("lookup was not held: {result:?}"),
            _ = provider.started.notified() => {},
        }
        assert_eq!(provider.script.requests(), 0);
        drop(run);
        assert!(a.startup_effort.is_some());
        provider.release.notify_one();
        assert!(a.run_pending(&tx).await.unwrap());
        assert_eq!(
            provider.lookups.load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        assert_eq!(
            provider.script.efforts.lock().unwrap()[0].as_deref(),
            Some("high")
        );
        assert!(a.startup_effort.is_none());
    }

    #[tokio::test]
    async fn invalid_explicit_startup_effort_fails_before_request() {
        let (mut a, provider) = startup_agent(false);
        a.set_startup_effort("invalid".into(), true).unwrap();
        let (tx, rx) = crate::event::channel();
        let error = a.run("hello", &tx).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "effort `invalid` is not available for test-model (have: high)"
        );
        assert_eq!(provider.script.requests(), 0);
        assert_eq!(a.effort(), Some("invalid"));
        assert!(
            !drain(rx)
                .iter()
                .any(|event| matches!(event, Event::SettingsChanged(_))
                    || matches!(event, Event::Notice { source, .. } if source == "startup"))
        );
    }

    #[tokio::test]
    async fn invalid_saved_startup_effort_warns_without_persisting_fallback() {
        let (mut a, provider) = startup_agent(false);
        a.set_startup_effort("invalid".into(), false).unwrap();
        let (tx, rx) = crate::event::channel();
        a.run("hello", &tx).await.unwrap();
        assert_eq!(a.effort(), None);
        assert_eq!(a.inbox().snapshot().settings.unwrap().effort, None);
        assert_eq!(provider.script.efforts.lock().unwrap()[0], None);
        let events = drain(rx);
        assert!(events.iter().any(|event| matches!(event, Event::Notice { source, message } if source == "startup" && message == "warning: saved effort `invalid` is not available for test-model (have: high); using the model default")));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::SettingsChanged(_)))
        );
    }

    /// A provider whose catalog load was refused, counting every catalog read.
    struct RefusedCatalog {
        script: Arc<Script>,
        reads: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl Provider for RefusedCatalog {
        fn name(&self) -> &str {
            "refused"
        }
        fn default_model(&self) -> &str {
            "test-model"
        }
        async fn models(&self) -> Vec<String> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Vec::new()
        }
        async fn effort_options(&self, _: &str) -> EffortOptions {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            EffortOptions::default()
        }
        fn catalog_error(&self) -> Option<String> {
            Some("refused: model catalog returned 401 Unauthorized: token revoked".into())
        }
        async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
            self.script.stream(req, tx).await
        }
    }

    fn refused_agent() -> (Agent, Arc<RefusedCatalog>) {
        let provider = Arc::new(RefusedCatalog {
            script: Script::new(vec![vec![Item::assistant("done")]]),
            reads: Default::default(),
        });
        let agent = Agent::new(
            provider.clone(),
            crate::mock::tools(),
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        );
        (agent, provider)
    }

    #[tokio::test]
    async fn an_unavailable_catalog_is_reported_as_such_not_as_a_missing_effort() {
        let (mut a, provider) = refused_agent();
        a.set_startup_effort("max".into(), true).unwrap();
        let (tx, _rx) = crate::event::channel();
        let error = a.run("hello", &tx).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "cannot check effort `max` for test-model: the refused/default model catalog is \
             unavailable: refused: model catalog returned 401 Unauthorized: token revoked"
        );
        assert_eq!(provider.script.requests(), 0);

        let (mut a, provider) = refused_agent();
        a.set_startup_effort("max".into(), false).unwrap();
        let (tx, rx) = crate::event::channel();
        a.run("hello", &tx).await.unwrap();
        assert_eq!(a.effort(), None);
        assert_eq!(provider.script.requests(), 1);
        assert!(drain(rx).iter().any(|event| matches!(event, Event::Notice { source, message } if source == "startup" && message == "warning: cannot check saved effort `max` for test-model: the refused/default model catalog is unavailable: refused: model catalog returned 401 Unauthorized: token revoked; using the model default")));
    }

    #[tokio::test]
    async fn a_startup_that_selected_nothing_reads_no_catalog() {
        let (mut a, provider) = refused_agent();
        let (tx, _rx) = crate::event::channel();
        a.run("hello", &tx).await.unwrap();
        assert_eq!(provider.script.requests(), 1);
        assert_eq!(provider.reads.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn intentional_settings_and_resume_discard_pending_startup_effort() {
        for change in 0..4 {
            let (mut a, provider) = startup_agent(false);
            a.set_startup_effort("invalid".into(), true).unwrap();
            match change {
                0 => a.set_effort(Some("high".into())).unwrap(),
                1 => a.switch_model("next-model").unwrap(),
                2 => a.switch_provider(provider.clone()).unwrap(),
                _ => {
                    a.resume(Vec::new()).unwrap();
                }
            }
            assert!(a.startup_effort.is_none());
            let (tx, _rx) = crate::event::channel();
            a.run("hello", &tx).await.unwrap();
            assert_eq!(
                provider.lookups.load(std::sync::atomic::Ordering::SeqCst),
                0
            );
            assert_eq!(provider.script.requests(), 1);
        }
    }

    struct ControlledProvider {
        script: Arc<Script>,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[async_trait]
    impl Provider for ControlledProvider {
        fn name(&self) -> &str {
            "controlled"
        }
        fn default_model(&self) -> &str {
            "test-model"
        }
        async fn models(&self) -> Vec<String> {
            vec!["test-model".into(), "next-model".into()]
        }
        async fn effort_options(&self, _: &str) -> EffortOptions {
            EffortOptions {
                levels: vec!["low".into(), "medium".into(), "high".into()],
                default: Some("low".into()),
            }
        }
        async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
            if self.script.requests() == 0 {
                self.started.notify_one();
                self.release.notified().await;
            }
            self.script.stream(req, tx).await
        }
    }

    #[tokio::test]
    async fn queued_actions_are_fifo_barriers_without_changing_the_tool_loop() {
        let script = Script::new(vec![
            vec![call("sleep", "sleep", r#"{"ms":20}"#)],
            vec![Item::assistant("first finished")],
            vec![Item::assistant("second finished")],
        ]);
        let provider = Arc::new(ControlledProvider {
            script: script.clone(),
            started: Default::default(),
            release: Default::default(),
        });
        let mut a = Agent::new(
            provider.clone(),
            crate::mock::tools(),
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        );
        let inbox = a.inbox();
        let (tx, mut rx) = crate::event::channel();
        let mut run = Box::pin(a.run("first", &tx));
        tokio::select! {
            result = &mut run => panic!("request was not held: {result:?}"),
            _ = provider.started.notified() => {},
        }
        inbox.push_user("before setting");
        let set = inbox.push_action(Action::Effort(Some("high".into())));
        inbox.push_action(Action::CycleEffort);
        inbox.push_action(Action::CycleEffort);
        inbox.push_user("after setting");
        assert_eq!(inbox.snapshot().settings.unwrap().effort, None);
        provider.release.notify_one();
        // Also submit a command while the returned tool is actually running.
        loop {
            tokio::select! {
                result = &mut run => panic!("tool was not observed: {result:?}"),
                event = rx.recv() => if matches!(event, Some(Event::ToolStart { .. })) { break },
            }
        }
        let inspect = inbox.push_action(Action::Effort(None));
        run.await.unwrap();
        assert_eq!(script.requests(), 3, "commands started extra main requests");
        assert_eq!(
            *script.efforts.lock().unwrap(),
            [None, None, Some("medium".into())]
        );
        assert_eq!(
            kinds(&script.request(1)),
            ["user", "call", "result", "user"]
        );
        assert!(script.request(1).contains(&Item::user("before setting")));
        assert!(!script.request(1).contains(&Item::user("after setting")));
        assert!(script.request(2).contains(&Item::user("after setting")));
        assert!(encode(a.items()).is_unchanged());
        let snapshot = inbox.snapshot();
        assert!(snapshot.actions.is_empty());
        assert_eq!(snapshot.settings.unwrap().effort.as_deref(), Some("medium"));
        let events = drain(rx);
        let finished: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::ActionFinished { action, result, .. } => {
                    assert!(result.is_ok());
                    Some(action.id)
                }
                _ => None,
            })
            .collect();
        assert_eq!(finished, [set, set + 1, set + 2, inspect]);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::SettingsChanged(_)))
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn picker_selection_is_atomic_and_cannot_change_a_running_tool_loop() {
        let script = Script::new(vec![
            vec![call("sleep", "sleep", r#"{"ms":10}"#)],
            vec![Item::assistant("finished old loop")],
            vec![Item::assistant("new selection")],
        ]);
        let provider = Arc::new(ControlledProvider {
            script: script.clone(),
            started: Default::default(),
            release: Default::default(),
        });
        let mut a = Agent::new(
            provider.clone(),
            crate::mock::tools(),
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        );
        let inbox = a.inbox();
        let (tx, rx) = crate::event::channel();
        let mut run = Box::pin(a.run("first", &tx));
        tokio::select! {
            result = &mut run => panic!("request was not held: {result:?}"),
            _ = provider.started.notified() => {},
        }
        inbox.push_action(Action::Select {
            provider: ProviderId::default_instance("controlled"),
            model: "next-model".into(),
            effort: Some("high".into()),
        });
        inbox.push_user("after selection");
        assert_eq!(inbox.snapshot().settings.unwrap().model, "test-model");
        provider.release.notify_one();
        run.await.unwrap();
        assert_eq!(
            *script.models.lock().unwrap(),
            ["test-model", "test-model", "next-model"]
        );
        assert_eq!(
            *script.efforts.lock().unwrap(),
            [None, None, Some("high".into())]
        );
        assert_eq!(script.requests(), 3);
        assert!(!script.request(1).contains(&Item::user("after selection")));
        assert!(script.request(2).contains(&Item::user("after selection")));
        assert!(drain(rx).iter().any(|event| matches!(
            event,
            Event::ActionFinished {
                result: Ok(ActionOutcome::Selection(_)),
                ..
            }
        )));
        let settings = inbox.snapshot().settings;
        let (tx, rx) = crate::event::channel();
        for (provider, model, effort) in [
            ("missing", "test-model", "low"),
            ("controlled", "missing-model", "low"),
            ("controlled", "test-model", "invalid"),
        ] {
            inbox.push_action(Action::Select {
                provider: ProviderId::default_instance(provider),
                model: model.into(),
                effort: Some(effort.into()),
            });
        }
        assert!(!a.run_pending(&tx).await.unwrap());
        assert_eq!(
            inbox.snapshot().settings,
            settings,
            "invalid selection partly applied"
        );
        assert_eq!(script.requests(), 3);
        assert_eq!(
            drain(rx)
                .iter()
                .filter(|event| matches!(event, Event::ActionFinished { result: Err(_), .. }))
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn failed_session_install_keeps_the_old_provider_history_and_writer() {
        struct RefusingWriter;
        impl SessionWriter for RefusingWriter {
            fn path(&self) -> &Path {
                Path::new("destination")
            }
            fn append_records(&mut self, _: &[SessionRecord]) -> Result<()> {
                anyhow::bail!("destination refused repairs")
            }
            fn sync(&mut self) -> Result<()> {
                Ok(())
            }
        }
        let journal = RecordingSession::default();
        let mut a = agent(Script::new(vec![vec![Item::assistant("still works")]]))
            .with_session(Box::new(journal.clone()));
        a.resume(vec![SessionRecord::Item(Item::user("original history"))])
            .unwrap();
        let before = a.inbox().snapshot();
        let provider = Arc::new(ControlledProvider {
            script: Script::new(vec![]),
            started: Default::default(),
            release: Default::default(),
        });
        let error = a
            .install_session(
                vec![SessionRecord::Item(call("missing", "ping", "{}"))],
                Some(Box::new(RefusingWriter)),
                provider,
                "next-model".into(),
                None,
                0,
            )
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("destination refused repairs"),
            "{error:#}"
        );
        assert_eq!(a.items(), [Item::user("original history")]);
        assert_eq!(a.inbox().snapshot().settings, before.settings);
        assert_eq!(a.inbox().snapshot().generation, before.generation);
        assert_eq!(a.inbox().snapshot().session_path, before.session_path);
        let (tx, _rx) = crate::event::channel();
        a.run("continue", &tx).await.unwrap();
        assert!(
            journal
                .0
                .lock()
                .unwrap()
                .items
                .contains(&Item::assistant("still works"))
        );
    }

    struct ControlledCompactor(Arc<tokio::sync::Notify>);

    #[async_trait]
    impl Compactor for ControlledCompactor {
        async fn compact(
            &mut self,
            history: &[Item],
            _: &mut dyn InterceptorCx,
        ) -> Result<Option<Vec<Item>>> {
            self.0.notified().await;
            let tail = history
                .iter()
                .rposition(|item| {
                    matches!(
                        item,
                        Item::Message {
                            role: Role::User,
                            ..
                        }
                    )
                })
                .unwrap_or(history.len());
            let mut compacted = vec![Item::user("checkpoint")];
            compacted.extend_from_slice(&history[tail..]);
            Ok(Some(compacted))
        }
    }

    #[tokio::test]
    async fn compaction_is_observable_while_suspended_and_later_actions_survive_errors() {
        let release = Arc::new(tokio::sync::Notify::new());
        let script = Script::new(vec![vec![Item::assistant("done")]]);
        let mut a = agent(script.clone())
            .with_plugin("compaction", |host| {
                host.compactor_at_percent(ControlledCompactor(release.clone()), 100)
            })
            .unwrap();
        a.seed_history(vec![
            Item::user("old"),
            Item::assistant("answer"),
            Item::user("latest"),
            Item::assistant("latest answer"),
        ]);
        let inbox = a.inbox();
        let id = inbox.push_action(Action::Compact);
        let (tx, rx) = crate::event::channel();
        let mut run = Box::pin(a.run_pending(&tx));
        assert!(futures_util::FutureExt::now_or_never(run.as_mut()).is_none());
        assert_eq!(inbox.snapshot().actions.len(), 1);
        assert!(inbox.snapshot().actions[0].running);
        assert_eq!(
            inbox.push_action(Action::Compact),
            id,
            "duplicate compaction was queued"
        );
        inbox.push_action(Action::Effort(Some("invalid".into())));
        inbox.push_action(Action::Name(Some("no session".into())));
        inbox.push_user("after compaction");
        release.notify_one();
        assert!(run.await.unwrap());
        assert!(inbox.snapshot().actions.is_empty());
        assert_eq!(script.requests(), 1);
        assert_eq!(
            script.request(0),
            [
                Item::user("checkpoint"),
                Item::user("latest"),
                Item::assistant("latest answer"),
                Item::user("after compaction")
            ]
        );
        assert_eq!(a.effort(), None);
        let finished: Vec<_> = drain(rx)
            .into_iter()
            .filter_map(|event| match event {
                Event::ActionFinished { result, .. } => Some(result),
                _ => None,
            })
            .collect();
        assert_eq!(finished.len(), 3);
        assert!(matches!(&finished[0], Ok(ActionOutcome::Compact(_))));
        assert!(finished[1].is_err());
        assert_eq!(finished[2].as_ref().unwrap_err(), "no session to name");
    }

    #[tokio::test]
    async fn cancelling_a_queued_compaction_clears_running_but_preserves_unstarted_input() {
        let release = Arc::new(tokio::sync::Notify::new());
        let mut a = agent(Script::new(vec![]))
            .with_plugin("compaction", |host| {
                host.compactor(ControlledCompactor(release))
            })
            .unwrap();
        let history = vec![Item::user("old"), Item::assistant("answer")];
        a.seed_history(history.clone());
        let inbox = a.inbox();
        let id = inbox.push_action(Action::Compact);
        let (tx, rx) = crate::event::channel();
        let mut run = Box::pin(a.run_pending(&tx));
        assert!(futures_util::FutureExt::now_or_never(run.as_mut()).is_none());
        inbox.push_user("kept");
        let later = inbox.push_action(Action::Effort(None));
        drop(run);
        assert_eq!(a.items(), history);
        assert_eq!(a.phase(), Phase::Idle);
        assert_eq!(inbox.pending_users(), ["kept"]);
        assert_eq!(inbox.snapshot().actions[0].id, later);
        assert!(!inbox.snapshot().actions[0].running);
        assert!(drain(rx).iter().any(|event| matches!(event,
            Event::ActionFinished { action, result: Err(error), .. }
                if action.id == id && error == "action cancelled"
        )));
    }

    #[tokio::test]
    async fn command_only_wakes_do_not_generate_and_session_changes_discard_actions() {
        let script = Script::new(vec![]);
        let mut a = agent(script.clone());
        let inbox = a.inbox();
        let (tx, rx) = crate::event::channel();
        inbox.push_action(Action::Effort(None));
        inbox.push_action(Action::Compact);
        assert!(!a.run_pending(&tx).await.unwrap());
        assert_eq!(script.requests(), 0);
        assert!(a.items().is_empty());
        assert!(
            !drain(rx)
                .iter()
                .any(|event| matches!(event, Event::TurnEnd | Event::Item(_)))
        );
        let old = inbox.push_action(Action::Effort(Some("old".into())));
        a.resume(vec![]).unwrap();
        assert!(inbox.snapshot().actions.is_empty());
        assert!(inbox.push_action(Action::Effort(None)) > old);
    }

    #[tokio::test]
    async fn selected_effort_reaches_every_request_in_the_turn() {
        let p = Script::new(vec![vec![Item::assistant("done")]]);
        let mut a = agent(p.clone());
        a.set_effort(Some("high".into())).unwrap();
        let (tx, _rx) = crate::event::channel();

        a.run("hello", &tx).await.unwrap();

        assert_eq!(*p.efforts.lock().unwrap(), [Some("high".into())]);
    }

    #[tokio::test]
    async fn a_turn_with_no_tool_calls_ends_after_one_request() {
        let p = Script::new(vec![vec![Item::assistant("done")]]);
        let mut a = agent(p.clone());
        let (tx, rx) = crate::event::channel();

        a.run("hello", &tx).await.unwrap();

        assert_eq!(p.requests(), 1);
        assert_eq!(kinds(a.items()), ["user", "assistant"]);
        assert!(drain(rx).iter().any(|e| matches!(e, Event::TurnEnd)));
    }

    #[tokio::test]
    async fn a_native_interceptor_can_compact_durable_history() {
        let recorded = RecordingSession::default();
        let p = Script::new(vec![
            vec![Item::assistant("old summary")],
            vec![Item::assistant("final answer")],
        ]);
        let mut a = agent(p.clone())
            .with_session(Box::new(recorded.clone()))
            .with_plugin("compaction", crate::compaction::install)
            .unwrap()
            .seed_usage([Usage {
                input: 80,
                ..Default::default()
            }]);
        a.seed_history(vec![
            Item::user("old question"),
            Item::assistant("old answer"),
        ]);
        let (tx, _rx) = crate::event::channel();

        a.run("new question", &tx).await.unwrap();

        assert_eq!(p.requests(), 2, "summary and guarded model call");
        assert_eq!(kinds(&p.request(0)), ["user", "assistant", "user", "user"]);
        assert_eq!(kinds(&p.request(1)), ["user", "user"]);
        assert_eq!(
            a.items(),
            [
                Item::user_from(
                    "Conversation checkpoint (earlier work, including completed steps of the current turn):\n\nold summary",
                    Some(crate::item::MessageOrigin::Compaction),
                ),
                Item::user("new question"),
                Item::assistant("final answer"),
            ]
        );
        assert_eq!(a.cost().steps, 3, "auxiliary usage was not accounted");
        assert_eq!(
            a.human_turns(),
            2,
            "compaction preserves the original human turns"
        );
        let mut resumed = agent(Script::new(Vec::new()));
        resumed.resume(a.records().to_vec()).unwrap();
        assert_eq!(resumed.human_turns(), 2);
        assert_eq!(resumed.items(), a.items());

        let loaded = recorded.0.lock().unwrap().clone();
        assert_eq!(loaded.items, a.items(), "compaction did not survive resume");
        assert_eq!(loaded.usage.len(), 2);
        assert_eq!(loaded.auxiliary.len(), 1);
        let auxiliary = &loaded.auxiliary[0];
        assert_eq!(auxiliary.purpose, "compaction");
        assert_eq!(auxiliary.model, "test-model");
        assert_eq!(auxiliary.request.items, 4);
        assert!(matches!(
            &auxiliary.outcome,
            AuxiliaryOutcome::Completed { response, .. } if response.messages == 1
        ));
    }

    struct StalledAuxiliaryProvider;

    #[async_trait]
    impl Provider for StalledAuxiliaryProvider {
        fn name(&self) -> &str {
            "stalled"
        }
        fn default_model(&self) -> &str {
            "stalled"
        }
        async fn stream(&self, _: Request<'_>, _: &EventTx) -> Result<Response> {
            std::future::pending().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_auxiliary_attempt_retains_diagnostics_without_inventing_usage() {
        let records = Arc::new(Mutex::new(Vec::new()));
        let mut cx = NativeInterceptorCx {
            grounding: None,
            conversation_id: "test-conversation".into(),
            provider: Arc::new(StalledAuxiliaryProvider),
            default_model: "stalled".into(),
            conversation: None,
            retry: crate::retry::RetryPolicy::default(),
            records: records.clone(),
            turn: None,
            tx: crate::event::channel().0,
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            cx.complete(AuxiliaryRequest {
                effort: None,
                tools: vec![],
                output: Default::default(),
                purpose: "compaction".into(),
                model: None,
                system: "summarize".into(),
                items: vec![Item::user("old")],
            }),
        )
        .await;
        assert!(result.is_err());
        let records = records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert!(records[0].usage.is_none());
        assert!(
            matches!(&records[0].call.outcome, AuxiliaryOutcome::Failed { error } if error.contains("cancelled before completion"))
        );
    }

    struct PendingAfterMain {
        ready: Arc<tokio::sync::Notify>,
        auxiliary: bool,
    }

    #[async_trait]
    impl ModelInterceptor for PendingAfterMain {
        async fn intercept(
            &mut self,
            call: ModelCall,
            next: &mut dyn ModelNext,
            cx: &mut dyn InterceptorCx,
        ) -> Result<Response> {
            let _ = next.run(call).await;
            if self.auxiliary {
                cx.complete(AuxiliaryRequest {
                    effort: None,
                    tools: vec![],
                    output: Default::default(),
                    purpose: "checking".into(),
                    model: None,
                    system: String::new(),
                    items: vec![Item::user("check the answer")],
                })
                .await?;
            }
            self.ready.notify_one();
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn cancellation_after_a_measured_main_attempt_keeps_its_usage() {
        for (failed, auxiliary) in [(false, false), (true, false), (false, true)] {
            let p: Arc<dyn Provider> = if failed {
                Arc::new(MeasuredFailureProvider { wrapped: false })
            } else {
                Script::new(vec![
                    vec![Item::assistant("main")],
                    vec![Item::assistant("check")],
                ])
            };
            let recorded = RecordingSession::default();
            let ready = Arc::new(tokio::sync::Notify::new());
            let mut a = Agent::new(
                p,
                Registry::new(),
                ToolCtx {
                    cwd: std::env::temp_dir(),
                },
            )
            .with_session(Box::new(recorded.clone()))
            .with_plugin("hold", |host| {
                host.model_interceptor(PendingAfterMain {
                    ready: ready.clone(),
                    auxiliary,
                });
                Ok(())
            })
            .unwrap();
            let (tx, _rx) = crate::event::channel();
            {
                let run = a.run("question", &tx);
                tokio::pin!(run);
                tokio::select! {
                    result = &mut run => panic!("unexpected completion: {result:?}"),
                    _ = ready.notified() => {}
                }
            }
            a.interrupt("cancelled").unwrap();
            a.interrupt("cancelled again").unwrap();
            assert_eq!(a.items(), [Item::user("question")]);
            assert_eq!(a.cost().steps, 1 + u32::from(auxiliary));
            let input = if failed { 393_702 } else { 10 };
            assert_eq!(a.cost().context, input);
            assert_eq!(a.state.last_input_tokens(), Some(input));
            assert_eq!(
                recorded.0.lock().unwrap().usage.len(),
                1 + usize::from(auxiliary)
            );
            let cost = a.cost();
            a.resume(a.records().to_vec()).unwrap();
            assert_eq!(
                serde_json::to_value(a.cost()).unwrap(),
                serde_json::to_value(cost).unwrap()
            );
        }
    }

    struct PendingAfterSummary;

    #[async_trait]
    impl crate::compaction::Compactor for PendingAfterSummary {
        async fn compact(
            &mut self,
            _: &[Item],
            cx: &mut dyn InterceptorCx,
        ) -> Result<Option<Vec<Item>>> {
            cx.progress("compaction", 0, 100);
            cx.complete(AuxiliaryRequest {
                effort: None,
                tools: vec![],
                output: Default::default(),
                purpose: "compaction".into(),
                model: None,
                system: "summarize".into(),
                items: vec![Item::user("old transcript")],
            })
            .await?;
            cx.progress("compaction", 50, 100);
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn cancelling_compaction_accounts_completed_auxiliary_work_once_and_preserves_history() {
        for automatic in [false, true] {
            let recorded = RecordingSession::default();
            let p = Script::new(vec![vec![Item::assistant("first fragment")]]);
            let mut a = agent(p)
                .with_session(Box::new(recorded.clone()))
                .with_plugin("compaction", |host| host.compactor(PendingAfterSummary))
                .unwrap()
                .seed_usage([Usage {
                    input: 80,
                    ..Default::default()
                }]);
            a.seed_history(vec![Item::user("old"), Item::assistant("answer")]);
            let (tx, mut rx) = crate::event::channel();
            {
                let future = async {
                    if automatic {
                        a.run("new", &tx).await
                    } else {
                        a.compact(&tx).await.map(|_| ())
                    }
                };
                tokio::pin!(future);
                loop {
                    tokio::select! {
                        result = &mut future => panic!("compaction completed: {result:?}"),
                        event = rx.recv() => {
                            if matches!(event, Some(Event::Progress { completed: 50, total: 100, .. })) {
                                break;
                            }
                        }
                    }
                }
            }
            let history = a.items().to_vec();
            if !automatic {
                let error = a.resume(a.records().to_vec()).unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("interrupt cancelled auxiliary work")
                );
            }
            a.interrupt("cancelled").unwrap();
            a.interrupt("cancelled again").unwrap();
            assert_eq!(a.items(), history);
            assert_eq!(
                a.cost().steps,
                2,
                "one seeded main sample and one auxiliary sample"
            );
            assert_eq!(
                a.cost().context,
                80,
                "auxiliary usage must not reset main context"
            );
            let stored = recorded.0.lock().unwrap().clone();
            assert_eq!(stored.auxiliary.len(), 1);
            assert_eq!(stored.usage.len(), 1);
            assert!(
                !a.records()
                    .iter()
                    .any(|r| matches!(r, SessionRecord::Compacted(_)))
            );
            let records = a.records().to_vec();
            let cost = a.cost();
            a.resume(records).unwrap();
            assert_eq!(
                serde_json::to_value(a.cost()).unwrap(),
                serde_json::to_value(cost).unwrap()
            );
        }
    }

    fn long_tool_turn() -> Vec<Item> {
        let mut items = vec![Item::user("keep working until done")];
        for step in 0..60 {
            items.push(Item::ToolCall {
                id: step.to_string(),
                name: "read".into(),
                args: "{}".into(),
                opaque: None,
            });
            items.push(Item::ToolResult {
                id: step.to_string(),
                output: "contents".into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                elapsed: None,
                is_error: false,
                presentation: None,
                synthetic: None,
                images: Vec::new(),
            });
        }
        items
    }

    #[tokio::test]
    async fn mid_turn_checkpoint_is_durable_and_resume_does_not_reuse_superseded_usage() {
        let recorded = RecordingSession::default();
        let p = Script::new(vec![
            vec![Item::assistant("checkpoint")],
            vec![Item::assistant("resumed")],
        ]);
        let mut a = agent(p.clone())
            .with_session(Box::new(recorded))
            .with_plugin("compaction", crate::compaction::install)
            .unwrap();
        a.seed_history(long_tool_turn());
        a = a.seed_usage([Usage {
            input: 921_311,
            cached_input: 919_936,
            ..Default::default()
        }]);
        let (tx, _rx) = crate::event::channel();
        let outcome = a.compact(&tx).await.unwrap();
        assert!(
            matches!(outcome, CompactionOutcome::Compacted { before: 121, after, .. } if after < 40)
        );
        assert_eq!(a.cost().context, 921_311, "do not invent a new measurement");
        assert_eq!(a.state.last_input_tokens(), None);
        let items = a.items().to_vec();
        let cost = a.cost();
        let records = a.records().to_vec();
        a.resume(records.clone()).unwrap();
        assert_eq!(a.items(), items);
        assert_eq!(
            serde_json::to_value(a.cost()).unwrap(),
            serde_json::to_value(cost).unwrap()
        );
        assert_eq!(a.state.last_input_tokens(), None);
        a.switch_session(records, Box::new(RecordingSession::default()))
            .unwrap();
        assert_eq!(a.items(), items);
        assert_eq!(
            serde_json::to_value(a.cost()).unwrap(),
            serde_json::to_value(cost).unwrap()
        );
        assert_eq!(a.state.last_input_tokens(), None);
        // No redundant checkpoint from the 921k measurement. Exactly one main
        // request follows, with all retained pairs intact.
        a.run("continue", &tx).await.unwrap();
        assert_eq!(p.requests(), 2);
        assert!(crate::encode::is_sendable(&p.request(1)));
        assert_eq!(a.state.last_input_tokens(), Some(20));
    }

    #[tokio::test]
    async fn automatic_checkpoint_can_cut_an_active_tool_loop_at_the_provider_boundary() {
        let p = Script::new(vec![
            vec![Item::assistant("checkpoint")],
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p.clone())
            .with_plugin("compaction", crate::compaction::install)
            .unwrap();
        a.seed_history(long_tool_turn());
        a = a.seed_usage([Usage {
            input: 921_311,
            ..Default::default()
        }]);
        let (tx, _rx) = crate::event::channel();
        // Exercise the interceptor's normal provider leaf without inserting a
        // new user message (the old bug only compacted when one arrived).
        a.state.begin_turn("temporary").unwrap();
        let mut history = a.items().to_vec();
        history.pop();
        a.state.replace_history(history).unwrap();
        a.state.record_usage(Usage {
            input: 921_311,
            ..Default::default()
        });
        a.drive(&tx).await.unwrap();
        assert_eq!(p.requests(), 2);
        assert_eq!(p.request(1)[1], Item::user("keep working until done"));
        assert!(p.request(1).len() < 40);
        assert!(
            a.records()
                .iter()
                .any(|r| matches!(r, SessionRecord::Compacted(_)))
        );
    }

    #[test]
    fn compaction_cannot_change_the_latest_user_or_drop_the_newest_exchange() {
        let mut a = agent(Script::new(vec![]));
        a.seed_history(long_tool_turn());
        let old = a.items().to_vec();
        let (tx, _rx) = crate::event::channel();
        let mut replacement = vec![Item::user("checkpoint"), Item::user("changed instruction")];
        replacement.extend_from_slice(&old[old.len() - 2..]);
        assert!(
            a.commit_history(replacement, &tx)
                .unwrap_err()
                .to_string()
                .contains("latest user")
        );
        assert!(
            a.commit_history(vec![old[0].clone()], &tx)
                .unwrap_err()
                .to_string()
                .contains("newest complete exchange")
        );
        let mut orphan = vec![Item::user("checkpoint"), old[0].clone()];
        orphan.push(old.last().unwrap().clone());
        assert!(
            a.commit_history(orphan, &tx)
                .unwrap_err()
                .to_string()
                .contains("malformed history")
        );
        assert_eq!(a.items(), old);
    }

    struct CountingCompactor(Arc<std::sync::atomic::AtomicUsize>);

    #[async_trait]
    impl Compactor for CountingCompactor {
        async fn compact(
            &mut self,
            history: &[Item],
            _cx: &mut dyn InterceptorCx,
        ) -> Result<Option<Vec<Item>>> {
            let call = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let tail = history
                .iter()
                .rposition(|item| {
                    matches!(
                        item,
                        Item::Message {
                            role: Role::User,
                            ..
                        }
                    )
                })
                .unwrap_or(history.len());
            let mut replacement = vec![Item::user(format!("custom checkpoint {call}"))];
            replacement.extend_from_slice(&history[tail..]);
            Ok(Some(replacement))
        }
    }

    #[tokio::test]
    async fn configured_compactor_instance_serves_interceptor_and_command() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let p = Script::new(vec![vec![Item::assistant("answer")]]);
        let mut a = agent(p)
            .with_plugin("compaction", |host| {
                host.compactor(CountingCompactor(Arc::clone(&calls)))
            })
            .unwrap()
            .seed_usage([Usage {
                input: 80,
                ..Default::default()
            }]);
        a.seed_history(vec![Item::user("old"), Item::assistant("old answer")]);
        let (tx, _rx) = crate::event::channel();

        a.run("new", &tx).await.unwrap();
        a.compact(&tx).await.unwrap();

        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn explicit_compaction_uses_the_same_operation_while_idle() {
        let p = Script::new(vec![vec![Item::assistant("first turn summary")]]);
        let mut a = agent(p.clone())
            .with_plugin("compaction", crate::compaction::install)
            .unwrap();
        a.seed_history(vec![
            Item::user("first question"),
            Item::assistant("first answer"),
            Item::user("latest question"),
            Item::assistant("latest answer"),
        ]);
        let (tx, _rx) = crate::event::channel();

        let outcome = a.compact(&tx).await.unwrap();

        assert_eq!(
            outcome,
            CompactionOutcome::Compacted {
                before: 4,
                after: 3,
                introduced: vec![Item::user_from(
                    "Conversation checkpoint (earlier work, including completed steps of the current turn):\n\nfirst turn summary",
                    Some(crate::item::MessageOrigin::Compaction),
                )],
            }
        );
        assert_eq!(p.requests(), 1);
        assert_eq!(
            kinds(&p.request(0)),
            ["user", "assistant", "user", "assistant", "user"]
        );
        assert_eq!(
            kinds(a.items()),
            ["user", "user", "assistant"],
            "the latest turn was not retained verbatim"
        );
    }

    #[tokio::test]
    async fn a_measured_main_failure_is_accounted_without_becoming_history() {
        assert_measured_main_failure_accounted(false).await;
    }

    #[tokio::test]
    async fn a_wrapped_main_failure_is_accounted_without_becoming_history() {
        assert_measured_main_failure_accounted(true).await;
    }

    async fn assert_measured_main_failure_accounted(wrapped: bool) {
        let recorded = RecordingSession::default();
        let mut a = Agent::new(
            Arc::new(MeasuredFailureProvider { wrapped }),
            Registry::new(),
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        )
        .with_session(Box::new(recorded.clone()));
        let (tx, rx) = crate::event::channel();

        let error = a.run("hello", &tx).await.unwrap_err();

        assert!(error.to_string().contains("without usable output"));
        if wrapped {
            assert!(error.to_string().contains("provider error:"));
        }
        assert_eq!(kinds(a.items()), ["user"]);
        assert_eq!(a.cost().steps, 1);
        let loaded = recorded.0.lock().unwrap().clone();
        assert_eq!(loaded.usage.len(), 1);
        assert_eq!(loaded.usage[0].input, 393_702);
        assert!(loaded.auxiliary.is_empty());
        assert_eq!(loaded.usage[0].output, 1);
        assert!(loaded.records.iter().any(|record| matches!(
            record,
            SessionRecord::Usage(sample) if sample.ttft == Some(MEASURED_FAILURE_TTFT)
        )));
        assert_eq!(
            drain(rx)
                .into_iter()
                .filter_map(|event| match event {
                    Event::Usage { ttft, .. } => Some(ttft),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [Some(MEASURED_FAILURE_TTFT)]
        );
    }

    #[tokio::test]
    async fn an_automatic_compaction_failure_is_logged_and_accounted_once() {
        assert_compaction_failure_accounted(false).await;
    }

    #[tokio::test]
    async fn a_wrapped_automatic_compaction_failure_is_logged_and_accounted_once() {
        assert_compaction_failure_accounted(true).await;
    }

    async fn assert_compaction_failure_accounted(wrapped: bool) {
        let recorded = RecordingSession::default();
        let mut a = Agent::new(
            Arc::new(MeasuredFailureProvider { wrapped }),
            Registry::new(),
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        )
        .with_session(Box::new(recorded.clone()))
        .with_plugin("compaction", crate::compaction::install)
        .unwrap()
        .seed_usage([Usage {
            input: 80,
            ..Default::default()
        }]);
        a.seed_history(vec![
            Item::user("old question"),
            Item::assistant("old answer"),
        ]);
        let (tx, rx) = crate::event::channel();

        let error = a.run("latest question", &tx).await.unwrap_err();

        assert!(error.to_string().contains("automatic compaction failed"));
        assert_eq!(a.cost().steps, 2);
        let loaded = recorded.0.lock().unwrap().clone();
        assert_eq!(loaded.usage.len(), 1, "failed usage was lost or doubled");
        assert_eq!(loaded.usage[0].input, 393_702);
        assert_eq!(loaded.auxiliary.len(), 1);
        let AuxiliaryOutcome::Failed { error } = &loaded.auxiliary[0].outcome else {
            panic!("expected a failed auxiliary call");
        };
        assert!(error.contains("without usable output"));
        if wrapped {
            assert!(error.contains("provider error:"));
        }
        assert_eq!(loaded.usage[0].output, 1);
        assert!(loaded.records.iter().any(|record| matches!(
            record,
            SessionRecord::AuxiliaryUsage(sample) if sample.ttft == Some(MEASURED_FAILURE_TTFT)
        )));
        assert_eq!(
            drain(rx)
                .into_iter()
                .filter_map(|event| match event {
                    Event::AuxiliaryUsage { ttft, .. } => Some(ttft),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [Some(MEASURED_FAILURE_TTFT)]
        );
    }

    #[tokio::test]
    async fn an_old_repair_is_announced_once_not_before_every_turn() {
        let p = Script::new(vec![
            vec![Item::assistant("first")],
            vec![Item::assistant("second")],
        ]);
        let mut a = agent(p);
        a.seed_history(vec![Item::Reasoning {
            text: "abandoned scratchpad".into(),
            opaque: None,
        }]);
        let (tx, rx) = crate::event::channel();

        a.run("one", &tx).await.unwrap();
        a.run("two", &tx).await.unwrap();

        let repairs = drain(rx)
            .into_iter()
            .filter(|event| matches!(event, Event::Repaired(_)))
            .count();
        assert_eq!(repairs, 1);
    }

    #[tokio::test]
    async fn the_user_message_is_in_the_first_request() {
        let p = Script::new(vec![vec![Item::assistant("ok")]]);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        a.run("the prompt", &tx).await.unwrap();

        assert_eq!(kinds(&p.request(0)), ["user"]);
    }

    #[tokio::test]
    async fn runs_a_tool_and_feeds_the_result_back() {
        let p = Script::new(vec![
            vec![call("c1", "ping", "{}")],
            vec![Item::assistant("finished")],
        ]);
        let mut a = agent(p.clone());
        let (tx, rx) = crate::event::channel();

        a.run("go", &tx).await.unwrap();

        assert_eq!(p.requests(), 2);
        assert_eq!(kinds(a.items()), ["user", "call", "result", "assistant"]);
        // The second request must carry the result, or the model is answering
        // a question it never got an answer to.
        assert_eq!(kinds(&p.request(1)), ["user", "call", "result"]);
        match &p.request(1)[2] {
            Item::ToolResult { id, output, .. } => {
                assert_eq!(id, "c1");
                assert_eq!(output, "pong");
            }
            other => panic!("expected a tool result, got {other:?}"),
        }

        let events = drain(rx);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::ToolStart { name, .. } if name == "ping"))
        );
        assert!(events.iter().any(|e| matches!(
            e,
            Event::ToolEnd {
                is_error: false,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn a_tools_renderer_rides_its_live_and_durable_result() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("a.rs");
        std::fs::write(&path, "before\n").unwrap();
        let args = serde_json::json!({
            "path": path,
            "old": "before",
            "new": "after"
        })
        .to_string();
        let p = Script::new(vec![
            vec![call("c1", "edit", &args)],
            vec![Item::assistant("finished")],
        ]);
        let mut a = agent(p);
        let (tx, rx) = crate::event::channel();

        a.run("change it", &tx).await.unwrap();

        let Item::ToolResult { presentation, .. } = &a.items()[2] else {
            panic!("missing result");
        };
        assert_eq!(
            presentation
                .as_ref()
                .and_then(|p| p.diff())
                .map(|p| (p.added, p.removed)),
            Some((1, 1))
        );
        assert!(drain(rx).iter().any(|event| matches!(
            event,
            Event::ToolEnd {
                presentation: Some(p),
                ..
            } if p.diff().map(|p| (p.added, p.removed)) == Some((1, 1))
        )));
    }

    /// What a tool drew has to reach the next request, or a model driving a
    /// browser is told about a screenshot instead of shown one.
    #[tokio::test]
    async fn an_image_a_tool_produced_reaches_the_next_request() {
        let p = Script::new(vec![
            vec![call("c1", "draw", "{}")],
            vec![Item::assistant("saw it")],
        ]);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        a.run("click something", &tx).await.unwrap();

        match &p.request(1)[2] {
            Item::ToolResult { output, images, .. } => {
                assert_eq!(output, "clicked (1, 2)");
                assert_eq!(
                    images.len(),
                    1,
                    "the image was dropped between tool and provider"
                );
                assert_eq!(images[0].media_type, "image/png");
                assert_eq!(images[0].data, PIXEL);
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    /// Whichever tool drew it, an oversized image goes to the provider fitted
    /// to that provider's limits and the request says so; history keeps the
    /// original, so another provider gets its own fit.
    #[tokio::test]
    async fn any_tool_image_is_sent_fitted_to_the_provider_and_kept_whole() {
        use base64::Engine;
        struct Photo;
        #[async_trait]
        impl Tool for Photo {
            async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
                let pixels = image::RgbImage::from_fn(3000, 1000, |x, y| {
                    image::Rgb([(x % 251) as u8, (y % 241) as u8, ((x * y) % 239) as u8])
                });
                let mut png = std::io::Cursor::new(Vec::new());
                pixels.write_to(&mut png, image::ImageFormat::Png).unwrap();
                ToolOut::Done(
                    Done::ok("took a photo").with_images(vec![crate::item::Image {
                        media_type: "image/png".into(),
                        data: base64::engine::general_purpose::STANDARD.encode(png.into_inner()),
                    }]),
                )
            }
        }
        let p = Script::new(vec![
            vec![call("c1", "photo", "{}")],
            vec![Item::assistant("saw it")],
        ]);
        *p.request_limits.lock().unwrap() = crate::provider::RequestLimits {
            image_edge: Some(2000),
            image_bytes: Some(500 * 1024),
            ..Default::default()
        };
        let mut a = agent(p.clone());
        let photo = Arc::new(Photo);
        a.tools
            .register(
                photo,
                ToolDef {
                    name: "photo".into(),
                    description: "photo".into(),
                    parameters: serde_json::json!({ "type": "object", "properties": {} }),
                    asyncness: Async::Never,
                    concurrency: Concurrency::Parallel,
                },
            )
            .unwrap();
        let (tx, _rx) = crate::event::channel();

        a.run("take one", &tx).await.unwrap();

        let size = |images: &[crate::item::Image]| {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&images[0].data)
                .unwrap();
            let image = image::load_from_memory(&bytes).unwrap();
            ((image.width(), image.height()), bytes.len())
        };
        let Item::ToolResult { output, images, .. } = &p.request(1)[2] else {
            panic!("expected the tool result");
        };
        let (sent, bytes) = size(images);
        assert_eq!(sent, (2000, 667));
        assert!(bytes <= 500 * 1024);
        assert!(output.contains("as 2000x667"), "{output}");
        let Some(Item::ToolResult { output, images, .. }) = a
            .items()
            .iter()
            .find(|i| matches!(i, Item::ToolResult { .. }))
        else {
            panic!("no tool result in history");
        };
        assert_eq!(size(images).0, (3000, 1000), "history keeps the original");
        assert_eq!(
            output, "took a photo",
            "the fit is the request's, not history's"
        );
    }

    /// The event stream is what a frontend renders, and no terminal wants a
    /// megabyte of base64 in it. The text stands on its own.
    #[tokio::test]
    async fn the_event_for_a_drawn_result_carries_the_words_not_the_pixels() {
        let p = Script::new(vec![
            vec![call("c1", "draw", "{}")],
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p.clone());
        let (tx, rx) = crate::event::channel();

        a.run("go", &tx).await.unwrap();

        let ends: Vec<String> = drain(rx)
            .into_iter()
            .filter_map(|e| match e {
                Event::ToolEnd { output, .. } => Some(output.into()),
                _ => None,
            })
            .collect();
        assert_eq!(ends, ["clicked (1, 2)"]);
    }

    #[tokio::test]
    async fn runs_several_tool_calls_in_the_order_given() {
        let p = Script::new(vec![
            vec![call("a", "ping", "{}"), call("b", "ping", "{}")],
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        a.run("go", &tx).await.unwrap();

        assert_eq!(
            kinds(a.items()),
            ["user", "call", "call", "result", "result", "assistant"]
        );
        let ids: Vec<String> = a
            .items()
            .iter()
            .filter_map(|i| match i {
                Item::ToolResult { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, ["a", "b"]);
    }

    #[tokio::test]
    async fn an_unknown_tool_becomes_an_error_result_rather_than_ending_the_turn() {
        let p = Script::new(vec![
            vec![call("c1", "nosuchtool", "{}")],
            vec![Item::assistant("recovered")],
        ]);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        // The model must get a chance to notice and try something else.
        a.run("go", &tx).await.unwrap();

        match &a.items()[2] {
            Item::ToolResult {
                output, is_error, ..
            } => {
                assert!(is_error);
                assert!(output.contains("unknown tool"), "{output}");
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn malformed_tool_arguments_become_an_error_result() {
        let p = Script::new(vec![
            vec![call("c1", "ping", "{not json")],
            vec![Item::assistant("recovered")],
        ]);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        a.run("go", &tx).await.unwrap();

        match &a.items()[2] {
            Item::ToolResult {
                output, is_error, ..
            } => {
                assert!(is_error);
                assert!(output.contains("not valid JSON"), "{output}");
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn empty_arguments_mean_an_empty_object() {
        let p = Script::new(vec![
            vec![call("c1", "ping", "")],
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        a.run("go", &tx).await.unwrap();

        match &a.items()[2] {
            Item::ToolResult {
                output, is_error, ..
            } => {
                assert!(!is_error, "{output}");
                assert_eq!(output, "pong");
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_model_can_take_more_than_64_steps() {
        let mut steps: Vec<Vec<Item>> = (0..65)
            .map(|n| vec![call(&format!("c{n}"), "ping", "{}")])
            .collect();
        steps.push(vec![Item::assistant("done")]);
        let p = Script::new(steps);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        a.run("go", &tx).await.unwrap();

        assert_eq!(p.requests(), 66);
        assert_eq!(a.phase(), Phase::Idle);
    }

    #[tokio::test]
    async fn cost_sums_output_but_takes_context_from_the_last_step() {
        let p = Script::new(vec![
            vec![call("c1", "ping", "{}")],
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        a.run("go", &tx).await.unwrap();

        let cost = a.cost();
        assert_eq!(cost.steps, 2);
        assert_eq!(cost.output, 2);
        assert_eq!(cost.fresh_input, 30, "input tokens are a flow and do sum");
        // Prompts of 10 and 20 mean a 20-token context. 30 is the bug.
        assert_eq!(cost.context, 20);
    }

    #[test]
    fn loaded_usage_seeds_the_session_cost() {
        let a = agent(Script::new(vec![])).seed_usage([
            Usage {
                input: 100,
                output: 10,
                ..Default::default()
            },
            Usage {
                input: 180,
                cached_input: 80,
                output: 20,
                ..Default::default()
            },
        ]);

        assert_eq!(a.cost().steps, 2);
        assert_eq!(a.cost().context, 180);
        assert_eq!(a.cost().fresh_input, 200);
        assert_eq!(a.cost().output, 30);
    }

    #[tokio::test]
    async fn cost_keeps_running_across_turns() {
        let p = Script::new(vec![
            vec![Item::assistant("first")],
            vec![Item::assistant("second")],
        ]);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        a.run("one", &tx).await.unwrap();
        a.run("two", &tx).await.unwrap();

        assert_eq!(a.cost().steps, 2, "the session cost restarted mid-session");
        assert_eq!(a.cost().context, 20);
    }

    #[tokio::test]
    async fn frontends_get_the_raw_per_step_sample_not_a_total() {
        let p = Script::new(vec![
            vec![call("c1", "ping", "{}")],
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p.clone());
        let (tx, rx) = crate::event::channel();

        a.run("go", &tx).await.unwrap();

        let samples: Vec<u64> = drain(rx)
            .iter()
            .filter_map(|e| match e {
                Event::Usage { usage, .. } => Some(usage.input),
                _ => None,
            })
            .collect();
        assert_eq!(samples, [10, 20]);
    }

    #[tokio::test]
    async fn a_provider_failure_leaves_the_user_message_in_history() {
        let p = Script::new(vec![]);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        let err = a.run("go", &tx).await.unwrap_err();

        assert!(err.to_string().contains("script exhausted"), "{err}");
        // The next turn has to be able to continue from here.
        assert_eq!(kinds(a.items()), ["user"]);
        assert_eq!(a.phase(), Phase::Idle);
    }

    #[tokio::test]
    async fn history_carries_across_turns() {
        let p = Script::new(vec![
            vec![Item::assistant("first")],
            vec![Item::assistant("second")],
        ]);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        a.run("one", &tx).await.unwrap();
        a.run("two", &tx).await.unwrap();

        assert_eq!(
            kinds(&p.request(1)),
            ["user", "assistant", "user"],
            "the second turn forgot the first"
        );
    }

    /// A second provider, so a switch has somewhere to go.
    struct Other;

    #[async_trait]
    impl Provider for Other {
        fn name(&self) -> &str {
            "other"
        }
        fn default_model(&self) -> &str {
            "other-model"
        }
        async fn stream(&self, _: Request<'_>, _: &EventTx) -> Result<Response> {
            unimplemented!("switch tests never send")
        }
    }

    #[tokio::test]
    async fn a_response_is_described_after_it_is_shown() {
        // The cost line describes the response. Emitting it first puts it above
        // the text it is describing on any frontend that buffers.
        let p = Script::new(vec![vec![Item::assistant("hello")]]);
        let mut a = agent(p);
        let (tx, rx) = crate::event::channel();

        a.run("hi", &tx).await.unwrap();

        let order: Vec<&str> = drain(rx)
            .iter()
            .filter_map(|e| match e {
                Event::Item(Item::Message {
                    role: Role::Assistant,
                    ..
                }) => Some("item"),
                Event::Usage { .. } => Some("usage"),
                _ => None,
            })
            .collect();

        assert_eq!(order, ["item", "usage"], "usage was announced first");
    }

    #[tokio::test]
    async fn a_model_switch_reaches_the_wire() {
        let p = Script::new(vec![vec![Item::assistant("ok")]]);
        let mut a = agent(p.clone());
        a.switch_model("gpt-b").unwrap();

        let (tx, _rx) = crate::event::channel();
        a.run("go", &tx).await.unwrap();

        assert_eq!(
            p.models.lock().unwrap()[0],
            "gpt-b",
            "the switch never left the machine"
        );
    }

    #[tokio::test]
    async fn switching_provider_takes_its_model_with_it() {
        // The old model names nothing the new provider serves, so carrying it
        // over is a 404 rather than a fallback.
        let mut a = agent(Script::new(vec![]));
        assert_eq!(a.model(), "test-model");

        a.switch_provider(Arc::new(Other)).unwrap();

        assert_eq!(a.provider_id(), ProviderId::default_instance("other"));
        assert_eq!(a.model(), "other-model");
    }

    #[tokio::test]
    async fn a_failed_request_leaves_switches_available() {
        let mut a = agent(Script::new(vec![vec![call("c1", "ping", "{}")]]));
        let (tx, _rx) = crate::event::channel();

        // The script runs dry after the tool call. A request failure is not an
        // in-flight turn, so it must not strand subsequent UI actions either.
        assert!(a.run("go", &tx).await.is_err());
        assert_eq!(a.phase(), Phase::Idle);

        a.switch_model("gpt-b").unwrap();
        a.switch_provider(Arc::new(Other)).unwrap();
        assert_eq!(a.provider_id(), ProviderId::default_instance("other"));
    }

    #[tokio::test]
    async fn every_item_reaches_the_session_writer() {
        let recorded = RecordingSession::default();

        let p = Script::new(vec![
            vec![call("c1", "ping", "{}")],
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p).with_session(Box::new(recorded.clone()));
        let (tx, _rx) = crate::event::channel();

        a.run("go", &tx).await.unwrap();

        let back = recorded.0.lock().unwrap().clone();
        assert_eq!(kinds(&back.items), ["user", "call", "result", "assistant"]);
        // One sample per round trip, so the cost of a finished session is a
        // question the log can answer.
        let inputs: Vec<u64> = back.usage.iter().map(|u| u.input).collect();
        assert_eq!(inputs, [10, 20]);
    }

    /// Cost belongs to the session, not to the machine reading it. `resume`
    /// installs a fresh `State`, so a caller that seeded usage first used to
    /// lose all of it and resume reporting zero, with nothing to say so.
    /// Neither order should be able to.
    #[test]
    fn resume_rebuilds_tool_presentation_without_storing_a_second_copy() {
        let p = Script::new(Vec::new());
        let mut a = agent(p);
        a.seed_history(vec![
            call("c", "edit", r#"{"path":"a.rs","old":"old","new":"new"}"#),
            Item::ToolResult {
                id: "c".into(),
                output: "edited a.rs".into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            },
        ]);

        let Item::ToolResult { presentation, .. } = &a.items()[1] else {
            panic!("result disappeared");
        };
        let presentation = presentation.as_ref().expect("presentation was not rebuilt");
        let diff = presentation.diff().expect("an edit is a diff");
        assert_eq!((diff.added, diff.removed), (1, 1));
    }

    /// A script's activity is journaled with its presentation and comes back
    /// as it was; one journaled before activity existed gets one derived
    /// from its itemized calls.
    #[test]
    fn resume_keeps_a_scripts_activity_and_derives_one_for_an_older_journal() {
        use crate::tool::{ActivityGroup, ActivityKind, CodeExecution, ScriptActivity};
        let execution = |activity| {
            let mut execution: CodeExecution = serde_json::from_value(serde_json::json!({
                "language": "typescript", "source": "await bash('make')", "logs": [],
                "error": null,
                "calls": [{"name": "bash", "arguments": "{\"command\":\"make\"}",
                            "result": "(exit 2, no output)", "is_error": true}],
            }))
            .unwrap();
            execution.activity = activity;
            crate::tool::ToolPresentation::CodeExecution(Box::new(execution))
        };
        let mut group = ActivityGroup::new(ActivityKind::Command);
        group.calls = 7;
        group.failed = 1;
        group.itemized = vec![0];
        let kept = ScriptActivity {
            groups: vec![group],
        };
        let result = |id: &str| Item::ToolResult {
            id: id.into(),
            output: "{}".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            is_error: false,
            presentation: None,
            synthetic: None,
            elapsed: None,
            images: Vec::new(),
        };
        let trace = |id: &str, presentation| {
            SessionRecord::Execution(crate::session::ExecutionTrace {
                call_id: id.into(),
                calls: Vec::new(),
                omitted: Default::default(),
                presentation: Some(presentation),
            })
        };
        let mut a = agent(Script::new(Vec::new()));
        a.resume(vec![
            SessionRecord::Item(call("new", "script", r#"{"source":""}"#)),
            SessionRecord::Item(result("new")),
            trace("new", execution(Some(kept.clone()))),
            SessionRecord::Item(call("old", "script", r#"{"source":""}"#)),
            SessionRecord::Item(result("old")),
            trace("old", execution(None)),
        ])
        .unwrap();
        let activity = |at: usize| match &a.items()[at] {
            Item::ToolResult {
                presentation: Some(crate::tool::ToolPresentation::CodeExecution(execution)),
                ..
            } => execution.activity.clone(),
            other => panic!("no script presentation: {other:?}"),
        };
        assert_eq!(activity(1), Some(kept));
        let derived = activity(3).expect("derived from its calls");
        let [group] = derived.groups.as_slice() else {
            panic!("{derived:?}")
        };
        assert_eq!(
            (group.kind, group.calls, group.failed),
            (ActivityKind::Command, 1, 1)
        );
        assert_eq!(group.commands[0].command, "make");
        assert_eq!(group.commands[0].exit, Some(2));
    }

    #[test]
    fn resume_bounds_a_presentation_saved_before_presentations_were_bounded() {
        let mut a = agent(Script::new(Vec::new()));
        let huge = crate::tool::ToolPresentation::Diff(crate::tool::Diff {
            added: 1,
            removed: 0,
            lines: vec![crate::tool::PresentationLine {
                kind: crate::tool::PresentationKind::Added,
                text: "x".repeat(700_000),
                line: Some(1),
            }],
            path: Some("part-000".into()),
        });
        a.seed_history(vec![
            call("c", "write", r#"{"path":"part-000","content":"x"}"#),
            Item::ToolResult {
                id: "c".into(),
                output: "wrote part-000".into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                is_error: false,
                presentation: Some(huge),
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            },
        ]);

        let Item::ToolResult { presentation, .. } = &a.items()[1] else {
            panic!("result disappeared");
        };
        let diff = presentation.as_ref().and_then(|p| p.diff()).unwrap();
        assert_eq!(diff.added, 1);
        assert!(diff.lines[0].text.len() <= crate::tool::PRESENTATION_LINE_BYTES);
    }

    #[test]
    fn resume_keeps_accounting_whichever_order_it_is_seeded_in() {
        let sample = Usage {
            input: 1_000,
            cached_input: 400,
            cache_write: 100,
            output: 50,
            reasoning: 10,
        };

        for seed_first in [true, false] {
            let mut a = agent(Script::new(vec![]));
            let items = vec![Item::user("hi")];
            if seed_first {
                a = a.seed_usage([sample]);
                a.seed_history(items);
            } else {
                a.seed_history(items);
                a = a.seed_usage([sample]);
            }
            let cost = a.cost();
            assert_eq!(cost.steps, 1, "steps lost, seed_first={seed_first}");
            assert_eq!(cost.output, 50, "output lost, seed_first={seed_first}");
            assert_eq!(cost.context, 1_000, "context lost, seed_first={seed_first}");
        }
    }

    /// Executing an async tool means starting it, not finishing it.
    ///
    /// The turn must come back at once with a handle and leave the work
    /// running. Anything else and `background: true` is a lie: the model paid
    /// the wall time it was trying to avoid and got an id for its trouble.
    #[tokio::test]
    async fn a_turn_does_not_wait_for_work_it_backgrounded() {
        let p = Script::new(vec![
            vec![call("c1", "sleep", r#"{"ms":5000,"background":true}"#)],
            vec![Item::assistant("started it")],
        ]);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        let started = std::time::Instant::now();
        a.run("kick it off", &tx).await.unwrap();
        let took = started.elapsed();

        assert!(
            took < std::time::Duration::from_millis(500),
            "the turn waited {took:?} for a 5s background call"
        );
        // And it really is still going, rather than having been skipped.
        assert_eq!(a.tasks().running(), 1);
    }

    /// A batch waits for the synchronous calls in it and not for the others.
    #[tokio::test]
    async fn a_batch_waits_for_the_sync_half_only() {
        let p = Script::new(vec![
            vec![
                call("bg", "sleep", r#"{"ms":5000,"background":true}"#),
                call("fg", "sleep", r#"{"ms":200}"#),
            ],
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        let started = std::time::Instant::now();
        a.run("both", &tx).await.unwrap();
        let took = started.elapsed();

        // Long enough to have waited for the 200ms one, nowhere near the 5s.
        assert!(
            took >= std::time::Duration::from_millis(150),
            "did not wait for the synchronous call: {took:?}"
        );
        assert!(
            took < std::time::Duration::from_millis(1_000),
            "waited for the backgrounded call: {took:?}"
        );
        assert_eq!(a.tasks().running(), 1);
    }

    /// A command run in the background describes its commits there; collected,
    /// the result carries them, and resume restores them from the journal.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_commands_commits_survive_collect_and_resume() {
        let dir = tempfile::tempdir().unwrap();
        let command = "git() { echo '[main 1a2b3c4] Made in the background'; }; git commit";
        let p = Script::new(vec![
            vec![call(
                "c1",
                "bash",
                &serde_json::json!({ "command": command, "background": true }).to_string(),
            )],
            vec![],
            vec![Item::assistant("done")],
        ]);
        let ctx = || ToolCtx {
            cwd: dir.path().to_path_buf(),
        };
        let mut a = Agent::new(p.clone(), crate::tools::builtin(), ctx());
        let id = a.tasks().public_id(1);
        p.steps.lock().unwrap()[1] = vec![call(
            "c2",
            "tasks",
            &serde_json::json!({ "action": "collect", "id": id }).to_string(),
        )];
        let (tx, _rx) = crate::event::channel();
        a.run("commit in the background", &tx).await.unwrap();
        let collected = |items: &[Item]| {
            items
                .iter()
                .find_map(|item| match item {
                    Item::ToolResult {
                        id,
                        presentation: Some(crate::tool::ToolPresentation::Command(command)),
                        ..
                    } if id == "c2" => Some(
                        command
                            .commits
                            .iter()
                            .map(|c| c.subject.clone())
                            .collect::<Vec<_>>(),
                    ),
                    _ => None,
                })
                .unwrap_or_default()
        };
        assert_eq!(collected(a.items()), ["Made in the background"]);
        fn stored<T: serde::Serialize + serde::de::DeserializeOwned>(value: &T) -> T {
            serde_json::from_value(serde_json::to_value(value).unwrap()).unwrap()
        }
        let records = a
            .records()
            .iter()
            .map(|record| match record {
                SessionRecord::Item(item) => SessionRecord::Item(stored(item)),
                SessionRecord::Execution(trace) => SessionRecord::Execution(stored(trace)),
                other => other.clone(),
            })
            .collect();
        let mut resumed = Agent::new(Script::new(Vec::new()), crate::tools::builtin(), ctx());
        resumed.resume(records).unwrap();
        assert_eq!(collected(resumed.items()), ["Made in the background"]);
    }

    /// The whole point, end to end: the model backgrounds a tool, is handed an
    /// id instead of a result, keeps working, and collects it later.
    ///
    /// The phase machine must not notice any of this — the deferred call is
    /// answered immediately, so the batch closes and the turn continues.
    #[tokio::test]
    async fn a_backgrounded_tool_answers_with_an_id_and_collects_later() {
        let p = Script::new(vec![
            vec![call("c1", "sleep", r#"{"ms":30,"background":true}"#)],
            vec![], // Filled with this agent's scoped handle below.
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p.clone());
        let id = a.tasks().public_id(1);
        p.steps.lock().unwrap()[1] = vec![call(
            "c2",
            "tasks",
            &serde_json::json!({"action": "collect", "id": id}).to_string(),
        )];
        let (tx, rx) = crate::event::channel();

        a.run("start it", &tx).await.unwrap();
        drop(tx);
        let events = drain(rx);

        // The first result is a handle, not an answer.
        let first = events
            .iter()
            .find_map(|e| match e {
                Event::ToolEnd { id, output, .. } if id == "c1" => Some(output.clone()),
                _ => None,
            })
            .expect("no result for the backgrounded call");
        let v: serde_json::Value = serde_json::from_str(&first).expect("not JSON");
        assert_eq!(v["future_id"], id, "expected a future_id, got {first}");
        assert!(
            v["notification"]
                .as_str()
                .is_some_and(|text| text.contains("user message")),
            "kickoff did not promise the automatic path: {first}"
        );
        assert!(
            v["hint"]
                .as_str()
                .is_some_and(|text| text.contains("No polling is needed")),
            "kickoff still made collection sound mandatory: {first}"
        );

        // The second is the real result, collected.
        let second = events
            .iter()
            .find_map(|e| match e {
                Event::ToolEnd { id, output, .. } if id == "c2" => Some(output.clone()),
                _ => None,
            })
            .expect("no result for the collect");
        let elapsed = a
            .tasks()
            .elapsed(1)
            .expect("background duration was not recorded");
        assert_eq!(
            second.as_str(),
            format!(
                "slept 30ms\n\nTask duration: {}",
                crate::fmt::tool_duration(elapsed)
            )
        );
        assert!(events.iter().any(|event| matches!(event,
            Event::ToolEnd { id, elapsed: Some(time), .. } if id == "c2" && *time == elapsed
        )));

        // The model's next request gets the collected result, not a redundant
        // runtime notification. UI task events are a separate channel.
        let request = p.request(2);
        assert_eq!(
            kinds(&request),
            ["user", "call", "result", "call", "result"]
        );
        assert!(matches!(
            &request[4], Item::ToolResult { id, output, .. }
                if id == "c2" && output == &second
        ));
        assert!(!events.iter().any(|event| matches!(
            event, Event::Item(Item::Message { role: Role::User, text, .. })
                if text.starts_with("Background task notification.")
        )));

        // And the machine ended the turn cleanly rather than stranded.
        assert_eq!(a.phase(), Phase::Idle);
    }

    #[tokio::test]
    async fn queued_user_messages_join_completed_tool_results_without_flattening() {
        let p = Script::new(vec![
            vec![call("fg", "sleep", r#"{"ms":100}"#)],
            vec![Item::assistant("handled both additions")],
        ]);
        let mut a = agent(p.clone());
        let inbox = a.inbox();
        let (tx, _rx) = crate::event::channel();

        let (ran, ()) = tokio::join!(a.run("start", &tx), async {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            inbox.push_user("first addition");
            inbox.push_user("second addition");
        });
        ran.unwrap();

        assert_eq!(
            kinds(&p.request(1)),
            ["user", "call", "result", "user", "user"]
        );
        assert_eq!(p.request(1)[3], Item::user("first addition"));
        assert_eq!(p.request(1)[4], Item::user("second addition"));
        assert_eq!(
            kinds(a.items()),
            ["user", "call", "result", "user", "user", "assistant"]
        );
    }

    #[tokio::test]
    async fn queued_input_never_splits_or_drops_a_tool_exchange() {
        let p = Script::new(vec![
            vec![
                Item::assistant("I will run both."),
                call("first", "sleep", r#"{"ms":100}"#),
                call("second", "sleep", r#"{"ms":140}"#),
            ],
            vec![Item::assistant("used both results and both messages")],
        ]);
        let recorded = RecordingSession::default();
        let mut a = agent(p.clone()).with_session(Box::new(recorded.clone()));
        let inbox = a.inbox();
        let (tx, _rx) = crate::event::channel();

        let (ran, ()) = tokio::join!(a.run("start", &tx), async {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            inbox.push_user("queued1");
            inbox.push_user("queued2");
        });
        ran.unwrap();

        let next = p.request(1);
        assert_eq!(
            kinds(&next),
            [
                "user",
                "assistant",
                "call",
                "call",
                "result",
                "result",
                "user",
                "user",
            ],
            "queued input split or displaced the tool exchanges"
        );
        assert!(matches!(&next[2], Item::ToolCall { id, .. } if id == "first"));
        assert!(matches!(&next[3], Item::ToolCall { id, .. } if id == "second"));
        for (item, (wanted, duration)) in next[4..6].iter().zip([("first", 100), ("second", 140)]) {
            let Item::ToolResult {
                id,
                output,
                is_error,
                ..
            } = item
            else {
                panic!("missing result")
            };
            assert_eq!(id, wanted);
            assert!(!is_error);
            assert_eq!(output.as_str(), format!("slept {duration}ms"));
        }
        assert_eq!(next[6], Item::user("queued1"));
        assert_eq!(next[7], Item::user("queued2"));
        assert!(encode(&next).is_unchanged(), "next request needed repair");

        let loaded = recorded.0.lock().unwrap().clone();
        assert_eq!(loaded.items, a.items(), "session lost part of the exchange");
        assert_eq!(
            kinds(&loaded.items),
            [
                "user",
                "assistant",
                "call",
                "call",
                "result",
                "result",
                "user",
                "user",
                "assistant",
            ]
        );
    }

    #[tokio::test]
    async fn input_past_the_boundary_cap_remains_fifo_for_the_following_request() {
        let p = Script::new(vec![
            vec![Item::assistant("first slice")],
            vec![Item::assistant("second slice")],
        ]);
        let mut a = agent(p.clone());
        let inbox = a.inbox();
        let (tx, _rx) = crate::event::channel();
        for i in 0..crate::inbox::MAX_DRAIN_ENTRIES + 3 {
            inbox.push_user(format!("message {i}"));
        }

        assert!(a.run_pending(&tx).await.unwrap());

        assert_eq!(p.requests(), 2);
        let first = p.request(0);
        assert_eq!(first.len(), crate::inbox::MAX_DRAIN_ENTRIES);
        assert_eq!(first[0], Item::user("message 0"));
        assert_eq!(
            first.last(),
            Some(&Item::user(format!(
                "message {}",
                crate::inbox::MAX_DRAIN_ENTRIES - 1
            )))
        );
        let second = p.request(1);
        assert_eq!(
            second[crate::inbox::MAX_DRAIN_ENTRIES],
            Item::assistant("first slice")
        );
        assert_eq!(
            second[crate::inbox::MAX_DRAIN_ENTRIES + 1],
            Item::user(format!("message {}", crate::inbox::MAX_DRAIN_ENTRIES))
        );
    }

    #[tokio::test]
    async fn task_batches_do_not_cross_an_intervening_human_message() {
        let p = Script::new(vec![vec![Item::assistant("kept the order")]]);
        let mut a = agent(p.clone());
        let inbox = a.inbox();
        let (tx, _rx) = crate::event::channel();
        inbox.push_user("start");
        for index in 0..2 {
            let mut changes = a.tasks.subscribe_changes();
            let id = a.tasks.spawn("sleep", "{}", async { Done::ok("ready") });
            while a.tasks.state(id) != Some(crate::task::State::Finished) {
                changes.changed().await.unwrap();
            }
            if index == 0 {
                inbox.push_user("between completions");
            }
        }
        a.run_pending(&tx).await.unwrap();

        let request = p.request(0);
        let users: Vec<&str> = request
            .iter()
            .filter_map(|item| match item {
                Item::Message {
                    role: Role::User,
                    text,
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(users.len(), 4, "initial prompt plus three inbox items");
        assert!(
            users[1].contains(&format!(
                "Task {} (`sleep`) finished",
                a.tasks().public_id(1)
            )),
            "{users:#?}"
        );
        assert_eq!(users[2], "between completions");
        assert!(
            users[3].contains(&format!(
                "Task {} (`sleep`) finished",
                a.tasks().public_id(2)
            )),
            "{users:#?}"
        );
        assert!(
            !users[1].contains(&a.tasks().public_id(2)),
            "batched across human input"
        );
    }

    #[tokio::test]
    async fn a_completion_during_work_joins_tool_results_in_the_next_request() {
        let p = Script::new(vec![
            vec![call("bg", "sleep", r#"{"ms":30,"background":true}"#)],
            vec![call("fg", "sleep", r#"{"ms":100}"#)],
            vec![Item::assistant("noticed the completion")],
        ]);
        let recorded = RecordingSession::default();
        let mut a = agent(p.clone()).with_session(Box::new(recorded.clone()));
        let (tx, _rx) = crate::event::channel();

        a.run("start it", &tx).await.unwrap();

        assert_eq!(p.requests(), 3);
        assert_eq!(
            kinds(a.items()),
            [
                "user",
                "call",
                "result",
                "call",
                "result",
                "user",
                "assistant"
            ]
        );
        let Item::Message {
            role: Role::User,
            text,
            ..
        } = &a.items()[5]
        else {
            panic!("completion was not a user message")
        };
        assert!(
            text.contains(&format!(
                "Task {} (`sleep`) finished",
                a.tasks().public_id(1)
            )),
            "{text}"
        );
        assert!(
            text.contains("`return await tasks.get(id).result()`"),
            "{text}"
        );
        assert_eq!(
            p.request(2),
            a.items()[..6],
            "the provider must receive the notification after both tool results"
        );

        let notification = text.clone();
        let loaded = recorded.0.lock().unwrap().clone();
        assert_eq!(loaded.items, a.items(), "notification was not persisted");
        assert_eq!(
            loaded.items[5],
            Item::user_from(notification, Some(crate::item::MessageOrigin::Runtime))
        );
        assert_eq!(a.human_turns(), 1, "task completion is not human input");
        assert!(!a.run_pending(&tx).await.unwrap(), "completion woke twice");
        assert_eq!(p.requests(), 3);
    }

    #[tokio::test]
    async fn a_failed_background_task_notifies_the_model_and_preserves_its_error() {
        let p = Script::new(vec![
            vec![], // Filled with this agent's scoped handle below.
            vec![Item::assistant("handled the failure")],
        ]);
        let mut a = agent(p.clone());
        let id = a.tasks().public_id(1);
        p.steps.lock().unwrap()[0] = vec![call(
            "collect",
            "tasks",
            &serde_json::json!({"action": "collect", "id": id}).to_string(),
        )];
        let (tx, _rx) = crate::event::channel();
        a.tasks().spawn("bash", "{}", async { Done::err("exit 7") });
        a.inbox().notified().await;

        assert!(a.run_pending(&tx).await.unwrap());

        let notification = Item::user_from(
            format!(
                "Background task notification. The following tasks you started have finished. \
                 Collect a result by ID with the `tasks` action `collect` or `return await tasks.get(id).result()` \
                 inside a script.\n\n- Task {id} (`bash`) failed."
            ),
            Some(crate::item::MessageOrigin::Runtime),
        );
        assert_eq!(p.request(0), std::slice::from_ref(&notification));
        let next = p.request(1);
        assert_eq!(kinds(&next), ["user", "call", "result"]);
        assert_eq!(next[0], notification);
        assert!(matches!(
            &next[2], Item::ToolResult { output, is_error: true, elapsed: Some(elapsed), .. }
                if output.as_str() == format!("exit 7\n\nTask duration: {}", crate::fmt::tool_duration(*elapsed))
        ));
        assert!(!a.run_pending(&tx).await.unwrap(), "failure woke twice");
        assert_eq!(p.requests(), 2);
    }

    #[tokio::test]
    async fn an_idle_completion_can_wake_a_frontend_once() {
        let p = Script::new(vec![
            vec![call("bg", "sleep", r#"{"ms":500,"background":true}"#)],
            vec![Item::assistant("started")],
            vec![Item::assistant("handled notification")],
        ]);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        a.run("start it", &tx).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;

        assert!(!a.inbox().is_empty(), "completion did not wake the inbox");

        // What a frontend does with the wake-up: drive the same inbox used by
        // human input. The second wake is stale and starts no provider request.
        assert!(a.run_pending(&tx).await.unwrap());
        assert!(!a.run_pending(&tx).await.unwrap());
        assert_eq!(p.requests(), 3);
        assert_eq!(
            kinds(a.items()),
            ["user", "call", "result", "assistant", "user", "assistant"]
        );
        let Item::Message { text, .. } = &a.items()[4] else {
            panic!("completion was not a user message")
        };
        assert!(
            text.contains(&format!(
                "Task {} (`sleep`) finished",
                a.tasks().public_id(1)
            )),
            "{text}"
        );
    }

    /// Nothing is deferred unless it is asked for, even by a tool that could.
    #[tokio::test]
    async fn without_the_flag_a_capable_tool_still_blocks() {
        let p = Script::new(vec![
            vec![call("c1", "sleep", r#"{"ms":1}"#)],
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p.clone());
        let (tx, rx) = crate::event::channel();

        a.run("go", &tx).await.unwrap();
        drop(tx);

        let out = drain(rx)
            .iter()
            .find_map(|e| match e {
                Event::ToolEnd { id, output, .. } if id == "c1" => Some(output.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(out, "slept 1ms");
        assert_eq!(a.tasks().running(), 0, "nothing should have been deferred");
    }

    /// A tool declaring `Never` cannot be backgrounded by asking, because the
    /// host never advertises the flag and the tool never reads one.
    #[test]
    fn a_never_tool_does_not_advertise_the_background_flag() {
        let r = crate::mock::tools();
        let specs = r.specs();
        let edit = specs.iter().find(|s| s.name == "edit").unwrap();
        assert!(
            edit.parameters["properties"]
                .get(crate::tool::BACKGROUND_ARG)
                .is_none(),
            "edit offers a background flag"
        );
        let sleep = specs.iter().find(|s| s.name == "sleep").unwrap();
        assert!(
            sleep.parameters["properties"]
                .get(crate::tool::BACKGROUND_ARG)
                .is_some(),
            "sleep should offer one"
        );
    }

    fn pending(id: &str, name: &str) -> PendingCall {
        PendingCall {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
        }
    }

    /// Batching, without running anything: a run of parallel-safe calls goes
    /// together, an exclusive call splits it, and the model's order survives.
    #[test]
    fn a_batch_splits_around_the_tools_that_must_run_alone() {
        let tools = crate::mock::tools();
        let calls = vec![
            pending("1", "read"),
            pending("2", "read"),
            pending("3", "edit"),
            pending("4", "read"),
            pending("5", "write"),
            pending("6", "write"),
        ];

        let groups: Vec<Vec<String>> = batches(&tools.snapshot(), calls)
            .into_iter()
            .map(|g| g.into_iter().map(|c| c.id).collect())
            .collect();

        assert_eq!(
            groups,
            vec![
                vec!["1", "2"], // both read: together
                vec!["3"],      // edit: alone
                vec!["4"],      // read, but nothing safe next to it
                vec!["5"],      // write: alone
                vec!["6"],      // and so is the next one
            ]
        );
    }

    /// An unknown tool is about to fail. Failing alone is easier to read than
    /// failing in the middle of a crowd.
    #[test]
    fn an_unknown_tool_runs_alone() {
        let tools = crate::mock::tools();
        let groups = batches(
            &tools.snapshot(),
            vec![
                pending("1", "read"),
                pending("2", "nope"),
                pending("3", "read"),
            ],
        );
        assert_eq!(groups.len(), 3);
    }

    /// The point of the whole change: two calls the model asked for together
    /// actually overlap in time.
    #[tokio::test]
    async fn parallel_calls_overlap_instead_of_queueing() {
        let p = Script::new(vec![
            vec![
                call("c1", "sleep", r#"{"ms":300}"#),
                call("c2", "sleep", r#"{"ms":300}"#),
            ],
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        let started = std::time::Instant::now();
        a.run("both", &tx).await.unwrap();
        let took = started.elapsed();

        // Sequentially this is 600ms. Generous bound: the point is that it is
        // nowhere near the sum.
        assert!(
            took < std::time::Duration::from_millis(500),
            "took {took:?}, so they queued rather than overlapped"
        );
    }

    /// And the protection that mattered still holds: two edits do not overlap,
    /// whatever the model asked for.
    #[tokio::test]
    async fn exclusive_calls_still_run_one_at_a_time() {
        let tools = crate::mock::tools();
        let calls = vec![pending("1", "edit"), pending("2", "edit")];
        for g in batches(&tools.snapshot(), calls) {
            assert_eq!(g.len(), 1, "two edits were put in one group");
        }
    }

    /// A tool that computes rather than waits must not block its neighbours.
    ///
    /// `join_all` alone would not give this: it polls every future on one task,
    /// so a busy tool starves the batch it is in. Each call goes to the runtime
    /// instead, which has a worker per core.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_busy_tool_does_not_block_the_batch() {
        struct Busy;
        #[async_trait]
        impl Tool for Busy {
            async fn run(&self, _a: serde_json::Value, _c: &ToolCtx) -> ToolOut {
                // Deliberately blocking: no await, so nothing can yield to a
                // neighbour on the same task.
                let until = std::time::Instant::now() + std::time::Duration::from_millis(300);
                while std::time::Instant::now() < until {
                    std::hint::spin_loop();
                }
                ToolOut::ok("burned")
            }
        }

        let p = Script::new(vec![
            vec![
                call("c1", "busy", "{}"),
                call("c2", "busy", "{}"),
                call("c3", "busy", "{}"),
            ],
            vec![Item::assistant("done")],
        ]);
        let tools = crate::mock::tools();
        tools
            .register(
                Arc::new(Busy),
                ToolDef {
                    name: "busy".into(),
                    description: "burns a core".into(),
                    parameters: serde_json::json!({ "type": "object", "properties": {} }),
                    asyncness: Async::Never,
                    concurrency: Concurrency::Parallel,
                },
            )
            .unwrap();
        let mut a = Agent::new(
            p.clone(),
            tools,
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        );
        let (tx, _rx) = crate::event::channel();

        let started = std::time::Instant::now();
        a.run("burn", &tx).await.unwrap();
        let took = started.elapsed();

        // One task would take 900ms. Four workers should land near 300.
        assert!(
            took < std::time::Duration::from_millis(700),
            "took {took:?}: the batch ran on one thread"
        );
    }

    /// Cancelling the turn drops its foreground tools rather than detaching
    /// them onto the runtime, where they could keep changing the machine after
    /// the frontend had reported the turn as interrupted.
    #[tokio::test]
    async fn cancelling_an_invoke_drops_the_foreground_tool() {
        struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        struct Hanging {
            started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            dropped: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        }
        #[async_trait]
        impl Tool for Hanging {
            async fn run(&self, _a: serde_json::Value, _c: &ToolCtx) -> ToolOut {
                let dropped = DropSignal(self.dropped.lock().unwrap().take());
                self.started
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap()
                    .send(())
                    .unwrap();
                let _ = dropped;
                std::future::pending().await
            }
        }

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let tools = crate::mock::tools();
        tools
            .register(
                Arc::new(Hanging {
                    started: Mutex::new(Some(started_tx)),
                    dropped: Mutex::new(Some(dropped_tx)),
                }),
                ToolDef {
                    name: "hanging".into(),
                    description: "never finishes".into(),
                    parameters: serde_json::json!({ "type": "object", "properties": {} }),
                    asyncness: Async::Never,
                    concurrency: Concurrency::Parallel,
                },
            )
            .unwrap();
        let a = Agent::new(
            Script::new(vec![]),
            tools,
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        );
        let catalog = a.tools.snapshot();

        let mut invoke = Box::pin(a.invoke(&catalog, "hanging", "{}"));
        tokio::select! {
            result = &mut invoke => panic!("hanging tool returned: {result:?}"),
            started = started_rx => started.unwrap(),
        }
        drop(invoke);

        tokio::time::timeout(std::time::Duration::from_secs(1), dropped_rx)
            .await
            .expect("foreground tool was detached")
            .expect("foreground tool dropped without its guard");
    }

    /// A tool that panics is a broken tool, not a broken session — the model
    /// should be told and allowed to try something else.
    #[tokio::test]
    async fn a_panicking_tool_fails_its_call_rather_than_the_turn() {
        struct Boom;
        #[async_trait]
        impl Tool for Boom {
            async fn run(&self, _a: serde_json::Value, _c: &ToolCtx) -> ToolOut {
                panic!("tool exploded");
            }
        }

        let p = Script::new(vec![
            vec![call("c1", "boom", "{}")],
            vec![Item::assistant("recovered")],
        ]);
        let tools = crate::mock::tools();
        tools
            .register(
                Arc::new(Boom),
                ToolDef {
                    name: "boom".into(),
                    description: "panics".into(),
                    parameters: serde_json::json!({ "type": "object", "properties": {} }),
                    asyncness: Async::Never,
                    concurrency: Concurrency::Parallel,
                },
            )
            .unwrap();
        let mut a = Agent::new(
            p.clone(),
            tools,
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        );
        let (tx, rx) = crate::event::channel();

        // The turn completes rather than unwinding.
        a.run("go", &tx).await.unwrap();
        drop(tx);

        let out = drain(rx)
            .iter()
            .find_map(|e| match e {
                Event::ToolEnd { id, output, .. } if id == "c1" => Some(output.clone()),
                _ => None,
            })
            .expect("no result for the panicking call");
        assert!(out.contains("panicked"), "{out}");
        assert_eq!(a.phase(), Phase::Idle);
    }

    #[tokio::test(start_paused = true)]
    async fn parallel_call_durations_belong_to_each_result_and_survive_replay() {
        let p = Script::new(vec![
            vec![
                call("slow", "sleep", r#"{"ms":90000}"#),
                call("fast", "sleep", r#"{"ms":30000}"#),
            ],
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p);
        let (tx, rx) = crate::event::channel();
        a.run("both", &tx).await.unwrap();
        let ends: Vec<_> = drain(rx)
            .into_iter()
            .filter_map(|event| match event {
                Event::ToolEnd { id, elapsed, .. } => Some((id, elapsed.unwrap())),
                _ => None,
            })
            .collect();
        assert_eq!(ends.len(), 2);
        for ((id, elapsed), (expected_id, duration)) in
            ends.iter().zip([("fast", "30s"), ("slow", "1m30s")])
        {
            assert_eq!(id, expected_id);
            assert_eq!(crate::fmt::tool_duration(*elapsed), duration);
            let item = a
                .items()
                .iter()
                .find(|item| {
                    matches!(item,
                        Item::ToolResult { id: call_id, .. } if call_id == id
                    )
                })
                .unwrap();
            assert!(
                matches!(item, Item::ToolResult { elapsed: Some(time), .. } if time == elapsed)
            );
            let encoded = serde_json::to_string(item).unwrap();
            assert_eq!(serde_json::from_str::<Item>(&encoded).unwrap(), *item);
        }
        assert!(
            ends[0].1 < ends[1].1,
            "fast call inherited slow call's duration"
        );
    }

    /// A finished call that proposes no plugin facts must be reported when it
    /// finishes, not when its neighbours do.
    ///
    /// The first version of this collected the whole batch and then emitted
    /// every `ToolEnd` at once, so a user watching saw nothing until the
    /// slowest call landed and the batch counter jumped straight to done. The
    /// fast call is asked for second here, so completion order and call order
    /// disagree and only live emission can produce it.
    #[tokio::test]
    async fn results_are_reported_as_each_call_lands() {
        let p = Script::new(vec![
            vec![
                call("slow", "sleep", r#"{"ms":400}"#),
                call("fast", "sleep", r#"{"ms":20}"#),
            ],
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p.clone());
        let (tx, rx) = crate::event::channel();

        a.run("both", &tx).await.unwrap();
        drop(tx);

        let ends: Vec<String> = drain(rx)
            .iter()
            .filter_map(|e| match e {
                Event::ToolEnd { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();

        assert_eq!(
            ends,
            vec!["fast", "slow"],
            "results were held back until the batch finished"
        );
    }

    /// History preserves the order in which the results were committed.
    #[tokio::test(start_paused = true)]
    async fn history_keeps_the_order_in_which_results_landed() {
        let p = Script::new(vec![
            vec![
                call("slow", "sleep", r#"{"ms":400}"#),
                call("fast", "sleep", r#"{"ms":20}"#),
            ],
            vec![Item::assistant("done")],
        ]);
        let mut a = agent(p.clone());
        let (tx, _rx) = crate::event::channel();

        a.run("both", &tx).await.unwrap();

        let ids: Vec<String> = a
            .items()
            .iter()
            .filter_map(|i| match i {
                Item::ToolResult { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec!["fast", "slow"]);
    }

    /// Names only: the metadata half of a store, for the naming action.
    #[derive(Default)]
    struct NameStore(std::sync::Mutex<(Option<String>, u64)>);

    impl crate::session_store::SessionStore for NameStore {
        fn create(&self, _: &Path, _: &crate::session::Meta) -> Result<Box<dyn SessionWriter>> {
            unimplemented!()
        }
        fn open(&self, _: &Path) -> Result<Box<dyn SessionWriter>> {
            unimplemented!()
        }
        fn load(&self, _: &Path) -> Result<crate::session::Loaded> {
            unimplemented!()
        }
        fn list(
            &self,
            _: &crate::session_store::SessionQuery,
        ) -> Result<crate::session_store::SessionPage> {
            unimplemented!()
        }
        fn metadata(&self, path: &Path) -> Result<crate::session_store::SessionInfo> {
            let (name, revision) = self.0.lock().unwrap().clone();
            Ok(crate::session_store::SessionInfo {
                path: path.into(),
                name,
                meta: crate::session::Meta {
                    provider: ProviderId::default_instance("script"),
                    model: "test-model".into(),
                    cwd: "/".into(),
                },
                activity: 0,
                revision,
            })
        }
        fn rename(
            &self,
            path: &Path,
            revision: u64,
            name: Option<&str>,
        ) -> Result<crate::session_store::SessionInfo> {
            {
                let mut stored = self.0.lock().unwrap();
                anyhow::ensure!(stored.1 == revision, "stale revision");
                *stored = (name.map(String::from), revision + 1);
            }
            self.metadata(path)
        }
        fn reconcile(&self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    fn named_agent(
        steps: Vec<Vec<Item>>,
    ) -> (Agent, Arc<Script>, Arc<NameStore>, RecordingSession) {
        let p = Script::new(steps);
        let recorded = RecordingSession::default();
        let store = Arc::new(NameStore::default());
        let mut a = agent(p.clone()).with_session(Box::new(recorded.clone()));
        a.set_session_store(Some(store.clone()));
        (a, p, store, recorded)
    }

    #[tokio::test]
    async fn generated_names_send_a_bounded_excerpt_and_leave_history_alone() {
        let (mut a, p, store, recorded) = named_agent(vec![
            vec![Item::assistant("It is the eviction path.")],
            vec![Item::assistant(
                "```json\n{\"name\": \"Cache eviction bug\"}\n```",
            )],
        ]);
        a.set_effort(Some("high".into())).unwrap();
        let (tx, _rx) = crate::event::channel();
        a.run("find the cache bug", &tx).await.unwrap();
        let history = a.state.items().to_vec();

        let id = a.inbox().push_action(Action::GenerateName);
        let (tx, rx) = crate::event::channel();
        assert!(!a.run_pending(&tx).await.unwrap());
        let finished = drain(rx)
            .into_iter()
            .find_map(|event| match event {
                Event::ActionFinished { action, result, .. } if action.id == id => Some(result),
                _ => None,
            })
            .unwrap();
        assert!(
            matches!(&finished, Ok(ActionOutcome::Name(Some(name))) if name == "Cache eviction bug"),
            "{finished:?}"
        );
        assert_eq!(
            store.0.lock().unwrap().0.as_deref(),
            Some("Cache eviction bug")
        );

        // Not the main prefix: same model and effort, but the naming system
        // prompt, no tools, and one user message with the bounded excerpt.
        assert_eq!(p.requests(), 2);
        assert_eq!(
            p.request(1),
            vec![Item::user(format!(
                "{NAME_PROMPT}\n\n{}\n\n<conversation>\n\
                 Human (message 1 of 1):\nfind the cache bug\n\n\
                 Assistant:\nIt is the eviction path.\n</conversation>",
                automatic_name::EXCERPT_INTRO
            ))]
        );
        assert_eq!(p.system(1), automatic_name::NAMING_SYSTEM);
        let models = p.models.lock().unwrap().clone();
        assert_eq!(models[0], models[1]);
        let efforts = p.efforts.lock().unwrap().clone();
        assert_eq!(efforts, vec![Some("high".into()), Some("high".into())]);
        let tools = p.tools.lock().unwrap().clone();
        assert!(!tools[0].is_empty());
        assert!(tools[1].is_empty(), "naming offered tools");
        let outputs = p.outputs.lock().unwrap().clone();
        assert_eq!(outputs[0], outputs[1]);
        assert_eq!(outputs[1], crate::provider::OutputOptions::default());

        assert_eq!(a.state.items(), history, "naming entered the conversation");
        let recorded = recorded.0.lock().unwrap().clone();
        assert_eq!(recorded.auxiliary.len(), 1);
        assert_eq!(recorded.auxiliary[0].purpose, "session_name");
        assert_eq!(
            recorded.usage.len(),
            2,
            "the naming call's usage was not accounted"
        );
    }

    #[tokio::test]
    async fn a_malformed_or_tool_calling_name_reply_saves_nothing() {
        for reply in [
            vec![Item::assistant("Cache eviction bug")],
            vec![Item::assistant("{\"name\": \"x\", \"why\": \"y\"}")],
            vec![Item::assistant("{\"name\": \"   \"}")],
            vec![call("c1", "ping", "{}")],
        ] {
            let (mut a, p, store, _) = named_agent(vec![vec![Item::assistant("ok")], reply]);
            let (tx, _rx) = crate::event::channel();
            a.run("hello", &tx).await.unwrap();
            let history = a.state.items().to_vec();
            assert!(a.generate_name(&tx).await.is_err());
            assert_eq!(store.0.lock().unwrap().0, None);
            assert_eq!(a.state.items(), history);
            assert_eq!(p.requests(), 2);
        }
    }

    #[tokio::test]
    async fn naming_an_empty_conversation_makes_no_request() {
        let (mut a, p, store, _) = named_agent(vec![]);
        let (tx, _rx) = crate::event::channel();
        let error = a.generate_name(&tx).await.unwrap_err();
        assert!(
            format!("{error}").contains("nothing to name yet"),
            "{error}"
        );
        assert_eq!(p.requests(), 0);
        assert_eq!(store.0.lock().unwrap().0, None);
    }
}
