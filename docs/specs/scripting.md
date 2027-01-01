# Scripting

A model can call `script` with a TypeScript module. The module imports the virtual
`bruh` SDK, calls allowed tools and harness operations, and returns any value.
Direct tools remain available. This implements the initial execution slice of
[RFC 0017](../rfcs/0017-typescript-host.md); it is not a persistent notebook or a
complete implementation of every future capability proposed there.

## Runtime-owned work

A JavaScript promise observes work; it does not own it. The harness allocates
identities, runs operations, retains outcomes, publishes progress, enforces
lifetimes and cancels work. A script is a client of that runtime, not a
persistent VM. A suspended continuation is never replayed after a restart.
Recover a supervised local command by its own identity, never by running its
parent script again. Report unrecoverable work explicitly.

- `await bash(command)` waits for the result, even if the script moves to the
  background. A handoff frees the conversation; a deadline stops execution.
  Waiting frees interpreter capacity.
- `await bash.start(command)` starts a finite job and returns a handle. Use it
  for independent work. `await bash.service(command)` starts a session-owned
  process whose exit is not a prerequisite for finishing a one-shot request.
  Neither is an unmanaged shell detach.
- `tasks.get(id)` reconstructs a handle in the same agent. `await job.result()`
  waits on the original operation, including across script calls, without
  allocating a separate waiter task on a timer. Results can be observed again.
  `status()` and `tail(lines)` inspect state and bounded live output without
  taking the result. `cancel()` explicitly stops the operation.
- SDK handles for tools supporting background execution expose `start(args)`.
  Existing task receipts, background launches and collection calls remain usable.
  A completion notice is for work not already observed, not a polling prompt.

## Boundaries

Core knows no JavaScript engine, TypeScript compiler, interpreter thread or JS
value. Its `execution` module defines a small engine-independent seam:

- `Operation`: a name, description, input JSON Schema and optional output schema.
- `Host`: the invocation-scoped operation catalog and asynchronous invocation.
- `Coordinator`: an optional tool execution capability which receives an owned
  host, not a mutable agent or live registry.

The `bruh-script` crate adapts this seam to Oxc and QuickJS/`rquickjs`. Application
wiring registers `TypeScriptTool` and optionally supplies a `HarnessHost` with
providers, the current inbox, an explicitly authorized session store, and a
separate optional session-messaging grant. Core never depends on the script crate. Other languages can implement the same
coordinator interface without changing tool admission policy.

## Tool and language

`script` accepts `source` and optional `expected_revision`, `background`,
`background_after_ms`, `timeout_ms` and,
with `tools.script.text` (the default), `text` ([text blocks](#text-blocks)). Source is one
TypeScript module. Top-level await is supported. The result is the default
export, or the value of a top-level `return` — common in other code hosts, so
models write it. A returning module runs as the body of an async function whose
value is the default export; its imports, which are hoisted anyway, move after
it, and authored line and column numbers are kept. A top-level `return` cannot be
combined with export statements. Console output is separately bounded.

The result may be any JavaScript value ([RFC 0024](../rfcs/0024-script-node-compat.md)).
The model reads plain text, not a JSON envelope: console output, one entry per
line, then the result — a string verbatim, anything else as YAML-like text — or,
when the script failed, the error. YAML-like: keys bare, nested values indented,
and JSON quotes only on strings that would otherwise read as a number, boolean,
null or structure (`crates/script/src/render.rs`). Indented JSON escaped every
newline and quote of a returned command output and quoted every key; this is for
reading, not for parsing back, and a script that wants JSON returns
`JSON.stringify(value)`.

A multi-line string inside a returned object or array is shown so it can be
copied byte for byte: `key: <<<`, then the text exactly as it is, never
indented, never prefixed, then a line `>>>`. Like a shell heredoc, each text
line ends with a newline; a text whose last line has none closes with
`>>> (no final newline)` instead. When a line of the text itself starts with
`>>>`, both delimiters grow to one `>`/`<` more than the longest such run, so
the closing line is always the first line that starts with the opening's length
in `>`. Tabs, carriage returns and trailing spaces stay as they are. Models
copy file text out of results into `edit`; the earlier YAML `|` blocks indented
every line by two spaces per level, and 123 of 132 collected edits whose old
text missed by a uniform indentation were two or four spaces too deep. The
unindented block costs fewer tokens than the indented one, because no
indentation is repeated per line: on 1,110 real script results from a
Terminal-Bench and SWE run that contained `|` blocks, 943k tokens became 894k
(−5.2%, o200k; −5.0%, cl100k), 875 results cheaper, 177 dearer.

`undefined`, a function or a symbol is no result; with no console output either the text is `(no output)`. Serialization
never fails: a reference to an enclosing object becomes `"[Circular]"`, a
`BigInt` its decimal string, a `Map` an object (an array of pairs when a key is
not a string), a `Set` an array, an `Error` `{name, message, stack, code?,
cause?}`, a byte array `{type: 'Buffer', data}` (a byte count above 64 KiB), and
`toJSON`, getters, `NaN` and omitted members behave as in `JSON.stringify`; a
getter that throws is shown as `[getter threw: …]`. Guest code that runs while
the result is serialized can admit no calls. Code that collects the script
(`tasks collect` from another script) receives the value itself.

The SDK namespaces and script-native bindings — `tools`, `mcp`, `tasks`,
`skills`, `read`, `write`, `edit`, `bash`, `models`, `context`, `sessions`,
`agents`, every tool namespace such as `browser` or `crm`, and every other
top-level tool such as `generate_image` — are also globals and `bruh` exports
when their underlying operation is in the host catalog (`describe` shows a
top-level tool as a top-level function, so that is what it is; MCP tools stay
under `mcp`), so a script that skips
the import still runs; scripts left it out constantly. A global never replaces a
built-in, a module-scope binding of the same name shadows it, and `self` stays
import-only.

The virtual `bruh` module and Node's built-in modules (`node:x` and `x`) are
importable. The built-ins and the globals (`process`, `console`, `Buffer`, `URL`,
timers, `structuredClone`, `performance`, ...) are Node's own JavaScript library,
bootstrapped as Node's embedder does ([RFC 0024](../rfcs/0024-script-node-compat.md));
`node:child_process` is still bruh's own (see
[Node child processes](#node-child-processes)). `console` writes through
`process.stdout`/`process.stderr`, formatted by Node's `util.format`; each line
is one console entry. `process.exit(code)` ends the script: code 0 is a success
without a result unless the module already settled, any other code an error.
Every effect outside the interpreter — files, processes, sockets, signals,
`fetch` — is a gated host operation or refuses with Node's `ERR_ACCESS_DENIED`
shape; there is no ambient authority. Local ES modules are supported as described
below; package resolution, CommonJS files and remote imports are not.

The interpreter runs off Tokio workers. Host operations are asynchronous and
resolve promises in the owning runtime. Pending host operations keep the loop
alive even after the module settles, including operations started by a
`beforeExit` listener. Between due event-loop turns, once guest
jobs and nextTicks have drained, ready host responses and agent-answer wakeups
get a chance to run even when an immediate keeps scheduling another immediate. A fresh runtime context belongs to each
execution; module state is not shared between agents or restored after restart.
The process may cache immutable entry-source transpilation and source maps for
exactly matching source text. The cache is bounded; it keeps neither runtime
objects, script values, file module resolution, nor host authority.
Oxc transforms TypeScript but does not semantically type-check it. Errors must
not claim otherwise. Unsupported syntax/imports are rejected explicitly. Parse
errors identify the source and show the offending excerpt when the parser
provides a location. Diagnostics distinguish an unfinished template literal
from an unterminated quoted string; incomplete source is not repaired or run.

### Text blocks

**implemented, on by default** (`tools.script.text`; `off` opts out). File
content written from a script has to survive JavaScript's string syntax, and
every in-language string form has a trap: in a template literal a backtick ends
the string, `${` interpolates and a backslash starts an escape (`String.raw`
keeps backslashes, so it cannot hold a backtick at all); quoted strings need
every quote, newline and backslash escaped. Markdown, shell, Go raw strings and
JavaScript itself are full of these characters, and models get them wrong. Only
text that never passes through the JavaScript parser avoids the trap.

With `tools.script.text` on (the default), `script` advertises an optional `text`
parameter beside `source`: an object of named strings. The provider delivers
them as JSON strings, so they need JSON's escaping, which models produce
reliably, and never JavaScript's. In the script the blocks are the frozen
global `T` (`T.readme`) and the `bruh` module's `text` export, the same
object. Reading a name the call did not pass throws a `ReferenceError` that
names it and lists the blocks the call did pass (or says it passed none);
`then`, `toJSON` and `Object.prototype`'s members read as usual, so the
object can be awaited, logged and serialized. A script's own `T` binding
shadows the global. With `tools.script.text: off` the parameter is not
advertised and `T` is not defined; a call that passes `text` anyway still
gets its blocks.

Blocks are data, not source: the complexity limits do not apply. Each block
counts against `script.source.bytes`; the source, every block and every name
together against `script.source.total_bytes`, and the rejection names the
block and the limit. A block that is not a string, or an empty name, is an
error before anything runs.

The blocks are part of the call's arguments, so the journal keeps them and
replay shows them as the call made them. The terminal shows one row per block
under the source (`T.name · 12 lines`), while the script runs and after, the web each block as a section of its
own after the source; files the script wrote from them still show as diffs.

The switch is a `BuiltinSettings` field and reconfigures the tool at the next
model step like `tools.edit.strategy` ([tools](tools.md#strategies)). The
measurements behind the default are in bench/hillclimb/script-mode.md.

Runtime, transform, serialization and source-map details belong in the script
crate. Engine heap, stack, source, wall time, output, logs,
call count and outstanding-call limits are enforced independently. An in-process
interpreter is not an OS security boundary, and source-bounded compilation is
not a claim that the compiler can be forcibly interrupted at any instruction.

Wall deadlines and the heap are application configuration too. Wall time
counts host waits — a child process, a nested tool or an agent's answer — so
its default allows a cold workspace build or test run. There is no CPU budget:
like any tool, a script runs until it is done, its wall deadline passes or it
is cancelled. A retired `script.cpu_time_ms` is accepted and ignored. The wall
deadline and `script.heap_bytes` (default 1 GiB) are pinned per execution
exactly like the source limits below. An exhausted heap fails the
execution with the engine's `InternalError: out of memory` and its stack,
followed by the limit that was reached and its setting. Measuring or encoding a
string (`Buffer.byteLength`, `Buffer.from`, `TextEncoder`) reads its units in
place rather than copying it onto the heap first.

`script` may run as background tool work (`background: true`): the call returns
a `future_id` at once, the agent's turn is free, and a task notification says when
the result is ready to collect. A background script's wall deadline is the task's, not the turn's:
`script.execution.background.wall_time_ms` (default 24 hours) is a backstop
against a forgotten task, not a work budget; `tasks cancel` ends one sooner.
Foreground is the default. With `timeout_ms`, the requested
execution deadline applies up to the configured task maximum. Without it, a
foreground script uses its configured default. `timeout_ms` is a hard limit on
**total** script execution, not extra time after a handoff.

`background_after_ms` limits only the foreground wait from admission (default
120000 ms). Zero disables timed handoff; `background: true` skips the wait
entirely. An explicit `timeout_ms` at or below the wait takes precedence over
the timer. Eligible human input can still hand off earlier; feedback cannot.
The receipt identifies the same running script. Do not start a duplicate:
collect by `future_id` when notified. For example, `background_after_ms: 30000`
with `timeout_ms: 600000` hands back control after 30 seconds if unfinished
and stops the script at ten minutes total. Neither handoff resets the deadline
or changes the result of a nested `await`. A separately started job has its
own lifetime; stopping a script waiting for its result does not cancel it.

An interpreter admission (at most four interpreters execute at once, process
wide) is held while guest code runs or results are delivered, not while a script
only waits for host calls or agents' answers: it is given up for the wait and
taken again, in turn, when there is work. A synchronous `execSync` keeps it: the
guest is mid-call. So a long wait never keeps other
scripts — including those of the agents it awaits — from running.

The host-call count is `script.max_calls` (default 100,000), pinned the same way.
It is a backstop against a runaway loop, not a work budget: a script that pages
through hundreds of sessions or tool results must not need splitting into
separate executions. Wall time and cancellation are what stop a long script, however
many calls it has made; a nested call in flight when the wall deadline passes is
cancelled with the execution. At most 16 calls run at once (fixed); a script that
starts more, such as a `Promise.all` over a list, has the rest queued in
submission order rather than refused. Queued request data (including Node
process arguments, environment and stdin) has a separate byte budget equal to
the interpreter heap limit. A call that would exceed it is refused before
admission, with a queue-budget error; already admitted calls are not replayed.
This budget is released as requests start, not when their results are delivered.
Host bookkeeping stays bounded whatever the count: the audit itemizes a fixed
prefix of calls and only counts the rest (see [Presentation](#presentation)).

Source admission limits are application configuration, not a fixed small-script
policy. The `script.source` section controls bytes, non-whitespace characters,
conservative lexical units and raw delimiter depth per source, plus module count
and cumulative source bytes for the graph. Defaults allow substantial
multi-operation programs; the script crate documents their values and compiler
safety tradeoffs. Each execution pins the current managed limits before admission.
Valid file edits apply to subsequent calls in existing sessions (including child
agents); in-flight executions keep their pinned limits. Invalid settings preserve
the last accepted configuration. Tool documentation must not advertise stale
hardcoded limits, and rejection diagnostics report the effective limits.

## Local modules

Scripts may import local `.ts`, `.mts`, `.js` and `.mjs` ES modules with ordinary
static imports, re-exports or dynamic `import()`. Imported files use standard
module semantics, including live bindings, cycles and top-level await; the
inline tool source alone has the top-level `return` extension. TypeScript is
transformed, not type-checked: explicit type-only imports are erased, while value
imports are preserved even when unused so module side effects and link errors
retain ESM semantics. `.js` is treated as ESM regardless of
`package.json`; there is no package resolver in this slice.

Relative specifiers must start with `./` or `../`. The inline source resolves
from the invocation's pinned working directory; dependencies resolve from the
importing file, not the process's or a later `process.chdir()` directory.
Absolute paths and local `file:` URLs also work (URL schemes are case-insensitive).
The current engine does not retain the originating module of code produced by
`eval` or `Function`: relative dynamic imports from that code are explicitly
unsupported. Pass an absolute file URL, resolved with `import.meta.resolve` in
authored module code, instead. Supporting relative imports there later requires
retaining the true originating module, not guessing from the call stack or cwd.
Extensions are required: there is no extension probing, directory index lookup, `tsconfig` alias handling,
`node_modules` search or package download. Bare specifiers remain limited to
`bruh` and public Node built-ins. Other URL schemes are refused.

File URLs use URL escaping and may carry a query or fragment, which are part of
module identity as in Node ESM. Encoded path separators and non-local file URL
hosts are rejected. Resolved files are realpathed through the host, so symlink
aliases share one identity (unless their query/fragment differs). Each canonical
URL is evaluated at most once per execution; no module state or source cache
survives into another execution. `import.meta.url` identifies the module;
`import.meta.resolve(specifier)` applies the same resolution rules without
loading or evaluating the target, and can return a URL for a missing file (an
actual import still fails when opening it). The inline source has a synthetic file URL
ending in `__bruh_script__.ts` in the invocation's working directory.

JSON modules require `with { type: 'json' }` (or the dynamic-import equivalent)
and expose only a default export. Unsupported attributes, missing JSON type
attributes and attributes mismatched with the target format fail explicitly,
even if the module was already cached.

Resolution and loading are separate from transformation, leaving package
resolution for a later extension. Both realpath and opening an imported file
are ordinary host filesystem operations with the invocation's read authority;
there is no direct interpreter-side filesystem access. Read refusals use
`ERR_ACCESS_DENIED`, and filesystem reads remain in the nested execution audit.
Files must be regular UTF-8 files. Reads are bounded before compilation, and
each file passes the same conservative complexity checks as inline source.
`script.source.modules` bounds the module graph (including the inline source)
and `script.source.total_bytes` bounds its cumulative source bytes; ordinary
per-source limits still apply. Re-importing a cached URL does not spend these
budgets again. Dynamic import failures reject their promise and never replay
previous effects. Compile errors and uncaught runtime stacks identify the
imported file and authored line/column where available.

## Schema-derived SDK

All per-operation TypeScript declarations derive from published JSON Schemas.
There are no handwritten per-tool interfaces or tool-name type overrides, with
one exception: a script-native binding that replaces a tool's call shape
([`browser`](#the-browser)) declares itself, from a declaration written beside
its code, and `format: 'schema'` still gives the tool's schema.
Generic mapping supports the documented representable subset; unsupported or
recursive shapes widen honestly rather than invent guarantees. Runtime
validation enforces schema refinements that TypeScript cannot express.

### Discovery: `describe` and `search`

Inside script the SDK is one tree of JavaScript functions: `read`, `bash.bg`,
`tasks.collect`, `browser.click`, `sessions.search`, `mcp.zigbee.set_light`. Whether
a function is backed by a provider tool, an MCP server, a native binding or a plugin
is not part of what the model learns. Two functions, exported from `bruh` and
installed as non-shadowing globals, read that tree:

- `describe(target?, {depth?})` takes nothing (the root), a path string, or an SDK
  object or function itself, and returns compact TypeScript declarations as a
  string. The root is an outline: top-level functions with their signatures,
  each namespace collapsed to its member names, and `mcp` collapsed to its
  servers with their function counts. A namespace or server lists its members,
  one doc line and one signature each, with output object types folded below
  their top level (`{…}`); `depth` expands nested namespaces. A function shows
  its whole description, its full input and output types and one comment line
  per documented argument. A function with no declared output says so and asks
  for one call's result instead.
- `search(words, {limit?, offset?})` scores every function in the tree, natives
  included, by the words in its path (weighted) and in its description and
  argument names, and returns the matches as the same declarations, grouped by
  namespace, with a first line saying how many matched and how to page.

Paths accept every spelling a model reaches for: `mcp.x.tools.y`, `mcp.x.y`,
`x.y`, `mcp['order-hub']['list-orders']` and its `_` alias, with a leading
`bruh.` or trailing `()`. An unknown path throws, naming the closest paths and
the members of its parent. Declarations come from the same schemas as
validation, printed for reading: identifier keys unquoted, unions without
parentheses that need none, no `[key: string]: unknown` for an open object,
`T[]` for a simple array. Natives (`read`, `write`, `edit`, `bash`, `tasks`,
`skills`) declare themselves beside the bootstrap that implements them; the
browser's methods come from its declaration file. Both functions return a
string ending in a newline, so a script that returns it shows it verbatim and
two of them concatenate readably.

Ordinary reflection agrees with `describe`: `Object.keys(tasks)`,
`Object.keys(read)` and `Object.keys(mcp.zigbee)` list the functions, not the
handle plumbing (`describe`, `schema`, `invoke`, …), which stays non-enumerable.

MCP functions are also reachable without the `tools` level, as
`mcp.<server>.<tool>` and its `_` alias, except where a tool name would shadow a
server member (`name`, `tools`, `list`, `describe`, `search`); those keep the
`mcp.<server>.tools.<tool>` path, and `describe` shows that path.

### Compatibility: `tools.search` and `tools.describe`

`tools.search` and `tools.describe` inspect the pinned catalog and return the
structured entries below. They predate `describe` and `search`, remain for
existing code, and are no longer what the script tool's description teaches.
Discovery is progressive and bounded, because whatever code returns reaches the model:

- `tools.search(query?, {limit?})` returns `{results, total, truncated}` (also
  iterable over `results`), where each hit in `results` is a **callable
  `ToolHandle`** function rather than a dead string. Calling `await hit(args)`
  (or `await hit.invoke(args)`) invokes the operation directly; `hit.describe(opts?)`
  and `hit.schema()` inspect its contract; `hit.name`, `hit.path`,
  `hit.signature`, `hit.summary` and optional `hit.actions` are properties on
  the handle; and `hit.toJSON()` serializes `{name, signature, summary, actions?}`
  so returning search results to the model still emits bounded JSON (one-line
  signature at most 400 chars, summary at most 160 chars, total response under
  8 KiB, `limit` default 10, max 50). Each word of the query matches on its own,
  case-insensitively, over names, MCP server/tool names, action names,
  descriptions and argument names; tools matching more words, and in their names,
  rank first, and an exact name ranks above everything. Action aliases are not
  separate hits; their parent lists them and attaches them as methods on its
  handle. `tools.get(name)` returns a tool's `ToolHandle` or `null`.
- `tools.describe(nameOrHandle, {format?})` accepts an operation name, an
  `mcp.<server>.tools.<tool>` path, or a `ToolHandle`, and returns one entry:
  name, description, catalog revision and either a TypeScript `declaration` (the
  default `'ts'`) or the `input_schema`/`output_schema` (`'schema'`), never both.
  A declaration is at most 8 KiB; a larger one widens to `unknown` and points at
  `'schema'`. A parent with actions declares its signature and one compact line
  per action with the arguments its property descriptions attribute to it. An
  action alias declares only its own call and points to the parent for the shared
  description instead of repeating it.

Tools published with [nested exposure](tools.md#exposure) (MCP servers' tools,
computer management through the top-level `compute.*` namespace, nonessential
direct tools under `tools.mode: minimal`, and every nestable built-in and plugin
tool under `tools.mode: script`) are operations like any other but are not
provider tools. No catalog of their schemas is loaded into the model's
context. The script tool's description teaches `describe` and `search`; its
nested pointer says when `script` is the only direct tool (without repeating the
built-ins the description already lists), names each MCP server with its
function count, and names the remaining namespaces. Listing every MCP function
name there was measured (`evals/script-discovery`): fewer discovery calls, but
no fewer tokens, and a fixed cost in every request of sessions that never use
MCP.

### Script-native built-ins, tasks and MCP

When the corresponding tool is present in the pinned catalog, `bruh` exports
ergonomic script-native bindings (also installed as non-shadowing globals):

- **`read(pathOrArgs, options?)`**: calls the `read` tool, returning `{text, read}`
  for text or the image description string while attaching decoded images onto
  the script result. The script tool's description says so where it lists
  `read`: an image read is shown to the model whether or not the script returns
  it, and also when the script throws, so code can render a plot, a frame or a
  page to a file and look at it. `read.text(path, options?)` returns the UTF-8 string (refusing
  truncations at the `tools.read.max_bytes` cap unless `{allowTruncated: true}`), `read.json(path, options?)`
  parses JSON, and `read.lines(path, options?)` splits lines.
- **`write(pathOrArgs, content?, options?)`** and **`write.json(path, value, options?)`**:
  validate string/JSON inputs and call the `write` tool.
- **`edit(pathOrArgs, oldOrEdits?, newText?, options?)`**: accepts `(path, old, new, {all?, replaceAll?, computer?})`,
  batched `(path, edits, options?)` where entries are `{old, new, all?}` or
  `[old, new, opts?]` tuples applied atomically through `edit`, or the raw tool
  object `{path, old?, new?, edits?, replace_all?, patch?}`. With the
  `exact-feedback` strategy (whose schema has `patch`), `edit(path, patchText)`
  sends a second argument that is a patch body (its first line `*** Begin Patch`,
  or a `<<<<<<< SEARCH` line) as `patch`, and `edit(patchText)` sends a patch of
  any number of files ([core tools](core-tools.md#patches)); with `exact` those
  forms reject with a `TypeError`. It resolves to `edit`'s result text, with
  `exact-feedback` the summary plus the changed lines numbered with context
  ([core tools](core-tools.md#result)); a failed edit rejects with the tool's error,
  including the nearest match. Without a patch, several files are several calls:
  one call is one file's all-or-nothing write. `describe('edit')` comments the
  function with the strategy's summary and, with `patch`, the patch forms.
- **`bash(cmdOrArgs, options?)`**: accepts `(command, {timeoutMs?, timeout_ms?, background?, detach?, sudo?, computer?})`,
  POSIX-quoted tagged templates `` bash`rg ${pattern} ${dir}` ``, and
  `bash.bg(cmd, opts?)` returning a `TaskHandle`.
  - `bash(cmd, opts?)` resolves to a plain object `{exitCode, stdout, stderr}`:
    the two streams separately, so a script can compose them (parse stdout,
    show stderr only on failure, pass one command's stdout into the next), and
    a nonzero exit is data, never a rejection, so one failing command does not
    throw away the independent work of the rest of the script. Its
    `toString()` is `stdout` (non-enumerable), so `${await bash('pwd')}` and
    string concatenation use the output; returning or logging the object shows
    all three fields once, as YAML-like text. Nothing is parsed: JSON output
    is `JSON.parse(r.stdout)`. Rejections are left for failures with no exit
    status: refusals, timeouts, signal deaths, SSH and elevation launcher
    failures. Spilled streams keep their spill path in the field that spilled
    (see *Values for code are whole* below). There is no `bash.nothrow`,
    `bash.text` or `bash.json` and no exit-1 special case; none is kept for
    compatibility. Measured in the full Terminal-Bench run on gpt-6.2-sol: 11%
    of 5,208 scripts failed, two thirds of them because a `bash()` exited
    nonzero, and 160 scripts worked around it with `|| true`.
  - On local commands, `r.pid` and `r.pgid` give the shell's process and
    group IDs when known. They are historical, not evidence that the process
    still exists. On `bash()` results they are non-enumerable so printing or
    serializing the result still shows the same three fields.
  - The model-facing result of the direct `bash` tool is unchanged: both
    streams in one text with the `(exit N)` footer. The tool attaches the
    structured value for code (`Done::with_shell_result`, see
    [tools](tools.md#results)); in the nested audit a nonzero exit still shows
    as a failed call with that text. A remote computer's transport delivers
    one interleaved stream: code receives it as `stdout`, with `stderr` empty.
  - A background (`bash.bg`, `background: true`) call resolves to its task
    receipt and a detached one to `{pgid}`; neither observes the command exit.
  - The `bash.bg` description states that work stops at one-shot exit and points
    to local `bash(command, {detach: true})` only for services that must outlive the session.
  - `bash(command, {detach: true})` launches a local Unix command to outlive bruh
    (see [Bash](core-tools.md#bash)). The result is `{pgid}`, not a task handle
    or captured output. Use a shell redirection for logging, and check readiness
    separately. To stop the process group while it belongs to that launch, use
    `kill -- -PGID`.
  - **Commands keep their backslashes.** A template literal that is the command
    of `bash`, its helpers or `execSync` (as the first argument, its `command`
    property, or a tagged template) is the command as written: every backslash
    reaches the shell, so `bash\`grep -E "a|\"User"\`` and
    `bash(\`rg 'New\('\`)` run what they say, and `\n`, `\x41`, `\1`, `\.`
    arrive unchanged for the shell, `sed`, `printf` or a heredoc's Python.
    Only the escapes the template needs for its own syntax unescape: \` for a
    backtick, `\${` for literal shell expansion syntax, and `\\`, which is
    one backslash as in JavaScript (`\\\\` is two). Models double backslashes
    out of JavaScript and JSON habit (`grep 'a\\|b'`, `printf 'x\\n'`); passed
    on, the doubled backslash silently means a literal backslash to grep,
    sed, awk or printf. A string literal in
    that position keeps the backslash of an escape JavaScript would only strip
    (`\(`, `\.`, `\d`, `\|`, `\b`) and of the quote that is not its
    delimiter; its own quote, `\\`, `\n`, `\x..` and `\u..` cook as
    JavaScript cooks them. The compiler does this; it and the template-text
    rule below are the only places source text means something other than
    JavaScript. It exists because models write shell text between the
    backticks, and a rule to double backslashes is one
    they forget.
  - **Interpolation only where quoting holds.** A tagged template shell-quotes
    each value as one single-quoted word, which is that value and nothing else
    only where the shell reads a word. So the template's own text is read first
    and the call is rejected, before any command runs, when a `${value}` falls
    inside `'…'`, `"…"`, `$'…'` or backticks, in a comment, in a heredoc's
    body or delimiter, in shell arithmetic or a shell `${…}` expansion, right
    after a `$` or an unpaired backslash, or after a `case` inside `$(…)` or a heredoc operator or delimiter written
    in an unusual way,
    which the reader does not follow. A `$(…)` starts afresh, also inside
    double quotes. A `Buffer` that is not UTF-8 is rejected too, rather than
    altered. What a command does with its argument is its own matter: `eval`
    and `bash -c` run it, and `let`, the numeric tests of `[[ … ]]` and array
    subscripts evaluate it as arithmetic, where a value can run commands.
  - **Template text that cannot be JavaScript stays text.** In the inline
    script, a template literal's `${…}` that only shell syntax gives a
    meaning, where parsing fails inside it (`${#x}`, `${!x}`, `${x[@]}`,
    `${x:-y}`, `${x:=y}`, `${x#p}`, `${x%%p}`, `${x/a/b}`, `${x^^}`,
    `${x,}`, `${x:1:2}`, `${1##*/}`, `${@:2}`), is the text `${…}`, as if
    written `\${`. So is an escape an untagged template cannot hold (`\1`,
    `\0` before a digit, `\x` or `\u` without their hex digits): it is the
    backslash and what follows, as a tagged template keeps it. A command
    (above) gets both exactly as written, an untagged template's value and
    `String.raw`'s hold them as written, and error locations refer to the
    script as written. This is what shell scripts, sed backreferences and
    file content mean, and JavaScript has no other reading of them. Imported
    modules are JavaScript as written. A parse error elsewhere in such a
    script is reported against the script as written too: its snippet and
    locations never show the backslashes.
  - **Interpolation stays interpolation.** A `${NAME}` that is valid
    JavaScript is interpolation even when nothing defines NAME: a misspelt
    binding fails loudly rather than handing the shell an empty variable.
    When such a reference throws ReferenceError and the script has `${NAME`
    in a template, the error says to write `\${` for the shell's or the
    file's own variable.
  - **A backtick is never guessed to be text.** A backtick in a template's
    text ends it, and what follows can as well be code as text, so nothing
    rewrites it. When parsing fails after one, the error names the backtick
    that most likely ended the literal (escaping it would let the parse get
    further) with its location, and says to write \` there. A backtick after
    `\\` (a literal backslash, then the end of the template: an escape doubled
    as if for JSON) is named as that.
  - **Values for code are whole.** A bash stream the tool spilled past its
    model-facing cap (each stream that spilled has a file of its own, apart from
    the model's file of both), and a `read.text` past the read cap, are read
    back whole from the local file; the script's own result cap still bounds what the model
    sees. Remote (`computer`) and background calls keep the tool's value.
  - A command, a write's content or an edit's text containing NUL is refused,
    naming JavaScript's `'\0'` (`write(path, content, {allowNul: true})` when meant).
- **`tasks`**: script-native background task management backed by structured
  `TasksTool` values. `tasks.list()` returns `TaskHandle[]`; `tasks.status(idOrHandle)`
  inspects `{id, tool, state, ready, collected, elapsed_ms, args}` without
  consuming the result. `ready` is true once the task has ended, whether it
  finished, failed or was cancelled, and stays true after its result was
  collected; `collected` says whether it was. `tasks.collect(idOrHandle, {now?, waitMs?})` (alias
  `tasks.wait`, also on handles) waits for and returns the original tool's value
  or throws its failure. If it is not ready by `waitMs`, or immediately with
  `now: true`, it returns `{id, state, ready: false}` without changing the task
  or cancelling its completion notice. Use the full `future_id` from the receipt,
  which stays valid across scripts of the same live agent. `await job.result()` waits
  on the original operation. Use `waitMs` or `now` only for an explicitly
  bounded observation.
  `tasks.cancel(idOrHandle)` cancels; `tasks.get(idOrReceipt)` (also
  `tasks.handle`) reconstructs a handle. `job.tail(lines?)` reads bounded
  live output as a string without observing the result.
  `tasks.start(toolOrHandle, args?)` remains available for operations that
  support background execution. Any `{future_id}` receipt returned inside
  `script` also receives `.id`, `.status()`, `.result()`, `.tail()`,
  `.collect()`, `.wait()` and `.cancel()` while preserving its JSON shape.
- **`skills`**: `skills.list(opts?)` attaches `.load()` onto each returned skill
  entry; `skills.load(nameOrArgs)` accepts a skill ID string or `{skill}`.
- **Action tools (`desktop`, `widgets`, …)**: exposed as callable
  `ToolHandle`s with their schema-derived `.action(args)` methods attached directly.
  Handles for operations that advertise background execution, including eligible
  MCP handles, expose `.start(args)` unless an existing action has that name.
  The tool's output schema applies to the eventual result, not the runtime's
  launch receipt. A declared string stays a string even when it looks like JSON.
  `bash.start(command, opts?)` starts a finite job; `bash.service(command, opts?)`
  starts a process owned by the session. Both return task handles.
  `await job.status()` can include live `pid` and `pgid`, as can the status
  of a background script awaiting one ordinary `bash()` call (see
  [task status](core-tools.md#completion-delivery)). `await job.result()`
  retains the IDs on a shell result when known, including a recorded leader
  recovered after exit. A recorded ID alone never implies a live process.
  `browser` has its own API instead ([below](#the-browser)).
- **`mcp`**: every operation carrying `McpTool {server, tool}` origin metadata is
  mounted at `mcp[server].tools[tool]` as a callable `ToolHandle` (for example
  `await mcp.warehouse.tools.list_orders(args)` or
  `await mcp['my-mcp'].tools['my-tool'](args)`, with non-colliding `-` → `_`
  property aliases for dot convenience). Each `mcp[server]` exposes `.name`,
  `.tools`, `.list()`, `.describe()` and `.search(query?, opts?)` returning an
  array of callable `ToolHandle`s (with `.results`, `.total`, `.truncated`).
  `mcp.servers()` lists server handles and `mcp.search(query?, opts?)` searches
  across all MCP servers. `tools.call` and `tools.describe` accept both
  `<server>.<tool>` and `mcp.<server>.tools.<tool>`.

`tools.call(name, args)` supports exact
names; ergonomic functions are generated where names permit. A client's prefix
(`mcp__bruh__bash`) resolves to the name behind it; any other unknown name fails
with `unknown tool '<name>'` and the likely meaning: this harness's tool for a
Claude Code name (`Edit` → `edit`), a namespace's operations, or the closest
names. A member a namespace, binding or MCP server does not have
(`sessions.list`, `browser.get_text`, `mcp.home`) throws where it is named,
listing what exists and the likely one; JavaScript's own probes (symbols,
`then`, `toJSON`, `constructor`, …) still see `undefined`.

Arguments cross as JSON: an `undefined` property is left out and an
`undefined` array element is `null`, as `JSON.stringify` does; other non-data
fails naming its path. Before validation, the SDK reads the shapes models
reliably guess the one way the schema allows: a bare string for an operation's
one string argument (`query` first), `provider: 'type/name'` (or `'type'`, the
`default` instance) for a `{type, name}` property, `model` given as
`{provider, model, effort}`, a fractional number for an integer, and a page
size (`limit`, `max_*`) beyond its bounds clamped to them. Anything else still
fails validation. `tools.describe` returns its entry directly, and the entry is
also thenable for code that awaits or chains it. Helper names and
unsafe object property names cannot replace SDK internals. An expected revision
mismatch fails before any host side effect. Schema descriptions and unusual
property names are data, not executable JavaScript.

### The browser

When the `browser` tool is in the catalog, `browser` is a page API, not a tool
that takes `{action, …}`. Each method is one browser action. An action's
obvious subject is positional; an options object follows with any other tool
argument, in camelCase or as the tool spells it (`waitFor`, `timeoutMs`,
`screenshot`, `tab`, `headless`, `freshProfile`, …). Values come back in
camelCase ([browser](browser.md#what-code-receives)).

- `navigate(url, opts?)` (alias `goto`), `back(opts?)`, `forward(opts?)`,
  `reload(opts?)`.
- `eval(fn, arg?, opts?)` (alias `evaluate`) calls `fn(arg)` in the page and
  resolves to what it returns, a promise awaited: the value itself, not a
  result envelope. `fn` crosses as source, so it sees the page and not the
  script; what it needs goes in `arg`, which must be JSON. A string is an
  expression instead: `eval('document.title', opts?)`. A value cut for size or
  depth rejects, saying why, unless `opts.allowTruncated`. `undefined` stays
  `undefined`.
- `text(opts?)` resolves to the page's text; `text({filter: 'main'})` to its
  main content only ([browser](browser.md#actions)). `readPage(opts?)` resolves to
  `{elements, truncated, nextCursor, blockedFrames?}`; `readPage({cursor})`
  continues it.
- `click(target, opts?)` and `move(target, opts?)` (alias `hover`) take a ref,
  `{x, y}` or `{ref}`, or `(x, y, opts?)`; click's `opts` take `button` and
  `count`. `drag(from, to, opts?)` takes two points, or `(x, y, toX, toY,
  opts?)`.
- `type(text, opts?)` types at the focus, or into `opts.ref`; `type(ref, text,
  opts?)` names the field first. `key(chord, opts?)` (alias `press`).
- `scroll(deltaY, opts?)` or `scroll({deltaX?, deltaY?, x?, y?}, opts?)`;
  `scrollTo(ref, opts?)`.
- `formInput(ref, value, opts?)`; `formFill(fields, opts?)`, `fields` as
  `{[ref]: value}`, `[{ref, value}]` or `[[ref, value]]`. `fill` is
  `formInput` given a ref and a value, `formFill` given fields.
- `screenshot(opts?)` attaches the viewport to the script's result.
- `waitFor({text} | {selector} | {js}, opts?)` waits as `wait_for` does, for
  the condition and DOM quiet, up to `opts.timeoutMs`. A function is a `js`
  condition run in the page: `waitFor(() => window.g_listviews?.items)`. It
  resolves to the readiness and rejects when the deadline passes first. Every
  method takes `waitFor` in its options too, which is how a script waits for
  late content after `navigate` or `click` instead of sleeping.
- `console()` resolves to the entries logged since the last check.
- `tabs()` resolves to `[{index, url, current}]`. `tab(index)` returns this
  same API bound to that tab, every method passing `tab: index`, plus
  `activate()`, the `tab` action. `newTab(url?, opts?)` opens a background tab
  (the `new_tab` action), navigates it when given a URL, and resolves to the
  API bound to it.
- `setViewport(width, height)` or `setViewport('1920x1080')`; `close()`.

Every page method sends `owner`, one token per script run, so the browser
refuses a call whose tab another script or a direct call moved to another page
since this run last used it ([browser](browser.md#concurrent-callers)). Scripts
that run alongside others use `newTab()`. The raw tool sends no owner.

An action that changes the page takes **no screenshot** here unless asked
(`{screenshot: true}`): a script that clicks through five pages would otherwise
attach five images to its result. `screenshot()` is how code looks. The
methods that do something resolve to the action's value, `{result, url, title,
elements, …}`. A failed action rejects with the tool's failure text.

`browser(args)`, like `tools.call('browser', args)`, is still the raw tool: it
takes `{action, …}` and resolves to the tool's value as it is, in snake_case.
The tool's own action names (`read_page`, `form_fill`, …) remain as hidden
aliases of the camelCase methods. `tools.describe('browser')` declares this
API, and the script tool's description names it.

### Tool calls

The tool JS API is the same for every tool — built-in, plugin, MCP or harness
operation. Where a tool comes from is a detail behind core's
[tool contract](tools.md#results); scripts never see a protocol envelope.

```ts
import { tools, calendar } from 'bruh';
const holidays = await calendar.get_holidays({ start_date, end_date }); // its value
await tools.calendar.get_holidays({ start_date, end_date });             // the same call
await tools.call('device-demo.status', {});                                  // any name
try { await tools.bash({ command: 'false' }); } catch (e) { e.message; } // failure throws
```

- A call resolves to the tool's **value**, as core derives it: the tool's
  declared or structured value; otherwise its text parsed as JSON when the tool
  declares no output schema and the text is a JSON object or array; otherwise
  the text itself, or `null` when there is none. A value never carries an
  error flag.
- A failed call **rejects** with an `Error` whose message is the tool's failure
  text: a tool error, a refusal by a gate or admission, or a result that breaks
  its declared contract. Catching it lets the script continue; an uncaught one
  fails the script, which the model sees. If Bash supplied a reliable nonzero
  exit status, it is accessible at `error.details.exitCode`. Either way the
  audit records the failure.
- A foreground call's TypeScript type is its declared output schema, or `unknown`.
  For tools supporting background execution, `background: true` returns a
  receipt instead, and a dynamic flag can return either. This applies to
  `tools.call`, callable handles and `.invoke`. Discovery shows both outcomes.
  Without a `tasks` operation a standalone host's receipt has only a
  `future_id` guarantee, not live methods.
  Explicit SDK `agents.spawn` and `agents.ask`
  bindings instead declare their final string result, not their internal handoff
  receipt; `'schema'` still shows the raw tool contract used by `tools.call`.
- Attachments (images) never enter the value. They are collected, in call order,
  onto the script's own result for the model. Each itemized call in the trace
  records how many it attached (`images`), so a frontend can show them with the
  call that produced them.
- Namespaced tools are reachable as `import { ns } from 'bruh'; ns.x(args)`, as
  `tools.ns.x(args)`, and by exact name with `tools.call`. Names that are not
  identifiers use `tools.call`.

Native executor contracts are pinned with the catalog and validated before guest
consumption; harness APIs publish their structured contracts at the same
boundary. Durable results keep their explicit encoding (text, declared JSON, or
raw text with read metadata; see [tools](tools.md#results)): the JSON guess above
shapes only the value code receives, never history, replay or what a model is
sent. Raw reads give `{text, read}` with exact UTF-8 content and the recorded
range/completeness. Routing provenance is host metadata, never injected into
text. Collection preserves the original result, so `tasks collect` resolves to
the collected tool's value or throws its failure. Source truncation is not
undone by scripting: the guest cannot recover bytes the tool discarded, except
that a structured value is not cut by a model-facing output cap (see
[tools](tools.md#results)). Coordinators with a declared output contract encode
their result/error wrapper as JSON; undeclared legacy coordinators retain their
text envelope.

### Model-facing result size

The text the model receives from a script call — console output, then the result
or error — is capped at `script.result_bytes` (configuration, pinned per
execution; default 32 KiB). A larger result is not an error: its effects have
already happened. The head is kept and the whole text is written to a new
owner-only file in the temporary directory whose path the marker names, the
same marker the MCP wrapper uses for oversized output. The value shown in the
terminal and web is capped at 32 KiB of compact JSON. The largest strings,
arrays and objects are cut first, each cut saying how much it dropped. For a
root object the renderer first tries clipping only field values, then can cut
and count root fields as well. If the clipping pass cannot produce a value
within the cap, a notice replaces the value.

The interpreter's larger internal result bound (`output_bytes`, 1 MiB) still
applies, and exceeding it remains an error, for the default export and for
each host result. The error
names the bound and the size and stores the whole value in a new file under the
session scratchpad's `outputs/` (the temporary directory without one): "result
byte limit of 1.0 MiB exceeded (1.3 MiB); output stored in <path>", so the model
reads the file instead of running the work again. Named exports count toward
the same bound: exports alone over it say "export byte limit …", with all of
their size, and store every export as one JSON object; a default value that fits only without them says
"result with its exports byte limit …", gives their combined size, and stores
the default value.

A coordinator chooses this text through `Coordinator::model_text`; core keeps
the `{result, error}` envelope for renderers and for coordinators that do not
choose, or that declare an output schema.

### Errors that say how to fix them

Failures that have one usual cause carry a `Hint:` naming it: a parse error
after a backtick in template text (naming that backtick's `script.ts`
location, and a doubled `\\` before it as such), inside an unclosed `${`
that is not shell syntax, on an invalid escape in an imported module (the
inline script keeps it as text), or an unterminated string; a ReferenceError
for a `${NAME}` interpolation nothing defines; `self` used as a global;
`node:crypto` and `node:zlib`, which the runtime does not have. A script stopped
by its wall time reports the effective limit and points to its logs above. For a
longer job it suggests `await bash.start(cmd)` and keeping the ID. It does not
imply a background script always has more time.

An imported module whose quoted string or regular expression a line break ends
was usually written by a script whose own string or template literal cooked an
escape such as `\n` into a real line break (code text in a template,
`split('\n')`). Its hint names that cause and suggests `\\n` or `String.raw`.
When exactly one literal of the entry script cooks to the text around the
break, the hint names that escape's `script.ts` position and quotes it as
written (`\r\n` for an escaped CRLF); otherwise it names the usual cause only.
Tagged templates and shell command templates, which keep their `\n`, are not
candidates. The file is reported as written, never rewritten. The
inline script keeps the unterminated-string hint above: it was typed, not
written. Hints follow the rendered diagnostic unwrapped, so an escape such as
`\\n` is never split across lines.

## Invocation and ownership

Every nested call uses core's common admission path: pinned definition/executor,
validated arguments, originating user intent, gates, cwd/computer routing,
generation checks and cancellation ownership. Each operation is gated using its
actual expanded arguments. Neither type annotations nor an outer script approval
grant permissions to an inner operation.

The parent coordinator holds no leaf execution-capacity slot. Nested and direct
owned work share the same capacity accounting, but no agent-wide execution lock
serializes their tool I/O. `Concurrency` orders direct calls within a provider
response; it does not exclude other operations for their lifetimes or serialize
nested calls. A script sequences dependencies with `await`; concurrent calls,
including edits, remain optimistic and may interfere. The runtime supplies no
file transactions or edit locks. Agents inspect outcomes and reconcile conflicts.
Operation observers/cancellation controls consume no execution-capacity slot.
Recursive coordinators are refused by typed capability rather than by checking
a spelling such as `script`.

**Proved: bounded and deadlock-free.** A script's host-call window never
exceeds `max_pending_calls`, queues only while it is full, and loses no
admitted call
([`Bruh.Lifecycle.Script.Submitter.in_flight_bounded`](../../proofs/Bruh/Lifecycle/Script.lean),
[`Bruh.Lifecycle.Script.Submitter.queue_only_when_full`](../../proofs/Bruh/Lifecycle/Script.lean),
[`Bruh.Lifecycle.Script.Submitter.pending_accounted`](../../proofs/Bruh/Lifecycle/Script.lean));
at most four interpreters hold an admission and a script that only waits
holds none
([`Bruh.Lifecycle.Script.Admission.interpreters_bounded`](../../proofs/Bruh/Lifecycle/Script.lean),
[`Bruh.Lifecycle.Script.Admission.waiting_script_holds_no_admission`](../../proofs/Bruh/Lifecycle/Script.lean)).
Among execution permits and interpreter admissions no chain of waits closes
on itself: each wait goes from a queued operation to a running one, from a
waiting interpreter to one that runs or is in `execSync`, and from those to
work outside bruh
([`Bruh.Lifecycle.Script.no_resource_deadlock`](../../proofs/Bruh/Lifecycle/Script.lean)).
The window and the admissions are counters in the model, guest code is
opaque, and the wait-for edges are read off the code by hand. This is about
the runtime's own resources: it does not make a wait finite, and a script can
still wait on a task that waits on it.

The coordinator's foreground observation waits for its final result even when
current-work feedback is queued. A task receipt is returned while the owned
continuation keeps executing as host operations complete only for an explicit
background invocation or a [timed or human-input handoff](scheduling.md#foreground-background-and-wait-deadlines).
There is one result per
provider-issued script invocation. Nested calls are not fabricated provider tool
calls. A frozen host catalog cannot
silently retarget a name after tool publication changes, and stale session
capabilities cannot submit work into a replacement conversation.

Every failure a nested call can have — tool failure, refusal, invalid output,
host protocol or harness operation — rejects the guest promise. The provider
still sees one result for the script call: the script's value, or its error.
If a script ends with a `TypeError` while an SDK call is still pending, and
there is no more specific hint, its error suggests checking for a missing
`await`. It does not expose nested arguments or output. A failure after a write
does not roll back the write. Pending operations and unawaited calls cannot be orphaned when a
promise rejects or the script returns. Cancellation stops guest execution and
cancels owned non-detached operations; already-transferred operations retain their
normal owners. No automatic replay follows cancellation, serialization failure,
or engine failure.

### Native plugin facts

Immediate native plugin tools may run inside a coordinator. Their owner-validated
facts are settled by the owning agent, never returned as guest data or collected
onto the coordinator's eventual result. The host queues each settlement on a
core-owned immediate channel and waits for acknowledgement after durable append
and plugin-handler acceptance before resolving the nested call. The agent services
this channel while observing tools, including background executions; it does not
wait for the running script's turn to end and does not fabricate a human message.
The execution trace for the settled call is persisted with its facts.

Once submitted, a settlement survives an outer script returning, failing or being
cancelled; it is not rolled back or silently discarded with the interpreter. The
agent drains submitted settlements at cancellation and detach boundaries as well
as before subsequent provider requests. A reload of the current record snapshot
includes any facts settled during that reload in the replayed snapshot, so an
acknowledged load cannot disappear from the live context. A switch to a different
record history or writer commits outgoing facts only to the outgoing session;
it never copies them into the destination. Generation checks refuse stale work
from a replaced session. Ownership/preflight rejection fails the nested call without
committing facts; an uncertain journal append or handler failure retains core's
fatal/poisoned-session semantics rather than claiming a clean rollback. Tools not
authorized to emit immediate facts still cannot return them through nested work.

In particular, loading a skill from script retains the same versioned
instructions across compaction and resume as a direct load. Its ordinary response
is a receipt, not the instruction body: return from the script after loading so
the model can read the retained instructions before doing the skill's work.

### Other restrictions

Direct current-session mutation/destruction and direct inference are not guest
APIs. `context.compact` requests core-owned compaction at a safe boundary; it
never replaces history inside a guest call. `self.name` changes only the
session's catalog name, through the same queued action as `:name`. Session reading is granted only by
explicitly supplying a scoped store. Initial session search is catalog/metadata
traversal, not a claim of indexed full-text
conversation search. Session reads are bounded in the response and run off the
async executor; the existing store may load a complete journal internally.

Cross-session messaging is a separate granted capability, not an implication of
catalog read access. `sessions.send({id, message, request?})` queues a note by
default, or an explicit request. `sessions.ask({id, message})` sends a request and
awaits its correlated final answer; `sessions.wait({requestId})` reconnects to an
already queued note or request without resending it. Sends use authorized catalog handles,
not arbitrary model-supplied paths. Receipts contain `requestId`, `kind` and
`status: "queued"`; completed results contain `requestId`, `status`, `text` and an
explicit `truncated` flag. Waiting on a note returns those same fields for any
terminal delivery status; `completed` means it was accepted and has no reply
text, while `discarded` reports an observed drop before acceptance.
`sessions.send` and `sessions.ask` accept at most 65,536
Unicode characters in `message`. `sessions.ask` and `sessions.wait` cap reply text
at 8 KiB of UTF-8, cutting at a character boundary without appending a marker and
setting `truncated: true` when shortened. This extra interface cap keeps the JSON
response within 64 KiB; the larger durable outcome remains available to CLI waits.
Failed/stopped requests reject with the model-safe outcome and its last committed
assistant message, bounded by the same 8 KiB text cap, which may be commentary
rather than a final answer. Waiting never cancels the recipient when the caller detaches.
See [session messaging](session-messaging.md) for authority, durability, root
ownership and note/request semantics.

## Files

Node's `fs` (sync, callback, promise and stream forms, `cp`, `glob`, `opendir`)
runs on core's `fs_op` host operations, never on the system directly:

- Each operation that names a path is admitted as the agent's `read` tool when
  it only reads (`readFile`, `stat`, `readdir`, `realpath`, `access`, a
  read-only `open`) and as `write` when it can change anything (an `open` with a
  write access mode or `O_CREAT`/`O_TRUNC`/`O_APPEND`, `writeFile`, `mkdir`,
  `rm`, `rename`, `chmod`, ...). A copy reads its source and writes its
  destination; `symlink` admits both the link path and its resolved target as
  `write`. The pinned catalog must hold the tool and offer `Tool::files`;
  gates see `{path, fs, other_path?}` with absolute paths. Composite
  operations (`readFile`, recursive `readdir`, `cp`) are sequences of single
  requests, each admitted on its own.
- An admitted `open` yields a handle in the execution's file table. Reading,
  writing, `fstat`, `fsync`, `dup` and `close` through it need no further
  admission, as with an open file descriptor; handle mutations (`fchmod`,
  `fchown`, `futimes`, `ftruncate`) require `write` authority and admit a
  read-only handle's path as `write`. The table closes its files when the
  execution ends.
- Relative paths resolve against the agent's working directory (`Host::cwd`),
  which `process.cwd()` reports. `process.chdir()` checks its target through
  the gate and moves only the script's own directory.
- A refusal is Node's permission-model error: `code: 'ERR_ACCESS_DENIED'`,
  `permission` `FileSystemRead` or `FileSystemWrite`, `resource` the path.
  A system failure is Node's `uvException` (`ENOENT: no such file or directory,
  open 'x'`, with `errno`, `code`, `syscall`, `path`, `dest`).
- Operations run only on the local computer; with a remote target selected
  they refuse rather than run locally. Watching (`fs.watch`, `watchFile`) is not
  provided yet.

Each operation is an entry in the execution trace and audit (`fs.open`,
`fs.stat`, ...) like any nested call.

What the user sees is what changed. Before an admitted operation that can
change a local file's content runs (a write-mode `open`, `writeFile`, `unlink`,
`rm`, both ends of a `rename`, a copy's or link's destination, or a nested
local `edit` or `write` tool call), core keeps that file as it was, once per
file per execution. When the execution ends, each kept file is compared with
what is there now, and the `CodeExecution` presentation carries one diff per
changed file (`files`), numbered like `edit`'s, with paths relative to the
working directory. A removed file is all removals; a binary or
large file (over 512 KiB) is shown as created, changed or removed without its
lines; at most 64 files and 200 lines per file are shown. Non-local `edit` and `write` calls whose tool renderer produces a `Diff` append
their per-call diff to `files` as well (up to the 64-file cap). Whatever the
source, a diff line is clipped at 1 KiB and the whole of `files` carries at most
256 KiB of line text, later lines becoming an omitted count, the same bound every
diff presentation has ([core tools](core-tools.md#presentation)). The terminal
counts changed files and their +/- on the script's `Edited` activity row and
draws each file diff after the rows with `✎` and the same syntax-highlighted,
row-tinted diff presentation as `edit` and `write`. The web renders both direct
`Diff` presentations and `CodeExecution.files` with the same colored,
syntax-highlighted diff cards: a script's under its `edit` activity row (§
Presentation), or in its `script` tab when it has no activity. Directory and metadata changes
are not shown as diffs; the trace lists them.

## Node child processes

Scripts replace shell glue with Node's own API rather than a bruh-specific one.
`node:child_process` exports `exec`, `execFile`, `execSync` and `execFileSync`,
with `promisify.custom` forms for Node's `util.promisify`. Their signatures,
option defaults, callback arguments, return values, error messages and error
properties follow Node; the script crate's README lists the implemented surface
and every deliberate difference. `spawn`, `spawnSync` and returned
`ChildProcess` streams and `kill()` use the same host-owned processes. IPC is not
provided. A child's first three standard streams may be pipes, ignored,
inherited, compatible child pipes, or already-open numeric file handles. An
asynchronous child's forwarded file output retains its own handles before spawn
and releases them on spawn failure or after output and exit. Closing the parent's
handle, renaming or replacing its path cannot discard or redirect that output;
the handles share the original open file's offset and append mode. Retention is
a handle operation, not a new path admission, and does not reopen the file.
`uid` and `gid` may name the script's current IDs, never different credentials;
`detached` is refused. No child leaves the execution's ownership.

A child process is a host operation, not ambient authority. Each call goes
through core's nested admission as the agent's `bash` tool would:

- The agent's pinned catalog must contain `bash`, and that executor must offer
  the structured process capability; otherwise the call is refused before spawn.
- Gates and the classifier judge a `bash` call whose `command` is the effective
  command line core renders from the structured request — the shell command
  verbatim for `/bin/sh -c`, otherwise a POSIX-quoted argv, prefixed by
  `cd <cwd> &&` and `env -i K=V …` when those options change it. The guest
  cannot supply the rendering. A refusal never spawns and reaches the script as
  an error with code `ERR_ACCESS_DENIED`.
- Relative `cwd` resolves against the agent's working directory; `env` replaces
  the environment as in Node, and otherwise the child inherits bruh's environment
  with the same user PATH and `BRUH_SESSION` the bash tool uses
  ([bash](core-tools.md#bash)). The script guest and inherited local child
  environment also receive invocation-scoped `BRUH_SCRATCH` when available;
  unavailable scratch removes any inherited value. Explicit `env`, including
  `env: {}`, retains its replacement semantics ([scratchpad](scratchpad.md)).
- Routing follows the `bash` tool: the call runs on the agent's attached computer
  ([computers](computers.md#attachment)). Remote computers do not yet provide
  separate streams, stdin or exit signals, so a call routed to one is refused
  rather than run locally or with merged output.
- Each call is an entry in the execution trace and audit, with its rendered
  command and a clipped status/stdout/stderr excerpt.

The child leads its own process group under the agent's process ownership. A
timeout or `maxBuffer` overflow sends `killSignal` to the whole group, escalating
to SIGKILL after a grace period; script cancellation, wall-time expiry, agent
teardown and bruh shutdown kill the group. A child that exits on its own is no
longer owned. The model-facing `bash` tool's output and truncation are unchanged:
scripts receive separate stdout/stderr bytes bounded by `maxBuffer` (Node's
default of 1 MiB), not by the bash tool's model-facing cap, and the generic host
payload limit does not apply to them. A `maxBuffer` larger than the interpreter
heap is capped at the heap size, and an overflow of that cap says so.

`execSync`/`execFileSync` block the interpreter thread on the host response. The
wait counts as idle rather than active time, honours the wall deadline, and is
interrupted by cancellation; asynchronous responses that arrive meanwhile are
delivered afterwards. These stashed responses, including both child-process
output streams, have a separate byte budget equal to the interpreter heap limit.
Exceeding it fails the execution even if guest code catches the synchronous
call's error, so buffering responses cannot bypass the heap bound. The returned
bytes are a `Buffer`-like `Uint8Array`
subclass; no global `Buffer` is installed.

## Harness operations

Models can be discovered through the supplied provider catalog. Selecting a
model/effort validates the choice and queues an idle-only action; its result says
queued for the next turn, not already applied. It never waits for the running
script's own turn to finish. The current provider request remains unchanged.

Provider references in `models.list/search/select`, `agents.spawn/models`,
`self.inspect`, session metadata and review model choices are structured
`{type, name}` objects. Enumeration and filtering preserve the exact pair,
including separate instances of the same implementation. For example:

```ts
await models.select({
  provider: {type: 'anthropic', name: 'account-2'},
  model: 'claude-sonnet-4-6',
});
```

The CLI/display spelling `type/name` and bare provider strings are not accepted
in these APIs. Creating an agent without a provider inherits the caller's exact
instance, not the first configured account of that type. Omitting a model-catalog
provider filter enumerates all configured instances.

### Project schedules

Daemon-owned session roots can discover the optional `schedule` namespace via
`tools.describe("schedule")`. The session host, not the tool registry, adds it,
so the nested-tool pointer cannot name it; the script tool's description lists
it among the namespaces in one short entry. See [Project schedules](project-schedules.md) for
one-off reminders, cron, targets, and run history.

### Sessions

`sessions.search({query?, project?, limit?, cursor?})` lists the sessions the
store authorizes, newest first. `query` is words that must all appear in a
session's name, project, model, provider or journal name — metadata, not the
conversation. Each entry includes `current: boolean` identifying whether it is
the calling session's own journal (compared by canonical file identity). An id
is opaque (no path crosses) and stable for its journal, so an id one script
found still works in the next and in other agents of the same store; a host
resolves one it did not hand out by looking it up in the store, and an id the
store does not list fails. Cursors are valid within one host.
`sessions.read({id, offset?, limit?})` ends a page where the next item would
pass the 64 KiB bound (`next_offset` continues it) rather than failing; one item
larger than the whole bound is cut, saying how much was kept.

`self.inspect({})` exposes `session_id` (the same opaque `s...` handle, or
`null` when storage is disabled) and `pending_switch`
(`{switch_id, target_id} | null`) alongside generation, settings, pending action
count, and scratchpad path.

#### Switching sessions

Session switching is a separate opt-in capability on `HarnessHost`
(`SessionSwitcher`), never implied by `SessionStore` read access or
`SessionMessenger`. Only interactive root sessions grant it; child agents,
one-shot prompts, and `--no-session` omit `sessions.switch` and
`sessions.cancelSwitch` from their catalogs. `HarnessHost::snapshot` preserves
the grant for its issuing root only.

`sessions.switch({id, handoff?})` (with 1- or 2-argument positional sugar
`sessions.switch(id, handoff?)`) queues an `exec`-style switch from the
calling session into an authorized target session. It must be called from a
foreground script in a running turn; background executions are refused. Before
queuing, preflight checks atomically:

- the caller's generation is current and no switch is already queued for it;
- `id` resolves in the authorized store and does not refer to the current
  session (compared by canonical file identity);
- the target is not already switching or closing, does not violate profile
  privilege rules (a browser-profile session cannot open a terminal-profile
  session unless the target's saved sidecar already records one), has an
  existing working directory, and its effective saved `{provider, model}`
  (including daemon/fork sidecar settings) is configured and `ready()`;
- if `handoff` is provided, it is non-empty after trimming, at most 65,536
  Unicode scalar values, and does not exceed the 1-hop handoff chain limit
  (a session whose current turn started from a handoff cannot queue another
  handoff-bearing switch).

Acceptance resolves immediately to
`{switch_id, status: 'queued', applies: 'turn_end', stops: {processes, active_agents}, target: {id, name, provider, model, project}}`.
If the issuing script execution later throws or fails before returning, its
queued switch is withdrawn automatically. A timed handoff also withdraws the
issuing script's pending switch and says so in the receipt. Preflight cannot
queue a switch once the script is in the background. `sessions.cancelSwitch({})` withdraws
a pending switch queued earlier in the same turn and resolves to
`{cancelled: boolean}`.

A pending switch is bound to the issuing turn: stopping/interrupting the turn
(`Esc`), a turn error, or new human input accepted during the turn cancels the
switch with a notice. Once the turn completes normally (after `TurnEnd` and
after any stop-policy evaluation, preempting idle automatic naming), the
session owner executes the switch in three phases: prepare/pin the target
without driving it, gracefully tear down outgoing session resources under a
shared 10 s deadline, then activate the target and release the outgoing session
(see [Sessions](session.md#agent-initiated-switching)).

If `handoff` was supplied, it is enqueued into the activated target as an owed
`MessageOrigin::Agent` input wrapped with an unforgeable host provenance header
naming the outgoing session and its opaque id (never human input, never
incrementing `human_turns`, never executing `:commands`).

### Naming the session

`self.name({name})` names the calling session in the session list; `null`
clears the name. It validates the name as `:name` does (trimmed, not empty, at
most 256 characters, no control characters) and queues that same core action, so
the store's revision check applies and every frontend sees the new title. It
resolves to `{action_id, status: 'queued', applies: 'next_turn'}`: the name is
saved once the agent is idle, after the script's turn. A name given this way is
a manual name, so automatic naming stops changing it. A session without storage
reports the failure when the action applies, as `:name` would.

### Context compaction

`context.compact({})` requests compaction of the calling agent's current model
context, not a session from the archive. It needs no session-store grant. Like
other SDK namespaces, `context` is both a global and an import from `bruh`;
`tools.call('context.compact', {})` reaches the same gated operation.

The promise resolves promptly to
`{action_id, status: 'queued', applies: 'next_boundary'}`. This is acceptance,
not a claim that compaction succeeded. Return from the script so its tool
exchange can finish. Core services the request at the next complete-history
boundary, after all outstanding tool results are committed and before the next
main provider step, without waiting for the assistant's turn to end. A background
script may request compaction while the agent is idle; this compacts history
without starting a main provider request.

Requests are generation-scoped, coalesce with queued/running compaction, and use
the installed compactor, retention validation, journal commit, usage accounting
and action lifecycle used by manual compaction. A queued manual compaction that
is also requested through `context` becomes boundary-eligible; other queued
commands keep their idle-only FIFO semantics. Failures, including an absent
compactor, and no-op results are reported through ordinary action completion
events. An accepted request is not rolled back if the script later fails or is
cancelled. Replacing the conversation discards unstarted requests, and a stale
host cannot request compaction of the replacement. No guest-supplied summary,
history replacement or direct inference is exposed.

### Agent operations

Agent operations act as the calling agent, under the agent-tree rules
(descendants only, depth, the agents limits, a live caller), gated like any
nested call. All agent management lives in the `agents` namespace (the standalone
`agents` tool is retired):

| call | resolves to |
|---|---|
| `agents.spawn({name, task?, provider?, model?, effort?, tools?, cwd?})` | starts creation and queues its optional `task` immediately; awaiting its result returns the agent's answer, or the creation summary without a `task` |
| `agents.ask(name, message)` | the answer of `name`, a descendant, to `message` |
| `agents.send(to, message)` | queues a request to a descendant or a note elsewhere without awaiting |
| `agents.list()`, `agents.models({provider?})`, `agents.stop(name)`, `agents.delete(name)` | the corresponding agent management operations |

`spawn` is the only creation operation; there is no `agents.create` alias.
Its result is a genuine `Promise<string>`: `await`, `.then`, `.catch`, `.finally`
and promise combinators observe the same answer, without creating another agent
or sending another request. Chaining returns ordinary promises. Merely calling
`agents.spawn(...)` does not wait for or consume its answer. Creation and request admission still finish before the script
returns, and a creation failure remains an ordinary tool-call failure.

There is no hidden guest inbox subscription: only an answer the script asked for
can resolve one of its promises.

The `review` namespace (`review.plan`, `review.execute`, `review.runVerifier`,
`review.post`) runs a code review as the calling agent; [review](review.md) specifies
it. `review.execute(input, options)` takes its two arguments positionally and
`review.runVerifier(...results)` any number of results; the SDK passes them to the
operations as `{input, options}` and `{results}`.

### Awaiting agents

**implemented.** `agents.spawn({name, task})` settles as soon as the agent exists
and its task is queued, exactly as `agents.send` queues one: awaiting it returns
the creation summary and `Request #N queued for NAME. Its final reply will arrive
in your inbox.`, and the answer arrives in the caller's inbox as a
`[reply from NAME to #N]`. It never waits for the task, so a long task cannot hold a
foreground script past its wall time. Waiting is explicit: `wait: true` (with a
task) makes the spawn await the answer, and `agents.ask` awaits a follow-up's;
everything below about `spawn` means a waiting spawn.

An answer has the same text as the inbox reply, including the fallback for a
[held request](agents.md#a-request-waits-for-the-task-its-turn-waits-on).
A waiter left for durable recovery can reject locally at retirement instead of
publishing a numbered fallback; see [awaiting agents](agents.md#awaiting-an-answer).
The promise rejects with the reason if the answering turn fails,
[Stop covers the request](agents.md#requests-notes-and-replies), or the agent
is deleted or paused. Later unread requests that Stop does not cover stay queued.

- **One final delivery.** While the script runs, an observed `spawn` result or an
  `ask` promise receives its answer provisionally. An unobserved
  `spawn` never consumes an answer, including a fast reply or a failed turn while
  the script awaits unrelated work. It may be observed later in the same script;
  otherwise its answer is released to the inbox when the execution ends, except
  for [local-only retirement errors](agents.md#awaiting-an-answer). Module
  settlement (return or throw) stops new observations, but the execution may
  still be running. Outstanding answers do not hold it open — their request was
  queued before the call resolved, so no effect is left uncertain. An answer not
  taken before settlement or cancellation goes to the caller's inbox as an
  ordinary `[reply from NAME to #N]`, subject to that same exception.
  `agents.send` queues a follow-up without awaiting its answer.
- **Time.** Awaiting is a wait: it costs wall time, never active time. A foreground
  script holds the model step until completion, interruption, a deadline or
  timed or human-input handoff, not for feedback alone.
  A script explicitly invoked with `background: true` uses the background wall
  deadline above and holds no turn while waiting. Neither form holds interpreter
  admission while only awaiting host calls or answers.
- **Ownership.** Agents the script creates belong to its execution. Cancelling
  the script (`tasks cancel`, deleting or replacing the agent that runs it)
  stops their current turns and settles their idle held replies as stopped;
  independent tasks are not cancelled by that stop.
  Ending, normally or with an error or a limit, lets them go: they keep working
  and answer to the inbox.
- **Coordination.** A background script holds no turn, so a child's note or
  clarifying question can be handled while it awaits that child. Foreground
  awaiting does hold the current model step: the note remains queued until the
  script settles or hands off. Use explicit background execution or send without awaiting
  when a clarification handshake or independent caller work is required.

The mechanism: the nested operations `agents.spawn` with `wait: true` and `agents.ask` queue the
request and hand its `Answer` to the execution, through core's per-execution
`Handoffs` table; the call itself resolves at once with a handoff ticket. The SDK
observes `spawn`'s ticket only when its promise is observed, and settles that
promise once; `ask` awaits its ticket immediately. `spawn` returns a Promise
subclass whose first `then` subscribes to the answer; inherited `catch`/`finally`
and standard promise assimilation use that same subscription. Its promise species
is `Promise`, so chaining returns ordinary promises. The interpreter takes an
answer only while the module is unsettled and the table is open, under the table's
lock, so taking an answer and ending or cancelling the script are strictly
ordered: an answer not
taken is dropped with the table, and dropping an `Answer` sends it to the inbox
except for a [local-only retirement error](agents.md#awaiting-an-answer).
Module settlement prevents further observations. A provisional observation
ends for live routing only when the operation manager accepts a successful
result, including after result preparation. Failure, timeout or cancellation
that wins before manager acceptance routes the answer to the same live requester's
inbox, even if logs or the error also show it. The same retirement exception
applies to this fallback. Already-ready untaken answers and fallback owed
by a failed result are routed before publication. An untaken pending answer is
released before publication; an eventual ordinary reply goes to the inbox,
while a local-only retirement error does not.
After manager acceptance, a detached result is not [durably accepted](agents.md#durable-agents)
until its collection commits. An append failure leaves the reply staged for reopening.
To bound host memory, provisional takes are limited to 128 replies and 1 MiB
of payload per execution. On overflow the execution fails; the overflowing
reply and previously taken replies use the same inbox fallback, without
truncation.
Core implements this settlement with `Handoffs::put_settled` and `Settle`.
The operations are registered nested in each agent's catalog when it has a
coordinator; an agent without `script` has no use for them.

**Proved:** once the table closes, each value has left the waiting set once:
taken, sent directly to fallback on overflow, dropped untaken or refused
([`Bruh.Lifecycle.Handoffs.value_has_one_fate`](../../proofs/Bruh/Lifecycle/Handoffs.lean)).
Nothing is taken after close
([`Bruh.Lifecycle.Handoffs.nothing_taken_after_end`](../../proofs/Bruh/Lifecycle/Handoffs.lean)).
Holds are released on return (including failure) or dropped if cancellation
closes the table first; later cancellation does not take a release back
([`Bruh.Lifecycle.Handoffs.hold_released_or_dropped`](../../proofs/Bruh/Lifecycle/Handoffs.lean)).
A provisional take survives coordinator return until the worker decides it
once, keeping it only on success without overflow
([`Bruh.Lifecycle.Handoffs.provisional_take_decided_once`](../../proofs/Bruh/Lifecycle/Handoffs.lean),
[`Bruh.Lifecycle.Handoffs.worker_decides_after_close`](../../proofs/Bruh/Lifecycle/Handoffs.lean)).
Overflow sends the offending reply to fallback immediately
([`Bruh.Lifecycle.Handoffs.overflow_recovers_the_reply`](../../proofs/Bruh/Lifecycle/Handoffs.lean)).
The model takes readiness, budget overflow and the worker's result as inputs.
It checks the choice of callback, not its effect, the budget arithmetic or
when the result is published.

Session IDs/cursors are opaque catalog handles scoped to the granted store and
execution. Supplying an arbitrary path cannot read a journal. No store supplied
means those capabilities are absent. `self.inspect` exposes effective public
settings, not credentials, provider clients or private interpreter state. It also
exposes the current optional `scratchpad` path ([scratchpad](scratchpad.md)).

## Presentation

The tool is labelled Script / TypeScript. A settled script is drawn as what it
did, not as its source: its activity (below), then its diffs, its console logs,
then its outcome — the returned value (omitted when null) or the error that
ended it. The source is readable, syntax-highlighted and whole in the terminal's
script detail (Ctrl-O) and the web's `script` tab; the terminal shows it,
bounded, only while the script runs and for a result with no presentation.
A failed script's logs stay apart from its error; the model still reads them as
one text, logs first. A returned value that fits on one row (72 columns) is
shown compact, `{ "ok": true, "n": 4 }`; a larger one pretty-printed (in the
terminal's transcript: `⎿ Returned 12 lines of JSON`, whole in Ctrl-O). Source locations
refer to the authored TypeScript where the compiler supplies mapping; error stacks
keep only authored frames when there are any, not the SDK's own.

A nested call reads like a transcript tool call one level in: the same glyph or
status, duration, computer and one-line argument summary (a command, path or
pattern; otherwise `key=value` pairs), never a different vocabulary. A failed
call keeps the first lines of its message under it even when the script caught
it; a call the script's end cut off is marked as not finished. A duration under a
millisecond is not shown. Consecutive successful calls that read the same (twenty
reads of one file in a loop) are one row, `×20` with their total duration;
failures and running calls are never folded, and bounded views count rows of
these runs, not calls. Bounded views keep
up to three failed calls in view wherever they are, then the earliest, and say
how many calls each gap holds.

While a foreground script runs, core reports each itemized nested call as it
starts and settles (`Event::NestedCall`, live display only; the execution's
presentation and audit stay the record; a background execution reports none).
The terminal's running block shows them under the script as they happen: its
source shrinks to a three-line excerpt once it calls anything, then the latest
six calls follow with the count of the rest, running ones with a spinner and
their own timer, settled ones as they will read in the result; the count says how
many are running when more than one is. The block may take up to fourteen live
rows. Short of them it gives up its source first, then its earlier calls, down to
the latest one; only what still does not fit is cropped, keeping its heading and
the latest rows. The running block lists calls, not activity groups: the
activity is computed for the finished presentation, and the terminal does not
classify calls itself. When the script ends, the settled exchange replaces it:
its heading (`• 2.4s script · 14 calls`, `✘` when it failed) and one row per
activity group, as RFC 0036 § The terminal lays out — a status column (`✘`
for a group with failures, `⏹` for a call the script's end cut off), the verb
(`Explored`, `Edited`, `Ran`, `Tested`, `Committed`, `Pushed`, `Merged`,
`Messaged`, `Spawned`, `Loaded`, `Scheduled`, `Browsed`, `Called`) and a
summary in the `Explored` vocabulary of a direct command (core-tools § Shell
commands), with up to four of a group's actions, commands, commits or failed
tests under it and the line that says what failed under a failed row. Changed
files always show as diffs after the rows; the logs and the returned value are
a row each. Ctrl-O (`:scripts`) opens the latest script's whole trace on the
alternate screen, ←/→ for earlier ones: source and text blocks, each group
opened to its calls with their arguments and results, the calls past the
itemized prefix paged in from the call log (§ The call log), diffs, logs,
value and error. Ctrl-R keeps every tool's literal output.
An attached terminal receives the same reports over `Watch`. The web draws a
script as one card: a heading (status, `script`, call count, elapsed) whose
chevron opens the `script` tab, and under it, open or not, one row per
activity group (below). The `script` tab holds the source, every call in order
(each expandable to its arguments and result, those past the itemized prefix
paged from the call log), logs, the outcome and the images the calls attached.
A script that made no calls is its heading alone, its source and returned value
in the tab. A collapsed script shows the first nonblank line of an uncaught
error, or `Script failed` for a whitespace-only diagnostic. `Show error` opens
the script tab with the original diagnostic available to read and copy. A
terminal result without activity (none is made or restored without one now)
lists up to eight call rows instead.

A script's presentation carries its *activity* (`CodeExecution.activity`,
[RFC 0036](../rfcs/0036-script-activity.md)): what its nested calls amounted
to, as one group per kind (`explore`, `edit`, `command`, `test`, `commit`,
`push`, `merge`, `message`, `spawn`, `skill`, `schedule`, `browser`, and `tool`
with one group per tool name), in the order each first appeared among the
calls. Core (`bruh_core::execution::activity`) classifies each call as it is
admitted, from its full arguments rather than the audit's excerpts, and folds
it into its group as it settles, so a group counts every call, itemized or
counted, and how many failed; a call the script's end cut off counts as
failed, as the audit counts it. Only calls still running are held one by one.
A group lists its itemized calls (indexes into `calls`). An `explore` group
lists what was read, listed, searched and counted (`bruh-shell`'s actions for
a `bash` or `child_process` command that only explores, with relative paths
under its leading `cd`; a `read`'s path and lines; an `fs` open for reading
as a read of its path, a directory listing as a listing), each action once:
the `fs` calls around a read (`fstat`, `read`, `close`, `stat`, `access`,
`realpath`) add nothing of their own. The execution host classifies `fs`
from the request itself, so an `open` for writing, and any operation on a
handle opened for writing, is an `edit`. A `command` group lists each command
as written and its exit status (`bash`'s `(exit N)`, a child process's
`status`, 0 for a `bash` that succeeded; a streaming child's arrives when it
exits). A `browser` group lists the pages it navigated to. A call whose
result carries commits, pushes or a test report is in the `commit`, `push` or
`test` group instead (each of them, when it carries several), never also a
command; merges are not marked yet. Lists keep the earliest calls (64
actions, 32 commands, 32 pages per group), strings at most 1 KiB, and count
the rest. Activity is journaled with the presentation and restored with it;
a presentation journaled before activity existed (or a script interrupted
before it finished) gets one derived from its itemized calls when it is
bounded, where arguments that were clipped make a command, never guessed
exploration, and its counted calls become one `tool` group without a name.
On the web wire it is the `ScriptActivity` effect (web § Protocol). The web
and the terminal draw the groups as rows.

### The call log

The audit itemizes an execution's first 128 calls; the *call log*
(`bruh_core::call_log`, RFC 0036 § Every call, recorded) records every call,
itemized or not, as it settles: its execution (the outer call ID), its ordinal
among all the execution's calls, name, arguments and result (each clipped to
64 KiB, full size kept), outcome, computer, duration, and the activity groups
it counted in (kind, and a tool group's name), so selecting one group's calls
is a scan, never a second classification. A call still running when its
execution ended is recorded as not settled; a streaming child when it exits.
The log is not provider history: it is never sent to a model and never read on
resume, only paged by a frontend.

Core buffers settled calls per agent and hands them to the session writer's
`CallLog` (`SessionWriter::call_log`) at the agent boundaries the audit is
flushed at, when an execution ends, and when 8 MiB are pending. Past 64 MiB
pending (flushes falling behind what settles) new calls are dropped, as are
calls of a session with no log and of a session generation no longer attached.
A failed append loses its batch. A crash loses at
most the unflushed tail, which the activity's counts still cover.

Storage belongs to the session store. Both local backends keep it beside the
journal as `<journal stem>.calls/`, one file per execution, a JSON line per
call in the order flushed (readers order by ordinal, the last record of an
ordinal winning, and skip an unfinished last line); no catalog discovers it.
An execution starts its file afresh when it begins (`CallLog::begin`, after
what is pending has been flushed), so a script under a call id used before
(a provider that repeats ids despite provider § Tool call ids, or a script
run again after a restart) leaves no stale calls. The earlier script's calls
are gone then: a page says how many calls the log holds of the call id in any
selection (`recorded`, beside `unrecorded`), and a reader that knows how
many its script made compares, so it never shows another script's calls as
its own (web § Protocol, `expected_total`). A journal's log holds 256 MiB in full (each agent's
journal has its own log and bound); past that a call is recorded bare (name, outcome, duration,
sizes), past twice that only counted, and a page says how many were only
counted (`unrecorded`). A fork copies the log of the executions in its
copied prefix; compaction never touches it; `remove_calls` removes it with
its journal. `SessionStore::call_log` reads it without the lease; a page holds
at most 200 calls. The web serves it as `ListExecutionCalls` (web § Protocol),
which the terminal's script detail pages too, on its embedded host or a
daemon, with the same check of the script's call count.

Generic `CodeExecution` presentation metadata carries code and result sections;
core does not render terminal escape sequences or depend on a specific language.
Nested outcomes remain inspectable even if the guest catches a failure. They do
not become unrelated root tool exchanges or duplicate task notifications.
Attachments remain typed images, not silently dropped strings. Background
completion announces a bounded completion summary; explicit collection shows the
full result once, using the same presentation as inline completion.

Limits on displayed excerpts must not imply a trace is complete when it was
clipped. The script result is a projection for the model; presentation must not
hide admitted actions or imply that cancellation rolled them back.

Core records execution audits separately from provider conversation items as
`SessionRecord::Execution`, keyed by the outer call ID. The first 128 admitted
calls keep their order, name, outcome and duration; argument/result excerpts are explicitly
clipped within a 64 KiB budget. Later calls are not itemized: the audit counts
them and how many failed, and frontends add those counts to the totals they show,
so a long script's trace is bounded without claiming fewer calls than ran.
Unsettled calls remain marked uncertain, not completed. Coalesced snapshots are
flushed at agent boundaries, including cancellation recovery; this is not an
fsync-before-each-effect guarantee. JSONL and SQLite replay retain these records
through compaction without executing code or adding trace payloads to provider
history. Optional generic presentation metadata restores collected results. The
same record, with no calls, also keeps a presentation that a call and its result
cannot rebuild on resume: a shell command's commits or the tests it ran (core
tools § Commits, § Test results).

## Verification

Offline tests cover schema generation/validation and declaration compilation,
TS execution, promise concurrency, imports, source locations, serialization,
resource limits, cancellation and callback lifetime. Child-process tests run real
local processes: callback/promisify/sync forms, Node error shapes, environment
replacement, cwd, encodings, `maxBuffer` and timeout kills without surviving
group members, cancellation, gate refusal before spawn, a catalog without `bash`,
trace entries and hot-reloaded time limits. Core tests cover shared
admission/gates, snapshots, recursion, concurrent nested work, foreground feedback
queueing and explicit background ownership, record-producing plugin refusal and
stale sessions. Harness tests cover model
selection, context-compaction receipts and validation, store grants/cursors and
bounded reads. Offline core and shipped-CLI tests cover compaction requested
inside a tool loop, complete-exchange retention, deduplication, generation checks,
no-op/failure and cancellation without manufacturing a main request. Agent-await tests, on mock
providers, cover an answer resolving its promise exactly once and never reaching
the inbox, a script that ends first leaving the answer in the inbox, cancellation
stopping the script's agents, failed and deleted agents rejecting, `Promise.all`
over several agents, a background script awaiting longer than the foreground wall
limit, a child's note reaching the caller while a background script awaits, and
feedback staying queued until a foreground awaiting script settles. Real CLI PTY
and web tests verify readable source and results, nested errors, attachments, idle wakeup and
no duplicate provider tool calls. No live model or network service is required.
