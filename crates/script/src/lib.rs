//! Ephemeral TypeScript execution. This in-process interpreter is not an OS sandbox.
pub use bruh_core::execution::{Host, Operation};
use bruh_core::execution::CallError;
use serde_json::Value;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
pub mod harness;
pub mod schema;
pub use harness::HarnessHost;
mod tool;
pub use tool::TypeScriptTool;
mod aliases;
mod child;
mod discovery;
mod fs;
mod limits;
mod modules;
mod node;
mod realm;
mod render;
pub use render::value_text;
mod result;
mod shell_literals;
mod template_text;
mod transform;
pub use limits::SourceLimits;

#[derive(Clone, Debug)]
pub struct Limits {
    pub source: SourceLimits,
    pub heap_bytes: usize,
    pub stack_bytes: usize,
    /// Internal bound on the default export and each host payload. Exceeding
    /// it is an error.
    pub output_bytes: usize,
    /// Model-facing envelope (value, logs, error). Over it the result is cut
    /// structurally and saved whole to a file; the script does not fail.
    pub result_bytes: usize,
    pub log_bytes: usize,
    pub max_calls: usize,
    pub max_pending_calls: usize,
    pub wall_time: Duration,
    /// Maximum lifetime of an execution and default for background jobs.
    pub background_wall_time: Duration,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            source: SourceLimits::default(),
            // Enough to hold the files a python one-off would.
            heap_bytes: 1024 * 1024 * 1024,
            stack_bytes: 512 * 1024,
            output_bytes: 1024 * 1024,
            result_bytes: 32 * 1024,
            log_bytes: 16 * 1024,
            // A backstop against runaway loops, not a work budget: wall time
            // and cancellation stop long scripts.
            max_calls: 100_000,
            max_pending_calls: 16,
            // Wall time includes host waits such as a child process or awaited
            // subagents. There is no artificial 10-minute cap: like any tool,
            // a script runs until done, its configured deadline or Escape.
            wall_time: Duration::from_secs(24 * 60 * 60),
            background_wall_time: Duration::from_secs(24 * 60 * 60),
        }
    }
}
#[derive(Debug, serde::Serialize)]
pub struct Execution {
    /// What the module returned, as JSON; null when it returned nothing.
    pub value: Value,
    /// Whether it returned anything: `undefined`, a function or a symbol is
    /// nothing.
    #[serde(skip)]
    pub returned: bool,
    pub logs: Vec<String>,
}
impl Execution {
    /// What the model reads: console output, then the result — a string
    /// verbatim, anything else as YAML-like text (`render`).
    pub fn text(&self) -> String {
        let mut parts = self.logs.clone();
        if self.returned {
            parts.push(match &self.value {
                Value::String(text) => text.clone(),
                value => render::value_text(value),
            });
        }
        if parts.is_empty() {
            return "(no output)".into();
        }
        parts.join("\n")
    }
}
/// What a model needs to fix the common runtime errors that are not about its
/// own logic, appended to the error.
fn runtime_hint(mut error: ScriptError, sdk_call_pending: bool, source: &str) -> ScriptError {
    let first = error.0.lines().next().unwrap_or("");
    let interpolated = interpolated_undefined(first, source);
    let hint = if first.starts_with("ReferenceError: self is not defined") {
        Some("self is not a global here; import { self } from 'bruh'.")
    } else if let Some(hint) = interpolated.as_deref() {
        Some(hint)
    } else if first.contains("ERR_NO_CRYPTO") {
        Some(
            "node:crypto is unavailable in scripts; hash with bash (sha256sum, md5sum) or execFileSync('sha256sum', {input}), and take random bytes from /dev/urandom.",
        )
    } else if error.0.contains("at node:zlib:") {
        Some(
            "node:zlib is unavailable in scripts; use gzip, gunzip or tar through bash or execFileSync.",
        )
    } else if sdk_call_pending
        && (first.starts_with("TypeError:") || first.starts_with("TypeError ["))
    {
        Some(
            "An SDK call was still pending. If you used its result, await the Promise first \
             (for example, `const text = await read.text(path)`).",
        )
    } else {
        None
    };
    if let Some(hint) = hint {
        error.0.push_str("\nHint: ");
        error.0.push_str(hint);
    }
    error
}

/// For `ReferenceError: NAME is not defined` where the script interpolates
/// `${NAME` in a template: the shell's or the file's own variable, written as
/// JavaScript interpolation.
fn interpolated_undefined(first: &str, source: &str) -> Option<String> {
    let name = first
        .strip_prefix("ReferenceError: ")?
        .strip_suffix(" is not defined")?;
    let needle = format!("${{{name}");
    let interpolates = source.match_indices(&needle).any(|(at, _)| {
        !source[at + needle.len()..]
            .starts_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$')
    });
    interpolates.then(|| {
        format!(
            "${{{name}…}} in a template literal is JavaScript interpolation, and nothing defines \
             {name}. For the shell's or the file's own variable, write \\${{ there instead of ${{."
        )
    })
}

/// Says what stopped the script and how to run work that takes longer.
fn wall_time_exceeded(limit: Duration) -> String {
    format!(
        "script wall time limit exceeded ({}); anything it logged is above. \
         The deadline comes from script.execution.foreground.wall_time_ms, \
         script.execution.background.wall_time_ms, or timeout_ms. \
         For a longer job, use await bash.start(cmd) and keep its ID.",
        bruh_core::fmt::duration(limit)
    )
}
/// QuickJS reports an exhausted heap as a bare `InternalError: out of memory`;
/// say which limit that was and where it is set.
fn heap_exhausted(error: ScriptError, heap_bytes: usize) -> ScriptError {
    if !error.0.starts_with("InternalError: out of memory") {
        return error;
    }
    ScriptError(format!(
        "{}\nThe script heap limit of {} MiB (script.heap_bytes) was reached. Strings count \
         two bytes per character once they hold any non-Latin-1 character, and a readline \
         line is one string: process large files as Buffers or with bash instead.",
        error.0,
        heap_bytes / (1024 * 1024)
    ))
}
#[derive(Debug)]
pub struct ScriptError(pub String);
impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ScriptError {}

pub type SecretHandleCheck = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct TypeScriptEngine {
    pub limits: bruh_core::managed::Managed<Limits>,
    pub secret_guard: Option<SecretHandleCheck>,
    /// `tools.script.text` (default on): `T` is defined even when a call
    /// passes no `text`, so a missing block says how to pass one.
    pub text: bool,
}
impl Default for TypeScriptEngine {
    fn default() -> Self {
        Self {
            limits: bruh_core::managed::Managed::fixed(Limits::default()),
            secret_guard: None,
            text: true,
        }
    }
}
/// The `script` tool's `text` argument: named raw strings beside the
/// source, `T.name` in the script (`docs/specs/scripting.md#text-blocks`).
pub type TextBlocks = std::collections::BTreeMap<String, String>;

/// A call's `text` argument; `None` when it passed none and the feature
/// is off, so `T` stays undefined.
fn text_blocks(args: &Value, always: bool) -> Result<Option<TextBlocks>, String> {
    match args.get("text") {
        None | Some(Value::Null) => Ok(always.then(TextBlocks::new)),
        Some(Value::Object(blocks)) => blocks
            .iter()
            .map(|(name, text)| match text {
                Value::String(text) => Ok((name.clone(), text.clone())),
                _ => Err(format!(
                    "text.{name} must be a string; text holds named raw strings"
                )),
            })
            .collect::<Result<_, _>>()
            .map(Some),
        Some(_) => Err("text must be an object of named strings, {\"name\": \"...\"}".into()),
    }
}

/// Text blocks are data, not source: no complexity limits, but each counts
/// against the per-source byte limit and all of them, with the source,
/// against the graph's total.
fn admit_text(source: &str, text: &TextBlocks, limits: &SourceLimits) -> Result<(), ScriptError> {
    let mut total = source.len();
    for (name, block) in text {
        if name.is_empty() {
            return Err(ScriptError("text block names must not be empty".into()));
        }
        if block.len() > limits.bytes {
            return Err(ScriptError(format!(
                "text block '{name}' exceeds the byte limit ({} bytes; script.source.bytes)",
                limits.bytes
            )));
        }
        total = total.saturating_add(name.len() + block.len());
    }
    if total > limits.total_bytes {
        return Err(ScriptError(format!(
            "source and text blocks together exceed the total byte limit ({} bytes; script.source.total_bytes)",
            limits.total_bytes
        )));
    }
    Ok(())
}
impl TypeScriptEngine {
    pub fn with_secret_guard(mut self, guard: SecretHandleCheck) -> Self {
        self.secret_guard = Some(guard);
        self
    }
}
/// The bindings `bruh` exports: the harness and `mcp` namespaces, every
/// operation namespace that is a usable identifier, and every other top-level
/// operation (`read`, `bash`, `generate_image`) whose name is one
/// (`import { edit, mcp, tasks, calendar, generate_image } from 'bruh'`).
/// `describe` shows a top-level operation as a top-level function, so it is
/// one. MCP tools stay under `mcp`.
pub(crate) fn sdk_namespaces(operations: &[Operation]) -> std::collections::BTreeSet<String> {
    let mut namespaces: std::collections::BTreeSet<String> =
        ["models", "context", "sessions", "agents", "self", "mcp"]
            .into_iter()
            .map(str::to_owned)
            .collect();
    for operation in operations {
        let name = operation.name.as_str();
        if let Some((namespace, _)) = name.split_once('.') {
            if aliases::identifier(namespace) {
                namespaces.insert(namespace.to_owned());
            }
        } else if operation.mcp.is_none()
            && aliases::identifier(name)
            // Exported already, as the discovery functions.
            && !matches!(name, "describe" | "search")
        {
            namespaces.insert(name.to_owned());
        }
    }
    namespaces
}
#[async_trait::async_trait]
impl bruh_core::execution::Coordinator for TypeScriptEngine {
    fn background_after(&self, args: &Value) -> Result<Option<Duration>, String> {
        let wait = match args.get("background_after_ms") {
            None => bruh_core::tool::FOREGROUND_WAIT,
            Some(value) => Duration::from_millis(
                value
                    .as_u64()
                    .ok_or("background_after_ms must be a non-negative integer")?,
            ),
        };
        if wait.is_zero()
            || args[bruh_core::tool::BACKGROUND_ARG] == true
            || args["timeout_ms"]
                .as_u64()
                .is_some_and(|ms| Duration::from_millis(ms) <= wait)
        {
            return Ok(None);
        }
        Ok(Some(wait))
    }

    fn describe_nested(&self, operations: &[Operation]) -> String {
        discovery::nested_pointer(operations)
    }
    async fn execute(&self, args: Value, host: Arc<dyn Host>) -> Result<Value, String> {
        let limits = self
            .limits
            .pin()
            .map_err(|error| bruh_core::diagnostics::model_error(&error))?;
        if let Some(expected) = args.get("expected_revision").and_then(Value::as_str)
            && expected != catalog_revision(&aliases::Aliases::new(host.clone()).operations())
        {
            return Err("catalog revision mismatch; refresh discovery".into());
        }
        let source = args
            .get("source")
            .and_then(Value::as_str)
            .ok_or("source must be a string")?;
        let cap = limits.result_bytes;
        let mut limits = (*limits).clone();
        // A timeout replaces the foreground default. Both forms of execution
        // have the same maximum, unchanged by later observation or handoff.
        let maximum = limits.background_wall_time;
        let requested = match args.get("timeout_ms").and_then(Value::as_u64) {
            Some(0) => return Err("timeout_ms must be positive".into()),
            Some(ms) => Duration::from_millis(ms),
            None if args[bruh_core::tool::BACKGROUND_ARG] == true => maximum,
            None => limits.wall_time,
        };
        limits.wall_time = requested.min(maximum);
        let text = text_blocks(&args, self.text)?;
        let logs = Logs::default();
        let scratchpad = host.scratchpad();
        match execute_with_text(
            source,
            text,
            host,
            limits,
            logs.clone(),
            self.secret_guard.clone(),
        )
        .await
        {
            Ok(execution) => {
                let text = result::cap_text(execution.text(), cap, scratchpad).await;
                let mut shown = serde_json::json!({"logs": execution.logs, "text": text});
                if execution.returned {
                    shown["value"] = execution.value;
                }
                Ok(shown)
            }
            Err(error) => {
                let logged = logs.lock().unwrap().clone();
                let mut parts = logged.clone();
                parts.push(error.to_string());
                let text = result::cap_text(parts.join("\n"), cap, scratchpad).await;
                // The model reads one text (see `model_text`); a renderer shows
                // the logs apart from the error that ended the script.
                Err(
                    serde_json::json!({"text": text, "logs": logged, "error": error.to_string()})
                        .to_string(),
                )
            }
        }
    }

    /// The model reads plain text: console output, then the result or the
    /// error. Code that collects the script gets the returned value.
    fn model_text(&self, result: &Result<Value, String>) -> Option<(String, Option<Value>)> {
        Some(match result {
            Ok(shown) => (
                shown.get("text")?.as_str()?.to_owned(),
                Some(shown.get("value").cloned().unwrap_or(Value::Null)),
            ),
            Err(error) => (failure_text(error), None),
        })
    }
}
/// What the model reads of a failed execution: its logs, then the error.
/// Failures before the script ran are plain text.
fn failure_text(error: &str) -> String {
    serde_json::from_str::<Value>(error)
        .ok()
        .and_then(|failure| failure.get("text")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| error.to_owned())
}

struct Cancel(Arc<AtomicBool>);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
enum Request {
    Call {
        id: u32,
        name: String,
        args: Value,
    },
    Process {
        id: u32,
        api: String,
        request: bruh_core::process_run::Request,
    },
    Fs {
        id: u32,
        request: bruh_core::fs_op::Request,
    },
    Child {
        id: u32,
        op: child::Op,
        data: Option<Vec<u8>>,
    },
    /// Start or stop a filesystem watch; answered as `Response::Child`.
    Watch {
        id: u32,
        op: fs::WatchOp,
    },
}

/// Conservatively account retained JSON payload allocations, including
/// container overhead, rather than only their serialized byte length.
fn json_heap(value: &Value) -> usize {
    match value {
        Value::String(text) => text.capacity(),
        Value::Array(values) => values.iter().fold(
            values
                .capacity()
                .saturating_mul(std::mem::size_of::<Value>()),
            |bytes, value| bytes.saturating_add(json_heap(value)),
        ),
        Value::Object(values) => values.iter().fold(0usize, |bytes, (key, value)| {
            bytes
                .saturating_add(std::mem::size_of::<(String, Value)>())
                // Spare BTreeMap/IndexMap node and capacity overhead.
                .saturating_add(8 * std::mem::size_of::<usize>())
                .saturating_add(key.capacity())
                .saturating_add(json_heap(value))
        }),
        _ => 0,
    }
}

impl Request {
    fn retained_bytes(&self) -> usize {
        let payload = match self {
            Self::Call { name, args, .. } => name.capacity().saturating_add(json_heap(args)),
            Self::Process { api, request, .. } => {
                let mut bytes = api.capacity().saturating_add(request.file.capacity());
                bytes = bytes.saturating_add(
                    request
                        .args
                        .capacity()
                        .saturating_mul(std::mem::size_of::<String>()),
                );
                for arg in &request.args {
                    bytes = bytes.saturating_add(arg.capacity());
                }
                if let Some(cwd) = &request.cwd {
                    bytes = bytes.saturating_add(cwd.capacity());
                }
                if let Some(env) = &request.env {
                    bytes = bytes.saturating_add(
                        env.capacity()
                            .saturating_mul(std::mem::size_of::<(String, String)>()),
                    );
                    for (key, value) in env {
                        bytes = bytes
                            .saturating_add(key.capacity())
                            .saturating_add(value.capacity());
                    }
                }
                if let Some(input) = &request.input {
                    bytes = bytes.saturating_add(input.capacity());
                }
                bytes
            }
            Self::Child { data, .. } => data.as_ref().map_or(0, Vec::capacity).saturating_add(4096),
            Self::Watch { .. } => 4096,
            Self::Fs { request, .. } => match request {
                bruh_core::fs_op::Request::Write { data, .. }
                | bruh_core::fs_op::Request::WriteFile { data, .. } => data.capacity(),
                _ => 0,
            }
            .saturating_add(4096),
        };
        // Include the entry itself and spare VecDeque capacity.
        payload.saturating_add(2 * std::mem::size_of::<(Self, usize)>())
    }
}

enum Response {
    Value(Result<Value, CallError>),
    /// Stream bytes stay bytes; they are bounded by `maxBuffer`, not by the
    /// JSON host payload limit.
    Process(Result<bruh_core::process_run::Output, String>),
    Fs(Result<bruh_core::fs_op::Response, bruh_core::fs_op::Error>),
    /// A child request's answer: `(ok, meta JSON)`.
    Child(bool, String),
    /// Something a running child did, keyed by its handle (the spawn's call
    /// id). Not an answer to a call. The permit is the event's share of the
    /// child's output in flight, given back once the guest has it.
    ChildEvent(
        bruh_core::process_run::Event,
        Option<tokio::sync::OwnedSemaphorePermit>,
    ),
    /// A change a running watch saw, keyed by its handle (the start's id).
    WatchEvent(bruh_core::fs_op::WatchEvent),
    /// A handed-over value the guest awaits may be ready: poll it. Not a host
    /// call's result, so it frees no call slot.
    Woken,
}

impl Response {
    fn retained_bytes(&self) -> usize {
        let payload = match self {
            Self::Value(Ok(value)) => json_heap(value),
            Self::Value(Err(error)) => error.message.capacity(),
            Self::Process(Err(error)) => error.capacity(),
            Self::Process(Ok(output)) => output
                .stdout
                .capacity()
                .saturating_add(output.stderr.capacity()),
            Self::Fs(Ok(bruh_core::fs_op::Response::Bytes(bytes))) => bytes.capacity(),
            Self::Fs(_) | Self::Child(..) => 4096,
            Self::ChildEvent(
                bruh_core::process_run::Event::Stdout(bytes)
                | bruh_core::process_run::Event::Stderr(bytes),
                _,
            ) => bytes.capacity(),
            Self::ChildEvent(..) => 64,
            Self::WatchEvent(event) => event
                .filename
                .as_ref()
                .map_or(0, Vec::capacity)
                .saturating_add(64),
            Self::Woken => 0,
        };
        payload.saturating_add(2 * std::mem::size_of::<(u32, Self)>())
    }
}

/// Sync Node calls cannot deliver other responses to JS yet. This storage is
/// outside the guest heap, so it needs its own budget and a sticky fatal error:
/// a catch around execSync must not hide a dropped response and hang forever.
struct ResponseStash {
    responses: std::collections::VecDeque<(u32, Response)>,
    bytes: usize,
    limit: usize,
    overflow: bool,
}
impl ResponseStash {
    fn new(limit: usize) -> Self {
        Self {
            responses: std::collections::VecDeque::new(),
            bytes: 0,
            limit,
            overflow: false,
        }
    }
    fn limit_error(&self) -> String {
        format!(
            "stashed host response byte limit exceeded ({} bytes; interpreter heap limit)",
            self.limit
        )
    }
    fn push(&mut self, response: (u32, Response)) -> Result<(), String> {
        let bytes = self.bytes.saturating_add(response.1.retained_bytes());
        if self.overflow || bytes > self.limit {
            self.overflow = true;
            return Err(self.limit_error());
        }
        self.bytes = bytes;
        self.responses.push_back(response);
        Ok(())
    }
    fn pop(&mut self) -> Option<(u32, Response)> {
        let response = self.responses.pop_front()?;
        self.bytes -= response.1.retained_bytes();
        Some(response)
    }
}

/// Dropping this future interrupts the guest and drops all non-detached host futures.
/// Cancellation never rolls back or replays effects already performed by the host.
pub async fn execute(
    source: impl Into<String>,
    host: Arc<dyn Host>,
    limits: Limits,
) -> Result<Execution, ScriptError> {
    execute_logged(source, host, limits, Logs::default()).await
}

/// Console output, readable after the script failed.
pub type Logs = Arc<std::sync::Mutex<Vec<String>>>;

/// [`execute`], writing console output to `logs` as it is produced.
pub async fn execute_logged(
    source: impl Into<String>,
    host: Arc<dyn Host>,
    limits: Limits,
    logs: Logs,
) -> Result<Execution, ScriptError> {
    execute_logged_with_guard(source, host, limits, logs, None).await
}

/// [`execute_logged`], with an optional guard rejecting active secret handles
/// passed to Node `fs` or `child_process` operations.
pub async fn execute_logged_with_guard(
    source: impl Into<String>,
    host: Arc<dyn Host>,
    limits: Limits,
    logs: Logs,
    secret_guard: Option<SecretHandleCheck>,
) -> Result<Execution, ScriptError> {
    execute_with_text(source, None, host, limits, logs, secret_guard).await
}

/// [`execute_logged_with_guard`] with the `script` tool's text blocks:
/// `Some` defines `T` (and the `bruh` module's `text`), even when empty.
pub async fn execute_with_text(
    source: impl Into<String>,
    text: Option<TextBlocks>,
    host: Arc<dyn Host>,
    limits: Limits,
    logs: Logs,
    secret_guard: Option<SecretHandleCheck>,
) -> Result<Execution, ScriptError> {
    let source = source.into();
    limits.source.validate().map_err(ScriptError)?;
    if source.len() > limits.source.bytes {
        return Err(ScriptError(format!(
            "source byte limit exceeded ({} bytes; script.source.bytes)",
            limits.source.bytes
        )));
    }
    if source.len() > limits.source.total_bytes {
        return Err(ScriptError(format!(
            "total source byte limit exceeded ({} bytes; script.source.total_bytes)",
            limits.source.total_bytes
        )));
    }
    check_complexity(&source, &limits.source)?;
    if let Some(text) = &text {
        admit_text(&source, text, &limits.source)?;
    }
    static ADMISSION: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    let admission = ADMISSION
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(4)))
        .clone()
        .acquire_owned()
        .await
        .map_err(|e| ScriptError(e.to_string()))?;
    let aliases = aliases::Aliases::new(host);
    let routes = aliases.routes();
    let host: Arc<dyn Host> = Arc::new(aliases);
    let operations = host.operations();
    let handoffs = host.handoffs();
    let cwd = host.cwd();
    let scratchpad = host.scratchpad();
    let cancel = Cancel(Arc::new(AtomicBool::new(false)));
    let flag = cancel.0.clone();
    let (requests, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let (responses, response_rx) = mpsc::channel();
    let (done, result) = tokio::sync::oneshot::channel();
    let contracts: std::collections::BTreeMap<_, _> = operations
        .iter()
        .map(|op| {
            (
                op.name.clone(),
                (op.input_schema.clone(), op.output_schema.clone()),
            )
        })
        .collect();
    let wakes = responses.clone();
    let semaphore = ADMISSION.get().expect("initialized").clone();
    let heap_bytes = limits.heap_bytes;
    spawn_admitted(admission, move |admission| {
        let value = run(
            source,
            text,
            operations,
            routes,
            limits,
            flag,
            requests,
            response_rx,
            logs,
            Waits {
                handoffs,
                cwd,
                scratchpad,
                wakes,
                admission: Admission {
                    semaphore,
                    permit: Some(admission),
                },
            },
        )
        .map_err(|error| heap_exhausted(error, heap_bytes));
        let _ = done.send(value);
    })
    .map_err(|e| ScriptError(e.to_string()))?;
    tokio::pin!(result);
    let mut tasks = tokio::task::JoinSet::new();
    // Host calls run on tasks of their own; what they print is still this
    // operation's live output, or withheld as it is.
    let live = bruh_core::task::output::Carried::current();
    // Running children, by handle; they die with this execution.
    let children: Children = Default::default();
    let watches: Watches = Default::default();
    loop {
        tokio::select! {
            result=&mut result=>return result.map_err(|_|ScriptError("interpreter thread stopped".into()))?,
            Some(request)=receiver.recv()=> match request {
            Request::Call{id,name,args} => {
                let host=host.clone();let responses=responses.clone();
                let contract=contracts.get(&name).cloned();
                let live=live.clone();
                tasks.spawn(async move {
                    let call=async move {
                        let (input,output)=contract.ok_or_else(|| "operation absent from snapshot".to_owned())?;
                        bruh_core::execution::validation::validate(&input,&args).map_err(|e|format!("invalid host input: {e}"))?;
                        let starting = input["x-bruh-background"] == true && args["background"] == true;
                        let value=host.call_with_details(&name,args).await?;
                        // A launch returns the runtime's receipt. Core validates the
                        // deferred tool's output when its work finishes.
                        if let Some(output) = output
                            && !(starting && value["future_id"].is_string())
                        {
                            bruh_core::execution::validation::validate(&output, &value)
                                .map_err(|e| format!("invalid host output: {e}"))?;
                        }
                        Ok(value)
                    };
                    let value=live.scope(call).await;
                    let _=responses.send((id,Response::Value(value)));
                });
            },
            Request::Process{id,api,request} => {
                if let Some(check) = &secret_guard
                    && process_request_has_secret(&request, check.as_ref())
                {
                    let _ = responses.send((
                        id,
                        Response::Process(Err(
                            "ERR_ACCESS_DENIED: secret handles cannot be passed to Node child_process; call tools.bash(...) instead".into(),
                        )),
                    ));
                    continue;
                }
                let host=host.clone();let responses=responses.clone();
                tasks.spawn(async move {
                    let output=host.process(&api,request).await;
                    let _=responses.send((id,Response::Process(output)));
                });
            }
            Request::Fs{id,request} => {
                if let Some(check) = &secret_guard
                    && fs_request_has_secret(&request, check.as_ref())
                {
                    let _ = responses.send((
                        id,
                        Response::Fs(Err(bruh_core::fs_op::Error::Denied(
                            "secret handles cannot be passed to Node fs operations; use tool calls instead".into(),
                        ))),
                    ));
                    continue;
                }
                let host=host.clone();let responses=responses.clone();
                tasks.spawn(async move {
                    let result=host.fs(request).await;
                    let _=responses.send((id,Response::Fs(result)));
                });
            }
            Request::Watch{id,op} => {
                if let Some(check) = &secret_guard
                    && matches!(&op, fs::WatchOp::Start { path } if check(&path.to_string_lossy()))
                {
                    let _ = responses.send((
                        id,
                        Response::Child(
                            false,
                            fs::failure(bruh_core::fs_op::Error::Denied(
                                "secret handles cannot be passed to Node fs operations; use tool calls instead".into(),
                            )),
                        ),
                    ));
                    continue;
                }
                tasks.spawn(serve_watch(host.clone(), watches.clone(), responses.clone(), id, op));
            }
            Request::Child{id,op,data} => {
                if let Some(check) = &secret_guard {
                    let denied = match &op {
                        child::Op::Spawn { request, .. } => {
                            process_request_has_secret(request, check.as_ref())
                        }
                        child::Op::Write { .. } => data
                            .as_deref()
                            .is_some_and(|bytes| check(&String::from_utf8_lossy(bytes))),
                        child::Op::End { .. } | child::Op::Kill { .. } => false,
                    };
                    if denied {
                        let _ = responses.send((
                            id,
                            Response::Child(
                                false,
                                serde_json::json!({
                                    "denied": "ERR_ACCESS_DENIED: secret handles cannot be passed to Node child_process; call tools.bash(...) instead"
                                })
                                .to_string(),
                            ),
                        ));
                        continue;
                    }
                }
                tasks.spawn(serve_child(host.clone(), children.clone(), responses.clone(), id, op, data));
            }
            },
            Some(joined)=tasks.join_next(),if !tasks.is_empty()=> {
                if let Err(error)=joined {return Err(ScriptError(format!("host task failed: {error}")));}
            }
        }
    }
}

fn fs_request_has_secret(
    request: &bruh_core::fs_op::Request,
    check: &dyn Fn(&str) -> bool,
) -> bool {
    if request
        .admissions()
        .into_iter()
        .any(|(_, path)| check(&path.to_string_lossy()))
    {
        return true;
    }
    match request {
        bruh_core::fs_op::Request::Write { data, .. }
        | bruh_core::fs_op::Request::WriteFile { data, .. } => {
            check(&String::from_utf8_lossy(data))
        }
        bruh_core::fs_op::Request::Symlink { target, .. } => check(&target.to_string_lossy()),
        _ => false,
    }
}

fn process_request_has_secret(
    request: &bruh_core::process_run::Request,
    check: &dyn Fn(&str) -> bool,
) -> bool {
    check(&request.file)
        || request.args.iter().any(|arg| check(arg))
        || request
            .cwd
            .as_ref()
            .is_some_and(|cwd| check(&cwd.to_string_lossy()))
        || request
            .env
            .as_ref()
            .is_some_and(|env| env.iter().any(|(k, v)| check(k) || check(v)))
        || request
            .input
            .as_ref()
            .is_some_and(|input| check(&String::from_utf8_lossy(input)))
}

/// Running watches by handle: dropping the sender stops one.
type Watches =
    Arc<std::sync::Mutex<std::collections::HashMap<u32, tokio::sync::oneshot::Sender<()>>>>;

/// Answer one watch request. A started watch keeps forwarding its events,
/// keyed by its handle, until stopped; the execution's end drops the task
/// and with it the watch.
async fn serve_watch(
    host: Arc<dyn Host>,
    watches: Watches,
    responses: mpsc::Sender<(u32, Response)>,
    id: u32,
    op: fs::WatchOp,
) {
    let answer = |ok: bool, meta: String| {
        let _ = responses.send((id, Response::Child(ok, meta)));
    };
    match op {
        fs::WatchOp::Start { path } => {
            let mut watch = match host.watch(path).await {
                Ok(watch) => watch,
                Err(error) => return answer(false, fs::failure(error)),
            };
            let (stop, mut stopped) = tokio::sync::oneshot::channel();
            watches.lock().unwrap().insert(id, stop);
            answer(true, serde_json::json!({"handle": id}).to_string());
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    event = watch.events.recv() => match event {
                        Some(event) => { let _ = responses.send((id, Response::WatchEvent(event))); }
                        None => break,
                    },
                }
            }
            watches.lock().unwrap().remove(&id);
        }
        fs::WatchOp::Stop { handle } => {
            watches.lock().unwrap().remove(&handle);
            answer(true, "{}".into());
        }
    }
}

/// A running child: its stdin until closed, and the handle that kills it.
struct ChildEntry {
    stdin: Arc<tokio::sync::Mutex<Option<tokio::process::ChildStdin>>>,
    spawned: Arc<std::sync::Mutex<bruh_core::process_run::Spawned>>,
}
type Children = Arc<std::sync::Mutex<std::collections::HashMap<u32, ChildEntry>>>;

/// Bytes of one child's output the guest may have yet to receive.
const CHILD_OUTPUT_IN_FLIGHT: usize = 1 << 20;

/// Answer one child request. A spawn keeps forwarding the child's events,
/// keyed by its handle, until it exits; the execution's end drops the task
/// and with it the child.
async fn serve_child(
    host: Arc<dyn Host>,
    children: Children,
    responses: mpsc::Sender<(u32, Response)>,
    id: u32,
    op: child::Op,
    data: Option<Vec<u8>>,
) {
    use serde_json::json;
    let answer = |ok: bool, meta: serde_json::Value| {
        let _ = responses.send((id, Response::Child(ok, meta.to_string())));
    };
    match op {
        child::Op::Spawn {
            api,
            request,
            pipes,
        } => {
            let mut spawned = match host.spawn(&api, request, pipes).await {
                Ok(Ok(spawned)) => spawned,
                Ok(Err(errno)) => return answer(false, json!({"errno": -errno})),
                Err(reason) => return answer(false, json!({"denied": reason})),
            };
            let stdin = spawned.stdin.take();
            let mut events =
                std::mem::replace(&mut spawned.events, tokio::sync::mpsc::channel(1).1);
            // Output delivered to the interpreter and not yet to the guest is
            // bounded, so a child that writes faster than the script reads
            // (or while it waits synchronously) blocks on its pipe.
            let in_flight = Arc::new(tokio::sync::Semaphore::new(CHILD_OUTPUT_IN_FLIGHT));
            let pid = spawned.pid;
            children.lock().unwrap().insert(
                id,
                ChildEntry {
                    stdin: Arc::new(tokio::sync::Mutex::new(stdin)),
                    spawned: Arc::new(std::sync::Mutex::new(spawned)),
                },
            );
            answer(true, json!({"pid": pid, "handle": id}));
            while let Some(event) = events.recv().await {
                let exit = matches!(event, bruh_core::process_run::Event::Exit { .. });
                let permit = match &event {
                    bruh_core::process_run::Event::Stdout(bytes)
                    | bruh_core::process_run::Event::Stderr(bytes) => {
                        let share = bytes.len().clamp(1, CHILD_OUTPUT_IN_FLIGHT) as u32;
                        in_flight.clone().acquire_many_owned(share).await.ok()
                    }
                    _ => None,
                };
                let _ = responses.send((id, Response::ChildEvent(event, permit)));
                if exit {
                    break;
                }
            }
            children.lock().unwrap().remove(&id);
        }
        child::Op::Write { handle } | child::Op::End { handle } => {
            let stdin = children
                .lock()
                .unwrap()
                .get(&handle)
                .map(|c| c.stdin.clone());
            let Some(stdin) = stdin else {
                return answer(false, json!({"errno": -libc::EBADF}));
            };
            let mut stdin = stdin.lock().await;
            match (data, stdin.as_mut()) {
                (Some(data), Some(pipe)) => {
                    use tokio::io::AsyncWriteExt;
                    match pipe.write_all(&data).await {
                        Ok(()) => answer(true, json!({"count": data.len()})),
                        Err(error) => answer(
                            false,
                            json!({"errno": -error.raw_os_error().unwrap_or(libc::EPIPE)}),
                        ),
                    }
                }
                (None, _) => {
                    stdin.take();
                    answer(true, json!({}));
                }
                (Some(_), None) => answer(false, json!({"errno": -libc::EPIPE})),
            }
        }
        child::Op::Kill { handle, signal } => {
            let spawned = children
                .lock()
                .unwrap()
                .get(&handle)
                .map(|c| c.spawned.clone());
            // The whole group, so a shell's own children go with it.
            let killed =
                spawned.is_some_and(|spawned| spawned.lock().unwrap().signal_group(signal));
            match killed {
                true => answer(true, json!({})),
                false => answer(false, json!({"errno": -libc::ESRCH})),
            }
        }
    }
}

/// What the interpreter waits with: values handed to this execution to await
/// (agents' answers), the channel their wakeups arrive on, and its admission.
struct Waits {
    handoffs: Option<bruh_core::execution::Handoffs>,
    /// The host's working directory, which relative fs paths resolve against.
    cwd: Option<std::path::PathBuf>,
    scratchpad: Option<std::path::PathBuf>,
    wakes: mpsc::Sender<(u32, Response)>,
    admission: Admission,
}

/// One of the four interpreter admissions, held while guest code runs or
/// results are delivered and given up while the interpreter only waits.
struct Admission {
    semaphore: Arc<tokio::sync::Semaphore>,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl Admission {
    fn release(&mut self) {
        self.permit = None;
    }

    /// Take an admission again, in turn. Cancellation and the wall deadline
    /// still end the wait.
    fn reacquire(
        &mut self,
        cancel: &AtomicBool,
        started: Instant,
        wall_time: Duration,
    ) -> Result<(), ScriptError> {
        if self.permit.is_some() {
            return Ok(());
        }
        struct Unpark(std::thread::Thread);
        impl std::task::Wake for Unpark {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = std::task::Waker::from(Arc::new(Unpark(std::thread::current())));
        let mut acquire = Box::pin(self.semaphore.clone().acquire_owned());
        let result = loop {
            if let std::task::Poll::Ready(permit) = acquire
                .as_mut()
                .poll(&mut std::task::Context::from_waker(&waker))
            {
                break permit.map_err(|e| ScriptError(e.to_string()));
            }
            if cancel.load(Ordering::Acquire) {
                break Err(ScriptError("script cancelled".into()));
            }
            if started.elapsed() >= wall_time {
                break Err(ScriptError(wall_time_exceeded(wall_time)));
            }
            std::thread::park_timeout(Duration::from_millis(5));
        };
        self.permit = Some(result?);
        Ok(())
    }
}

/// Wakes the interpreter to poll handoff `id`.
struct HandoffWake {
    id: u32,
    wakes: mpsc::Sender<(u32, Response)>,
}

impl std::task::Wake for HandoffWake {
    fn wake(self: Arc<Self>) {
        let _ = self.wakes.send((self.id, Response::Woken));
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    source: String,
    text: Option<TextBlocks>,
    operations: Vec<Operation>,
    routes: discovery::Routes,
    limits: Limits,
    cancel: Arc<AtomicBool>,
    requests: tokio::sync::mpsc::UnboundedSender<Request>,
    responses: mpsc::Receiver<(u32, Response)>,
    logs: Logs,
    waits: Waits,
) -> Result<Execution, ScriptError> {
    use rquickjs::{Context, Function, Module, Runtime, Value as JsValue, function::Func};
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };
    let started = Instant::now();
    let responses = Rc::new(responses);
    let Waits {
        handoffs,
        cwd,
        scratchpad,
        wakes,
        mut admission,
    } = waits;
    let transformed = transform::transpile_cached(&source)?;
    let js = transformed.code.as_str();
    let rt = Runtime::new().map_err(|e| ScriptError(e.to_string()))?;
    // Filled once Node's realm booted; the runtime cannot be reconfigured
    // from inside a context.
    let tracker: Rc<RefCell<Option<realm::RejectionTracker>>> = Rc::default();
    {
        let tracker = tracker.clone();
        rt.set_host_promise_rejection_tracker(Some(Box::new(
            move |ctx, promise, reason, handled| {
                if let Some(track) = tracker.borrow().as_ref() {
                    track(ctx, promise, reason, handled);
                }
            },
        )));
    }
    rt.set_memory_limit(limits.heap_bytes);
    rt.set_max_stack_size(limits.stack_bytes);
    let flag = cancel.clone();
    let wall_time = limits.wall_time;
    rt.set_interrupt_handler(Some(Box::new(move || {
        flag.load(Ordering::Acquire) || started.elapsed() >= wall_time
    })));
    let revision = catalog_revision(&operations);
    let namespaces = sdk_namespaces(&operations);
    let described = discovery::catalog(&operations, &routes, &namespaces);
    let catalog = serde_json::to_string(&described).map_err(|e| ScriptError(e.to_string()))?;
    let sdk = format!(
        "export const tools=globalThis.__sdk.tools; export const describe=globalThis.__sdk.describe; export const search=globalThis.__sdk.search; {} {} delete globalThis.__sdk;",
        namespaces
            .iter()
            .map(|ns| format!("export const {ns}=globalThis.__sdk[{ns:?}];"))
            .collect::<Vec<_>>()
            .join(" "),
        // The text blocks, when the call has them; a namespace of that name wins.
        if namespaces.contains("text") {
            ""
        } else {
            "export const text=globalThis[Symbol.for('bruh.text')];"
        }
    );
    let modules = modules::Modules::new(cwd.as_deref(), limits.source.clone(), &source);
    rt.set_loader(
        modules::Resolver(modules.clone()),
        (
            rquickjs::loader::BuiltinLoader::default().with_module("bruh", sdk),
            realm::ModuleLoader,
            modules::Loader(modules.clone()),
        ),
    );
    let ctx = Context::full(&rt).map_err(|e| ScriptError(e.to_string()))?;
    // Flushes the script's output and answers its process.exit code, once
    // the context is left however it was left.
    type Finish = Box<dyn Fn() -> Option<i32>>;
    let finish: RefCell<Option<Finish>> = RefCell::new(None);
    // SDK calls only, not Node's filesystem, subprocesses or timers.
    let pending_sdk = Rc::new(Cell::new(0usize));
    let execution = ctx
        .with(|ctx| {
            let accepting = Rc::new(Cell::new(true));
            let submission_open = accepting.clone();
            let pending = Rc::new(Cell::new(0usize));
            let count = Rc::new(Cell::new(0usize));
            let log_size = Rc::new(Cell::new(2usize)); // JSON array brackets
            let submitter = Rc::new(Submitter {
                open: submission_open,
                cancel: cancel.clone(),
                count: count.clone(),
                pending: pending.clone(),
                max_calls: limits.max_calls,
                max_pending: limits.max_pending_calls,
                in_flight: Cell::new(0),
                queued_bytes: Cell::new(0),
                max_queued_bytes: limits.heap_bytes,
                queued: RefCell::new(std::collections::VecDeque::new()),
                requests,
            });
            let names: Vec<_> = operations.iter().map(|o| o.name.clone()).collect();
            let max_bytes = limits.output_bytes;
            let submit = submitter.clone();
            let pending_on_submit = pending_sdk.clone();
            ctx.globals()
                .set(
                    "__submit",
                    Func::from(move |ctx: rquickjs::Ctx<'_>, name: String, args: String| -> rquickjs::Result<u32> {
                        // A plain Error with the reason, not a conversion error.
                        let thrown = |message: String| rquickjs::Exception::throw_message(&ctx, &message);
                        if !names.contains(&name) {
                            return Err(thrown(format!(
                                "unknown tool '{name}'; tools.search('{name}') finds tools by name"
                            )));
                        }
                        if args.len() > max_bytes {
                            return Err(thrown(format!("arguments of '{name}' exceed {max_bytes} bytes")));
                        }
                        let args = serde_json::from_str(&args)
                            .map_err(|e| thrown(format!("arguments of '{name}' are not JSON: {e}")))?;
                        let id = submit
                            .submit(|id| Request::Call { id, name, args })
                            .map_err(|error| match error {
                                rquickjs::Error::FromJs { message: Some(message), .. } => thrown(message),
                                error => error,
                            })?;
                        pending_on_submit.set(pending_on_submit.get() + 1);
                        Ok(id)
                    }),
                )
                .map_err(|e| ScriptError(e.to_string()))?;
            // Handed-over values the guest awaits, by their own ids, and those
            // to poll next: just awaited, or woken.
            type Awaiting = std::collections::BTreeMap<u32, (u64, std::task::Waker)>;
            let awaiting = Rc::new(RefCell::new(Awaiting::new()));
            let fresh = Rc::new(RefCell::new(Vec::<u32>::new()));
            let next_wait = Rc::new(Cell::new(0u32));
            {
                let awaiting = awaiting.clone();
                let fresh = fresh.clone();
                ctx.globals()
                    .set(
                        "__await",
                        Func::from(move |ticket: f64| -> rquickjs::Result<u32> {
                            if !(ticket >= 1.0 && ticket.fract() == 0.0 && ticket < 9e15) {
                                return Err(rquickjs::Error::new_from_js_message(
                                    "handoff",
                                    "ticket",
                                    "invalid handoff ticket",
                                ));
                            }
                            let id = next_wait.get();
                            next_wait.set(id.wrapping_add(1));
                            let waker = std::task::Waker::from(Arc::new(HandoffWake {
                                id,
                                wakes: wakes.clone(),
                            }));
                            awaiting.borrow_mut().insert(id, (ticket as u64, waker));
                            fresh.borrow_mut().push(id);
                            Ok(id)
                        }),
                    )
                    .map_err(|e| ScriptError(e.to_string()))?;
            }
            let stash = Rc::new(RefCell::new(ResponseStash::new(limits.heap_bytes)));
            let node_host = NodeHost {
                submitter: submitter.clone(),
                responses: responses.clone(),
                stash: stash.clone(),
                started,
                wall_time: limits.wall_time,
                heap_bytes: limits.heap_bytes,
                cwd: cwd.clone(),
                scratchpad: scratchpad.clone(),
            };
            modules.set_host(node_host.clone());
            install_node(&ctx, node_host).map_err(|e| js_error(&ctx, e))?;
            // Node's library before any guest or SDK code, while the
            // built-ins it captures as primordials are pristine; after the
            // host natives its bindings use.
            let node_loop = realm::boot(&ctx).map_err(|e| js_error(&ctx, e))?;
            *finish.borrow_mut() = Some(Box::new(node_loop.finisher()));
            // Rejections go to Node's promises.js: 'unhandledRejection', then
            // as uncaught exceptions (--unhandled-rejections=throw).
            *tracker.borrow_mut() = Some(node_loop.rejection_tracker());
            let l = logs.clone();
            let size = log_size.clone();
            let log_limit = limits.log_bytes;
            // process.stdout and process.stderr, which Node's console writes
            // to, are the logs: one entry per line.
            node_loop.set_output(move |text: &str| {
                        let available = log_limit.saturating_sub(size.get());
                        let mut cost = 2 + usize::from(!l.lock().unwrap().is_empty()); // quotes and comma
                        if available < cost {
                            return;
                        }
                        let mut clipped = String::new();
                        for c in text.chars() {
                            let encoded = match c {
                                '"' | '\\' => 2,
                                '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
                                c if c <= '\u{1f}' => 6,
                                c => c.len_utf8(),
                            };
                            if cost + encoded > available {
                                break;
                            }
                            cost += encoded;
                            clipped.push(c);
                        }
                        size.set(size.get() + cost);
                        l.lock().unwrap().push(clipped);
            });
            let boot: Function = ctx
                .eval(include_str!("bootstrap.js"))
                .map_err(|e| js_error(&ctx, e))?;
            let catalog_value = ctx
                .json_parse(catalog.as_bytes())
                .map_err(|e| js_error(&ctx, e))?;
            let namespace_list: Vec<&str> = namespaces.iter().map(String::as_str).collect();
            let complete: Function = boot
                .call((catalog_value, revision.as_str(), namespace_list))
                .map_err(|e| js_error(&ctx, e))?;
            if let Some(text) = &text {
                let blocks = serde_json::to_string(text).map_err(|e| ScriptError(e.to_string()))?;
                let blocks = ctx
                    .json_parse(blocks.as_bytes())
                    .map_err(|e| js_error(&ctx, e))?;
                ctx.eval::<Function, _>(include_str!("text_blocks.js"))
                    .and_then(|define| define.call::<_, ()>((blocks,)))
                    .map_err(|e| js_error(&ctx, e))?;
            }
            let serialize: Function = ctx
                .globals()
                .get("__serialize")
                .map_err(|e| js_error(&ctx, e))?;
            ctx.globals()
                .remove("__serialize")
                .map_err(|e| js_error(&ctx, e))?;
            let settle_handoff: Function = ctx
                .globals()
                .get("__settleHandoff")
                .map_err(|e| js_error(&ctx, e))?;
            ctx.globals()
                .remove("__settleHandoff")
                .map_err(|e| js_error(&ctx, e))?;
            // Node quotes source lines (assert.ok's message) from here.
            ctx.eval::<Function, _>("globalThis[Symbol.for('bruh.node.registerSource')]")
                .and_then(|register| register.call::<_, ()>(("script.js", js)))
                .map_err(|e| js_error(&ctx, e))?;
            let module =
                Module::declare(ctx.clone(), "script.js", js).map_err(|e| js_error(&ctx, e))?;
            modules.metadata(&ctx, &module, "script.js").map_err(|e| js_error(&ctx, e))?;
            let (module, promise) = module.eval().map_err(|e| js_error(&ctx, e))?;
            node_loop.watch_main(&promise).map_err(|e| js_error(&ctx, e))?;
            // `process.emit(name, process.exitCode ?? 0)` for the end of a run.
            let process_event: Function = ctx
                .eval(
                    "(name) => { const p = globalThis.process; if (!p || typeof p.emit !== 'function') return; \
                     const code = p.exitCode ?? 0; if (name === 'exit') p._exiting = true; p.emit(name, code); }",
                )
                .map_err(|e| js_error(&ctx, e))?;
            // Module settlement closes observations but the execution can
            // still be running. Untaken values are dropped with the handoff
            // table, sending an agent's untaken answer to the inbox.
            let mut settled = false;
            let mut poll_after_turn = false;
            loop {
                // process.exit or an uncaught exception: nothing more of the
                // script runs.
                if node_loop.exit_code().is_some() || node_loop.fatal().is_some() {
                    break;
                }
                if stash.borrow().overflow {
                    return Err(ScriptError(stash.borrow().limit_error()));
                }
                if cancel.load(Ordering::Acquire) {
                    return Err(ScriptError("script cancelled".into()));
                }
                if started.elapsed() >= limits.wall_time {
                    return Err(ScriptError(wall_time_exceeded(limits.wall_time)));
                }
                // Jobs exist only after guest code ran, which needs the
                // admission; it is given up only once no job is left.
                let holding = admission.permit.is_some();
                if let Some(result) = promise.result::<JsValue>() {
                    // Host calls stay admitted while the loop runs, as Node's
                    // process keeps its I/O after the main module returned
                    // (a child's stdin written from an event, fs in a timer).
                    settled = true;
                    // A module that threw rejects its promise; Node's
                    // rejection handling reports it (the tracker saw it).
                    if result.is_err() {
                        ctx.catch();
                    }
                    // As Node's process, the script runs while referenced
                    // timers or immediates remain.
                    if pending.get() == 0 {
                        if holding && ctx.execute_pending_job() {
                            continue;
                        }
                        if holding && node_loop.after_callback().map_err(|e| js_error(&ctx, e))? {
                            continue;
                        }
                        if !node_loop.alive() {
                            // Node's SpinEventLoop: 'beforeExit' each time
                            // the loop empties, running what it schedules,
                            // then 'exit' once.
                            admission.reacquire(&cancel, started, limits.wall_time)?;
                            process_event.call::<_, ()>(("beforeExit",)).map_err(|e| js_error(&ctx, e))?;
                            // What the listeners queued runs as part of the
                            // emit; only a live loop brings another round.
                            while ctx.execute_pending_job()
                                || node_loop.after_callback().map_err(|e| js_error(&ctx, e))?
                            {}
                            if node_loop.exit_code().is_some()
                                || node_loop.fatal().is_some()
                                || node_loop.alive() || pending.get() > 0
                            {
                                continue;
                            }
                            process_event.call::<_, ()>(("exit",)).map_err(|e| js_error(&ctx, e))?;
                            break;
                        }
                    }
                }
                if holding && ctx.execute_pending_job() {
                    continue;
                }
                // With the microtask queue empty, the nextTick queue runs.
                if holding && node_loop.after_callback().map_err(|e| js_error(&ctx, e))? {
                    continue;
                }
                let next_timer = node_loop.timeout();
                if next_timer == Some(Duration::ZERO) && !poll_after_turn {
                    admission.reacquire(&cancel, started, limits.wall_time)?;
                    node_loop.turn().map_err(|e| js_error(&ctx, e))?;
                    // Drain guest jobs as usual, then service ready I/O before
                    // another turn. A recurring immediate keeps timeout zero.
                    poll_after_turn = true;
                    continue;
                }
                poll_after_turn = false;
                if !settled {
                    let woken = std::mem::take(&mut *fresh.borrow_mut());
                    let mut delivered = false;
                    for id in woken {
                        let Some(waker) = awaiting.borrow().get(&id).map(|(_, w)| w.clone()) else {
                            continue;
                        };
                        let ticket = awaiting.borrow()[&id].0;
                        let mut context = std::task::Context::from_waker(&waker);
                        let outcome = match &handoffs {
                            Some(handoffs) => handoffs.poll(ticket, &mut context),
                            None => std::task::Poll::Ready(None),
                        };
                        let std::task::Poll::Ready(outcome) = outcome else {
                            continue;
                        };
                        if outcome.is_none()
                            && let Some(error) = handoffs.as_ref().and_then(|handoffs| handoffs.limit_error())
                        {
                            return Err(ScriptError(error.into()));
                        }
                        awaiting.borrow_mut().remove(&id);
                        let (ok, text) = match outcome {
                            Some(Ok(value)) => (true, value.to_string()),
                            Some(Err(error)) => (false, error),
                            None => (false, "nothing was handed over to await".to_string()),
                        };
                        if text.len() > limits.output_bytes {
                            return Err(over_limit(
                                "host result",
                                limits.output_bytes,
                                text.len(),
                                &text,
                                scratchpad.as_deref(),
                            ));
                        }
                        admission.reacquire(&cancel, started, limits.wall_time)?;
                        settle_handoff
                            .call::<_, ()>((id, ok, text))
                            .map_err(|e| js_error(&ctx, e))?;
                        delivered = true;
                    }
                    if delivered {
                        continue;
                    }
                }
                // Responses that arrived during a synchronous child process
                // are delivered first, in arrival order.
                let stashed = stash.borrow_mut().pop();
                if stashed.is_none()
                    && !settled
                    && pending.get() == 0
                    && !node_loop.alive()
                    && awaiting.borrow().is_empty()
                    && fresh.borrow().is_empty()
                {
                    admission.reacquire(&cancel, started, limits.wall_time)?;
                    process_event
                        .call::<_, ()>(("beforeExit",))
                        .map_err(|e| js_error(&ctx, e))?;
                    while ctx.execute_pending_job()
                        || node_loop.after_callback().map_err(|e| js_error(&ctx, e))?
                    {}
                    if node_loop.exit_code().is_some()
                        || node_loop.fatal().is_some()
                        || promise.result::<JsValue>().is_some()
                        || pending.get() > 0
                        || node_loop.alive()
                        || !awaiting.borrow().is_empty()
                        || !fresh.borrow().is_empty()
                    {
                        continue;
                    }
                    return Err(ScriptError("unsettled top-level await (exit code 13)".into()));
                }
                let response = match stashed {
                    Some(response) => Ok(response),
                    None => {
                        // Only waiting now: let another script run meanwhile.
                        admission.release();
                        // Host calls are polled for promptly; a script that
                        // only awaits agents is woken by their answers.
                        let timeout = Duration::from_millis(if pending.get() > 0 { 5 } else { 50 });
                        let timeout = next_timer.map_or(timeout, |timer| timer.min(timeout));
                        let response = responses.recv_timeout(timeout);
                        if let Ok((
                            _,
                            Response::Value(_)
                            | Response::Process(_)
                            | Response::Fs(_)
                            | Response::Child(..),
                        )) = &response
                        {
                            submitter.received();
                        }
                        response
                    }
                };
                if response.is_ok() {
                    admission.reacquire(&cancel, started, limits.wall_time)?;
                }
                match response {
                    Ok((id, Response::Value(result))) => {
                        pending.set(pending.get() - 1);
                        pending_sdk.set(pending_sdk.get() - 1);
                        let (ok, text) = match result {
                            Ok(value) => (true, value.to_string()),
                            Err(error) => (false, error.message),
                        };
                        if text.len() > limits.output_bytes {
                            return Err(over_limit(
                                "host result",
                                limits.output_bytes,
                                text.len(),
                                &text,
                                scratchpad.as_deref(),
                            ));
                        }
                        complete
                            .call::<_, ()>((id, ok, text))
                            .map_err(|e| js_error(&ctx, e))?;
                        node_loop.after_callback().map_err(|e| js_error(&ctx, e))?;
                    }
                    // Only synchronous waits submit processes; they take
                    // their own answers.
                    Ok((_, Response::Process(_))) => pending.set(pending.get() - 1),
                    Ok((id, Response::Fs(result))) => {
                        pending.set(pending.get() - 1);
                        let (ok, meta, bytes) = fs_values(&ctx, result).map_err(|e| js_error(&ctx, e))?;
                        node_loop
                            .complete(id, ok, meta, bytes)
                            .map_err(|e| js_error(&ctx, e))?;
                        node_loop.after_callback().map_err(|e| js_error(&ctx, e))?;
                    }
                    Ok((id, Response::Child(ok, meta))) => {
                        pending.set(pending.get() - 1);
                        let none = JsValue::new_undefined(ctx.clone());
                        node_loop
                            .complete(id, ok, meta, none)
                            .map_err(|e| js_error(&ctx, e))?;
                        node_loop.after_callback().map_err(|e| js_error(&ctx, e))?;
                    }
                    Ok((handle, Response::WatchEvent(event))) => {
                        let none = JsValue::new_undefined(ctx.clone());
                        node_loop
                            .event(handle, "change", fs::watch_event(&event), none)
                            .map_err(|e| js_error(&ctx, e))?;
                        node_loop.after_callback().map_err(|e| js_error(&ctx, e))?;
                    }
                    Ok((handle, Response::ChildEvent(event, _permit))) => {
                        let (kind, meta, bytes) = child::event(event);
                        let bytes = match bytes {
                            Some(bytes) => rquickjs::ArrayBuffer::new_copy(ctx.clone(), bytes)
                                .map_err(|e| js_error(&ctx, e))?
                                .into_value(),
                            None => JsValue::new_undefined(ctx.clone()),
                        };
                        node_loop
                            .event(handle, kind, meta, bytes)
                            .map_err(|e| js_error(&ctx, e))?;
                        node_loop.after_callback().map_err(|e| js_error(&ctx, e))?;
                    }
                    Ok((id, Response::Woken)) => fresh.borrow_mut().push(id),
                    Err(_) => {}
                }
            }
            admission.reacquire(&cancel, started, limits.wall_time)?;
            if let Some(text) = node_loop.fatal() {
                return Err(ScriptError(text));
            }
            match node_loop.exit_code() {
                // Exited before the module settled: there is no result.
                Some(0) if promise.result::<JsValue>().is_none_or(|result| result.is_err()) => {
                    return Ok(Execution { value: Value::Null, returned: false, logs: Vec::new() });
                }
                Some(0) => {}
                Some(code) => return Err(ScriptError(format!("process.exit({code})"))),
                None => {}
            }
            accepting.set(false);
            let namespace = module.namespace().map_err(|e| js_error(&ctx, e))?;
            let mut exported_bytes = 0usize;
            // Kept, so an overflow can store all of them.
            let mut exports: Vec<(String, String)> = Vec::new();
            for key in namespace.keys::<String>() {
                let key = key.map_err(|e| js_error(&ctx, e))?;
                if key == "default" {
                    continue;
                }
                let exported: JsValue = namespace.get(&key).map_err(|e| js_error(&ctx, e))?;
                let encoded: Option<String> = serialize
                    .call((exported, false))
                    .map_err(|e| js_error(&ctx, e))?;
                exported_bytes =
                    exported_bytes.saturating_add(encoded.as_ref().map_or(0, String::len));
                if let Some(encoded) = encoded {
                    exports.push((key, encoded));
                }
            }
            if exported_bytes > limits.output_bytes {
                // Every named export, as one JSON object.
                let object = exports
                    .iter()
                    .map(|(key, value)| format!("{}:{value}", Value::String(key.clone())))
                    .collect::<Vec<_>>()
                    .join(",");
                return Err(over_limit(
                    "export",
                    limits.output_bytes,
                    exported_bytes,
                    &format!("{{{object}}}"),
                    scratchpad.as_deref(),
                ));
            }
            let value: JsValue = namespace.get("default").map_err(|e| js_error(&ctx, e))?;
            let text: Option<String> = serialize.call((value,)).map_err(|e| js_error(&ctx, e))?;
            let bytes = text.as_ref().map_or(0, String::len);
            if bytes.saturating_add(exported_bytes) > limits.output_bytes {
                // The limit counts the named exports too, so the size does;
                // the file holds the default value, which is what was cut.
                return Err(over_limit(
                    if exported_bytes > 0 {
                        "result with its exports"
                    } else {
                        "result"
                    },
                    limits.output_bytes,
                    bytes.saturating_add(exported_bytes),
                    text.as_deref().unwrap_or_default(),
                    scratchpad.as_deref(),
                ));
            }
            let value = match &text {
                Some(text) => serde_json::from_str(text).map_err(|e| ScriptError(e.to_string()))?,
                None => Value::Null,
            };
            Ok(Execution {
                value,
                returned: text.is_some(),
                logs: logs.lock().unwrap().clone(),
            })
        })
        .map_err(|error| {
            let mapped = transform::remap(error, &transformed.map);
            runtime_hint(
                modules.remap(transform::shift_line_one(mapped, transformed.line_one_shift)),
                pending_sdk.get() > 0,
                &source,
            )
        });
    // The interrupt handler stops the guest wherever it is — in Node's
    // bootstrap, a module, a binding — and QuickJS only says "interrupted".
    let execution = execution.map_err(|error| {
        if !error.0.contains("interrupted") {
            error
        } else if cancel.load(Ordering::Acquire) {
            ScriptError("script cancelled".into())
        } else if started.elapsed() >= limits.wall_time {
            ScriptError(wall_time_exceeded(limits.wall_time))
        } else {
            error
        }
    });
    // A partial last line is output too; an exit ends the script whatever
    // was unwinding when it was called.
    let exit = finish.borrow().as_ref().and_then(|finish| finish());
    let lines = logs.lock().unwrap().clone();
    match (exit, execution) {
        (Some(0), Err(_)) => Ok(Execution {
            value: Value::Null,
            returned: false,
            logs: lines,
        }),
        (Some(code), Err(_)) if code != 0 => Err(ScriptError(format!("process.exit({code})"))),
        (_, Ok(execution)) => Ok(Execution {
            logs: lines,
            ..execution
        }),
        (_, Err(error)) => Err(error),
    }
}
/// Host-call admission shared by tool calls and child processes.
struct Submitter {
    open: std::rc::Rc<std::cell::Cell<bool>>,
    cancel: Arc<AtomicBool>,
    count: std::rc::Rc<std::cell::Cell<usize>>,
    /// Admitted calls whose result has not been delivered: in flight or queued.
    pending: std::rc::Rc<std::cell::Cell<usize>>,
    max_calls: usize,
    /// Calls the host runs at once. More are queued, not refused.
    max_pending: usize,
    in_flight: std::cell::Cell<usize>,
    queued_bytes: std::cell::Cell<usize>,
    max_queued_bytes: usize,
    queued: std::cell::RefCell<std::collections::VecDeque<(Request, usize)>>,
    requests: tokio::sync::mpsc::UnboundedSender<Request>,
}
impl Submitter {
    fn submit(&self, request: impl FnOnce(u32) -> Request) -> rquickjs::Result<u32> {
        if !self.open.get() || self.cancel.load(Ordering::Acquire) {
            return Err(rquickjs::Error::new_from_js_message(
                "call",
                "host",
                "the script has ended or was cancelled; no more calls are admitted",
            ));
        }
        if self.count.get() >= self.max_calls {
            return Err(rquickjs::Error::new_from_js_message(
                "call",
                "host",
                format!(
                    "host-call limit exceeded: script.max_calls is {}",
                    self.max_calls
                ),
            ));
        }
        let id = u32::try_from(self.count.get())
            .map_err(|_| rquickjs::Error::new_from_js("call", "id"))?;
        let request = request(id);
        if self.in_flight.get() < self.max_pending {
            self.requests
                .send(request)
                .map_err(|_| rquickjs::Error::new_from_js("call", "closed host"))?;
            self.in_flight.set(self.in_flight.get() + 1);
        } else {
            // A Promise.all over many calls is ordinary code: run them as
            // capacity frees, in submission order, rather than fail it.
            let bytes = request.retained_bytes();
            let total = self.queued_bytes.get().saturating_add(bytes);
            if total > self.max_queued_bytes {
                return Err(rquickjs::Error::new_from_js_message(
                    "call",
                    "host",
                    format!(
                        "queued host request byte limit exceeded ({} bytes; interpreter heap limit)",
                        self.max_queued_bytes
                    ),
                ));
            }
            self.queued.borrow_mut().push_back((request, bytes));
            self.queued_bytes.set(total);
        }
        self.count.set(self.count.get() + 1);
        self.pending.set(self.pending.get() + 1);
        Ok(id)
    }

    /// A result arrived from the host: its slot is free for the next queued
    /// call. Delivery to the guest, which settles `pending`, may come later.
    fn received(&self) {
        self.in_flight.set(self.in_flight.get().saturating_sub(1));
        while self.in_flight.get() < self.max_pending {
            let Some((request, bytes)) = self.queued.borrow_mut().pop_front() else {
                break;
            };
            self.queued_bytes.set(self.queued_bytes.get() - bytes);
            // A closed host fails every call anyway; the loop reports it.
            if self.requests.send(request).is_err() {
                break;
            }
            self.in_flight.set(self.in_flight.get() + 1);
        }
    }
}

type Responses = std::rc::Rc<mpsc::Receiver<(u32, Response)>>;

/// What the Node natives share with the interpreter loop.
#[derive(Clone)]
struct NodeHost {
    submitter: std::rc::Rc<Submitter>,
    responses: Responses,
    stash: std::rc::Rc<std::cell::RefCell<ResponseStash>>,
    started: Instant,
    wall_time: Duration,
    heap_bytes: usize,
    cwd: Option<std::path::PathBuf>,
    scratchpad: Option<std::path::PathBuf>,
}

/// A result too large to hand back: say which limit, how large it was, and
/// where the whole of it now is, so the model can read it from there instead of
/// running the work again.
/// `size` is what the limit measured, which can be more than `text`.
fn over_limit(
    what: &str,
    limit: usize,
    size: usize,
    text: &str,
    scratchpad: Option<&std::path::Path>,
) -> ScriptError {
    let saved = bruh_core::tools::spill::output_dir(scratchpad)
        .and_then(|dir| bruh_core::tools::spill::Spill::SCRIPT.save(text, &dir));
    let head = format!(
        "{what} byte limit of {} exceeded ({})",
        byte_size(limit),
        byte_size(size)
    );
    ScriptError(match saved {
        Ok(path) => format!("{head}; output stored in {}", path.display()),
        Err(error) => format!("{head}; the output could not be stored: {error}"),
    })
}

/// `512 bytes`, `32.0 KiB`, `1.0 MiB`.
fn byte_size(bytes: usize) -> String {
    const KIB: f64 = 1024.0;
    let n = bytes as f64;
    if n >= KIB * KIB {
        format!("{:.1} MiB", n / (KIB * KIB))
    } else if n >= KIB {
        format!("{:.1} KiB", n / KIB)
    } else {
        format!("{bytes} bytes")
    }
}

fn host_error(message: impl Into<String>) -> rquickjs::Error {
    rquickjs::Error::new_from_js_message("child_process", "host", message.into())
}

/// The bytes of an optional trailing argument.
fn optional_bytes(
    value: rquickjs::function::Opt<rquickjs::Value<'_>>,
) -> rquickjs::Result<Option<Vec<u8>>> {
    match value.0 {
        Some(value) => input_bytes(&value),
        None => Ok(None),
    }
}

fn input_bytes(value: &rquickjs::Value<'_>) -> rquickjs::Result<Option<Vec<u8>>> {
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    let array = rquickjs::TypedArray::<u8>::from_value(value.clone())?;
    // Copied before any JavaScript can run again.
    Ok(Some(
        unsafe { array.as_bytes() }
            .ok_or_else(|| host_error("input buffer is detached"))?
            .to_vec(),
    ))
}

/// `(ok, meta | refusal, stdout, stderr)`. Copies count against the heap limit.
fn process_values<'js>(
    ctx: &rquickjs::Ctx<'js>,
    result: Result<bruh_core::process_run::Output, String>,
) -> rquickjs::Result<(
    bool,
    String,
    rquickjs::ArrayBuffer<'js>,
    rquickjs::ArrayBuffer<'js>,
)> {
    let (ok, meta, stdout, stderr) = match result {
        Ok(output) => (true, node::meta(&output), output.stdout, output.stderr),
        Err(refusal) => (false, refusal, Vec::new(), Vec::new()),
    };
    Ok((
        ok,
        meta,
        rquickjs::ArrayBuffer::new_copy(ctx.clone(), stdout)?,
        rquickjs::ArrayBuffer::new_copy(ctx.clone(), stderr)?,
    ))
}

/// Block the interpreter thread until host call `id` answers, as Node's sync
/// APIs block its event loop. Cancellation and the wall deadline still end
/// the wait. Other responses that arrive meanwhile are stashed for the guest.
fn wait_sync(host: &NodeHost, id: u32) -> rquickjs::Result<Response> {
    loop {
        if host.submitter.cancel.load(Ordering::Acquire) {
            return Err(host_error("script cancelled"));
        }
        if host.started.elapsed() >= host.wall_time {
            return Err(host_error(wall_time_exceeded(host.wall_time)));
        }
        match host.responses.recv_timeout(Duration::from_millis(5)) {
            Ok((done, response))
                if done == id
                    && !matches!(
                        response,
                        Response::Woken | Response::ChildEvent(..) | Response::WatchEvent(_)
                    ) =>
            {
                host.submitter.received();
                host.submitter.pending.set(host.submitter.pending.get() - 1);
                return Ok(response);
            }
            Ok(other) => {
                // Received now, so a queued call can start; the guest sees it
                // after this synchronous call.
                let call = !matches!(
                    other.1,
                    Response::Woken | Response::ChildEvent(..) | Response::WatchEvent(_)
                );
                if let Err(error) = host.stash.borrow_mut().push(other) {
                    host.submitter.open.set(false);
                    return Err(host_error(error));
                }
                if call {
                    host.submitter.received();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(host_error("host closed")),
        }
    }
}

/// `(ok, meta, bytes)` of a filesystem answer; bytes are an ArrayBuffer, or
/// undefined when there are none. The copy counts against the heap.
fn fs_values<'js>(
    ctx: &rquickjs::Ctx<'js>,
    result: Result<bruh_core::fs_op::Response, bruh_core::fs_op::Error>,
) -> rquickjs::Result<(bool, String, rquickjs::Value<'js>)> {
    let (ok, meta, bytes) = fs::encode(result);
    let bytes = match bytes {
        Some(bytes) => rquickjs::ArrayBuffer::new_copy(ctx.clone(), bytes)?.into_value(),
        None => rquickjs::Value::new_undefined(ctx.clone()),
    };
    Ok((ok, meta, bytes))
}

fn install_node<'js>(ctx: &rquickjs::Ctx<'js>, host: NodeHost) -> rquickjs::Result<()> {
    use rquickjs::{Function, Value as JsValue};
    let globals = ctx.globals();
    globals.set(
        "__scratchpad",
        host.scratchpad
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
    )?;
    let fs_host = host.clone();
    let heap = host.heap_bytes;
    if let Some(cwd) = &host.cwd {
        globals.set("__cwd", cwd.to_string_lossy().into_owned())?;
    }
    // spawn_sync's: a non-streaming process, admitted as `bash`, that blocks
    // until it ends; the realm takes it as `natives.processSync`.
    globals.set(
        "__execSync",
        Function::new(
            ctx.clone(),
            move |ctx: rquickjs::Ctx<'js>,
                  request: String,
                  input: JsValue<'js>|
                  -> rquickjs::Result<
                rquickjs::convert::List<(
                    bool,
                    String,
                    rquickjs::ArrayBuffer<'js>,
                    rquickjs::ArrayBuffer<'js>,
                )>,
            > {
                let (api, request) =
                    node::Call::parse(&request, input_bytes(&input)?, heap).map_err(host_error)?;
                let id = host
                    .submitter
                    .submit(|id| Request::Process { id, api, request })?;
                // The owner kills the child if the wait ends early.
                match wait_sync(&host, id)? {
                    Response::Process(result) => {
                        process_values(&ctx, result).map(rquickjs::convert::List)
                    }
                    _ => Err(host_error("unexpected host response")),
                }
            },
        )?,
    )?;
    let child_submitter = fs_host.submitter.clone();
    globals.set(
        "__child",
        Function::new(
            ctx.clone(),
            move |request: String,
                  data: rquickjs::function::Opt<JsValue<'js>>|
                  -> rquickjs::Result<u32> {
                let op = child::parse(&request).map_err(host_error)?;
                let data = optional_bytes(data)?;
                child_submitter.submit(|id| Request::Child { id, op, data })
            },
        )?,
    )?;
    let child_host = fs_host.clone();
    globals.set(
        "__childSync",
        Function::new(
            ctx.clone(),
            move |request: String,
                  data: rquickjs::function::Opt<JsValue<'js>>|
                  -> rquickjs::Result<rquickjs::convert::List<(bool, String)>> {
                let op = child::parse(&request).map_err(host_error)?;
                let data = optional_bytes(data)?;
                let id = child_host
                    .submitter
                    .submit(|id| Request::Child { id, op, data })?;
                match wait_sync(&child_host, id)? {
                    Response::Child(ok, meta) => Ok(rquickjs::convert::List((ok, meta))),
                    _ => Err(host_error("unexpected host response")),
                }
            },
        )?,
    )?;
    let watch_host = fs_host.clone();
    globals.set(
        "__watchSync",
        Function::new(
            ctx.clone(),
            move |request: String| -> rquickjs::Result<rquickjs::convert::List<(bool, String)>> {
                let op = fs::parse_watch(&request).map_err(host_error)?;
                let id = watch_host
                    .submitter
                    .submit(|id| Request::Watch { id, op })?;
                match wait_sync(&watch_host, id)? {
                    Response::Child(ok, meta) => Ok(rquickjs::convert::List((ok, meta))),
                    _ => Err(host_error("unexpected host response")),
                }
            },
        )?,
    )?;
    let fs_submitter = fs_host.submitter.clone();
    globals.set("__heapBytes", heap as f64)?;
    globals.set(
        "__fs",
        Function::new(
            ctx.clone(),
            move |request: String,
                  data: rquickjs::function::Opt<JsValue<'js>>|
                  -> rquickjs::Result<u32> {
                let request =
                    fs::parse(&request, optional_bytes(data)?, heap).map_err(host_error)?;
                fs_submitter.submit(|id| Request::Fs { id, request })
            },
        )?,
    )?;
    globals.set(
        "__fsSync",
        Function::new(
            ctx.clone(),
            move |ctx: rquickjs::Ctx<'js>,
                  request: String,
                  data: rquickjs::function::Opt<JsValue<'js>>|
                  -> rquickjs::Result<rquickjs::convert::List<(bool, String, JsValue<'js>)>> {
                let request = fs::parse(&request, optional_bytes(data)?, heap).map_err(host_error)?;
                let id = fs_host.submitter.submit(|id| Request::Fs { id, request })?;
                match wait_sync(&fs_host, id)? {
                    Response::Fs(result) => fs_values(&ctx, result).map(rquickjs::convert::List),
                    _ => Err(host_error("unexpected host response")),
                }
            },
        )?,
    )?;
    Ok(())
}

/// An uncaught error as Node prints it: its stack, which begins with
/// `Name: message` (V8's format), or the message when it has none.
fn exception_text(exception: &rquickjs::Exception<'_>) -> String {
    let stack = exception
        .get::<_, rquickjs::Value<'_>>("stack")
        .ok()
        .and_then(|stack| stack.as_string().and_then(|s| s.to_string().ok()))
        .filter(|stack| !stack.is_empty());
    if let Some(stack) = stack {
        return stack;
    }
    let message = exception.message().unwrap_or_default();
    match exception.get::<_, String>("name") {
        Ok(name) if !name.is_empty() && !message.is_empty() => format!("{name}: {message}"),
        Ok(name) if !name.is_empty() => name,
        _ => message,
    }
}

fn js_error(ctx: &rquickjs::Ctx<'_>, error: rquickjs::Error) -> ScriptError {
    if error.is_exception() {
        let value = ctx.catch();
        if let Some(exception) = value.as_exception() {
            return ScriptError(exception_text(exception));
        }
        ScriptError(format!("JavaScript exception: {value:?}"))
    } else {
        ScriptError(error.to_string())
    }
}

/// Revision of catalog names, documentation and schemas; independent of input order.
pub fn catalog_revision(operations: &[Operation]) -> String {
    use sha2::{Digest, Sha256};
    let mut sorted = operations.to_vec();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&sorted).expect("operation serializes"))
    )
}

#[cfg(test)]
mod friction_tests;
#[cfg(test)]
mod handoff_tests;
#[cfg(test)]
mod module_tests;
#[cfg(test)]
mod native_sdk_tests;
#[cfg(test)]
mod describe_tests;
#[cfg(test)]
mod node_tests;
#[cfg(test)]
mod source_safety_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod text_tests;

// Fail closed before invoking the recursive parser. This intentionally counts
// literal/comment contents too: no second, incomplete JS lexer guards Oxc.
fn check_complexity(source: &str, limits: &SourceLimits) -> Result<(), ScriptError> {
    let (mut characters, mut units, mut depth) = (0usize, 0usize, 0usize);
    let mut in_word = false;
    for c in source.chars() {
        if c.is_whitespace() {
            in_word = false;
            continue;
        }
        characters += 1;
        let word = c.is_alphanumeric() || c == '_' || c == '$';
        if !word || !in_word {
            units += 1;
        }
        in_word = word;
        if matches!(c, '(' | '[' | '{') {
            depth += 1;
        }
        if matches!(c, ')' | ']' | '}') {
            depth = depth.saturating_sub(1);
        }
        if characters > limits.characters
            || units > limits.lexical_units
            || depth > limits.delimiter_depth
        {
            return Err(ScriptError(format!(
                "source complexity limit exceeded ({} non-whitespace characters, {} lexical units, {} delimiter depth; literal/comment contents count; configurable in script.source)",
                limits.characters, limits.lexical_units, limits.delimiter_depth
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
fn spawn_worker<T: Send + 'static>(
    admission: tokio::sync::OwnedSemaphorePermit,
    work: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<T>> {
    spawn_admitted(admission, move |admission| {
        let _admission = admission;
        work()
    })
}

/// A worker that owns its admission and decides when to hold it.
fn spawn_admitted<T: Send + 'static>(
    admission: tokio::sync::OwnedSemaphorePermit,
    work: impl FnOnce(tokio::sync::OwnedSemaphorePermit) -> T + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<T>> {
    std::thread::Builder::new()
        .name("bruh-script".into())
        .stack_size(64 * 1024 * 1024)
        .spawn(move || work(admission))
}
