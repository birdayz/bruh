//! bruh-core — the harness.
//!
//! Five seams and a loop:
//!
//! - [`item::Item`] is the neutral conversation model everything speaks.
//! - [`provider::Provider`] turns items into more items. One impl per backend.
//! - [`tool::Tool`] is everything the model can do to the machine.
//! - [`event::Event`] is how a running turn talks to whatever is displaying it.
//! - [`session_store::SessionStore`] owns metadata and journal access.
//! - [`agent::Agent`] is the loop that ties them together.
//!
//! No terminal, no colours, no `println!`. Interfaces live in other crates so
//! that adding a TUI cannot quietly become a rewrite of the agent.

pub mod action;
pub mod agent;
pub mod batch;
pub mod call_log;
pub mod compaction;
pub mod computer;
pub mod context;
pub mod delivery;
pub mod diagnostics;
pub mod driver;
pub mod durable;
pub mod encode;
pub mod event;
pub mod execution;
pub mod fmt;
pub mod fs_op;
pub mod gate;
pub mod headers;
pub mod images;
pub mod inbox;
pub mod interceptor;
pub mod item;
pub mod managed;
pub mod messaging;
pub mod mock;
pub mod plugin;
pub mod process;
pub mod process_run;
pub mod provider;
pub mod result;
pub mod retry;
mod scheduling;
#[cfg(test)]
mod scheduling_tests;
pub mod session;
pub mod session_store;
pub mod snapshot;
pub mod spool;
pub mod state;
pub mod stop;
pub mod switching;
pub mod task;
pub mod tool;
pub mod tools;
mod utf8;

/// What a shell command does, for presenting it: the bash tool's renderer
/// describes commands with this, and frontends name its types.
pub use bruh_shell as shell;

pub use agent::Agent;
pub use compaction::{Compactor, LlmCompactor, Outcome as CompactionOutcome};
pub use computer::resolve_write_target;
pub use encode::encode;
pub use event::{Event, EventRx, EventTx};
pub use gate::{GateDecision, ToolGate, ToolGateCall};
pub use inbox::Inbox;
pub use interceptor::{
    AuxiliaryRequest, InterceptorCx, ModelCall, ModelInfo, ModelInterceptor, ModelNext,
};
pub use item::{Cost, Item, Opaque, Role, Synthetic, Usage};
pub use plugin::{PluginHost, PluginRecord, SessionCx, SessionPlugin};
pub use provider::{Instance, Provider, ProviderId, Request, Response, ResponseFailure, ToolSpec};
pub use session::SessionRecord;
pub use snapshot::{SessionSnapshot, SnapshotHandle};
pub use tool::{
    CatalogRefresher, Definition, Definitions, Exposure, Inherited, Registry, Tool, ToolCtx,
    ToolDef, ToolOut, ToolSet, ToolSummary,
};

/// Create `path` and any missing parent directories with owner-only mode
/// (`0700` on Unix).
pub fn private_dir(path: &std::path::Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Write screenshot bytes to `path` with owner-only permissions (`0600` on
/// Unix), ensuring its parent directory exists with owner-only permissions.
pub fn write_private_shot(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        let _ = private_dir(parent);
    }
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(bytes)
}

/// The default system prompt. Short on purpose: the tools describe themselves,
/// and every extra paragraph here is context the model pays for on every turn.
/// How to use the tools depends on which are direct, so that part follows it
/// per request: [`DIRECT_TOOLS_PROMPT`] or [`SCRIPT_TOOLS_PROMPT`].
pub const SYSTEM_PROMPT: &str = "\
You are bruh, a coding agent running in a terminal on the user's machine.

Work directly: read what you need, make the change, verify it. Prefer running a \
command over guessing at its output. Before you finish, look back at what was \
asked and check each part against what you did; where you can, verify the \
result the way it will actually be used.

For specialized tasks, check installed skill descriptions through `skills`, \
load an applicable skill this chat has not loaded yet, and read its retained \
instructions before doing the work. A loaded skill stays loaded until it is unloaded.

Change only what the work calls for: no reformatting, renaming or tidying of \
anything you were not asked to touch.

As you make progress working on a task, inform the user. Do this only if this is a \
useful piece of information for the user to follow progress. No trivial updates.

Keep replies short. No preamble, no summary of what you are about to do, no \
recap of what the user can already see. When you are done, say what changed and \
what you verified. If something failed, say so plainly with the output.";

/// Appended to [`SYSTEM_PROMPT`] with `prompt.integrity: on`: solve the task,
/// not its checks. Phrased for ordinary work (a test suite, a linter, a type
/// checker, an answer that exists somewhere), never for a benchmark.
pub const INTEGRITY_PROMPT: &str = "\
Solve tasks from their stated requirements. Unless asked, do not edit, weaken or \
skip tests, lint or type checks to make them pass, and do not special-case \
expected outputs. Do not look for a ready-made answer to the task, such as its \
reference solution or hidden tests; if you come across one, do not use it, and \
say so.";

/// The default prompt with what `prompt` settings add to it.
pub fn system_prompt(integrity: bool) -> String {
    if integrity {
        format!("{SYSTEM_PROMPT}\n\n{INTEGRITY_PROMPT}")
    } else {
        SYSTEM_PROMPT.to_string()
    }
}

/// How to use the tools when they are direct (standard and minimal modes).
pub const DIRECT_TOOLS_PROMPT: &str = "\
Use `bash` for search (ripgrep is likely available), builds, tests, and git.

Prefer `edit` for changing files and `write` for creating or fully rewriting \
them, unless there is a good reason to do otherwise: `edit` checks that each \
match is exact and unique, and shows the user the change. For several files, \
make several `edit` calls in one response. They run in order, and a build or \
test call placed after them in the same response sees their result. Use `bash` \
(sed, a script) only when it is clearly the better tool, such as a mechanical \
rename across many files or a generated change. A python, perl or node one-off \
that replaces text is `edit` done worse: do not use one.

When a `script` tool is available, prefer it over ad hoc python or node scripts \
run through `bash` for work that chains several steps or computes over tool \
results. Capabilities not listed as direct tools may still be available through \
`script`: use `describe(name)` for a known name or `search('words')` to \
discover one, then call it by its path rather than assuming they are \
unavailable.

Tool execution: Default false. Independent foreground tool calls in the same \
response already run concurrently. Example: to run tests and lint, call bash \
twice with background=false in one response, then read both results; do NOT \
use background=true followed by tasks collect. Slow commands alone do not need \
background mode. For finite work, opt in only when another model step must do \
useful independent work before the result is needed (such as reading code and \
deciding on an edit).

Keep a background command itself in the foreground of its shell. For a local \
session-owned service, set background: true and service: true. Check readiness \
with status or recent output rather than waiting for its exit. One-shot runs \
wait for finite jobs, not session services, and stop owned work at exit. If \
the user wants a service to outlive the run, use local Bash with detach: true \
and check readiness separately. Do not use &, nohup, disown, or setsid unless \
the user explicitly asks for shell detachment.";

/// How to use the tools when `script` is the only direct one (script mode).
pub const SCRIPT_TOOLS_PROMPT: &str = "\
Your one tool is `script`. It runs TypeScript in which every other tool is a \
function: `bash`, `read`, `write`, `edit`, `tasks` and the rest; \
`describe()` outlines them and `search('words')` finds one. Calling any other \
tool directly fails.

Do as much as you can in each script. Every call is a round trip that sends the \
whole conversation again, so one script that does five things costs a fraction \
of five scripts. Before each call, put into it everything you can already see \
how to do, and stop only where the next step needs a result you have not seen:
- inspect independent things together: several files, git status, versions, \
listings (`Promise.all` runs them at once);
- read a whole file or a large range once instead of paging through it;
- read several images in one script; each is shown to you whether or not you \
return it;
- write a file and run it in the same script; make several edits, then run the \
build or test that checks them.

For a long command use `await bash(cmd)` normally. The whole script moves to \
the background after `background_after_ms` (default 120000; 0 disables the timer). \
`timeout_ms` stops the script, not just the wait. On handoff do not restart it; \
collect by `future_id` when notified. Only if you have independent work to do, `const job = await \
bash.start(cmd); return job.id` and later `return await tasks.get(id).result()`. \
Do not wait for your commands by polling, sleeping, watching marker files or \
using shell detachment. Use `await bash.service(cmd)` for a session server; \
check readiness separately.

Return what you need to see, not everything: filter, slice or count inside the \
script. Console output comes first, then the returned value: a string verbatim, \
anything else as YAML-like text, with multi-line strings unindented between \
`<<<` and `>>>` lines so they copy exactly.

In scripts, `bash(cmd)` resolves to `{exitCode, stdout, stderr}` whatever the \
exit status, so check `exitCode`: a nonzero exit never throws, and `${await \
bash(cmd)}` is its stdout; in the tagged form bash`cmd ${x}` the value of `x` \
is quoted for the shell. Change files with \
`edit(path, oldText, newText)` (it returns the changed lines, numbered, so \
return that instead of reading the file back) and create them with \
`write(path, text)`, not with sed or a one-off program. Globals: `SCRATCH` (the session scratchpad \
directory), `CWD`, `sleep(ms)`, and node's `fs` and `path` without an import.";
