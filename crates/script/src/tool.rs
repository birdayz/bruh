use crate::{Limits, SecretHandleCheck, TypeScriptEngine};
use bruh_core::tool::{Async, Concurrency, Tool, ToolCtx, ToolDef, ToolOut};

#[derive(Clone)]
pub struct TypeScriptTool {
    engine: TypeScriptEngine,
    /// `tools.tasks.poll_wait`, which the description's task sentences follow.
    poll_wait: Option<std::time::Duration>,
}

impl Default for TypeScriptTool {
    fn default() -> Self {
        Self {
            engine: TypeScriptEngine::default(),
            poll_wait: Some(bruh_core::task::DEFAULT_POLL_WAIT),
        }
    }
}

/// The description's sentences about collecting background results, as
/// `poll_wait` makes them: with held polls and notices that carry results,
/// or without.
fn task_sentences(poll_wait: Option<std::time::Duration>) -> [String; 2] {
    match poll_wait {
        None => [
            "(the receipt has its future_id; a completion notice tells you when to collect it)".into(),
            "Prefer collecting after its completion notice: return await tasks.collect(id). Before that, {now:true} checks immediately and {waitMs:30000} only waits up to 30 seconds; if still pending, either returns {id,state,ready:false} for the original task without stopping it.".into(),
        ],
        Some(wait) => [
            "(the receipt has its future_id; its completion notice includes the result)".into(),
            format!(
                "Its completion notice includes the result, so nothing needs collecting after it (return await tasks.collect(id) still returns it as a value). A script that does nothing but check running tasks ({{now:true}}, a short waitMs, tasks.status) is held until one of them finishes, new input arrives, or up to {}; a check of a task still unfinished then returns {{id,state,ready:false}} without stopping it.",
                bruh_core::tools::spoken_wait(wait)
            ),
        ],
    }
}

/// `description` with its task sentences changed from `from`'s to `to`'s,
/// leaving whatever a wrapper added.
fn retell(
    description: &str,
    from: Option<std::time::Duration>,
    to: Option<std::time::Duration>,
) -> String {
    let mut description = description.to_owned();
    for (old, new) in task_sentences(from).iter().zip(task_sentences(to)) {
        description = description.replacen(old.as_str(), &new, 1);
    }
    description
}
impl TypeScriptTool {
    pub fn new(limits: Limits) -> Self {
        Self::with_managed_limits(bruh_core::managed::Managed::fixed(limits))
    }
    pub fn with_managed_limits(limits: bruh_core::managed::Managed<Limits>) -> Self {
        Self {
            engine: TypeScriptEngine {
                limits,
                ..TypeScriptEngine::default()
            },
            poll_wait: Some(bruh_core::task::DEFAULT_POLL_WAIT),
        }
    }
    pub fn with_secret_guard(mut self, guard: SecretHandleCheck) -> Self {
        self.engine = self.engine.with_secret_guard(guard);
        self
    }
    pub fn definition(&self) -> ToolDef {
        ToolDef {
            name: "script".into(),
            description: retell(
                "Run TypeScript with Node's standard library (fs, child_process, path, process, Buffer, util, events, streams, timers) and bruh's script-native SDK. Prefer combining related steps (search/read, transform, edit/write, run tests, call services) into one script call instead of separate round trips; use Promise.all for independent work. bash(cmd) resolves to {exitCode, stdout, stderr} for every exit status: check exitCode; a nonzero exit is data and never throws, so independent commands in Promise.all all report back. Example: import { globSync, readFileSync, writeFileSync } from 'node:fs'; const changed = []; for (const f of globSync('src/**/*.ts')) { const text = readFileSync(f, 'utf8'); const next = text.replaceAll('oldName', 'newName'); if (next !== text) { writeFileSync(f, next); changed.push(f); } } return changed; File reads are checked like the read tool, writes like write and processes like bash; a refusal throws ERR_ACCESS_DENIED, and local edits/writes render file diffs. Note: fetch/sockets, node:crypto and npm packages are unavailable in JS (use bash with curl/python3/sha256sum when needed; pass text as bash`printf '%s' ${text} | sha256sum` or execFileSync('sha256sum', {input: text}), not JSON inside shell quotes). Globals and 'bruh' module exports (when permitted): read(path, {offset?, limit?}) (on an image (PNG, JPEG, WebP, GIF) the picture is shown to you with the script's result, whether or not you return it: this is how you look at a rendered plot, frame or screenshot), read.text(path), read.json(path), read.lines(path); edit(path, oldText, newText, {all?}) or edit(path, [[old1, new1], ...]); write(path, content), write.json(path, value); bash(cmd, {timeoutMs?, background?, detach?}) (resolves {exitCode, stdout, stderr}, stdout and stderr apart and unparsed (JSON.parse(r.stdout) for JSON); its string form is stdout, so `${r}` and r + '' use the output; it rejects only without an exit status: a refusal, a timeout or a signal; a command runs until it ends unless timeoutMs stops it, and a script still running after 2 minutes moves to the background (the receipt has its future_id; a completion notice tells you when to collect it) rather than being stopped), bash`cmd ${arg}` (shell-quotes interpolations; double \\x/\\u backslashes to pass them through), bash.bg(cmd) (stops at one-shot exit; use bash(cmd, {detach: true}) on local Unix only if the service must outlive the session); tasks.list(), tasks.status(id), tasks.collect(id, {now?, waitMs?}), tasks.cancel(id), tasks.start(tool, args) (background calls return TaskHandle objects with .id, .status(), .collect(), .wait(), .cancel()). For a receipt, use the whole future_id across scripts of this agent. Prefer collecting after its completion notice: return await tasks.collect(id). Before that, {now:true} checks immediately and {waitMs:30000} only waits up to 30 seconds; if still pending, either returns {id,state,ready:false} for the original task without stopping it. During the automatic foreground window a bounded wait may be shortened to leave time to return (reason: foreground_window if still pending); wait for the original task's notice. An unbounded wait can hand off the collecting script itself; its new receipt is not the original task. Collecting a failed task throws its original failure. skills.list(), skills.load(id) (a load retains instructions in the conversation: return from the script right after loading so you can read those instructions before continuing); browser, a Firefox page API: browser.navigate(url), browser.readPage(), browser.click(ref | {x, y}), browser.type(ref, text), browser.formFill({[ref]: value}), browser.eval((sel) => document.querySelector(sel).textContent, sel) (runs in the page, resolves to the value), browser.text(), browser.screenshot(), browser.tab(i).<method> (actions take no screenshot unless {screenshot: true}; describe('browser') declares every method); desktop; widgets; mcp; tools; models; context; sessions; agents; schedule (project cron jobs and reminders); panel (the session panel beside the chat in the web UI: panel.set({id, title, blocks}) publishes progress, plans and findings for the user, and panel.patch updates them; use it to keep the user posted during multi-step work; describe('panel')); and import {self} from 'bruh' for self.inspect({}) and self.name({name}) (names this session in the list; null clears). MCP tools are functions at mcp.<server>.<tool>(args) (a '-' in a name becomes '_'). Discover the SDK with describe() (an outline of everything), describe('mcp.<server>'), describe(path) or describe(object) for one part, and search('words') to find functions anywhere: both return TypeScript declarations as a string, so return or log it to read it. Local ES module imports (.ts, .mts, .js, .mjs, and .json with { type: 'json' }) require explicit extensions and resolve from the working directory (or importing file). console output comes first, then the top-level return or export default (strings verbatim, other values as YAML-like text). Also global: SCRATCH (the session scratchpad directory), CWD, sleep(ms), and node's fs and path modules without an import. A tool call resolves to its typed/structured value and throws Error on failure. Use models.search({query}) to find a provider/model pair, then await models.select({provider, model}) to switch your own model on your next turn. To switch an existing child, use agents.send({to, message}) to ask it to call models.select itself; no respawn needed. context.compact({}) queues boundary compaction; sessions.search({query?}) and sessions.read({id}) (ids stay valid across scripts), optional sessions.send/ask/wait, and optional sessions.switch({id, handoff?}) / sessions.cancelSwitch({}) access and switch sessions. agents.spawn({name, task?, ...}) starts a child agent and inherits your exact provider, model, effort, cwd and tools automatically when omitted; it returns as soon as the agent exists and its task is queued ('Request #N queued for NAME'), and the child's final answer arrives in your inbox as a [reply from NAME to #N], so a long task never holds the script; pass wait: true to await the answer instead (const [a, b] = await Promise.all([agents.spawn({name:'a', task:'...', wait: true}), agents.spawn({name:'b', task:'...', wait: true})])), in a background: true script when the tasks are long; agents.ask(name, message), agents.send({to, message}), agents.list({}), agents.models({}), agents.stop({name}) and agents.delete(name) manage descendants. Effects are not rolled back on failure or cancellation; expected_revision rejects stale catalogs before effects.",
                None,
                self.poll_wait,
            ),
            parameters: serde_json::json!({"type":"object","properties":{"source":{"type":"string","description":"TypeScript module source; a top-level return or default export supplies the result."},"expected_revision":{"type":"string","description":"Optional catalog revision returned by tools.describe."},"timeout_ms":{"type":"integer","minimum":1,"description":"Optional wall-clock timeout in milliseconds (capped at the configured deadline). Given, the call waits for the script until then; omitted, a script still running after 2 minutes moves to the background."}},"required":["source"],"additionalProperties":false}),
            asyncness: Async::Sometimes,
            concurrency: Concurrency::Exclusive,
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
    /// `tools.tasks.poll_wait` changes what the description says about
    /// collecting background results; `tools.edit.lenient` reaches scripts
    /// too: the `[old, new]` call form and the files a failed script had
    /// already changed.
    fn configure(
        &self,
        settings: &bruh_core::tool::BuiltinSettings,
        def: &ToolDef,
    ) -> Option<(std::sync::Arc<dyn Tool>, ToolDef)> {
        let poll_same = settings.poll_wait == self.poll_wait;
        if poll_same && settings.edit_lenient == self.engine.lenient_edits {
            return None;
        }
        let mut def = def.clone();
        if !poll_same {
            def.description = retell(&def.description, self.poll_wait, settings.poll_wait);
        }
        let mut next = self.clone();
        next.poll_wait = settings.poll_wait;
        next.engine.lenient_edits = settings.edit_lenient;
        Some((std::sync::Arc::new(next), def))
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

#[cfg(test)]
mod poll_wait_tests {
    use super::*;

    /// `tools.tasks.poll_wait` changes only the task sentences, both ways,
    /// and keeps what a wrapper appended.
    #[test]
    fn poll_wait_retells_the_task_sentences() {
        let tool = TypeScriptTool::default();
        let mut def = tool.definition();
        assert!(
            def.description
                .contains("its completion notice includes the result")
        );
        assert!(def.description.contains("up to 2 minutes"));
        assert!(!def.description.contains("{now:true} checks immediately"));
        def.description.push_str("\n\nappended by a wrapper");
        let same = bruh_core::tool::BuiltinSettings::default();
        assert!(tool.configure(&same, &def).is_none());
        let off = bruh_core::tool::BuiltinSettings {
            poll_wait: None,
            ..same
        };
        let (_, off_def) = tool.configure(&off, &def).unwrap();
        assert!(
            off_def
                .description
                .contains("{now:true} checks immediately")
        );
        assert!(
            off_def
                .description
                .contains("a completion notice tells you when to collect it")
        );
        assert!(!off_def.description.contains("includes the result"));
        assert!(off_def.description.ends_with("appended by a wrapper"));
        let off_tool = TypeScriptTool {
            poll_wait: None,
            ..TypeScriptTool::default()
        };
        let (_, back) = off_tool.configure(&same, &off_def).unwrap();
        assert_eq!(back.description, def.description);
    }
}
