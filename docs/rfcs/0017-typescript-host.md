# RFC 0017 — A typed TypeScript interface to the harness

**Status:** initial execution slice implemented with Oxc and QuickJS/`rquickjs`;
see [the scripting specification](../specs/scripting.md) for the implemented
contract and current restrictions. This RFC retains broader proposals, not all
of which are implemented. Embedding evidence and limits live in
[`crates/script/README.md`](../../crates/script/README.md).

## Summary

Let the model execute a small TypeScript program that calls tools and harness
operations, processes their results, and returns only the useful output.

Use **Oxc to transpile TypeScript and QuickJS through `rquickjs` to execute the
resulting JavaScript**. Keep both behind a language-independent Rust host API.
Expose typed tools, model discovery/selection, session search/read, and agent
messaging through a virtual `bruh` module.

This is a programmable interface to bruh, not a second shell, a Node installation,
or permission to reach arbitrary Rust objects. TypeScript declarations describe
capabilities; Rust remains the authority for validation, permissions, scheduling,
state transitions, and side effects.

Agent communication remains asynchronous as specified in [agents](../specs/agents.md):
creation and sends acknowledge queue acceptance, and replies enter inboxes and
wake idle recipients. There is no script API for waiting for an agent's final reply.

## Motivation

Ordinary tool calling makes the model act as the glue between operations. It must
receive a large result, extract a few values, construct the next call, and spend
another model step doing something a short program could express exactly.

A scripting interface should let it:

- Branch, filter, aggregate, and chain tool results without putting every
  intermediate value into the model's context.
- Run independent operations concurrently, within the harness's actual limits.
- Discover tools and models instead of receiving every definition up front.
- Search and read permitted sessions without reverse-engineering storage files.
- Delegate work, end its turn, and resume when another agent messages it.
- Request changes such as its next model through supported host operations.

"Access everything" means a broad, discoverable API to supported capabilities,
not ambient authority over process memory, credentials, all sessions, or global
configuration. Adding a capability should not require adding a new interpreter
primitive or a new model-visible tool.

## Current seams and required changes

The current design already supplies useful boundaries:

- [Tools](../specs/tools.md): immutable catalog snapshots, pinned executors,
  allowlists, gates, and owned invocations.
- [Scheduling](../specs/scheduling.md): tool execution and observation have
  separate ownership; current-work feedback can release a tool wait.
- [Input](../specs/input.md): one owner runs each agent; input and control changes
  take effect at safe boundaries, with truthful delivery diagnostics.
- [Configuration](../specs/configuration.md): managed generations and leases.
- [Provider](../specs/provider.md): providers receive Items; they do not execute
  tools or own conversation history.
- [Agents](../specs/agents.md): direct, asynchronous inbox messaging.

There is no complete scripting API hiding behind these interfaces today.
`ToolCtx` currently supplies a working directory, not a mutable harness handle.
`ToolDef` has an input schema but no general output schema. `Done` carries text,
images, presentation, and host-owned effects; it does not provide universally
structured tool data. Model selection and session services need explicit host
interfaces rather than calls through UI command parsing.

This RFC proposes those seams. Merely exposing `Registry` and calling
`Tool::run` from JavaScript would bypass necessary execution policy and is not
an implementation of this proposal.

## Language and embedding decision

### TypeScript authored, JavaScript executed

The model submits one TypeScript module. The host parses and transforms it with
Oxc, producing JavaScript and a source map, then evaluates it in QuickJS.

- Allow ordinary JavaScript, TypeScript annotations, and top-level `await`.
- Use the module's default export as its result; absence means a null result.
- Initially allow only virtual host modules, starting with `bruh`.
- Do not provide npm resolution, arbitrary file/URL imports, Node built-ins,
  CommonJS, JSX, decorators, or runtime loading of TypeScript packages in v1.
- Reject unsupported syntax/imports explicitly, rather than silently removing
  behavior. Configure transforms for the selected engine's verified feature set.
- Preserve source locations for syntax errors, host-call sites, and runtime
  stacks. Transpilation does not provide missing runtime APIs or polyfills.

Rsbuild/Rspack are not required: this is one module execution, not an application
bundle. SWC is the fallback transformer candidate if the Oxc spike exposes a
material integration problem.

### Transpilation is not type-checking

Oxc transformation is not a TypeScript semantic checker. A script can transpile
while assigning the wrong type or calling an API with invalid arguments.

V1 provides accurate declarations, syntax diagnostics, and runtime validation.
It must never label a successfully transpiled script "type checked". A later
optional checker must consume the exact same declaration snapshot and module
policy, without fetching packages or becoming a prerequisite for every execution.

### Why QuickJS

JavaScript is familiar to models, handles JSON naturally, and makes asynchronous
composition straightforward. `rquickjs` is the first binding to evaluate, not an
assumption that its APIs automatically satisfy all of bruh's lifecycle needs.

Alternatives:

| Candidate | Why not the first choice |
|---|---|
| CPython worker | Good for a Python/data ecosystem, but requires interpreter/environment management and a larger ambient-capability surface. A possible future binding to the same host API. |
| Embedded CPython/PyO3 | Adds interpreter lifecycle, native-extension, cancellation, and isolation complexity without a need for Python libraries in the initial workload. |
| Rhai | Attractive Rust integration, but a less familiar language for models and less natural fit for this async SDK. |
| Boa | Worth evaluating if a pure-Rust engine becomes a requirement; compare embedding, compatibility, limits and cancellation rather than choosing solely on implementation language. |
| Deno/V8 | Appropriate for a broader JS/TS platform, but a larger integration and distribution commitment than this initial host needs. |

### Runtime placement

Start with a dedicated interpreter thread and a fresh execution context per
script. Do not execute unbounded JS on a Tokio worker or share one mutable JS
context across arbitrary workers. A bounded number of runtime threads may be
pooled, provided contexts and authority are isolated and cleared between runs.

Host functions submit typed requests to Rust and return JS promises. Tokio runs
the host operations; their completions are delivered to the owning runtime,
which drives the promise job queue. Neither side blocks its executor waiting for
the other to synchronously re-enter it. No JS value or engine pointer escapes
its supported thread/lifetime boundary.

An in-process engine is **not a strong security boundary**. A supervised worker
process is a compatible placement for the same API if crash containment or hard
termination is required. We must choose that placement before claiming protection
against malicious guest code. Even a worker needs an actual OS sandbox to deny
ambient operating-system access; IPC alone is not a sandbox.

## Proposed user-facing interface

Names below are illustrative until the spike and API review are complete.
Expose a `script` tool that accepts TypeScript source and a bounded execution
budget. Ordinary tools remain usable directly; code mode is additive.

```ts
import { tools, sessions, agents } from "bruh";

const matches = await sessions.search({ query: "collation", limit: 5 });
const status = await tools.bash({ command: "git status --short" });

await agents.send({
  to: "reviewer",
  message: "Review the collation changes; send your findings back.",
}); // Queue acceptance, never the reviewer's final answer.

export default {
  sessions: matches.map(s => ({ id: s.id, title: s.title })),
  status,
};
```

The original TypeScript is retained for inspection. Console output is a bounded
execution log, not a second implicit return channel. The default export is
serialized as the model-facing result. Ordinary exports must be bounded JSON
values; functions, cycles, unencoded big integers and unsupported engine objects
produce an explicit serialization error, without retrying earlier side effects.
Image/file attachments use explicit host handles and an emission API, not base64
strings dumped into console output.

Returning does not cause unawaited host calls to disappear. Before completing,
the coordinator settles all admitted non-detached calls, reports their failures,
and prevents any further guest submissions. Explicitly detached ordinary tool
operations retain their normal owner and inspectable operation identity. A
rejected `Promise.all` does not implicitly cancel or forget its sibling calls.

## One typed host API

Define a versioned, language-independent capability catalog in Rust. Each
operation describes:

- Stable namespace/name and documentation.
- Input schema and, where available, output schema.
- Required authority and scope: current agent, conversation, permitted session
  store, selected computer, or application configuration.
- Execution, concurrency, cancellation, and effect semantics.
- Whether completion is a result, a queued-control acknowledgement, or an
  explicitly detached operation receipt.

From that definition derive JS bindings, TypeScript declarations, runtime
validation, and discovery documentation. There must not be a separate handwritten
TypeScript SDK that silently disagrees with executable routing.

**Invariant: all per-tool TypeScript types are derived from the tool's published
JSON Schemas.** Input schemas generate parameter types; output schemas, when
present, generate result-data types. Names and execution metadata determine the
binding and its host-defined result envelope, not additional handwritten payload
fields. No manually maintained per-tool interfaces, type overrides, tool-name
special cases, or inferred schemas from example/text results are permitted.

If a generated type needs correction, fix the source schema or the general
schema-to-TypeScript mapping. Shared SDK types for result envelopes, attachment
handles and operation receipts are host API contracts, not per-tool exceptions.
The same rule applies to native tools and dynamically discovered MCP tools.

Proposed namespaces:

| Namespace | Initial scope |
|---|---|
| `tools` | Discover, describe, invoke the caller's allowed native/MCP tools. |
| `models` | Discover available models and capabilities; request a model/effort change for the current agent. |
| `sessions` | Search and read authorized session metadata/history with pagination. |
| `agents` | List, create, send, stop and delete, with the existing direction and authority rules. |
| `self` | Inspect current agent identity, effective settings, and execution context. |

Session creation/switching, cross-agent model changes, broad config mutation,
plugin installation and credential management are not automatically included.
They need separate operation contracts and grants. Unsupported operations must be
absent or explicitly refused, not emulated by editing internal files.

### Tool names and discovery

Known identifiers can have ergonomic bindings such as `tools.bash(args)`.
Arbitrary tool names remain callable without lossy renaming:

```ts
await tools.call("a-server/tool-with-an-unusual-name", { query: "example" });
```

Reserve SDK helper names; collisions never overwrite helpers or silently select
a different tool. A typed name-to-arguments/result map can support string-literal
calls. Unknown or unsupported schemas degrade to `unknown`, not permissive `any`.

Search returns a bounded list of operation identities and summaries. Describe
returns relevant schemas/declarations and the catalog revision. The model need
not receive every declaration for every installed tool in every request.

JSON Schema-to-TypeScript translation has a documented supported subset. Preserve
required/optional fields, enums, nullable values, unions and closed-object rules
where representable. Runtime validation remains authoritative for refinements or
schema constructs that TypeScript cannot express faithfully. "Entirely derived"
does not mean TypeScript can statically enforce every JSON Schema constraint:
patterns, numeric bounds and other refinements still require runtime validation
against the original schema. Never fetch remote schema references during execution.

### Snapshot coherence

Each script pins one executable capability/catalog snapshot. Bindings, discovery
results inside the script, validators and declarations all refer to that snapshot.
Catalog changes do not retarget an already admitted call to a new implementation
with the same name. Revocation can still refuse execution under the source's
existing policy; a snapshot is not authority to defeat revocation.

A describe result used to author a later script may be stale. Let a caller supply
its expected catalog revision; a mismatch fails before side effects and asks for
fresh discovery. Do not claim compile-time types checked against one revision
validate calls against another. A script that needs a newer catalog finishes and
starts a new invocation; no mid-script binding refresh in v1.

## Honest tool results

Input typing is available from existing tool schemas. Typed output requires a
new optional output-schema contract and structured result payload; annotations
alone cannot turn existing text into structured data.

Illustrative result types:

```ts
type Completed<T = unknown> =
  | { state: "completed"; ok: true; data: T; text: string;
      attachments: AttachmentHandle[] }
  | { state: "completed"; ok: false; error: Failure; text: string;
      attachments: AttachmentHandle[] };

type Pending = {
  state: "pending";
  operation: OperationHandle;
};

type ToolOutcome<T = unknown> = Completed<T> | Pending;
```

Actual declarations must reflect each operation's completion policy. A queued
agent send is a distinct acknowledgement type, not `Pending` and not an operation
handle for collecting the child's reply. A queued model change likewise must not
claim that the new model is already active.

- Existing text-only tools expose text and attachment handles, with no promised
  structured `data`. Provide a distinct text-only result type rather than making
  up fields or automatically JSON-parsing arbitrary output.
- Tools with output schemas validate successful structured payloads before exposing
  them as that type. Invalid output is an explicit contract failure.
- Ordinary tool failures are result values that the script can inspect and handle.
  Syntax/runtime errors terminate the script with mapped diagnostics. Bridge
  failures must identify any host operations already admitted or still running.
- Successful outer script execution does not erase nested failures. The audit
  trace retains them even when the script deliberately recovers and returns success.

"Raw" means machine-facing payload rather than terminal rendering or the
model-facing excerpt. It does **not** mean bypassing source truncation, secret
redaction, retention policy, or memory limits. Existing tools may truncate before
returning `Done`; access to fuller output requires an explicit retained-output
contract, not a promise that the script can recover discarded bytes.

Large output should use bounded read/range handles with explicit ownership and
expiry. Handles are validated by Rust and scoped to the caller; guessing a handle
or adding a TypeScript cast cannot confer authority. A stale or partial result
is labelled as such, not presented as complete.

Host-owned plugin records, effect metadata, internal credentials and provider
opaque state are not ordinary guest-editable result data.

## Execution and scheduling

### Nested calls are real invocations

Extract/reuse the harness invocation service, not a tool-only back door. Every
nested call goes through argument validation, authorization, gates, target
routing, pinned generations, concurrency admission, cancellation supervision and
result/effect settlement. It uses the same authenticated caller and originating
human intent as the outer invocation. A script cannot expand a child's allowlist
by reaching through `tools.call`, invoke itself recursively, or change a computer
by accessing the controller's filesystem directly.

Give each nested invocation an ID linked to the script invocation. They are not
fabricated provider-issued tool calls: the provider issued one script call and
must receive exactly one matching tool result. Nested activity is separately
journaled and observable.

### No coordinator deadlocks

The outer script is an orchestration coordinator, not an exclusive leaf tool.
It must not hold an execution permit or exclusive lane that its nested calls need.
Interpreter admission is separately bounded; real tool calls acquire normal
execution resources. `Promise.all` submits concurrent work but cannot override
an exclusive tool's ordering or bypass capacity limits. Define nested admission
order at host-call submission, not at nondeterministic completion.

Today concurrency grouping is scoped to provider tool batches; it is not a global
lock that automatically covers guest calls. The new invocation service must
coordinate nested calls with sibling direct calls and other still-running scripts
in the same execution scope. An outer approval does not approve arbitrary inner
arguments: each expanded call passes the applicable gates.

This requires an explicit scheduler/coordinator seam, not a special case guessed
from the tool name `script`. It does not restore agent reply tasks.

### Feedback can release observation without replay

A long script must not prevent its agent from receiving a child's clarification.
While the script awaits host work, eligible feedback may release the outer
observation using the existing owned-operation contract. The runtime retains the
script's context, promises, pinned capabilities and operation identity. The next
model step can process the feedback; the script continues autonomously as its
host promises resolve, without re-executing earlier statements or requiring a
model call to resume it. Its retained scope cannot be retargeted by a new cwd,
model or session. Completion follows ordinary tool-operation delivery.

Nested waits do not each generate unrelated model notifications. Their outcomes
resolve guest promises; if a nested call explicitly requested independent
background ownership, its receipt and notification follow that declared contract.
Do not JSON-parse a model-facing `future_id` string to implement either path.

Non-detached nested outcomes have one consumer: the script's bridge. A model or
UI can inspect activity but cannot race the guest to collect those outcomes.
Explicitly detached operations use the ordinary single-consumer collection
contract; ownership and collection authority must be clear in the handle. If a
host method promises a completed result, an outer scheduling handoff must not
resolve its JS promise with a pending receipt instead.

Scripts cannot subscribe to agent inboxes or await a child's final reply in v1.
They send work and finish. Inbox delivery wakes the model, which can run another
script if needed. Host-call promises wait for the operation they actually describe,
not for a whole agent conversation.

### Host controls and self-mutation

The running agent remains singly owned. Do not lend `&mut Agent` to its script
while the agent is waiting for that script.

A model-selection request validates the target against the host's provider
catalog, then queues a scoped idle-only action with an identity. Its promise resolves on
acceptance, not on application. In v1, model selection follows the existing
idle-only action contract: it applies after the current model turn ends, before
a subsequent turn starts. A pending script receipt opens an input boundary but
does not by itself end that turn or apply the selection. The acknowledgement
explicitly says `effective: "next_turn"`; the model can finish its turn rather
than poll or wait for application. Later scripts or model requests can inspect
the applied/rejected disposition.

```ts
import { models } from "bruh";

const candidates = await models.search({ capability: "vision" });
if (candidates.length === 0) throw new Error("No available vision model");
const change = await models.select({
  provider: candidates[0].provider,
  model: candidates[0].id,
});
export default change; // Accepted/queued is not already applied.
```

Selecting a model does not change the executing script's authority, restart the
current provider request, or mutate its pinned tool catalog. Multiple actions
retain their accepted order and session generation. Invalidated actions receive
an explicit disposition. Do not wait for the current turn to end from inside a
call that prevents that turn from ending.

Switching the current conversation or destroying the current agent from inside
its script is initially refused. Those operations need an explicit handoff and
ownership policy before being exposed. These restrictions apply at the underlying
capability boundary, including generic `tools.call` and aliases, not merely in
the ergonomic namespaces. Recursion is denied by executor/capability identity,
not a string comparison with the name `script`.

## Limits, cancellation and security

Every execution has host-configured upper bounds on source size, transform work,
JS heap/stack, CPU/job execution, wall time, console bytes, emitted result size,
retained payloads, outstanding host calls, and total host-call count. Requested
budgets may narrow these limits, never enlarge the caller's grant.

No ambient filesystem, network, process execution, environment, package loader,
credentials or arbitrary Rust reflection is exposed. Tools can grant relevant
operations through their normal permissions; the absence of `fetch` is not a
security claim if the caller is already permitted to run unrestricted shell code.
Session access is checked through the same authorized storage service, not by
trusting session IDs supplied by guest code. The session-store interface performs
blocking I/O today; use owned off-executor jobs and bounded, paginated reads, not
blocking JS callbacks on Tokio. Preserve backend limitations and opaque provider
metadata. No direct SQL, journal append, credential-bearing provider clients or
second writer lease is exposed to scripts.

Interrupt infinite loops and runaway promise-job chains through engine-supported
checks. Host waits remain cancellable while JS is not executing. The embedding
spike must establish which time/memory guarantees are enforceable in process;
if a required hard limit is not enforceable, use a worker process rather than
claiming the thread can always be killed safely.

On cancellation:

1. Reject new guest host calls and stop guest execution.
2. Cancel and settle owned, non-detached operations under their existing policies.
3. Retain explicitly transferred background operations, queued agent requests
   and accepted controls under their respective owners and disposition rules;
   stopping a script does not stop a child agent or silently undo a queued change.
4. Record completed effects, failures, and any retained operation identities.
5. Release the context only after callbacks can no longer access it.

Every bridge submission checks its captured owner/conversation generation and
current authority, not just the initial script admission. Session replacement,
agent deletion or authority revocation forbids further submissions through stale
session-scoped capabilities. Already admitted work is cancelled or drained
according to its original owner policy, never reassigned to the new conversation.
Late results and controls cannot enter a replacement inbox. Shutdown must close
the bridge and account for all contexts and admitted work.

Cancellation is not rollback. A timeout after two edits does not undo them, and
an engine crash must not cause the script to be replayed automatically. Avoid
false exactly-once guarantees across process crashes; uncertain side effects
must be reported as uncertain.

## History, output, and UX

Keep model context and the execution audit distinct:

- Provider history contains the original script tool call and one matching result
  or pending receipt, plus later ordinary operation/input delivery as appropriate.
- A durable execution trace links source, catalog revision, nested calls, outcomes,
  control acknowledgements and side-effect dispositions. Retained payloads follow
  explicit size, sensitivity and expiry policy.
- Intermediate values remain in the execution context or bounded result storage;
  they are not automatically copied into the next provider request.
- Explicit result/attachment emission is visible to the model, subject to normal
  output limits and redaction. Console output is capped and separately inspectable.
- The UI shows one script execution with expandable nested activity, genuine
  failures, duration, queued/applied controls, and cancellation state. It must not
  turn hidden intermediate output into hidden actions.
- Core emits events; CLI/TUI, web and other frontends choose presentation. Approval
  or gate interactions remain frontend-independent.

Specify admission and durable outcome records around nested side effects. A failed
journal write cannot turn a completed edit into "never ran" or trigger a retry.
Host-owned plugin records must be committed once through the owning plugin's
existing effect path, not delayed until an arbitrary guest export or accepted as
guest-fabricated records.

Initial contexts are ephemeral. Resume shows recorded results and interrupted
executions; it does not reconstruct JS heaps, rerun source, or replay effects.
Persistent REPL heaps, saved functions, timers and background JS services are
outside v1. Explicit persistent state can be proposed separately with size,
serialization, ownership and replay contracts.

## Implementation stages

1. **Embedding spike.** Compare Oxc and the chosen `rquickjs` version on module
   evaluation, top-level await, source maps, promise bridging, resource limits and
   interruption. Use fake host operations, no production permissions. Record
   supported syntax, engine placement limitations, dependency/license footprint
   and results before approving those choices.
2. **Typed host seam.** Define capability descriptors, versioned snapshots, result
   schemas, guest-safe serialization and the nested invocation/effect service.
   Generate declarations and validate them against executable examples.
3. **Minimal code mode.** Fresh contexts, tool discovery/invocation, bounded output,
   parent/nested events, cancellation and cooperative outer observation. Keep
   existing direct tools available.
4. **Harness operations.** Add model discovery and boundary-applied selection,
   authorized session search/read, and asynchronous agents. Do not widen authority
   merely because these methods share a module.
5. **UX and rollout.** Exercise terminal and web flows with scripted providers;
   expose a feature flag until lifecycle and recovery tests pass. Compare useful
   task completion, tokens, latency and failure recovery against direct tools
   before making code mode a default.

No production dependency or implementation change is authorized by this draft
alone. Once accepted, move the established contracts into specs before changing
behavior.

## Required verification

Tests are offline with scripted providers and deterministic fake services.
Use barriers and explicit events rather than timing-dependent sleeps.

1. TypeScript input transforms and executes; unsupported syntax/imports fail
   before any host call. Runtime stacks point to the authored TypeScript.
2. Generated declarations match input/output validation, including required fields,
   unusual names, helper collisions, unions, unsupported schemas and absent output
   schemas. The same schemas and metadata generate the same declarations regardless
   of tool identity; changing a schema updates its generated type without an SDK
   edit. Tools without output schemas never gain invented structured result types.
   Runtime-only constraints remain enforced by schema validation. Transpilation is
   never reported as type-checking.
3. Script discovery, bindings and invocation use one catalog revision; stale
   expected revisions fail before effects, and revocation cannot be bypassed.
4. Chained and parallel tool calls use real gates and concurrency limits. An
   exclusive nested edit cannot deadlock behind its own coordinator. Recursion
   into the script executor is refused.
5. Tool failures remain inspectable; malformed typed output fails explicitly.
   Images, large output, clipping, expired handles and unknown data retain honest
   types and bounded storage.
6. A child clarification releases observation of a script awaiting slow work.
   The model receives it, responds through async messaging, and the original
   script completes once without replay or duplicate nested notifications.
7. Agent sends acknowledge immediately; root can finish and go idle, then wakes
   on one reply. No child-reply task, collection API or hidden JS inbox waiter exists.
8. A script requests its own next-turn model without deadlock; accepted, applied,
   rejected and invalidated controls are distinguishable. Verify an outer pending
   receipt alone does not apply an idle-only action. The current provider request
   and pinned operations remain unchanged.
9. Stop, deadline, infinite loop, runaway microtasks, oversized source/heap/output,
   and callback-after-disposal cases terminate or fail within documented bounds.
   Explicit background transfers survive only according to their owner policy.
10. Rejected promises and unawaited calls cannot orphan work. Cancellation,
    failed journaling and engine failure after an edit never silently replay it.
    Resume reports interrupted execution without executing source.
11. Permissions hold for restricted children, other users' sessions, stale handles,
    removed tools and cross-computer operations. No ungranted import supplies an
    alternate path to a denied capability.
12. Real CLI PTY and web tests show one script with inspectable nested calls and
    errors, bounded final output, continued input responsiveness, and accurate
    control/operation state. One-shot exit accounts for owned script work.

## Open decisions

- Exact public names and schema-to-TypeScript supported subset.
- In-process placement versus supervised worker for the first supported release,
  based on interruption, containment and packaging requirements from the spike.
- Concrete default budgets and retained-output expiry/storage policy.
- Whether optional semantic type-checking justifies a second compiler component.
- How much of the capability catalog should appear in the initial model prompt
  versus on-demand discovery; measure rather than assume token savings.
- Whether a later explicit state API is useful enough to justify persistence;
  it must not accidentally become a resumable interpreter or workflow engine.
