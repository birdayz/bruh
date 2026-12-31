//! Engine-independent, capability-scoped coordination of nested operations.
//!
//! A coordinator receives a host owned by the invocation, never a mutable agent
//! or a registry. Implementations may interpret a language, but core does not.

pub(crate) mod activity;
mod facts;
mod handoffs;
pub mod validation;

pub(crate) use facts::{FactSettlement, MAX_PENDING, MAX_PENDING_BYTES};

pub(crate) use handoffs::Ending;
pub use handoffs::{Handoff, Handoffs, Release, Settle};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

/// MCP server and remote tool identity of an operation published by an MCP source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpTool {
    pub server: String,
    pub tool: String,
}

/// One operation advertised by the exact host supplied to an execution.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Operation {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// Absent means no structured output contract, not an arbitrary JSON claim.
    pub output_schema: Option<Value>,
    /// Present when this operation was published by an MCP server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpTool>,
}

/// What a host operation did, for its call's presentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEffect {
    Schedule(crate::tool::ScheduleChange),
    /// A message it sent to another session, with what came back when it
    /// awaited the answer.
    Message(crate::tool::MessageSent),
}

/// A nested tool failure with the original text. A shell command's own
/// nonzero exit is no failure for code: it is the call's value.
#[derive(Debug)]
pub struct CallError {
    pub message: String,
}

impl From<String> for CallError {
    fn from(message: String) -> Self {
        Self { message }
    }
}

#[async_trait]
pub trait Host: Send + Sync {
    /// Invocation-captured local session storage, not mutable frontend state.
    fn scratchpad(&self) -> Option<std::path::PathBuf> {
        None
    }
    fn operations(&self) -> Vec<Operation>;
    /// Capture mutable harness authority at the invocation boundary.
    fn snapshot(&self) -> Option<Arc<dyn Host>> {
        None
    }
    async fn call(&self, name: &str, args: Value) -> Result<Value, String>;
    /// [`Host::call`], and what the operation did that a frontend shows as a
    /// fact (a schedule it created, a message it sent), typed rather than read
    /// back from its value. A failed call may have done something too (a
    /// message sent whose awaited answer failed), so effects come either way.
    /// A host that wraps another delegates this, not just `call`.
    async fn call_with_effects(
        &self,
        name: &str,
        args: Value,
    ) -> (Result<Value, String>, Vec<HostEffect>) {
        (self.call(name, args).await, Vec::new())
    }
    /// Native nested tool execution can attach shell status provenance.
    /// Extension operations admitted by core use the message-only call contract.
    async fn call_with_details(&self, name: &str, args: Value) -> Result<Value, CallError> {
        self.call(name, args).await.map_err(CallError::from)
    }
    /// Run a child process with the authority of this invocation's `bash` tool.
    /// `api` names the guest API for the trace. `Err` means it was refused
    /// before anything started; a started process always yields `Ok`.
    async fn process(
        &self,
        api: &str,
        request: crate::process_run::Request,
    ) -> Result<crate::process_run::Output, String> {
        let _ = (api, request);
        Err("child processes are not available from this host".into())
    }
    /// A child process with streaming stdio, admitted as `process` is. `Err`
    /// means nothing was started for a reason of this host; the inner `Err`
    /// is the spawn's errno.
    async fn spawn(
        &self,
        api: &str,
        request: crate::process_run::Request,
        pipes: crate::process_run::Pipes,
    ) -> Result<Result<crate::process_run::Spawned, i32>, String> {
        let _ = (api, request, pipes);
        Err("child processes are not available from this host".into())
    }
    /// A filesystem operation, each named path admitted as the agent's `read`
    /// or `write` tool would be. See [`crate::fs_op`].
    async fn fs(
        &self,
        request: crate::fs_op::Request,
    ) -> Result<crate::fs_op::Response, crate::fs_op::Error> {
        let _ = request;
        Err(crate::fs_op::Error::Denied(
            "the filesystem is not available from this host".into(),
        ))
    }
    /// Values this execution's nested calls handed over to await outside the
    /// call, such as an agent's answer. See [`Handoffs`].
    fn handoffs(&self) -> Option<Handoffs> {
        None
    }
    /// Watch a path, admitted as reading it (see [`crate::fs_op::Watch`]).
    /// The watch stops when the handle is dropped.
    async fn watch(
        &self,
        path: std::path::PathBuf,
    ) -> Result<crate::fs_op::Watch, crate::fs_op::Error> {
        let _ = path;
        Err(crate::fs_op::Error::Denied(
            "the filesystem is not available from this host".into(),
        ))
    }
    /// The working directory relative paths in [`Host::fs`] resolve
    /// against: the agent's. `None` when the host has no filesystem.
    fn cwd(&self) -> Option<std::path::PathBuf> {
        None
    }
}

/// Optional executor capability. Coordinators cannot invoke other coordinators;
/// this restriction follows executor identity/capability, not a tool name.
#[async_trait]
pub trait Coordinator: Send + Sync {
    async fn execute(&self, args: Value, host: Arc<dyn Host>) -> Result<Value, String>;

    /// Optional foreground observation limit for background-capable coordinators.
    /// A handoff keeps the execution (including its original deadline) intact.
    fn background_after(&self, _args: &Value) -> Result<Option<std::time::Duration>, String> {
        Ok(None)
    }

    /// A pointer to the tools reachable only through this coordinator,
    /// appended to its own description: what exists and how to discover it,
    /// not a catalog. Core composes it; the coordinator owns its call syntax.
    /// Empty adds nothing.
    fn describe_nested(&self, operations: &[Operation]) -> String {
        format!(
            "{} more tools are callable only from inside this tool.",
            operations.len()
        )
    }

    /// What the model reads in place of the `{"result","error"}` envelope,
    /// and the value code that collects the call receives (`None` for a
    /// failure). `None` keeps the envelope. Ignored for a coordinator that
    /// declares an output schema. Renderers still see the envelope.
    fn model_text(&self, result: &Result<Value, String>) -> Option<(String, Option<Value>)> {
        let _ = result;
        None
    }
}

use crate::gate::{GateDecision, ToolGate, ToolGateCall};
use crate::inbox::Inbox;
use crate::tool::{CatalogSnapshot, Done, OmittedCalls, ToolCtx, ToolOut, WaitMode};
use std::path::PathBuf;
use std::sync::Mutex;

/// Metadata for the currently executing coordinator call, exposed via task-local
/// to nested harness operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallContext {
    pub call_id: String,
    pub foreground: bool,
}

tokio::task_local! {
    static CURRENT_CALL: (String, Option<tokio::sync::watch::Receiver<bool>>);
}

/// Active coordinator call context when running inside a nested host call.
pub fn current_call() -> Option<CallContext> {
    CURRENT_CALL
        .try_with(|(id, background)| CallContext {
            call_id: id.clone(),
            foreground: !background.as_ref().is_some_and(|rx| *rx.borrow()),
        })
        .ok()
}

/// Coalesced host-owned audit snapshots survive cancellation of the observer.
#[derive(Clone, Default)]
pub(crate) struct AuditQueue(
    Arc<Mutex<std::collections::BTreeMap<(u64, String), crate::session::ExecutionTrace>>>,
);
impl AuditQueue {
    fn reserve(&self, generation: u64, call_id: &str) -> bool {
        let mut queue = self.0.lock().unwrap();
        if queue.len() >= 128 {
            return false;
        }
        queue.insert(
            (generation, call_id.to_owned()),
            crate::session::ExecutionTrace {
                call_id: call_id.to_owned(),
                calls: Vec::new(),
                omitted: OmittedCalls::default(),
                presentation: None,
            },
        );
        true
    }
    pub(crate) fn drain(&self, generation: u64) -> Vec<crate::session::SessionRecord> {
        std::mem::take(&mut *self.0.lock().unwrap())
            .into_iter()
            .filter(|((owner, _), _)| *owner == generation)
            .map(|(_, trace)| crate::session::SessionRecord::Execution(trace))
            .collect()
    }
    pub(crate) fn remove(&self, generation: u64, call_id: &str) {
        self.0
            .lock()
            .unwrap()
            .remove(&(generation, call_id.to_owned()));
    }
}

/// Owned authority captured at the model-step boundary. No live registry lookup
/// is possible from this host.
#[derive(Clone)]
pub(crate) struct Invocation {
    pub call_id: String,
    pub audit: AuditQueue,
    pub catalog: CatalogSnapshot,
    pub gates: Vec<Arc<dyn ToolGate>>,
    pub cwd: PathBuf,
    pub inbox: Inbox,
    pub tasks: crate::task::Tasks,
    pub generation: u64,
    pub user_request: String,
    pub extension: Option<Arc<dyn Host>>,
    pub extension_operations: Vec<Operation>,
    /// The calling agent's journal, as its commands are told it. Entered
    /// wherever this invocation's work moves to a task that does not inherit
    /// it, as the process scope is.
    pub journal: crate::process::Journal,
    /// The coordinator execution this invocation's nested calls belong to:
    /// entered as [`Handoffs::current`] around each of them.
    pub handoffs: Option<Handoffs>,
    /// Where a foreground coordinator execution reports its nested calls as
    /// they start and settle ([`crate::event::Event::NestedCall`]).
    pub progress: Option<crate::event::EventTx>,
    /// Tracks the coordinator even when its foreground observer leaves.
    pub background: Option<tokio::sync::watch::Receiver<bool>>,
    /// Where its nested calls go as they settle, on their way to the
    /// journal's call log.
    pub calls: crate::call_log::CallQueue,
}

/// Calls itemized in the durable audit; later calls are only counted, so the
/// audit stays bounded however many calls an execution makes.
const TRACE_CALLS: usize = 128;
/// Argument/result excerpts across one execution's itemized calls.
const TRACE_BYTES: usize = 64 * 1024;
/// The result a call has that was still running when its execution ended.
pub(crate) const UNSETTLED: &str = "[uncertain: operation did not settle before execution ended]";

/// An execution's calls on their way to the call log (RFC 0036 § Every call,
/// recorded): each recorded as it settles, itemized or not. The records in
/// flight are the activity's ([`activity::Activity::log`]).
struct CallLogging {
    queue: crate::call_log::CallQueue,
    generation: u64,
    execution: String,
}

impl CallLogging {
    fn push(&self, call: crate::call_log::LoggedCall) {
        self.queue.push(self.generation, call);
    }
}

struct Collected {
    /// Settled children that still carry attachments or notes for the result,
    /// with the trace index of the itemized call that produced each.
    done: Vec<(Option<usize>, Done)>,
    /// Provisional takes carried by nested results, independently of attachments.
    taken_reply_keys: std::collections::BTreeSet<String>,
    /// Per-call diffs from non-local edit/write calls not covered by local Changes.
    remote_diffs: Vec<crate::tool::Diff>,
    trace: Vec<crate::tool::ExecutionCall>,
    trace_bytes: usize,
    omitted: OmittedCalls,
    /// The outer call ID and where its itemized calls are reported live.
    progress: Option<(
        String,
        crate::event::EventTx,
        tokio::sync::watch::Receiver<bool>,
    )>,
    /// Schedule changes, at most [`crate::tool::MAX_SCHEDULE_CHANGES`].
    schedules: Kept<crate::tool::ScheduleChange>,
    /// Skill loads, at most [`crate::tool::MAX_SKILL_LOADS`].
    skills: Kept<crate::tool::SkillLoad>,
    /// Messages sent, at most [`crate::tool::MAX_MESSAGES`].
    messages: Kept<crate::tool::MessageSent>,
    /// Where an awaited message's answer comes through: the tickets of the
    /// messages kept are watched there, so the execution can say what came
    /// back, and no others.
    handoffs: Option<Handoffs>,
    /// What the calls amount to, folded in as each settles.
    activity: activity::Activity,
    /// Where every call is recorded; `None` for a proposal never published.
    log: Option<CallLogging>,
}

/// What calls reported, kept by the order the audit gave the calls: at most
/// `limit` of them, the earliest by that order among those settled so far.
/// One displaced or never kept is counted, not held, so memory stays bounded
/// however many a script makes.
struct Kept<T> {
    limit: usize,
    held: Vec<((u64, usize), T)>,
    omitted: usize,
}

impl<T> Kept<T> {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            held: Vec::new(),
            omitted: 0,
        }
    }

    /// Returns what is no longer held: items not kept and those displaced.
    fn keep(&mut self, ordinal: u64, items: Vec<T>, omitted: usize) -> Vec<T> {
        self.omitted += omitted;
        let mut dropped = Vec::new();
        for (i, item) in items.into_iter().enumerate() {
            let key = (ordinal, i);
            if self.held.len() < self.limit {
                self.held.push((key, item));
                continue;
            }
            self.omitted += 1;
            let latest = (0..self.held.len())
                .max_by_key(|&j| self.held[j].0)
                .expect("full");
            if key < self.held[latest].0 {
                let (_, displaced) = std::mem::replace(&mut self.held[latest], (key, item));
                dropped.push(displaced);
            } else {
                dropped.push(item);
            }
        }
        dropped
    }

    /// The kept items in call order, and how many were not kept.
    fn take(&mut self) -> (Vec<T>, usize) {
        let mut held = std::mem::take(&mut self.held);
        held.sort_by_key(|(key, _)| *key);
        (
            held.into_iter().map(|(_, item)| item).collect(),
            std::mem::take(&mut self.omitted),
        )
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.held.len()
    }
}

impl Default for Collected {
    fn default() -> Self {
        Self {
            done: Vec::new(),
            taken_reply_keys: Default::default(),
            remote_diffs: Vec::new(),
            trace: Vec::new(),
            trace_bytes: 0,
            omitted: OmittedCalls::default(),
            progress: None,
            schedules: Kept::new(crate::tool::MAX_SCHEDULE_CHANGES),
            skills: Kept::new(crate::tool::MAX_SKILL_LOADS),
            messages: Kept::new(crate::tool::MAX_MESSAGES),
            handoffs: None,
            activity: activity::Activity::default(),
            log: None,
        }
    }
}

impl Collected {
    /// Keeps what a settled call reported, by its place in the audit's order.
    fn keep_effects(&mut self, ordinal: u64, done: &mut Done) {
        if !done.is_error {
            self.taken_reply_keys.extend(std::mem::take(&mut done.taken_reply_keys));
        }
        let (schedules, schedules_omitted) = done.take_schedules();
        self.schedules.keep(ordinal, schedules, schedules_omitted);
        let (skills, skills_omitted) = done.take_skills();
        self.skills.keep(ordinal, skills, skills_omitted);
        let (messages, messages_omitted) = done.take_messages();
        if let Some(handoffs) = &self.handoffs {
            for ticket in messages.iter().filter_map(|m| m.handoff) {
                handoffs.watch(ticket);
            }
        }
        let dropped = self.messages.keep(ordinal, messages, messages_omitted);
        if let Some(handoffs) = &self.handoffs {
            for ticket in dropped.iter().filter_map(|m| m.handoff) {
                handoffs.unwatch(ticket);
            }
        }
    }

    /// The messages kept, in call order, each awaited one with what its
    /// handoff came to if the execution took it; and how many were not kept.
    fn take_messages(&mut self) -> (Vec<crate::tool::MessageSent>, usize) {
        let (mut messages, omitted) = self.messages.take();
        for message in &mut messages {
            let Some(ticket) = message.handoff.take() else {
                continue;
            };
            if let Some(outcome) = self.handoffs.as_ref().and_then(|h| h.take_outcome(ticket)) {
                message.outcome = Some(outcome);
            }
        }
        (messages, omitted)
    }
}

/// Where one admitted call is recorded.
#[derive(Clone, Copy)]
enum Traced {
    Itemized(usize, std::time::Instant),
    /// Past the itemized prefix, with its place in the audit's order.
    Counted(u64),
}

impl Traced {
    /// The call's place among all the execution's calls; an itemized call's
    /// index is its place, since the itemized calls are the first ones.
    fn ordinal(self) -> u64 {
        match self {
            Traced::Itemized(index, _) => index as u64,
            Traced::Counted(ordinal) => ordinal,
        }
    }
}

struct InvocationHost {
    invocation: Invocation,
    /// `true` once the execution is in the background (handed off, or started
    /// there): the calls it awaits then hold no foreground permit.
    handoff: tokio::sync::watch::Receiver<bool>,
    collected: Arc<Mutex<Collected>>,
    /// The owning agent's process scope, captured where the execution runs:
    /// host calls arrive on tasks that do not inherit it.
    scope: std::sync::OnceLock<crate::process::Scope>,
    /// Files this execution opened; they close with it.
    files: crate::fs_op::Files,
    /// Files it may have changed, as they were before; diffed at its end.
    changes: Mutex<crate::fs_op::changes::Changes>,
}

impl Collected {
    fn settle(&mut self, traced: Traced, result: &str, is_error: bool, computer: Option<String>) {
        let logged = self
            .activity
            .settle(traced.ordinal(), result, is_error, computer.clone());
        if let (Some(log), Some(call)) = (&self.log, logged) {
            log.push(call);
        }
        match traced {
            Traced::Counted(_) => {
                if !is_error {
                    self.omitted.failed -= 1;
                }
            }
            Traced::Itemized(index, started) => {
                let result = excerpt(
                    result,
                    4096.min(TRACE_BYTES.saturating_sub(self.trace_bytes)),
                );
                self.trace_bytes += result.len();
                let elapsed = started.elapsed();
                if let Some(call) = self.trace.get_mut(index) {
                    call.result = result;
                    call.is_error = is_error;
                    call.computer = computer;
                    call.elapsed_ms = Some(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
                    self.report(
                        index,
                        crate::event::NestedState::Finished {
                            is_error,
                            elapsed: Some(elapsed),
                        },
                    );
                }
            }
        }
    }
}

impl Collected {
    fn report(&self, index: usize, state: crate::event::NestedState) {
        let (Some((id, tx, background)), Some(call)) = (&self.progress, self.trace.get(index))
        else {
            return;
        };
        if *background.borrow() {
            return;
        }
        let _ = tx.send(crate::event::Event::NestedCall {
            id: id.clone(),
            index,
            name: call.name.clone(),
            args: call.arguments.clone(),
            state,
        });
    }
}

impl InvocationHost {
    fn native_trace(&self, traced: Traced, ordinal: u64) -> facts::NativeTrace {
        facts::NativeTrace {
            ordinal,
            audit: self.invocation.audit.clone(),
            generation: self.invocation.generation,
            call_id: self.invocation.call_id.clone(),
            collected: self.collected.clone(),
            traced,
            settled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn publish_audit(
        &self,
        calls: &[crate::tool::ExecutionCall],
        omitted: OmittedCalls,
        presentation: Option<crate::tool::ToolPresentation>,
    ) {
        let key = (self.invocation.generation, self.invocation.call_id.clone());
        self.invocation.audit.0.lock().unwrap().insert(
            key,
            crate::session::ExecutionTrace {
                call_id: self.invocation.call_id.clone(),
                calls: calls.to_vec(),
                omitted,
                presentation,
            },
        );
    }

    /// Update only the counts: copying an unchanged itemized trace for every
    /// counted call would make a long script quadratic.
    fn publish_omitted(&self, omitted: OmittedCalls) {
        let key = (self.invocation.generation, self.invocation.call_id.clone());
        if let Some(trace) = self.invocation.audit.0.lock().unwrap().get_mut(&key) {
            trace.omitted = omitted;
        }
    }

    /// Record an admitted call as uncertain until it settles.
    fn begin(&self, name: &str, arguments: &str) -> Traced {
        self.begin_ordered(name, arguments).0
    }

    /// [`Self::begin`], and the call's place among all this execution's calls
    /// as the audit orders them, itemized or counted.
    fn begin_ordered(&self, name: &str, arguments: &str) -> (Traced, u64) {
        self.begin_classified(name, arguments, activity::classify(name, arguments))
    }

    /// [`Self::begin_ordered`] for a call already classified, from its full
    /// arguments (the audit keeps excerpts only).
    fn begin_classified(
        &self,
        name: &str,
        arguments: &str,
        classified: activity::Classified,
    ) -> (Traced, u64) {
        let mut collected = self.collected.lock().unwrap();
        // Calls the audit has recorded, itemized or counted: this one's place.
        let ordinal = (collected.trace.len() + collected.omitted.calls) as u64;
        let logged = collected.log.as_ref().map(|log| {
            crate::call_log::LoggedCall::admitted(&log.execution, ordinal, name, arguments)
        });
        if collected.trace.len() >= TRACE_CALLS {
            collected.omitted.calls += 1;
            collected.omitted.failed += 1;
            collected.activity.begin(ordinal, None, classified);
            if let Some(call) = logged {
                collected.activity.log(ordinal, call);
            }
            self.publish_omitted(collected.omitted);
            return (Traced::Counted(ordinal), ordinal);
        }
        let index = collected.trace.len();
        collected.activity.begin(ordinal, Some(index), classified);
        if let Some(call) = logged {
            collected.activity.log(ordinal, call);
        }
        let arguments = excerpt(
            arguments,
            2048.min(TRACE_BYTES.saturating_sub(collected.trace_bytes)),
        );
        collected.trace_bytes += arguments.len();
        collected.trace.push(crate::tool::ExecutionCall {
            name: name.into(),
            arguments,
            result: UNSETTLED.into(),
            is_error: true,
            computer: None,
            elapsed_ms: None,
            images: 0,
        });
        self.publish_audit(&collected.trace, collected.omitted, None);
        collected.report(index, crate::event::NestedState::Started);
        (Traced::Itemized(index, std::time::Instant::now()), ordinal)
    }

    fn settle(&self, traced: Traced, result: &str, is_error: bool, computer: Option<String>) {
        let mut collected = self.collected.lock().unwrap();
        collected.settle(traced, result, is_error, computer);
        match traced {
            Traced::Counted(_) => self.publish_omitted(collected.omitted),
            Traced::Itemized(..) => self.publish_audit(&collected.trace, collected.omitted, None),
        }
    }
}

impl Invocation {
    pub(crate) async fn admit(&self, name: &str, args: &str, nested: bool) -> ToolOut {
        self.admit_with_trace(name, args, nested, None, None).await
    }

    async fn admit_with_trace(
        &self,
        name: &str,
        args: &str,
        nested: bool,
        native_trace: Option<facts::NativeTrace>,
        changes: Option<&Mutex<crate::fs_op::changes::Changes>>,
    ) -> ToolOut {
        if self.generation != self.inbox.generation() {
            return rejected("session changed");
        }
        let parsed: Value = if args.trim().is_empty() {
            serde_json::json!({})
        } else {
            match serde_json::from_str(args) {
                Ok(value) => value,
                Err(error) => return rejected(format!("arguments are not valid JSON: {error}")),
            }
        };
        let tool = self.catalog.get(name);
        let extension_operation = self
            .extension_operations
            .iter()
            .find(|operation| operation.name == name);
        if tool.is_none() && (!nested || extension_operation.is_none()) {
            return rejected(format!("unknown tool `{name}`"));
        }
        if !nested && let Some(coordinators) = self.catalog.nested_only(name) {
            let carriers = coordinators
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(" or ");
            return rejected(format!(
                "`{name}` is not a direct tool; call it from inside {carriers}"
            ));
        }
        if nested
            && tool
                .as_ref()
                .is_some_and(|tool| tool.coordinator().is_some() || !tool.supports_nested())
        {
            return rejected("this executor does not permit nested invocation");
        }
        if nested {
            let validated = if tool.is_some() {
                self.catalog.validate_arguments(name, &parsed)
            } else {
                validation::validate(
                    &extension_operation.expect("known operation").input_schema,
                    &parsed,
                )
            };
            if let Err(error) = validated {
                return rejected(format!("invalid arguments: {error}"));
            }
        }
        if tool.is_some() {
            if let Err(error) = self.catalog.validate_output_contract(name) {
                return rejected(format!("invalid output contract: {error}"));
            }
        } else if let Some(schema) =
            extension_operation.and_then(|operation| operation.output_schema.as_ref())
            && let Err(error) = validation::Validator::new(schema)
        {
            return rejected(format!("invalid output contract: {error}"));
        }
        let call = ToolGateCall {
            user_request: self.user_request.clone(),
            project_dir: self.cwd.clone(),
            name: name.to_owned(),
            args: args.to_owned(),
        };
        for gate in &self.gates {
            let reason = match gate.check(&call).await {
                Ok(GateDecision::Allow) => continue,
                Ok(GateDecision::Deny { reason }) => reason,
                Err(error) => format!(
                    "tool classifier failed: {}",
                    crate::diagnostics::model_error(&error)
                ),
            };
            let mut done = Done::err(format!("tool call blocked: {reason}"));
            done.synthetic = Some(crate::item::Synthetic::NeverRan);
            return ToolOut::Done(done);
        }
        if self.generation != self.inbox.generation() {
            return rejected("session changed");
        }
        if let Some(tool) = tool.as_ref()
            && let Some(coordinator) = tool.coordinator()
        {
            // Inline-only coordinators never acquire handoff permission.
            let interactive = self.catalog.asyncness(name) == Some(crate::tool::Async::Sometimes);
            let yield_after = if interactive {
                match coordinator.background_after(&parsed) {
                    Ok(after) => after,
                    Err(error) => return rejected(error),
                }
            } else {
                None
            };
            if !self.audit.reserve(self.generation, &self.call_id) {
                return rejected("execution audit queue is full; wait for the next agent boundary");
            }
            let tool = tool.clone();
            let catalog = self.catalog.clone();
            let name = name.to_owned();
            let background = parsed
                .get(crate::tool::BACKGROUND_ARG)
                .and_then(Value::as_bool)
                == Some(true);
            let started = tokio::time::Instant::now();
            let handoffs = Handoffs::new();
            // `tx` signals the handoff of this execution; its nested calls watch it.
            let (tx, handed_off) = tokio::sync::watch::channel(background);
            let host = Arc::new(InvocationHost {
                handoff: handed_off.clone(),
                invocation: Invocation {
                    handoffs: Some(handoffs.clone()),
                    background: Some(handed_off.clone()),
                    ..self.clone()
                },
                collected: Arc::new(Mutex::new(Collected {
                    progress: (!background)
                        .then(|| {
                            self.progress
                                .clone()
                                .map(|tx| (self.call_id.clone(), tx, handed_off))
                        })
                        .flatten(),
                    handoffs: Some(handoffs.clone()),
                    log: Some(CallLogging {
                        queue: self.calls.clone(),
                        generation: self.generation,
                        execution: self.call_id.clone(),
                    }),
                    ..Collected::default()
                })),
                files: crate::fs_op::Files::default(),
                changes: Mutex::default(),
                scope: std::sync::OnceLock::new(),
            });
            // The whole execution, not each host await, owns the detachable task.
            let ending = Some(Ending::new(handoffs.clone()));
            let work = async move {
                let _ = host.scope.set(crate::process::Scope::current());
                // Its call log starts afresh: a call id can repeat, and an
                // earlier script's calls under it must not mix with these.
                let (calls, generation, id) = (
                    host.invocation.calls.clone(),
                    host.invocation.generation,
                    host.invocation.call_id.clone(),
                );
                let _ = tokio::task::spawn_blocking(move || calls.begin(generation, &id)).await;
                let result = tool
                    .coordinator()
                    .expect("coordinator capability")
                    .execute(parsed.clone(), host.clone())
                    .await;
                // The coordinator may already have returned its rich error
                // envelope (including script logs) for this limit.
                let result = result.and_then(|value| match handoffs.limit_error() {
                    Some(error) => Err(error.to_owned()),
                    None => Ok(value),
                });
                handoffs.close_for_result();
                if result.is_err() {
                    host.invocation.inbox.cancel_switch_by_call(
                        host.invocation.generation,
                        &host.invocation.call_id,
                    );
                }
                let declared = catalog.output_schema(&name).is_some();
                let model_text = (!declared)
                    .then(|| {
                        tool.coordinator()
                            .expect("coordinator capability")
                            .model_text(&result)
                    })
                    .flatten();
                let mut collected = host.collected.lock().unwrap();
                let (value, error) = match result {
                    Ok(value) => (value, None),
                    Err(error) => (Value::Null, Some(error)),
                };
                let envelope = serde_json::json!({"result":value,"error":error});
                let mut done = if catalog.output_schema(&name).is_some() {
                    Done::json(envelope)
                } else {
                    // Legacy coordinators retain their honest text envelope.
                    Done::ok(envelope.to_string())
                };
                done.is_error = error.is_some();
                done.execution_trace = std::mem::take(&mut collected.trace);
                done.execution_omitted = collected.omitted;
                // Calls may settle out of order; attachments keep call order,
                // with counted calls' after every itemized one.
                collected
                    .done
                    .sort_by_key(|(index, _)| index.unwrap_or(usize::MAX));
                let mut commits = Vec::new();
                let mut pushes = Vec::new();
                let mut tests = Vec::new();
                for (_, child) in &mut collected.done {
                    done.images.append(&mut child.images);
                    done.metadata.notes.append(&mut child.metadata.notes);
                    commits.extend(child.take_commits());
                    pushes.extend(child.take_pushes());
                    tests.extend(child.take_tests());
                }
                let (schedules, schedules_omitted) = collected.schedules.take();
                let (skills, skills_omitted) = collected.skills.take();
                let (messages, messages_omitted) = collected.take_messages();
                // Calls still running are recorded as such, and what is
                // pending goes to the log.
                let unsettled = collected.activity.unsettled();
                if let Some(log) = &collected.log {
                    for call in unsettled {
                        log.push(call);
                    }
                    log.queue.flush_soon();
                }
                let activity = collected.activity.finish();
                done = done
                    .with_commits(commits)
                    .with_pushes(pushes)
                    .with_tests(tests)
                    .with_schedules(schedules, schedules_omitted)
                    .with_skills(skills, skills_omitted)
                    .with_messages(messages, messages_omitted)
                    .with_activity(activity);
                collected.done.clear();
                let mut done = validate_done(done, &catalog, &name);
                if !done.is_error {
                    collected.taken_reply_keys.extend(handoffs.durable_reply_keys());
                    done.taken_reply_keys = std::mem::take(&mut collected.taken_reply_keys).into_iter().collect();
                }
                let mut diffs = host.changes.lock().unwrap().diffs(&host.invocation.cwd);
                for diff in collected.remote_diffs.drain(..) {
                    if diffs.len() >= 64 {
                        break;
                    }
                    diffs.push(diff);
                }
                done.set_file_changes(diffs);
                if let Some(renderer) = tool.renderer() {
                    done.presentation = renderer
                        .render(&parsed, &done)
                        .map(crate::tool::ToolPresentation::bounded);
                }
                if let Some((text, value)) = model_text
                    // A result that broke its contract keeps that error.
                    && (value.is_none() || !done.is_error)
                {
                    done.text = text;
                    done.output_kind = crate::tool::OutputKind::Text;
                    done.value = value.map(Box::new);
                }
                host.publish_audit(
                    &done.execution_trace,
                    done.execution_omitted,
                    done.presentation.clone(),
                );
                done
            };
            return ToolOut::coordinate(
                started,
                background,
                interactive,
                yield_after,
                ending,
                tx,
                work,
            );
        }
        let ctx = ToolCtx {
            cwd: self.cwd.clone(),
        };
        if nested
            && let Some(changes) = changes
            && matches!(name, "edit" | "write")
            && parsed.get("computer").is_none()
            && tool
                .as_ref()
                .and_then(|tool| tool.files())
                .is_some_and(|fs| fs.uses_local_paths())
            && let Some(path) = parsed.get("path").and_then(Value::as_str)
        {
            let resolved = std::path::Path::new(path);
            let target = if resolved.is_absolute() {
                resolved.to_path_buf()
            } else {
                self.cwd.join(resolved)
            };
            changes.lock().unwrap().keep(target);
        }
        let extension = self.extension.clone();
        let output_schema =
            extension_operation.and_then(|operation| operation.output_schema.clone());
        let name = name.to_owned();
        let catalog = self.catalog.clone();
        let failure_name = name.clone();
        // A nested call can hand values to the execution it belongs to.
        let handoffs = self.handoffs.clone();
        let inbox = self.inbox.clone();
        let self_call_id = self.call_id.clone();
        let self_background = self.background.clone();
        // A process the tool starts while it runs belongs to the agent's
        // scope, as one started by the work it hands back does.
        let scope = self.tasks.scope().clone();
        let Some(tracked) = self.tasks.track(scope.enter(self.journal.clone().enter(Handoffs::enter(
            handoffs,
            async move {
                if let Some(tool) = tool {
                    match tool.run(parsed.clone(), &ctx).await {
                        ToolOut::Done(done) => {
                            let mut done = validate_done(done, &catalog, &name);
                            if let Some(renderer) = tool.renderer() {
                                done.presentation = renderer
                                    .render(&parsed, &done)
                                    .map(crate::tool::ToolPresentation::bounded);
                            }
                            // Accepting facts settles the call: what it did
                            // goes to its activity first.
                            if let Some(trace) = &native_trace {
                                trace.effects(&done);
                            }
                            if nested && !done.records.is_empty() {
                                done = match &native_trace {
                                    Some(trace) => {
                                        trace
                                            .accept(
                                                done,
                                                &inbox,
                                                catalog.output_schema(&name).is_some(),
                                            )
                                            .await
                                    }
                                    None => Done::err(
                                        "native fact settlement requires an owned nested call",
                                    ),
                                };
                            }
                            ToolOut::Done(done)
                        }
                        ToolOut::Deferred(work) => {
                            ToolOut::Deferred(work.map(move |done| async move {
                                let mut done = validate_done(done, &catalog, &name);
                                // Collection has no access to the original schema. Preserve
                                // declared text before the collector adds its duration or
                                // tries to interpret undeclared text as JSON.
                                if !done.is_error
                                    && done.value.is_none()
                                    && done.output_kind == crate::tool::OutputKind::Text
                                    && catalog.output_schema(&name).is_some()
                                {
                                    done.value = done.code_value(true).ok().map(Box::new);
                                }
                                if let Some(renderer) = tool.renderer() {
                                    done.presentation = renderer
                                        .render(&parsed, &done)
                                        .map(crate::tool::ToolPresentation::bounded);
                                }
                                done
                            }))
                        }
                    }
                } else {
                    let call_cx = (self_call_id, self_background);
                    let (result, effects) = CURRENT_CALL
                        .scope(
                            call_cx,
                            extension
                                .expect("validated extension")
                                .call_with_effects(&name, parsed),
                        )
                        .await;
                    let (mut schedules, mut messages) = (Vec::new(), Vec::new());
                    for effect in effects {
                        match effect {
                            HostEffect::Schedule(change) => schedules.push(change),
                            HostEffect::Message(message) => messages.push(message),
                        }
                    }
                    // A failure may have done something (a message sent whose
                    // answer failed); a host that broke its own contract is
                    // not believed about anything.
                    let done = match result {
                        Ok(value) => match output_schema
                            .map(|schema| validation::validate(&schema, &value))
                        {
                            Some(Err(error)) => {
                                return ToolOut::err(format!("invalid host output: {error}"));
                            }
                            _ => Done::json(value),
                        },
                        Err(error) => Done::err(error),
                    };
                    ToolOut::Done(done.with_schedules(schedules, 0).with_messages(messages, 0))
                }
            },
        )))) else {
            return ToolOut::err(format!("tool `{failure_name}` was cancelled"));
        };
        let handle = tokio::spawn(tracked);
        let mut owned = Abort(handle);
        match (&mut owned.0).await {
            Ok(out) => out.value,
            Err(error) if error.is_panic() => {
                ToolOut::err(format!("tool `{failure_name}` panicked"))
            }
            Err(_) => ToolOut::err(format!("tool `{failure_name}` was cancelled")),
        }
    }
}

impl Invocation {
    /// Admit each path `request` names (including resolved symlink targets) as
    /// the tool it amounts to — `read` or `write` — then run it through that
    /// tool's filesystem. Handle mutations (`fchmod`, `fchown`, `futimes`,
    /// `ftruncate`) require `write` authority and admit read-only handles as
    /// `write`; other operations on an open handle were admitted when it was
    /// opened.
    async fn admit_fs(
        &self,
        request: crate::fs_op::Request,
        files: &crate::fs_op::Files,
        changes: &Mutex<crate::fs_op::changes::Changes>,
    ) -> Result<crate::fs_op::Response, crate::fs_op::Error> {
        use crate::fs_op::Error;
        let denied = |reason: String| Err(Error::Denied(reason));
        let (tool, runner) = self.admit_fs_paths(&request, Some(files)).await?;
        let ctx = ToolCtx {
            cwd: self.cwd.clone(),
        };
        // Only a genuinely local filesystem may snapshot controller paths.
        // A remote/rejecting route must not read a same-named local or SSHFS
        // file merely to present a diff for an operation it cannot perform.
        if tool.files().is_some_and(|fs| fs.uses_local_paths()) {
            for path in request.changes() {
                changes.lock().unwrap().keep(self.cwd.join(path));
            }
        }
        let files = files.clone();
        let Some(tracked) = self.tasks.track(async move {
            match tool.files() {
                Some(fs) => fs.run(request, &ctx, &files).await,
                None => Err(Error::Denied(format!(
                    "this agent's {runner} tool cannot serve filesystem operations"
                ))),
            }
        }) else {
            return denied("filesystem operation was cancelled".into());
        };
        let mut owned = Abort(tokio::spawn(tracked));
        match (&mut owned.0).await {
            Ok(result) => result.value,
            Err(error) if error.is_panic() => denied("filesystem operation panicked".into()),
            Err(_) => denied("filesystem operation was cancelled".into()),
        }
    }

    /// Watch a path under the agent's `read` authority: admitted as reading
    /// it, watched by that tool's filesystem until the handle is dropped.
    async fn admit_watch(
        &self,
        path: std::path::PathBuf,
    ) -> Result<crate::fs_op::Watch, crate::fs_op::Error> {
        let request = crate::fs_op::Request::Watch { path: path.clone() };
        let (tool, runner) = self.admit_fs_paths(&request, None).await?;
        let ctx = ToolCtx {
            cwd: self.cwd.clone(),
        };
        match tool.files() {
            Some(fs) => fs.watch(path, &ctx).await,
            None => Err(crate::fs_op::Error::Denied(format!(
                "this agent's {runner} tool cannot serve filesystem operations"
            ))),
        }
    }

    /// Admit each path `request` names as the tool it amounts to; the tool
    /// that runs it, and that tool's name.
    async fn admit_fs_paths(
        &self,
        request: &crate::fs_op::Request,
        files: Option<&crate::fs_op::Files>,
    ) -> Result<(Arc<dyn crate::tool::Tool>, &'static str), crate::fs_op::Error> {
        use crate::fs_op::{Access, Error};
        let denied = |reason: String| Err(Error::Denied(reason));
        if self.generation != self.inbox.generation() {
            return denied("session changed".into());
        }
        let mut admissions: Vec<(Access, std::path::PathBuf)> = request
            .admissions()
            .into_iter()
            .map(|(access, path)| (access, path.to_path_buf()))
            .collect();
        if let crate::fs_op::Request::Symlink { target, path } = request {
            let resolved = resolve_symlink_target(target, path, &self.cwd);
            let link_abs = normalize_path(&self.cwd.join(path));
            if resolved != link_abs {
                admissions.push((Access::Write, resolved));
            }
        }
        let mutating_fd = mutating_fd(request);
        if let Some(fd) = mutating_fd
            && let Some((path, false)) = files.and_then(|files| files.meta(fd))
        {
            admissions.push((Access::Write, path));
        }
        // Read/write/stat on an open handle run where `read` would run them;
        // handle mutations (`fchmod`, `fchown`, `futimes`, `ftruncate`)
        // require `write` authority and admit read-only handles as `write`.
        let runner = if mutating_fd.is_some()
            || admissions
                .iter()
                .any(|(access, _)| *access == Access::Write)
        {
            "write"
        } else {
            "read"
        };
        for (access, path) in &admissions {
            let name = match access {
                Access::Read => "read",
                Access::Write => "write",
            };
            let Some(tool) = self.catalog.get(name) else {
                return denied(format!(
                    "{} files requires the {name} tool, which this agent is not allowed to use",
                    if *access == Access::Read {
                        "reading"
                    } else {
                        "changing"
                    },
                ));
            };
            if tool.coordinator().is_some() || !tool.supports_nested() || tool.files().is_none() {
                return denied(format!(
                    "this agent's {name} tool cannot serve filesystem operations"
                ));
            }
            let call = ToolGateCall {
                user_request: self.user_request.clone(),
                project_dir: self.cwd.clone(),
                name: name.into(),
                args: fs_arguments(request, path, &self.cwd).to_string(),
            };
            for gate in &self.gates {
                let reason = match gate.check(&call).await {
                    Ok(GateDecision::Allow) => continue,
                    Ok(GateDecision::Deny { reason }) => reason,
                    Err(error) => format!(
                        "tool classifier failed: {}",
                        crate::diagnostics::model_error(&error)
                    ),
                };
                return denied(format!("tool call blocked: {reason}"));
            }
        }
        if self.generation != self.inbox.generation() {
            return denied("session changed".into());
        }
        let Some(tool) = self.catalog.get(runner) else {
            return denied(format!(
                "files require the {runner} tool, which this agent is not allowed to use"
            ));
        };
        Ok((tool, runner))
    }

    /// Admit `request` as the agent's `bash` would be: the tool exists and can
    /// run structured processes, gates allow the rendered command, and the
    /// session is still the one that started the work.
    async fn admit_bash(
        &self,
        request: &crate::process_run::Request,
    ) -> Result<Arc<dyn crate::tool::Tool>, String> {
        if self.generation != self.inbox.generation() {
            return Err("session changed".into());
        }
        let Some(tool) = self.catalog.get("bash") else {
            return Err(
                "child processes require the bash tool, which this agent is not allowed to use"
                    .into(),
            );
        };
        if tool.coordinator().is_some() || !tool.supports_nested() || tool.process().is_none() {
            return Err("this agent's bash tool cannot run structured child processes".into());
        }
        let call = ToolGateCall {
            user_request: self.user_request.clone(),
            project_dir: self.cwd.clone(),
            name: "bash".into(),
            args: process_arguments(request).to_string(),
        };
        for gate in &self.gates {
            let reason = match gate.check(&call).await {
                Ok(GateDecision::Allow) => continue,
                Ok(GateDecision::Deny { reason }) => reason,
                Err(error) => format!(
                    "tool classifier failed: {}",
                    crate::diagnostics::model_error(&error)
                ),
            };
            return Err(format!("tool call blocked: {reason}"));
        }
        if self.generation != self.inbox.generation() {
            return Err("session changed".into());
        }
        Ok(tool)
    }

    /// Start a streaming child under the agent's `bash` authority, in the
    /// owning agent's process scope. The child dies with the returned handle.
    async fn admit_spawn(
        &self,
        request: crate::process_run::Request,
        pipes: crate::process_run::Pipes,
        scope: crate::process::Scope,
    ) -> Result<Result<crate::process_run::Spawned, i32>, String> {
        let tool = self.admit_bash(&request).await?;
        let ctx = ToolCtx {
            cwd: self.cwd.clone(),
        };
        let journal = self.journal.clone();
        scope
            .enter(journal.enter(async move {
                tool.process()
                    .expect("checked process capability")
                    .spawn_process(request, pipes, &ctx)
                    .await
            }))
            .await
    }

    /// Admit a structured child process exactly as a nested `bash` call: the
    /// pinned catalog must grant `bash`, and gates judge the command line core
    /// renders from the request, never one the guest supplied.
    async fn admit_process(
        &self,
        request: crate::process_run::Request,
        scope: crate::process::Scope,
    ) -> Result<crate::process_run::Output, String> {
        let tool = self.admit_bash(&request).await?;
        let ctx = ToolCtx {
            cwd: self.cwd.clone(),
        };
        // Owned like any nested leaf: dropping the host call aborts the task,
        // and the runner's process group dies with it.
        let journal = self.journal.clone();
        let Some(tracked) = self.tasks.track(scope.enter(journal.enter(async move {
            tool.process()
                .expect("checked process capability")
                .run_process(request, &ctx)
                .await
        }))) else {
            return Err("child process was cancelled".into());
        };
        let handle = tokio::spawn(tracked);
        let mut owned = Abort(handle);
        match (&mut owned.0).await {
            Ok(result) => result.value,
            Err(error) if error.is_panic() => Err("bash process runner panicked".into()),
            Err(_) => Err("child process was cancelled".into()),
        }
    }
}

/// Whether `request` changes a file: it names a path to write, mutates a
/// handle, or works on a handle opened for writing (a write's `close` belongs
/// to the write).
fn fs_writes(request: &crate::fs_op::Request, files: &crate::fs_op::Files) -> bool {
    use crate::fs_op::Request::*;
    if mutating_fd(request).is_some()
        || request
            .admissions()
            .iter()
            .any(|(access, _)| *access == crate::fs_op::Access::Write)
    {
        return true;
    }
    match request {
        Dup { fd }
        | Close { fd }
        | Read { fd, .. }
        | Write { fd, .. }
        | Fstat { fd, .. }
        | Fsync { fd, .. } => files.meta(*fd).is_some_and(|(_, write)| write),
        _ => false,
    }
}

fn mutating_fd(request: &crate::fs_op::Request) -> Option<u64> {
    use crate::fs_op::Request::*;
    match request {
        Fchmod { fd, .. } | Fchown { fd, .. } | Futimes { fd, .. } | Ftruncate { fd, .. } => {
            Some(*fd)
        }
        _ => None,
    }
}

pub(crate) fn normalize_path(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_symlink_target(
    target: &std::path::Path,
    link: &std::path::Path,
    cwd: &std::path::Path,
) -> std::path::PathBuf {
    if target.is_absolute() {
        normalize_path(target)
    } else {
        let link_abs = cwd.join(link);
        let base = link_abs.parent().unwrap_or(cwd);
        normalize_path(&base.join(target))
    }
}

/// What gates and the trace see for a filesystem operation on `path`: the
/// absolute path, the operation, and the other path it names.
fn fs_arguments(
    request: &crate::fs_op::Request,
    path: &std::path::Path,
    cwd: &std::path::Path,
) -> Value {
    let mut args = serde_json::json!({
        "path": cwd.join(path).to_string_lossy(),
        "fs": request.syscall(),
    });
    if let crate::fs_op::Request::Symlink { target, path: link } = request {
        let link_abs = normalize_path(&cwd.join(link));
        let target_abs = resolve_symlink_target(target, link, cwd);
        let path_abs = normalize_path(&cwd.join(path));
        let other = if path_abs == link_abs {
            target_abs
        } else {
            link_abs
        };
        args["other_path"] = serde_json::json!(other.to_string_lossy());
    } else if let Some(other) = request
        .admissions()
        .iter()
        .map(|(_, other)| *other)
        .find(|other| *other != path)
    {
        args["other_path"] = serde_json::json!(cwd.join(other).to_string_lossy());
    }
    args
}

/// What gates and the trace see: the `bash` arguments this request is
/// equivalent to.
fn process_arguments(request: &crate::process_run::Request) -> Value {
    let mut args = serde_json::json!({"command": request.command_line()});
    if let Some(timeout) = request.timeout {
        args["timeout_ms"] =
            serde_json::json!(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX));
    }
    args
}

struct Abort<T>(tokio::task::JoinHandle<T>);
impl<T> Drop for Abort<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A declared output schema describes success values only; a failure's body is
/// checked for its encoding, never against the schema.
fn validate_done(mut done: Done, catalog: &CatalogSnapshot, name: &str) -> Done {
    let checked = if done.is_error {
        done.check_encoding()
    } else {
        let declared = catalog.output_schema(name).is_some();
        done.code_value(declared)
            .and_then(|value| catalog.validate_output(name, &value))
    };
    if let Err(error) = checked {
        let error = format!("invalid tool output: {error}");
        done.text = error.clone();
        done.output_kind = crate::tool::OutputKind::Text;
        done.metadata.read = None;
        done.is_error = true;
        done.protocol_error = Some(error);
        // What the refused facts would have loaded is not shown either. A
        // coordinator's settled loads (it proposes no records) stay.
        if !done.records.is_empty() {
            let _ = done.take_skills();
        }
        done.records.clear();
        done.records_owner = None;
        done.presentation = None;
    }
    done
}

impl InvocationHost {
    async fn run_nested_job(
        &self,
        journal: crate::process::Journal,
        name: &str,
        args: &str,
        work: impl std::future::Future<Output = Done> + Send + 'static,
        started: tokio::time::Instant,
        background: bool,
    ) -> Done {
        let (run, permission) = tokio::sync::oneshot::channel();
        let tasks = &self.invocation.tasks;
        let id = tasks.reserve_nested(
            journal.clone(),
            name,
            args,
            async move {
                if permission.await.is_err() {
                    return Done::err("nested command start was cancelled");
                }
                work.await
            },
            started,
            (!background).then(|| self.handoff.clone()),
        );
        let mut attached = NestedWork {
            tasks: tasks.clone(),
            id,
            armed: true,
        };
        if let Err(error) = facts::FactSettlement::start_task(
            &self.invocation.inbox,
            self.invocation.generation,
            tasks,
            id,
        )
        .await
        {
            return Done::err(error);
        }
        if background {
            let receipt = tasks.promote(id);
            if !receipt.is_error {
                let _ = run.send(());
                attached.armed = false;
            }
            receipt
        } else {
            let observer = tasks.observe(id);
            let _ = run.send(());
            let done = journal.enter(tasks.wait_result(id)).await;
            attached.armed = false;
            drop(observer);
            done
        }
    }
}

#[async_trait]
impl Host for InvocationHost {
    fn scratchpad(&self) -> Option<std::path::PathBuf> {
        self.invocation
            .journal
            .scratchpad()
            .map(std::path::Path::to_path_buf)
    }

    fn operations(&self) -> Vec<Operation> {
        let mut operations: Vec<_> = self
            .invocation
            .catalog
            .all_specs()
            .into_iter()
            .filter(|spec| {
                self.invocation
                    .catalog
                    .get(&spec.name)
                    .is_some_and(|tool| tool.coordinator().is_none() && tool.supports_nested())
            })
            .map(|spec| {
                // Undeclared: the value's type is unknown.
                let output_schema = self.invocation.catalog.output_schema(&spec.name);
                let mcp = self.invocation.catalog.mcp(&spec.name);
                Operation {
                    name: spec.name,
                    description: spec.description,
                    input_schema: spec.parameters,
                    output_schema,
                    mcp,
                }
            })
            .collect();
        operations.extend(
            self.invocation
                .extension_operations
                .iter()
                .filter(|operation| self.invocation.catalog.get(&operation.name).is_none())
                .cloned(),
        );
        // A tool can have its own argument called "background". Only the
        // captured runtime catalog can authorize the SDK's .start() sugar.
        for op in &mut operations {
            if let Some(schema) = op.input_schema.as_object_mut() {
                schema.remove("x-bruh-background");
                if self.invocation.catalog.asyncness(&op.name)
                    == Some(crate::tool::Async::Sometimes)
                {
                    schema.insert("x-bruh-background".into(), Value::Bool(true));
                }
            }
        }
        operations
    }

    async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        self.call_with_details(name, args)
            .await
            .map_err(|e| e.message)
    }

    async fn call_with_details(&self, name: &str, args: Value) -> Result<Value, CallError> {
        let args = args.to_string();
        #[cfg(test)]
        if let Ok(gate) = tests::BEFORE_BEGIN.try_with(Arc::clone) {
            gate.0.notify_one();
            gate.1.notified().await;
        }
        let (traced, admitted) = self.begin_ordered(name, &args);
        let trace = self.native_trace(traced, admitted);
        // A call the script makes is not a call of the agent: without the call
        // id, a tool cannot mistake it for the script's own and reattach.
        let out = self
            .invocation
            .journal
            .clone()
            .without_call()
            .enter(self.invocation.admit_with_trace(
                name,
                &args,
                true,
                Some(trace.clone()),
                Some(&self.changes),
            ))
            .await;
        let mut done = match out {
            ToolOut::Done(done) => done,
            ToolOut::Deferred(pending) => {
                // Nested calls ignore `yield_after`: a script cannot use a
                // receipt where it awaited output.
                let crate::tool::Pending {
                    supervised,
                    future,
                    mode,
                    started,
                    maps,
                    yield_after: _,
                } = pending;
                // Host calls arrive on tasks that do not inherit the agent's
                // journal: carry it into the operation this call becomes.
                let journal = self.invocation.journal.clone();
                match mode {
                    WaitMode::Coordinate { .. } => {
                        Done::err("nested coordinators are not permitted")
                    }
                    WaitMode::New { background } => {
                        let work =
                            async move { crate::scheduling::apply_maps(future.await, maps).await };
                        let tasks = &self.invocation.tasks;
                        // An environment path alone does not imply a journal
                        // writer. The agent supplies a gate when it owns one.
                        if supervised
                            && journal.result_gate().is_some()
                            && journal.path().is_some()
                            && !crate::task::output::withheld()
                        {
                            let journal =
                                journal.with_nested_job(&uuid::Uuid::new_v4().to_string());
                            self.run_nested_job(journal, name, &args, work, started, background)
                                .await
                        } else if background {
                            let id = tasks.spawn_in(
                                journal.clone(),
                                name,
                                &args,
                                journal.enter(work),
                                started,
                            );
                            tasks.promote(id)
                        } else {
                            // A handoff releases this call's foreground permit (#129).
                            let id = tasks.spawn_awaited(
                                name,
                                &args,
                                journal.enter(work),
                                started,
                                self.handoff.clone(),
                            );
                            let mut attached = NestedWork {
                                tasks: tasks.clone(),
                                id,
                                armed: true,
                            };
                            let _observer = tasks.observe(id);
                            let done = tasks.wait_result(id).await;
                            attached.armed = false;
                            done
                        }
                    }
                    WaitMode::Collect { .. } => {
                        // Preserve the caller's settlement gate, but never put a
                        // second deadline on an observation of an existing task.
                        journal
                            .enter(async {
                                crate::scheduling::apply_maps(future.await, maps).await
                            })
                            .await
                    }
                }
            }
        };
        // Harness operations always produce declared JSON.
        let declared = self.invocation.catalog.get(name).is_none()
            || self.invocation.catalog.output_schema(name).is_some();
        let outcome = match done.protocol_error.take() {
            Some(error) => Err(CallError::from(error)),
            None if done.synthetic.is_some() && !done.is_error => {
                Err(CallError::from(done.text.clone()))
            }
            None => done.code_value(declared).map_err(CallError::from),
        };
        let index = match traced {
            Traced::Itemized(index, _) => Some(index),
            Traced::Counted(_) => None,
        };
        // A call that committed, pushed or ran tests is in those groups.
        trace.effects(&done);
        if let Some(index) = index
            && !done.images.is_empty()
            && let Some(call) = self.collected.lock().unwrap().trace.get_mut(index)
        {
            call.images = done.images.len();
        }
        match &outcome {
            // A shell command's nonzero exit is code's value, and still a
            // failed call in the trace, shown as the model would see it.
            Ok(_) if done.is_error => {
                trace.settle(&done.text, true, done.metadata.computer.clone())
            }
            Ok(value) => trace.settle(&value.to_string(), false, done.metadata.computer.clone()),
            Err(error) => trace.settle(&error.message, true, done.metadata.computer.clone()),
        }
        let uses_local_changes = matches!(name, "edit" | "write")
            && done
                .metadata
                .computer
                .as_deref()
                .is_none_or(|c| c == "local")
            && self
                .invocation
                .catalog
                .get(name)
                .is_some_and(|tool| tool.files().is_some_and(|fs| fs.uses_local_paths()));
        if !uses_local_changes
            && !done.is_error
            && let Some(crate::tool::ToolPresentation::Diff(diff)) = done.presentation.take()
        {
            let mut collected = self.collected.lock().unwrap();
            if collected.remote_diffs.len() < 64 {
                collected.remote_diffs.push(diff);
            }
        }
        self.collected
            .lock()
            .unwrap()
            .keep_effects(admitted, &mut done);
        // Text is in the trace; attachments remain Rust-owned. Native facts
        // have already been settled and never enter guest data.
        if !done.images.is_empty()
            || !done.metadata.notes.is_empty()
            || !done.commits().is_empty()
            || !done.pushes().is_empty()
            || !done.tests().is_empty()
        {
            done.text.clear();
            done.output_kind = crate::tool::OutputKind::Text;
            done.metadata.read = None;
            self.collected.lock().unwrap().done.push((index, done));
        }
        outcome
    }

    fn handoffs(&self) -> Option<Handoffs> {
        self.invocation.handoffs.clone()
    }

    fn cwd(&self) -> Option<std::path::PathBuf> {
        Some(self.invocation.cwd.clone())
    }

    async fn process(
        &self,
        api: &str,
        request: crate::process_run::Request,
    ) -> Result<crate::process_run::Output, String> {
        let arguments = process_arguments(&request).to_string();
        let traced = self.begin(api, &arguments);
        let scope = self
            .scope
            .get()
            .cloned()
            .unwrap_or_else(crate::process::Scope::current);
        let result = self.invocation.admit_process(request, scope).await;
        let (summary, is_error) = match &result {
            Ok(output) => (process_summary(output), !output.success()),
            Err(error) => (serde_json::json!({"refused": error}), true),
        };
        self.settle(traced, &summary.to_string(), is_error, None);
        result
    }

    async fn spawn(
        &self,
        api: &str,
        request: crate::process_run::Request,
        pipes: crate::process_run::Pipes,
    ) -> Result<Result<crate::process_run::Spawned, i32>, String> {
        let arguments = process_arguments(&request).to_string();
        let classified = activity::classify(api, &arguments).awaiting_exit();
        let traced = self.begin_classified(api, &arguments, classified).0;
        let scope = self
            .scope
            .get()
            .cloned()
            .unwrap_or_else(crate::process::Scope::current);
        let result = self.invocation.admit_spawn(request, pipes, scope).await;
        let (summary, is_error) = match &result {
            Ok(Ok(spawned)) => (serde_json::json!({"pid": spawned.pid}), false),
            Ok(Err(errno)) => (
                serde_json::json!({"spawn_error": crate::process_run::errno_code(*errno)}),
                true,
            ),
            Err(error) => (serde_json::json!({"refused": error}), true),
        };
        self.settle(traced, &summary.to_string(), is_error, None);
        if let Ok(Ok(mut spawned)) = result {
            let pid = spawned.pid;
            let mut inner = std::mem::replace(&mut spawned.events, tokio::sync::mpsc::channel(1).1);
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            spawned.events = rx;
            let collected = self.collected.clone();
            let audit = self.invocation.audit.clone();
            let key = (self.invocation.generation, self.invocation.call_id.clone());
            tokio::spawn(async move {
                use crate::process_run::Event;
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                let mut stdout_bytes = 0usize;
                let mut stderr_bytes = 0usize;
                while let Some(event) = inner.recv().await {
                    match &event {
                        Event::Stdout(chunk) => {
                            stdout_bytes += chunk.len();
                            let room = 2048usize.saturating_sub(stdout.len());
                            stdout.extend_from_slice(&chunk[..chunk.len().min(room)]);
                        }
                        Event::Stderr(chunk) => {
                            stderr_bytes += chunk.len();
                            let room = 2048usize.saturating_sub(stderr.len());
                            stderr.extend_from_slice(&chunk[..chunk.len().min(room)]);
                        }
                        Event::Exit { status, signal } => {
                            let is_error = *status != Some(0) || signal.is_some();
                            let summary = serde_json::json!({
                                "pid": pid,
                                "status": status,
                                "signal": signal.map(|s| crate::process_run::signal_name(s).map_or_else(|| s.to_string(), str::to_owned)),
                                "stdout_bytes": stdout_bytes,
                                "stderr_bytes": stderr_bytes,
                                "stdout": String::from_utf8_lossy(&stdout),
                                "stderr": String::from_utf8_lossy(&stderr),
                            });
                            update_spawn_trace(
                                &collected,
                                &audit,
                                key.clone(),
                                traced,
                                &summary.to_string(),
                                is_error,
                            );
                        }
                    }
                    let is_exit = matches!(event, Event::Exit { .. });
                    if tx.send(event).await.is_err() || is_exit {
                        break;
                    }
                }
            });
            return Ok(Ok(spawned));
        }
        result
    }

    async fn fs(
        &self,
        request: crate::fs_op::Request,
    ) -> Result<crate::fs_op::Response, crate::fs_op::Error> {
        let arguments = match request.admissions().first() {
            Some((_, path)) => fs_arguments(&request, path, &self.invocation.cwd),
            None => match mutating_fd(&request).and_then(|fd| self.files.meta(fd)) {
                Some((path, _)) => fs_arguments(&request, &path, &self.invocation.cwd),
                None => serde_json::json!({"fs": request.syscall()}),
            },
        };
        let name = format!("fs.{}", request.syscall());
        let classified = activity::classify_fs(
            request.syscall(),
            request
                .admissions()
                .first()
                .map(|(_, path)| path.to_string_lossy().into_owned()),
            fs_writes(&request, &self.files),
        );
        let traced = self
            .begin_classified(&name, &arguments.to_string(), classified)
            .0;
        let result = self
            .invocation
            .admit_fs(request, &self.files, &self.changes)
            .await;
        let (summary, is_error) = match &result {
            Ok(_) => (serde_json::json!("ok"), false),
            Err(error) => (serde_json::json!(error.to_string()), true),
        };
        self.settle(traced, &summary.to_string(), is_error, None);
        result
    }

    async fn watch(
        &self,
        path: std::path::PathBuf,
    ) -> Result<crate::fs_op::Watch, crate::fs_op::Error> {
        let request = crate::fs_op::Request::Watch { path: path.clone() };
        let arguments = fs_arguments(&request, &path, &self.invocation.cwd);
        let traced = self.begin("fs.watch", &arguments.to_string());
        let result = self.invocation.admit_watch(path).await;
        let (summary, is_error) = match &result {
            Ok(_) => (serde_json::json!("watching"), false),
            Err(error) => (serde_json::json!(error.to_string()), true),
        };
        self.settle(traced, &summary.to_string(), is_error, None);
        result
    }
}

/// Update a streaming child's trace entry once it exits, before the exit event
/// reaches the guest.
fn update_spawn_trace(
    collected: &Mutex<Collected>,
    audit: &AuditQueue,
    key: (u64, String),
    traced: Traced,
    result: &str,
    is_error: bool,
) {
    let mut collected = collected.lock().unwrap();
    let logged = collected
        .activity
        .exited(traced.ordinal(), result, is_error);
    if let (Some(log), Some(call)) = (&collected.log, logged) {
        log.push(call);
    }
    match traced {
        Traced::Counted(_) => {
            if is_error {
                collected.omitted.failed += 1;
                if let Some(trace) = audit.0.lock().unwrap().get_mut(&key) {
                    trace.omitted = collected.omitted;
                }
            }
        }
        Traced::Itemized(index, started) => {
            let old_len = collected
                .trace
                .get(index)
                .map_or(0, |call| call.result.len());
            collected.trace_bytes = collected.trace_bytes.saturating_sub(old_len);
            let result = excerpt(
                result,
                4096.min(TRACE_BYTES.saturating_sub(collected.trace_bytes)),
            );
            collected.trace_bytes += result.len();
            if let Some(call) = collected.trace.get_mut(index) {
                call.result = result;
                call.is_error = is_error;
                call.elapsed_ms =
                    Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
            }
            if let Some(trace) = audit.0.lock().unwrap().get_mut(&key) {
                trace.calls = collected.trace.clone();
                trace.omitted = collected.omitted;
            }
        }
    }
}

/// A trace excerpt of a process outcome. Streams are clipped before decoding.
fn process_summary(output: &crate::process_run::Output) -> Value {
    let stream =
        |bytes: &[u8]| String::from_utf8_lossy(&bytes[..bytes.len().min(2048)]).into_owned();
    serde_json::json!({
        "status": output.status,
        "signal": output.signal.map(|signal| crate::process_run::signal_name(signal).map_or_else(|| signal.to_string(), str::to_owned)),
        "spawn_error": output.spawn_error.map(crate::process_run::errno_code),
        "timed_out": output.timed_out,
        "max_buffer_exceeded": output.overflow.map(|stream| match stream {
            crate::process_run::Stream::Stdout => "stdout",
            crate::process_run::Stream::Stderr => "stderr",
        }),
        "stdout_bytes": output.stdout.len(),
        "stderr_bytes": output.stderr.len(),
        "stdout": stream(&output.stdout),
        "stderr": stream(&output.stderr),
    })
}

struct NestedWork {
    tasks: crate::task::Tasks,
    id: u64,
    armed: bool,
}
impl Drop for NestedWork {
    fn drop(&mut self) {
        if self.armed {
            self.tasks.cancel_attached(self.id);
        }
    }
}

fn excerpt(value: &str, limit: usize) -> String {
    if value.len() <= limit {
        return value.to_owned();
    }
    let mut end = limit;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [truncated]", &value[..end])
}

fn rejected(message: impl Into<String>) -> ToolOut {
    let mut done = Done::err(message);
    done.synthetic = Some(crate::item::Synthetic::NeverRan);
    ToolOut::Done(done)
}

#[cfg(test)]
mod tests;
