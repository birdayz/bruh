# Local-module UX probes

Three small, reproducible user/agent workflow probes for local ES modules in the
`script` tool. These are **small UX probes, not statistical quality claims** or a
broad coding benchmark. They are opt-in and are not part of `cargo test`.
Python 3.10+, POSIX, `uv` and a built `bruh` binary are required; the harness uses
only Python's standard library.

## Run

From the repository root:

```sh
# Parser/grader/isolation tests: no binary, credentials, inference or network.
uv run --no-project python -m unittest discover -s evals/local-modules -p 'test_*.py' -v

cargo build -p bruh-cli

# Offline integration: the real CLI, tools, module loader, journals and child
# agents run with deterministic mock-provider decisions. No login is borrowed.
uv run --no-project python evals/local-modules/run.py \
  --binary target/debug/bruh --out evals/local-modules/results/mock-1

# Explicit live opt-in: paid inference. Run each of the three probes ONCE.
OPENAI_API_KEY=... uv run --no-project python evals/local-modules/run.py --live \
  --provider openai-compat/default --api-key-env OPENAI_API_KEY \
  --binary target/debug/bruh --model gpt-6.1-terra --effort low --timeout 180 \
  --out evals/local-modules/results/live-1
```

`--tasks reuse,refresh` restricts an invocation. `--provider TYPE/NAME` selects the
live provider (default `openai-compat/default`). Use `--binary PATH` for a
custom executable, repeated `--provider-env NAME` flags (`--api-key-env` is an
alias) to replace the default `OPENAI_API_KEY` variable, and/or
`--provider-settings FILE.json` to pass only that instance's settings, not a
full bruh config. Providers other than `openai-compat` require one of these
explicit options and never inherit `OPENAI_API_KEY` by default. Settings are
written into the isolated run home and validated by the binary. If a custom `default` instance is not built in, declare it
through the settings file (`{}` if sufficient). Keep credentials in the
selected environment, not the settings file. These options require `--live`.
The default live identity is `openai-compat/default / gpt-6.1-terra / low`;
children inherit it. Mock runs identify themselves as
`mock/default / local-modules-mock / low` and their synthetic token counts are
**not** live efficiency measurements.

Every invocation requires a **new** output directory, including after failure.
There is no resume, automatic retry, repetition loop or hidden exclusion of bad
attempts. Provider transport retries are also disabled with `retry.max_retries: 0`.
A model can still visibly correct its own tool mistakes within an attempt; those
calls and errors are retained. Behavioral failures and timeouts exit nonzero.
On Ctrl-C the current attempt is settled/preserved and later probes are not started.

## Scenarios and evidence

| Probe | Workflow | Deterministic checks |
|---|---|---|
| `reuse` | Use an existing typed receipt helper with nested relative imports and JSON-module input | Existing helper/input hashes unchanged; script actually imports/uses `makeReceipt` and imports the JSON module; loader trace opens the nested helper; exact `receipt.json` |
| `refresh` | Create a typed helper with module-local state, import/use it, modify it, then reimport the same path in another script call | Typed helper retained; distinct ordered successful import calls return exact v1/v2 results; module counter is 1 in each result; exact `before.json`/`after.json`; no query/fragment cache-busting |
| `delegate` | Import typed exported task/options configuration and orchestrate two actual child agents doing independent arithmetic on fictional text | Imported exports used in root source with awaited `agents.spawn` calls; actual spawn traces, two child manifests/journals with matching provider/model/effort and nonzero steps; each child reads its assigned fixture and replies with exact JSON; root does not read the arithmetic files; exact `combined.json` |

Prompts describe the work, not a canned import snippet. In particular `reuse`
does not teach import syntax or JSON attributes; discovering the tool's local
module contract is part of the UX. `refresh` requires multiple import invocations
but does not demand an arbitrary exact number of total tool calls. Extra
inspection/setup/error-recovery calls are counted, not rejected merely for being
extra calls. The grader uses artifacts and actual recorded calls/sources, not the
root's final claims.

The current SDK has one creation operation: `agents.spawn({name, task?, ...})`.
Calling it starts creation eagerly. Awaiting a spawn with a task returns that
first task's answer; awaiting one without a task returns a creation summary.
An unawaited spawn runs independently rather than waiting for promise observation,
and its answer is delivered to the inbox. The deterministic delegation program
uses `await Promise.all(tasks.map(task => agents.spawn({...options, ...task})))`
to collect both first-task answers. `agents.create` is no longer a current API;
the grader still recognizes its spelling in saved historical journals.

Expected artifacts (JSON formatting/key order are irrelevant):

- `reuse`: `{"batch":"FABLE-17","line_ids":["R1","R3"],"total_cents":1125}`.
- `refresh`: before `{"value":13,"calls":1,"revision":"v1"}`, after
  `{"value":17,"calls":1,"revision":"v2"}`.
- `delegate`: `{"north":50,"south":73,"combined":123}`.

## Artifacts and measurements

`manifest.json` records binary SHA-256, exact provider/model/effort, timeout and
task list, including the provider object, such as `{"type":"openai-compat","name":"default"}` (or
`{"type":"mock","name":"default"}` for offline runs). Child-provider grading
compares both fields, not just the implementation type. It also records harness
hashes and per-prompt/per-fixture hashes before starting attempts.
The runner checks the binary hash again before each admission. Each probe keeps:

- `prompt.txt`, `command.json`, isolated `home/`, `work/`, `tmp/`;
- root `session.jsonl`, child journals under `agents/session/` when applicable;
- `stdout.txt`, `stderr.txt`, `sources.json` with authored script calls/results;
- `result.json` with each grading check, wall time, artifact/source hashes,
  script calls/errors, all tool error excerpts and journal diagnostics.

`results.jsonl` contains one compact record per attempted probe, including failed
and timed-out attempts. Usage records count provider steps, including final
responses, and sum input/cached-input/cache-write/output/reasoning tokens across
root **and children**. Per-journal root/child usage and auxiliary inference are
also retained separately. Input includes cache hits; reasoning is a subset of
output, not an extra output-token charge. Direct and nested tool calls are
counted separately; successive execution traces for one outer call are snapshots,
so only the latest is counted. A collector's copy of its script trace is folded
back into that script, not counted twice; collected failures/runtime task-state
notifications also count as script errors rather than successful receipt returns.
Local `tools.search/describe` need not appear as
host calls. Wall time includes binary-hash admission verification, CLI startup,
inference and teardown, but excludes fixture/config setup and harness grading.
An incomplete/missing journal remains a failed attempt with diagnostics and any
recoverable metrics, not an omitted attempt.

## Isolation, safety and limitations

Each attempt has a fresh HOME, XDG directories, temporary directory, config,
working directory and JSONL session. The config has no MCP servers or remote
computers. Commands use `--no-context-files --no-browser --no-desktop --no-skills`
and `--only script,read,write,tasks`. The delegation root additionally allows the
explicit SDK operations `agents.spawn`, `agents.ask`, `agents.send`,
`agents.list`, `agents.models`, `agents.stop` and `agents.delete`. These are agent
coordination capabilities, not extra machine-access tools. There is no dependency
on a monolithic `agents` tool being present.
Shell/process capability is absent.
Only a small environment allowlist is inherited, not unrelated API keys or
`BRUH_*` overrides. Fixtures and tasks are entirely fictional. No browser,
desktop, MCP, shell, external-repository edit or network task is requested.

Only live attempts receive a credential: the one variable named by
`--api-key-env`, inherited unchanged. The harness does not read, print, copy,
hash or archive it. Do not archive run homes. All `results/`
are ignored; do not commit generated outputs, credentials or full journals.
Inspect any curated source/error excerpts before sharing them.

This is configuration/tool isolation, **not an OS security sandbox**. File tools
can still access the machine. Source evidence uses focused regex recognizers for
common named/namespace/dynamic import forms, not a TypeScript AST, dataflow proof
or adversarial anti-cheating grader. It may miss unusual valid code and cannot
prove that every output truly depends on the imported value or awaited reply.
Exact child JSON replies deliberately make these tiny checks mechanically
gradable rather than assessing conversational quality. The artifact grader does
not follow symlinks. Timeout/interrupt handling sends SIGTERM to the attempt's
process group, waits five seconds, then sends SIGKILL; this is not full
process-tree containment. Bruh owns any separately grouped descendants.

The following development invocations used earlier API versions; their measured
catalogs and outcomes are historical, not current API guidance.

The first offline development invocation (`results/mock-1`) preserved a
restricted-catalog failure: its delegation root omitted `agents.create,agents.ask`
from `--only`, so `agents.create` was the ordinary non-awaiting action alias and
returned a creation acknowledgement instead of the expected reply. Both children
ran, but parsing the acknowledgement failed and no combined artifact was written.
This was a harness authorization mistake, not an ESM engine failure. The explicit
new `mock-2` invocation adds those two capabilities; `mock-1` is not overwritten
or silently retried. No paid attempt was made with that mistaken catalog.

A later offline final-build check (`results/mock-final-1`) preserved three startup
failures after concurrent agent-API changes removed the monolithic `agents` tool:
`--only` rejected that now-unknown spelling before any model or script ran. The
harness now selects the explicit SDK operations instead; the separate
`mock-final-2` check records the compatibility correction without overwriting the
failed attempts. The earlier live probes keep their original binary, catalog and
harness hashes and are not represented as measurements of this later binary.

One run per scenario can expose syntax discovery, error recovery, stale state or
delegation friction. It cannot estimate a success rate, establish statistical
non-inferiority, measure broad coding quality or substitute for engine and
filesystem-admission tests. Offline mock success exercises plumbing, not model
usability. Keep failed paid attempts and explain any later explicit rerun.
