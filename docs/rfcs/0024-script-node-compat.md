# RFC 0024 — Scripts that replace ad hoc python and node: Node's fs and child_process, any result, no CPU limit

**Status:** in progress on branch `script-node`. Sections 3–5 are implemented on `main`; section 1 is being
built as decided in [Implementation](#implementation). Extends [scripting](../specs/scripting.md)
([RFC 0017](0017-typescript-host.md)). Replaces its CPU budget, its JSON-only result and its child-process
subset.

## Problem

Models do not use `script` for the work it is meant for; they use python and node through `bash`.
Session logs since the script tool shipped (926 sessions):

| | calls |
|---|---|
| `bash` calls running `python3 -`/`python3 -c`/a heredoc | 6,558 |
| …of which read files | 5,667 |
| …of which write files | 3,762 |
| …of which use `str.replace` | 3,149 |
| …of which parse JSON | 1,965 |
| …of which use `subprocess` | 601 |
| `bash` calls running `node -e`/`node -` | 313 |
| `script` calls, in 28 sessions | 445 |

Most of that python finds files, reads them, transforms them, and writes them back or prints a summary.
`script` cannot do that well:

1. **No filesystem.** Files go through `tools.read`/`tools.write`/`tools.edit`, one nested tool call per file.
   There is no directory listing or glob, so finding files means `tools.bash` and parsing its output.
   Python does it with `pathlib` in one block.
2. **`tools.read` truncates.** Its value stops at 100 KB (`truncated: true`); a 145 KB source file comes back cut.
   Whole-file work means paging by hand or being silently wrong.
3. **A 5 s CPU budget.** A plain loop of 3·10⁷ iterations takes 2 s. Processing benchmark output or a large
   JSON file fails where python succeeds. No other tool has a CPU budget; `bash` runs python for minutes.
4. **The result must be JSON.** A returned string is quoted inside `{"result":{"value":…,"logs":[]},"error":null}`;
   a cycle, a `Map`, a `BigInt` or an `Error` fails serialization after the work is done. Python prints.
5. **Partial Node.** `child_process` has `exec`/`execFile` and their sync forms only: no `spawn`, no streams, no
   `process`, no `Buffer` global, no `fs`, no `path`, no timers, no `require`. Code a model writes for Node fails
   on import, so it goes back to `node -e`, which has all of it.
6. **The description sells restrictions.** It starts with "bounded", lists what is missing (modules, globals,
   filesystem, network, npm, timers, limits, "Literal/comment contents count") and never says what `script` is
   for or when to choose it over `bash`. Until e9e1960 the system prompt named only `bash`.
7. **Opaque errors.** Calling an unknown tool (`tools.call("glob", …)`) fails with
   `TypeError: Error converting from js 'call' into type 'host': unknown operation, cancelled, or host-call limit
   exceeded` (20 times in the logs). One such failure and the model goes back to python.

## Decision

`script` is a tool like any other. Code written for Node runs unchanged for the APIs below, and whatever it
returns reaches the model.

### 1. Node compatibility

Target: **the latest Node release** (v26.12.1 today), not an LTS line. The conformance suite below is
pinned to a release and moved to each new one; a new Node release that changes these modules is a failing
CI job until the runtime follows. Modules are importable as `node:x` and `x`, by ESM `import` and CommonJS
`require`:

| module | surface |
|---|---|
| `fs` | the whole module: sync, callback and `fs.promises` forms; `readFile`/`writeFile`/`appendFile`, `readdir` (with `withFileTypes`, `recursive`), `stat`/`lstat`/`fstat` with `Stats`/`BigIntStats`, `mkdir` (`recursive`), `rm`/`rmdir`/`unlink`, `rename`, `copyFile`/`cp`, `symlink`/`readlink`/`realpath`, `access`/`exists(Sync)`, `chmod`/`chown`/`utimes`, `truncate`, `mkdtemp`, file descriptors (`open`/`read`/`write`/`close`, `FileHandle`), `opendir`/`Dir`, `glob`/`globSync`, `createReadStream`/`createWriteStream`, `watch`/`watchFile`, `constants`. |
| `fs/promises` | as `fs.promises`. |
| `child_process` | the whole module: `spawn`, `spawnSync`, `exec`, `execSync`, `execFile`, `execFileSync`, `fork`; `ChildProcess` with `stdin`/`stdout`/`stderr` streams, events, `kill()`, `pid`, `exitCode`, `signalCode`; `stdio` arrays including `'inherit'` (bound to the script's logs) and `'ignore'`; `signal` (AbortSignal); `shell`, `cwd`, `env`, `input`, `timeout`, `killSignal`, `maxBuffer`, `encoding`, `detached`. |
| `path`, `path/posix` | whole module. |
| `buffer` and global `Buffer` | whole module. |
| `events` | `EventEmitter`, `once`, `on`. |
| `stream`, `stream/promises` | `Readable`, `Writable`, `Duplex`, `Transform`, `PassThrough`, `pipeline`, `finished`; what fs and child_process streams need. |
| `util`, `util/types` | `promisify`, `callbackify`, `format`, `inspect`, `types`, `isDeepStrictEqual`, `TextEncoder`/`TextDecoder`. |
| `os` | `EOL`, `platform`, `arch`, `homedir`, `tmpdir`, `hostname`, `cpus`, `totalmem`, `freemem`, `userInfo`. |
| `url` | `URL`, `fileURLToPath`, `pathToFileURL`. |
| `readline` | `createInterface` over a stream (line-by-line reading of files and child output). |
| `assert` | whole module. |
| `timers`, `timers/promises` and the globals | `setTimeout`, `setInterval`, `setImmediate`, their `clear*`, `queueMicrotask`. Pending timers keep the script running, as in Node, until the wall deadline. |
| global `process` | `cwd()` (the agent's working directory), `chdir()`, `env` (bruh's environment with the bash tool's PATH and `BRUH_SESSION`), `argv` (`['bruh', '<script>']`), `platform`, `arch`, `pid`, `version`, `versions`, `exit(code)` (ends the script; code ≠ 0 makes it an error), `exitCode`, `hrtime`, `memoryUsage`, `nextTick`, `stdout.write`/`stderr.write` (into the script's logs), `on('exit')`. |

`fork(module)` runs the system `node` with an IPC channel when one is installed; without one it throws as
Node does when its executable is missing.

**Conformance is measured, not claimed.** CI runs Node's own tests for these modules
(`test/parallel/test-fs-*`, `test-child-process-*`, `test-path-*`, `test-buffer-*`, `test-stream-*`, …) against
the script runtime. The script crate's README lists every excluded test with its reason. A test is excluded only
for something outside the modules above (an internal binding, `--expose-internals`, a `node` flag). "Node
compatible" means this list is empty of behavioral exceptions.

Network modules (`http`, `net`, `fetch`, …), `worker_threads`, `vm` and npm packages stay out of scope; importing
them fails before execution with a message naming the module. A later RFC may add `fetch`.

### 2. Every effect is still a nested tool call

fs and child_process are host operations, not ambient authority, as `exec` is today:

- **Admission.** An fs operation that only reads (`readFile`, `stat`, `readdir`, `glob`, `realpath`, `access`,
  `watch`, read-only `open`, …) is admitted as the agent's `read` tool would be; one that changes the filesystem
  is admitted as `write`. A child process is admitted as `bash`, with the rendered command line, as today. The
  agent's pinned catalog must contain the tool; otherwise the operation fails with Node's `EACCES` shape
  (`code: 'ERR_ACCESS_DENIED'` for processes, as today). Gates judge each operation with its actual arguments;
  approving the script grants nothing to what it does.
- **Routing.** Operations run on the computer the corresponding tool would pick without an explicit `computer`.
  Remote computers get fs operations through the compute protocol; until a target supports one, it is refused,
  never run locally.
- **Speed.** Admission is in process and synchronous where the operation is: `readFileSync` over 10,000 small
  files completes in about a second, not 10,000 provider-visible calls. They count toward `max_calls` and the
  audit like any nested call (itemized prefix, then counts).
- **What the user sees.** Writes are file effects: the transcript shows a script's changes as diffs, the way
  `edit` shows its change ([RFC 0015](0015-file-effects.md)), aggregated per file per execution. A script that
  rewrites forty files shows forty diffs, not forty opaque `fs.writeFileSync` rows.
- **Ownership.** File descriptors, watchers, streams and child process groups belong to the execution and are
  closed or killed when it ends, is cancelled or exceeds its wall deadline.

Sync forms block the interpreter thread on the host response and are interrupted by cancellation, as
`execSync` already does.

A refusal is Node's permission-model error: `code: 'ERR_ACCESS_DENIED'` with the reason, thrown by a sync
form, passed to a callback, rejected by a promise, or emitted as a child's `'error'`.

### Implementation

Decided while building section 1:

- **Node's own library, unmodified.** `just vendor-node` copies `lib/` of the pinned release into
  `crates/script/node/`; it runs on QuickJS as Node's C++ embedder runs it: the per-context scripts,
  `internal/bootstrap/realm.js` and the bootstrap, with bruh supplying `internalBinding(name)` — the native
  layer (`src/node_*.cc` in Node). Writing the modules ourselves, or reusing other runtimes' modules (LLRT's
  call the operating system directly and cover far less), could never match Node's own tests; this can.
  Bindings that only compute are Rust natives or JavaScript in `crates/script/src/realm/`.
- **Effects are host operations.** The bindings for files and processes call the host, never the system:
  core's `fs_op` (each path admitted as `read` or `write`, then run through that tool's filesystem; open files
  are handles in the execution's table, so reading through one needs no further admission) and
  `process_run::spawn` (a streaming child admitted as `bash`; its process group dies with the execution).
  Both run only on the local computer for now; a remote target refuses rather than falls back.
- **One event loop.** Node's timers, immediates, `nextTick` and microtasks run on a loop the interpreter
  drives (`realm/bindings/loop.js`); like Node's process, a script runs while referenced timers, immediates
  or children remain.
- **Two conformance layers.** Recorded differential snippets (bruh prints what the pinned `node` printed) in
  the normal test run, and Node's own `test/parallel` against the realm with recorded expectations.

### 3. No CPU budget

`script.cpu_time_ms` and the active-time limit are removed. A script is limited like `bash`: by its wall
deadline (`wall_time_ms`, `background_wall_time_ms`), cancellation (Escape, `tasks cancel`) and its memory.
A runaway loop costs one interpreter admission until one of those ends it. An existing `cpu_time_ms` in a
config file is accepted, kept when the file is saved, and ignored.

The heap limit becomes configuration (`script.heap_bytes`) and its default rises from 32 MiB to 1 GiB, so a
script can hold the file a python one-off would.

### 4. Any result

The module's result — a top-level `return` or the default export — may be any JavaScript value:

| value | the model receives |
|---|---|
| `undefined`, or nothing returned | no result section; logs only, or `(no output)` |
| a string | the string itself, verbatim, not quoted |
| anything else | `JSON.stringify(value, null, 2)` with these replacements, so serialization never fails: a reference to an enclosing object becomes `"[Circular]"`; `BigInt` → its decimal string; `Map` → an object of its entries (an array of pairs when a key is not a string); `Set` → an array; `Error` → `{name, message, stack, code?, cause?}`; typed arrays and `Buffer` → `{type: 'Buffer', data: [...]}` as Node's `toJSON`, or a byte-count placeholder above 64 KiB; functions and symbols → omitted, as `JSON.stringify` does; `NaN`/`Infinity` → `null`. |

Console output (`console.*`, `process.stdout`/`stderr`) comes first, then the result, as plain text — no
`{"result":…,"logs":…,"error":…}` envelope. An uncaught error ends the output with its message and authored
stack, and makes the call an error. The structured value keeps its type for programmatic consumers
(`tasks collect` from another script resolves to the value), but what the model reads is text.

The model-facing cap stays (`script.result_bytes`), with the full output spilled to a file, as today.

### 5. Errors and description

- An unknown operation fails with `unknown tool 'glob'; tools.search('glob') finds tools by name` instead of a
  host conversion error. Exceeding `max_calls`, cancellation and host failures each get their own message.
- The tool description starts with what `script` is for and when to choose it:
  "Run TypeScript with Node's fs, child_process, path and process. Prefer it to python or node one-offs through
  bash: find, read, transform and write files, run commands and combine their output, call several tools in one
  step." It shows one example (glob, read, replace, write, return a summary) and then the SDK. Limits are not
  listed; their errors name them. Recorded python one-offs from the session logs, replayed as scripts, are the
  test that the description and runtime are enough.

## Interfaces

- `crates/script`: Node module implementations (in Rust behind the host seam, with JS facades in `node.js`),
  `require`, globals, timers, result marshalling, error messages, description.
- `crates/core`: nested admission for fs operations (as `read`/`write`), synchronous fast path, file-effect
  records from nested writes.
- `crates/computers`/compute protocol: fs operations on remote targets.
- `crates/config`: drop `cpu_time_ms`, add `heap_bytes`.
- `docs/specs/scripting.md`: replace "Node child processes", the CPU budget and the result rules.

## Verification

- Node's own test suites for the listed modules, in CI, with the exclusion list in the README.
- Differential snippets: each `crates/script/conformance/*.mjs` must print in bruh exactly what the pinned
  Node release printed (recorded, so tests need no Node); a known difference is listed with its reason and
  the test fails when it disappears, so the list only shrinks on purpose.
- Replays of 200 python and node one-offs sampled from session logs, rewritten as scripts by a model given only
  the new description; each must produce the same files and output.
- Admission: a gate refusing `write` stops `fs.writeFileSync` before the file changes; a catalog without `read`
  refuses `readFileSync`; a remote target without fs support refuses rather than running locally.
- Ownership: cancellation and wall expiry close descriptors and watchers and kill `spawn`ed process groups.
- Presentation: a script writing several files shows one diff per file in the terminal and the web.
- Results: string, `undefined`, cyclic object, `Map`, `BigInt`, `Error`, `Buffer` each reach the model as
  specified; none fails after the module settled.
- Limits: a 30 s CPU-bound loop completes; one past the wall deadline is stopped; a 500 MB read fails with the
  heap limit named.

## Open questions

- **fs speed through admission.** Gating every `statSync` in a recursive walk may be too slow even in process.
  Option: admit a read-only operation once per directory subtree per execution, re-checked when gates change.
- **`process.chdir`** changes the script's cwd for later operations only, not the agent's.
- **Writes outside the working directory** follow whatever gate applies to `write` today; this RFC adds no new
  policy.
