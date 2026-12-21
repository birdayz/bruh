use crate::{Limits, SecretHandleCheck, TypeScriptEngine};
use bruh_core::tool::{Async, Concurrency, Tool, ToolCtx, ToolDef, ToolOut};

/// The runtime: what holds for every script, whatever it calls. Functions are
/// documented by their tools, delivered by `describe()`, `search()` and the
/// pinned block the catalog appends (`docs/specs/tools.md#documentation-and-delivery`).
const SCRIPT_DESCRIPTION: &str = "Run TypeScript with Node's standard library (fs, child_process, path, \
process, Buffer, util, events, streams, timers) and bruh's SDK, in which every other tool is a \
function. Prefer combining related steps (search/read, transform, edit/write, run tests, call \
services) into one script call instead of separate round trips; use Promise.all for independent \
work. Example: import { globSync, readFileSync, writeFileSync } from 'node:fs'; const changed = []; \
for (const f of globSync('src/**/*.ts')) { const text = readFileSync(f, 'utf8'); const next = \
text.replaceAll('oldName', 'newName'); if (next !== text) { writeFileSync(f, next); \
changed.push(f); } } return changed;

Modules: every SDK name is a global and an export of 'bruh'. Local ES module imports (.ts, .mts, \
.js, .mjs, and .json with { type: 'json' }) require explicit extensions and resolve from the \
working directory (or importing file). Also global: SCRATCH (the session scratchpad directory), \
CWD, sleep(ms), and node's fs and path modules without an import.

Results: console output comes first, then the top-level return or export default (strings \
verbatim, other values as YAML-like text). An SDK call resolves to its typed value and throws \
Error on failure. Effects are not rolled back on failure or cancellation; expected_revision \
rejects stale catalogs before effects.

Limits: file reads are checked like the read tool, writes like write and processes like bash; a \
refusal throws ERR_ACCESS_DENIED, and local edits/writes render file diffs. fetch/sockets, \
node:crypto and npm packages are unavailable (use bash with curl/python3/sha256sum; pass text as \
bash`printf '%s' ${text} | sha256sum` or execFileSync('sha256sum', {input: text}), not JSON inside \
shell quotes).

Background: a script still running after 2 minutes moves to the background rather than being \
stopped; the receipt has its future_id and a completion notice tells you when to collect it with \
tasks.collect(id). Background calls return TaskHandle objects (.id, .status(), .collect(), \
.wait(), .cancel()); a future_id stays valid across scripts of this agent.

Discovery: describe() outlines the SDK, describe('path') or describe(object) declares one part \
with its documentation, and search('words') finds functions anywhere; both return TypeScript \
declarations as a string, so return or log it to read it.";

#[derive(Clone, Default)]
pub struct TypeScriptTool {
    engine: TypeScriptEngine,
}
impl TypeScriptTool {
    pub fn new(limits: Limits) -> Self {
        Self::with_managed_limits(bruh_core::managed::Managed::fixed(limits))
    }
    pub fn with_managed_limits(limits: bruh_core::managed::Managed<Limits>) -> Self {
        Self {
            engine: TypeScriptEngine {
                limits,
                secret_guard: None,
            },
        }
    }
    pub fn with_secret_guard(mut self, guard: SecretHandleCheck) -> Self {
        self.engine = self.engine.with_secret_guard(guard);
        self
    }
    pub fn definition(&self) -> ToolDef {
        ToolDef {
            name:"script".into(),
            description:SCRIPT_DESCRIPTION.into(),
            parameters:serde_json::json!({"type":"object","properties":{"source":{"type":"string","description":"TypeScript module source; a top-level return or default export supplies the result."},"expected_revision":{"type":"string","description":"Optional catalog revision returned by tools.describe."},"timeout_ms":{"type":"integer","minimum":1,"description":"Optional wall-clock timeout in milliseconds (capped at the configured deadline). Given, the call waits for the script until then; omitted, a script still running after 2 minutes moves to the background."}},"required":["source"],"additionalProperties":false}),
            asyncness:Async::Sometimes,
            concurrency:Concurrency::Exclusive,
            doc: None,
        }
    }
}
#[async_trait::async_trait]
impl Tool for TypeScriptTool {
    fn coordinator(&self) -> Option<&dyn bruh_core::execution::Coordinator> {
        Some(&self.engine)
    }
    fn renderer(&self) -> Option<&dyn bruh_core::tool::ToolRenderer> {
        Some(self)
    }
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        ToolOut::err("script requires an invocation-scoped host")
    }
}

impl bruh_core::tool::ToolRenderer for TypeScriptTool {
    fn render(
        &self,
        args: &serde_json::Value,
        done: &bruh_core::tool::Done,
    ) -> Option<bruh_core::tool::ToolPresentation> {
        use bruh_core::tool::{CodeExecution, ToolPresentation};
        let source = args.get("source")?.as_str()?.to_owned();
        let envelope: serde_json::Value = serde_json::from_str(&done.text).unwrap_or_default();
        let result = envelope.get("result").unwrap_or(&envelope);
        let value = result
            .get("value")
            .map(|value| crate::result::fit(value, 32 * 1024));
        let logs = result
            .get("logs")
            .and_then(serde_json::Value::as_array)
            .map(|logs| {
                logs.iter()
                    .filter_map(|line| line.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let mut logs: Vec<String> = logs;
        let mut error = envelope
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .or_else(|| done.is_error.then(|| done.text.clone()));
        // A script that ran and failed: what it logged, and what ended it.
        if let Some(failure) = error
            .as_deref()
            .and_then(|error| serde_json::from_str::<serde_json::Value>(error).ok())
            .filter(|failure| failure.get("text").is_some())
        {
            logs = failure
                .get("logs")
                .and_then(serde_json::Value::as_array)
                .map(|logs| {
                    logs.iter()
                        .filter_map(|line| line.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            error = failure
                .get("error")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
        }
        let calls = done.execution_trace().to_vec();
        Some(ToolPresentation::CodeExecution(Box::new(CodeExecution {
            language: "typescript".into(),
            source,
            value,
            logs,
            error,
            calls,
            omitted: done.execution_omitted(),
            files: done.file_changes().to_vec(),
            commits: done.commits().to_vec(),
            pushes: done.pushes().to_vec(),
            tests: done.tests().to_vec(),
            schedules: done.schedules().to_vec(),
            schedules_omitted: done.schedules_omitted(),
            skills: done.skills().to_vec(),
            skills_omitted: done.skills_omitted(),
            messages: done.messages().to_vec(),
            messages_omitted: done.messages_omitted(),
        })))
    }
}
