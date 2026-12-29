# bruh-script

Ephemeral TypeScript execution behind core's language-independent `Coordinator`
and `Host`. Core has no dependency on Oxc or QuickJS. The CLI installs
`TypeScriptTool`; calling its ordinary `run` cannot grant a host.

## Verified embedding

The implementation uses Oxc 0.153 (MIT, minimum Rust 1.97) and rquickjs 0.14
(MIT, minimum Rust 1.87). The repository toolchain is Rust 1.98.1. Oxc parses,
checks syntax/early errors and erases/transforms TypeScript; this is **not type
checking**. The transformer handles interfaces, assertions, enums and ordinary
JavaScript without source-text substitution. Source maps remap runtime stack
locations and captured host-call stacks to authored TypeScript. Tests are offline.

A fresh QuickJS runtime/context runs on a dedicated OS thread. Only JSON request
and response messages cross threads. Tokio owns concurrent host futures; QuickJS
owns all JS values and drives its own promise jobs. Requests beyond the concurrent
call bound queue in submission order. Their retained request data, including Node
process arguments, environment and stdin, has a separate byte budget equal to the
interpreter heap limit; a call exceeding that budget fails before admission.
Starting a queued request releases its budget. Responses buffered during a Node
synchronous call have another heap-sized byte budget (including both process
output streams); exceeding it fails the execution even if guest code catches the
synchronous error. Tests use a two-party barrier
to establish actual `Promise.all` concurrency, not replay-based simulation.

The virtual `bruh` module and Node's built-in modules resolve; the built-ins and
globals are Node's own library (`node/lib`, RFC 0024) except
`node:child_process`, which is bruh's own; see
[Node child processes](#node-child-processes). Local JS/TS ES modules, dynamic
`import()`, re-exports and `import.meta` are supported (see [Local modules](#local-modules)).
Package resolution, remote imports, CommonJS files, JSX, decorators, `import =`,
and `export =` are unsupported. The SDK namespaces (`tools`,
`models`, `context`, `sessions`, `agents`, tool namespaces; not `self`) are also globals,
and a top-level `return` is the result. Node's globals (`process`, `console`,
`Buffer`, timers, ...) are installed; files, processes, sockets and `fetch`
are gated host operations or refuse with `ERR_ACCESS_DENIED`. `Function`/`eval`
receive no additional capabilities; their relative dynamic imports are not
supported because the engine does not retain their originating module. Use an
absolute file URL resolved by `import.meta.resolve` in authored module code.
All module filesystem access still goes through the host. This is an
**in-process capability boundary, not an OS sandbox or crash-containment boundary**.

## Context compaction

`await context.compact({})` (or `import { context } from 'bruh'`) requests
compaction of the current agent's model context, without session-store access.
It returns `{action_id, status: 'queued', applies: 'next_boundary'}` promptly,
not the eventual compaction result. Return from the script to complete its tool
exchange. Core then uses the configured compactor before the next model step,
without waiting for the turn to end or splitting calls from results. Requests
coalesce, are session-generation-scoped, and report completion/failure through
normal action events. An accepted request survives a later script failure;
replacing the conversation discards it. No summary or replacement history is
accepted from guest code.

## Catalog and results

`Host::operations` is snapshotted once per execution. `tools.call` uses exact
operation names; safe identifiers additionally have aliases. `expected_revision`
is checked before execution.

Discovery is sized for a model context, not for a compiler:

- `tools.search(query?, { limit? })` →
  `{ results: ToolHandle[], total, truncated }` (also iterable). Each hit is a
  callable `ToolHandle` function (`await hit(args)`, `hit.describe()`, `hit.schema()`,
  `hit.name`, `hit.path`, `hit.signature`, `hit.summary`) that serializes via
  `toJSON()` as `{ name, signature, summary, actions? }` when returned to the
  model. `signature` is the one-line call and result type, at most 400 characters;
  `summary` is the description's first sentence, at most 160 characters. No
  schemas or full declarations. Each query word matches on its own,
  case-insensitively, over names, MCP server/tool names, action names,
  descriptions and argument names; more matches, and name matches, rank first.
  Action aliases are listed under their parent rather than returned as hits.
  `limit` defaults to 10, is clamped to 1–50, and results are dropped until the
  JSON is under 8 KiB (`truncated` says so).
- `tools.describe(nameOrHandle, { format? })` → `{ name, description, catalog_revision }`
  plus either `declaration` (`format: 'ts'`, the default) or `input_schema` and
  `output_schema` (`format: 'schema'`). Declarations are compact call
  signatures, capped at 8 KiB; over the cap the types widen to `unknown` with a
  pointer to `format: 'schema'`. A parent with actions adds one line per action
  listing the arguments whose descriptions name it (`For click. …`,
  `create/delete: …`), then the shared ones. An alias such as `browser.click`
  declares only its own call, narrowed the same way, with a pointer to the
  parent instead of its description; `format: 'schema'` has every accepted
  property. Attribution reads property descriptions and only narrows the
  documentation: the host still validates the complete schema.

The model-facing envelope (value, logs, error) is capped at `script.result_bytes`
(default 32 KiB). Over the cap the result is cut structurally — the largest
strings, arrays and objects first, each cut marked with what it dropped — so it
stays valid JSON, and a `truncated` field carries
`[truncated: N of M bytes shown; full output saved to PATH]` for a 0600 file in the
temporary directory holding the complete JSON. Effects have already happened, so
the script does not fail. The 1 MiB interpreter result bound below still errors. Dotted
names export namespace methods. An operation with an `action` property containing
a string enum additionally gets schema-derived `operation.action` aliases;
explicit dotted operations win collisions. Alias arguments omit `action`, and the
adapter injects it before the original host validates and routes the call.

Generated types reflect complete host output schemas, never guessed payloads.
Missing output schemas remain `unknown`. Explicit SDK `agents.spawn` and
`agents.ask` declarations describe their final string result rather than the
internal handoff receipt; schema discovery still exposes the raw tool contract. Core owns admission, input validation,
gates, task ownership, effect settlement and the nested audit. Runtime logs and
the default export are bounded; nested results do not automatically become the
model-facing result. Default exports must be finite acyclic JSON data: unsupported
objects, accessors, functions, bigints, sparse arrays and undefined are rejected.
An absent default export is null. No failed serialization retries effects.

## Invocation

Call `script` with a `source` string, for example:

```ts
import { read, edit, bash, mcp, tasks } from 'bruh';
const manifest = await read.text('Cargo.toml');
const [listOrders] = mcp.warehouse.search('orders');
const page = await listOrders({ cursor: '0' });
export default { hasWorkspace: manifest.includes('[workspace]'), orders: page };
```

Built-in capabilities (`read`, `read.text`, `read.json`, `read.lines`, `edit`,
`write`, `write.json`, `bash`, `` bash`…` ``, `bash.bg`,
`tasks.{list,status,collect,cancel,start}`, `skills.{list,load}`, `browser`,
`desktop`, `widgets`) and `mcp[server].tools[tool]` are exported from `'bruh'`
and installed as non-shadowing globals whenever present in the host catalog.
`browser` is a page API rather than an action tool — `browser.navigate(url)`,
`browser.click(ref)`, `browser.eval(fn, arg)` resolving to the value itself —
implemented in `src/bootstrap.js` and declared in `src/browser.d.ts`
([spec](../../docs/specs/scripting.md#the-browser)).
Under `tools.mode: script`, `script` is the sole advertised provider tool and
all built-ins, tasks, plugins and MCP servers execute through it.

`bash(cmd)` resolves to `{exitCode, stdout, stderr}` for every command that
exited, whatever its status: a nonzero exit is data to check, not a rejection,
so independent commands in one `Promise.all` all report back. Its string form
is `stdout`. Refusals, timeouts and signal deaths still reject, as do SSH and
native elevation failures, whose launcher status is not an authoritative shell
exit code; nonzero exits remain failures in the nested audit.

Every tool, whatever provides it, follows the
[tool JS API](../../docs/specs/scripting.md#tool-calls): a call resolves to the
tool's value — its declared or structured result, JSON text parsed when the tool
declares no output schema, or the text (`null` when empty) — and rejects with
the tool's message when it fails. Call ordinary tools directly with the
arguments the model already knows. Use `tools.search`/`tools.describe` for
script-only operations (`models.*`, `context.*`, `sessions.*`, `self.*`, nested MCP tools) or
when writing typed code; `tools.describe('read')` gives a compact declaration
and `tools.describe('read', { format: 'schema' })` the schemas. A namespaced
tool is `import { ns } from 'bruh'; ns.x(args)` or `tools.ns.x(args)`;
`tools.call(name, args)` works for names that cannot become JavaScript
identifiers. The model sees the selected
return and bounded logs, while the UI keeps a separate nested-call activity
report. `expected_revision` can pin a previously discovered catalog at admission.

## Local modules

Store reusable helpers, task definitions and orchestration code in local ES modules:

```ts
import { agents } from 'bruh';
import { options, task } from './scripts/exporter-tests.ts';
export default await agents.spawn({ ...options, name: 'exporter-tests', task });
```

Explicit `.ts`, `.mts`, `.js`, `.mjs` and `.json` extensions are required. `.js`
is always ESM here; package.json, extension probing, directory indexes, CommonJS,
`tsconfig` aliases and npm resolution are not implemented. Static and dynamic
imports and re-exports use the same resolver. Relative imports in inline source
resolve from the pinned host cwd; dependencies resolve from the importing file.
Absolute paths and local `file:` URLs (including case-insensitive scheme spellings)
work. `process.chdir()` does not retarget imports. Bare `bruh` and Node built-ins retain their existing meanings; other
bare specifiers and remote URL schemes are rejected. This separation between
resolution, bounded loading and compilation leaves room for a package resolver
without changing module evaluation or granting ambient filesystem authority.

The runtime provides ordinary ESM live bindings, cycles, top-level await and a
per-execution module cache. File identities are realpathed file URLs, preserving
query/fragment distinctions; symlink aliases otherwise share an instance. No
source or state cache survives a script call. URL escaping is significant: use
`pathToFileURL` for paths containing `#`, `?` or `%`. Encoded separators and
non-local file URL hosts are rejected. `import.meta.url`, `.filename`, `.dirname`,
`.main` and `.resolve(specifier)` are populated. Inline source has the synthetic
URL `__bruh_script__.ts` under the host cwd (`bruh:script` for a host with no cwd).
`import.meta.resolve` resolves without loading/evaluating the target, but can
perform a gated realpath read. Missing files resolve to a URL, like modern Node,
but an actual import still fails when opening them. Specifiers and resolved URLs
are independently bounded at 16 KiB because identities are retained outside the
guest heap too. Imported modules are strict modules; only inline source permits
a top-level `return`.

JSON imports expose only a default export and require modern attributes:

```ts
import config from './config.json' with { type: 'json' };
const { default: other } = await import('./other.json', { with: { type: 'json' } });
```

Attributes are validated before a cache hit too. Reads and realpath requests use
ordinary host fs admission and audit, never `std::fs` in the interpreter. Imports
must be regular UTF-8 files. They are opened nonblocking, checked with fstat, read
in bounded chunks and closed on success or failure; no unbounded readFile takes
place before source admission. Each imported file passes the same byte and
complexity limits as inline source. A second budget bounds the graph (256 distinct
attempted user module URLs including the entry, 8 MiB cumulative source admitted
for transformation by default). Built-ins and
cached modules do not spend graph source budgets. Imported TypeScript gets its
own source map; uncaught stacks retain its authored filename and locations.
Dynamic-import rejection is ordinary failure data and never retries prior effects.

## Node child processes

Scripts replace shell glue with Node's own API:

```ts
import { execFile, execSync } from 'node:child_process';
import { promisify } from 'node:util';
const run = promisify(execFile);
const { stdout } = await run('git', ['status', '--short']);
let clippy = 0;
try { execSync('cargo clippy --all-targets 2>&1', { encoding: 'utf8' }); }
catch (error: any) { clippy = error.status; }
export default { dirty: stdout.split('\n').filter(Boolean), clippy };
```

| Node API | bruh | Notes |
| --- | --- | --- |
| `exec(command[, options][, callback])` | yes | `/bin/sh -c` (or a string `shell`); callback `(error, stdout, stderr)` |
| `execFile(file[, args][, options][, callback])` | yes | argv without a shell unless `shell` is set |
| `execSync(command[, options])` | yes | blocks the interpreter; returns `Buffer` or a string with `encoding` |
| `execFileSync(file[, args][, options])` | yes | as `execSync`, argv without a shell |
| `exec`/`execFile` `[util.promisify.custom]` | yes | resolves `{stdout, stderr}`; rejects with the callback error plus `stdout`/`stderr`; `promise.child` |
| `util.promisify(fn)`, `promisify.custom` | yes | Node's own `node:util` |
| options `cwd`, `env`, `timeout`, `killSignal`, `maxBuffer`, `encoding`, `shell` | yes | defaults as Node: `utf8`, 1 MiB `maxBuffer`, `SIGTERM`, no timeout |
| sync option `input` (string, `Buffer`, TypedArray, DataView) | yes | strings use `encoding`; empty input closes stdin, as in Node |
| `stdio` | pipes, ignore, inherit, compatible child pipes, or open numeric file handles | only the first three streams; async file output retains its own handles until exit, sharing offsets and append mode without reopening paths |
| `uid`, `gid` | current IDs only | different IDs fail with `EPERM`; credentials never change |
| `detached` | no | fails with `EPERM`; children remain execution-owned |
| `argv0` | not forwarded | the host uses the executable's default argument zero |
| `spawn`, `spawnSync`, streams | yes | host-owned processes; stdin, stdout, stderr and exit events follow Node's stream API |
| IPC | no | fails with `ENOTSUP`, including the IPC channel required by `fork` |
| returned `ChildProcess` | yes | `pid`, exit status, stdio streams, events and `kill()`; signals target the child's host-owned process group |
| `Buffer` | yes | the outputs are bruh's own `Uint8Array` subclass with `toString`, `toJSON`, `equals`; the global `Buffer` is Node's |
| `process.env` | yes | the script's copy of bruh's environment; `env` must still be complete |

Errors follow Node: a failed `exec`/`execFile` passes an `Error` whose message is
`Command failed: <cmd>\n<stderr>` with own properties `code` (exit status, or
`null` when signalled), `killed`, `signal`, `cmd`; the promisified form adds
`stdout` and `stderr`. Spawn failures are errno errors (`spawn <file> ENOENT`,
`errno`, `code`, `syscall`, `path`, `spawnargs`, `cmd`). `maxBuffer` overflow is a
`RangeError` with code `ERR_CHILD_PROCESS_STDIO_MAXBUFFER`. Sync failures throw an
`Error` carrying `status`, `signal`, `output`, `pid`, `stdout`, `stderr`; a timeout
or overflow is `spawnSync <file> ETIMEDOUT`/`ENOBUFS` with those properties too.
Invalid arguments throw Node's `ERR_INVALID_ARG_TYPE`, `ERR_INVALID_ARG_VALUE`,
`ERR_OUT_OF_RANGE` and `ERR_UNKNOWN_SIGNAL`. Explicit TypeScript type imports
(`import type { ExecException } ...` or `import { execSync, type ExecSyncOptions } ...`)
are erased and accepted. Value imports are preserved even when used only in a
type annotation, matching verbatim module semantics; mark types with `type`.

Deliberate differences from Node:

- Each call is a host operation admitted as the agent's `bash` tool (catalog,
  gates over the command line core renders, generation checks, routing), so a
  refusal arrives asynchronously for `exec`/`execFile`, as an `Error` with code
  `ERR_ACCESS_DENIED` and `permission: 'ChildProcess'`. `pid` is only known when
  the process has finished.
- `timeout`, `maxBuffer` overflow and cancellation signal the child's whole
  process group, not only the child, and a member ignoring `killSignal` is killed
  with SIGKILL after a two-second grace. Script cancellation, wall-time expiry,
  agent teardown and bruh shutdown kill the group.
- Async `exec`/`execFile` close the child's stdin at once instead of leaving an
  unreachable pipe open. `execSync` does not echo the child's stderr to a parent
  stderr; it is returned and included in errors.
- Without `env` the child inherits bruh's environment with the bash tool's user
  PATH. Relative `cwd` resolves against the agent's working directory.
- `maxBuffer` (including `Infinity`) is capped at the interpreter heap
  (`heap_bytes`, 1 GiB); an overflow of the cap says so. The 1 MiB host payload
  limit and the bash tool's 60 KB model-facing truncation do not apply to process
  output; copies into the guest count against the heap.
- Only the local computer runs child processes. A remote target, or several
  active targets, is refused before spawn rather than run elsewhere.

## Limits and lifetime

Defaults: 256 KiB per-source bytes, 256 user modules (including inline source),
8 MiB total source bytes, 1 GiB QuickJS heap, 512 KiB JS stack, 1 MiB result
or host payload, 16 KiB JSON-encoded logs (including quotes, escaping and entry
framing), 100,000 total calls and 16 running at once (child processes included;
more are queued), and 10 minutes wall time. There is no CPU budget: like any
tool, a script runs until it is done, its wall deadline passes or it is
cancelled. The call total is a runaway-loop
backstop, not a work budget; time is what stops a long script. Core's audit
itemizes the first 128 calls and counts the rest. The wall default fits a cold workspace
`cargo build`/`cargo test` started from a script, since wall time counts host
waits. Empty log messages consume budget too. Four interpreters may
be admitted concurrently; the OS thread retains its admission permit even if its
observer is cancelled.

Before Oxc sees source, a deliberately conservative complexity guard defaults to
**262144 non-whitespace characters, 32768 lexical units (each punctuation mark
and each alphanumeric/underscore/dollar-sign run), and 256 raw delimiter depth**.
The character and lexical-unit defaults are 64 times the original limits.
Literal/comment contents count too; this guard is not a second JavaScript parser.

CLI/TUI and web read these positive integer settings from
`~/.bruh/config.yaml`:

```yaml
script:
  execution:
    foreground:
      wall_time_ms: 86400000
    background:
      wall_time_ms: 86400000
  heap_bytes: 1073741824
  result_bytes: 32768
  max_calls: 100000
  source:
    bytes: 262144
    modules: 256
    total_bytes: 8388608
    characters: 262144
    lexical_units: 32768
    delimiter_depth: 256
```

Omitted fields use defaults; zero does not disable a guard or budget. Valid edits hot-reload
for subsequent invocations in existing sessions and child agents. Each execution
pins one managed limits generation, including while queued for interpreter
admission; running scripts are unaffected. Invalid edits preserve the last good
configuration. Removing the section restores defaults. Diagnostics report the
limits actually applied rather than a hardcoded bound in the tool description.
The retired `cpu_time_ms` is accepted, kept when the file is saved, and ignored.
Embedders can set `Limits::source`, `Limits::wall_time` and `Limits::heap_bytes`, or
supply `TypeScriptTool::with_managed_limits`. The foreground default is
`script.execution.foreground.wall_time_ms` (`Limits::wall_time`). A positive
`timeout_ms` replaces the default. `script.execution.background.wall_time_ms`
(`Limits::background_wall_time`) is both the background default and the maximum
for all scripts. A handoff for human input keeps the original deadline.
A script holds one of the four interpreter admissions while
guest code runs or results are delivered, and gives it up whenever it only waits
for host responses or agents' answers, taking one again, in turn, when one
arrives: a long wait never keeps other scripts from running.

These guards protect recursive compiler passes alongside a **64 MiB native
interpreter-thread stack**, separate from the QuickJS stack limit. Subprocess
regressions cover admitted boundary inputs and reject oversized parentheses,
unary/binary chains, templates and types without crashing. Raising limits further
is an explicit resource tradeoff: compiler allocations are outside the QuickJS
heap, and sufficiently complex input can exhaust the native stack. This is not
crash containment. Generated JS omits pretty-print indentation to avoid quadratic
growth for long statement chains; source maps still refer to authored TypeScript.
Compiler diagnostics render lazily, capped at eight entries and 16 KiB of UTF-8
text including the truncation marker.

The wall deadline counts blocking waits for host responses. QuickJS interrupt
callbacks and checks between jobs terminate loops and runaway promise chains at
the deadline or on cancellation. Transform work is bounded by source size and
charged to the wall time, but Oxc itself cannot be interrupted halfway through a transform.
These are embedding limits, not a hard OS CPU/memory quota; Rust/catalog/channel
allocations are outside the QuickJS heap limit.

Dropping the execution future signals the interpreter and aborts owned host
futures. Cancellation while waiting is checked every 5 ms; CPU execution uses the
engine interrupt hook. Host cancellation policy still governs effects already
accepted or explicitly transferred to independent ownership. Normal completion
and a rejected `Promise.all` drain admitted sibling calls. Caught host rejections
allow recovery; QuickJS's rejection tracker reports unhandled promises separately
and caps retained rejection diagnostics at 128 entries. There is no automatic
replay, persistent heap or background guest service.

`agents.spawn` is the only creation operation. It creates the agent and queues its
optional task like `agents.send`, then settles: `await agents.spawn(...)` returns
the creation summary and the queued request, and the answer arrives in the
inbox. With `wait: true` it instead awaits the agent's answer. An unawaited waiting spawn works independently
and sends its answer to the inbox when the execution ends, even if it finishes
while the script awaits unrelated work. It returns a genuine `Promise<string>`
whose first observation subscribes to its answer on `await`, `.then`, `.catch`,
`.finally` or promise assimilation. Chaining returns ordinary promises, and delayed
or repeated awaits do not create or consume another request. Creation failures
still reject the eager host call; unobserved answer failures remain inbox replies.
`agents.ask` awaits a follow-up answer.

These nested operations hand the answer to the execution (`Host::handoffs`) and
settle with a ticket; the SDK awaits the ticket with `__await` only when observed
for `spawn`, immediately for `ask`. The interpreter polls the handed-over value,
with a waker that posts to its response channel, only while the module is
unsettled. A value left untaken when the script ends is dropped with the handoff
table, which sends an agent's answer to the inbox. An observed answer is
provisional until the whole execution succeeds (not just until the module
settles). If the execution fails, reaches a limit or is cancelled, that answer
goes to the same live requester's inbox instead, even if the script's logs or
error also show it.

## Node conformance

Node's own library (`node/lib`, `just vendor-node`) runs on QuickJS; `src/realm/`
supplies its native layer. Two checks hold it to Node:

- **Differential snippets.** Each `conformance/*.mjs` runs in bruh and must print
  exactly what real Node printed for it, `conformance/*.out`. Record those with
  `just node-conformance-record [path-to-node]` (it insists on the release in
  `node/VERSION`); the test needs no Node. `tests/node_conformance.rs` runs them
  in its own process, so timing does not depend on other tests holding the
  interpreter admissions. A snippet in `conformance/expected-failures.txt` must
  still differ, with its reason; when it starts to match, the test fails until
  the line is removed. The recordings are Node's on Linux; on another system
  `conformance/expected-failures.<os>.txt` (`macos`) lists the snippets that
  print that system's values there (errno numbers, platform names), as Node
  there would. Snippets print only what is deterministic: a 0 ms timeout
  and an immediate race in Node too.
- **Node's test suite** (`test/parallel`), run against the realm with recorded
  expectations; see [Node's test suite](#nodes-test-suite).

Errors carry V8's stack trace API (`src/realm/stack.js`): `error.stack` is an own
accessor formatted on first read as `Name: message\n    at fn (file:line:col)`,
through Node's `prepareStackTraceCallback` or `Error.prepareStackTrace(error,
callSites)`; `Error.stackTraceLimit` is a data property read at capture, and
`Error.captureStackTrace(object, fn)` skips frames up to `fn`. It is installed
through QuickJS-ng's own `prepareStackTrace` hook, which hands over at most 64
frames. QuickJS records no receiver per frame, so JavaScript frames print as
`fn (...)` where V8 prints `Type.fn (...)`, `getThis()` is undefined and
`getTypeName()`/`getMethodName()` are null except for built-ins (named from a
table: `Array.map (<anonymous>)`); there are no async frames, and columns are
QuickJS's. Messages of errors the engine throws are QuickJS's own
(`cannot read property 'x' of null`), and out of stack an error has no stack.
Uncaught errors are reported as Node does, by their stack.

`cargo test -p bruh-script probe -- --ignored --nocapture` lists which public
modules load and which binding properties the library asked for and did not get
(`PROBE="fs os"` narrows it).

Run `cargo test -p bruh-script --offline`; the optional local `tsc --strict` test
can be run with `cargo test -p bruh-script generated_declarations_compile_with_tsc
--offline -- --ignored`. It does not fetch a compiler.

## Node's test suite

RFC 0024 measures Node compatibility with Node's own tests. `just vendor-node`
vendors, from the pinned release, `test/common`, the fixtures those tests read
(top-level `test/fixtures` files, a few of its directories and the WPT URL
data) and the `test/parallel` files for the modules in scope (`test-path*`,
`test-buffer-*`, `test-string-decoder*`, `test-events-*`,
`test-event-emitter-*`, `test-util*`, `test-assert*`, `test-fs-*`,
`test-child-process-*`, `test-stream*`, `test-readline*`, `test-timers*`,
`test-os*`, `test-url*`, `test-whatwg-url*`, `test-process-*`) into
`node/test`. The recipe replaces `node/` whole from the same tag, so `node/lib`
stays byte-identical.

`just node-test-suite [filter]` runs every vendored file (or those whose name
contains `filter`) and compares each outcome with `node/expectations.txt`:
one line per file, `name pass`, `name fail <first error>` or
`name skip <reason>`. The run fails on a regression (expected `pass`, now
fails), an unexpected pass (expected `fail`, now passes: record it), a file
with no expectation, or an expectation for a file that is not vendored.
`fail` reasons are informational and not compared. `just
node-test-suite-update [filter]` records the run's outcomes instead; `skip`
lines are kept as written. `every_vendored_test_has_an_expectation` in the
ordinary test suite keeps the file in step with `just vendor-node`.

A test passes as under Node's `tools/test.py`: the file runs as the main
module, the job queue drains, `'beforeExit'` and `'exit'` are emitted on
`process`, and the exit code is 0. An exception nothing catches, or a rejection
with no handler, fails it unless `process` has an `'uncaughtException'` (or
`'unhandledRejection'`) listener, as Node's default `--unhandled-rejections=throw`
does. Each file runs in its own process (this test binary, running only the
ignored `realm::conformance::worker`), so a crash, abort or hang costs that file
alone: the worker interrupts itself after 30 s and the driver kills it 15 s
later. Workers get `NODE_SKIP_FLAG_CHECK=1` and a scratch `NODE_TEST_DIR`,
and run with `node/` as their working directory.

The harness provides what `node file` has around a test that is not Node's
library: a CommonJS loader for files on disk (`realm/conformance.js`; Node's
own needs the fs and contextify bindings), ES module loading for `.mjs` files
with `import.meta.url`/`filename`/`dirname`, CommonJS imported from ES modules,
and a `module` built-in with `createRequire`, `builtinModules` and `isBuiltin`.
These are test-only and read only vendored files. Known differences: columns on
a CommonJS file's first line are offset by the wrapper (QuickJS has no column
offset); the harness drains microtasks only, so timers belong to the runtime's
own event loop once it has one.

Excluded tests are the `skip` lines of `node/expectations.txt`, each with its
reason. The driver excludes a file whose `// Flags:` line needs a node option
the runtime does not have (`--expose-internals`, `--expose-gc`,
`--experimental-stream-iter`, …; `--no-warnings` changes only stderr, which is
not checked, and runs). Other exclusions are written by hand, with a reason, and
must be outside RFC 0024's modules.
