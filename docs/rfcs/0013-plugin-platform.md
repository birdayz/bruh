# RFC 0013 — Consolidated plugin platform

**Status:** accepted for the native first slice; implementation is authorized.
[Native session plugins](../specs/plugins.md) is the design of record. Remaining
WASM/hot-code-loading proposals below are not implemented.

[Skills](0012-skills.md) exposed missing session and extension semantics. Fixing
only its path would leave other plugins with different lifecycle, persistence,
and ordering rules. Design the complete platform contract first; implementation
can still proceed in slices.

## Relationship to existing work

[RFC 0002](0002-interceptors.md) contains both implemented native interfaces and a
much larger, unimplemented platform proposal. The native `ModelInterceptor`,
`ToolGate`, `Tool`, registry, and `Compactor` seams remain the starting point.
This RFC does not silently replace their implemented behavior.

The proposed platform portions need reconciliation, not mechanical adoption:

| Earlier proposal | Current direction |
|---|---|
| A module is primarily a WASM distribution unit | Separate the runtime contract from native/WASM packaging |
| Session plugin state lives in host-persisted KV | Session state is reconstructable entirely from the durable session log |
| There is no record hook; observers wrap execution calls | A session plugin receives ordered journal records through `on_record` |
| Plugins need core-defined state/reducer/contributor interfaces | Plugins may own arbitrary in-memory state; core supplies a session view and controls effects |
| History behavior can be entirely plugin-defined | Compaction has core-defined journal/replay semantics, with a pluggable reduction policy |

[RFC 0001](0001-hooks.md) also contains a different event-hook design. Its frontend
Event chain is not the journal callback proposed here. Accepted platform decisions
must explicitly retire conflicting proposals, and then enter the relevant specs.
Do not leave three documents presenting incompatible APIs as the intended design.

## Event-sourced session, not an audit log

The organizing principle is event sourcing for the **whole logical session**, not
just a plugin record type appended beside an independently mutable agent. Core
state, plugin state, and model-visible context are projections of committed facts.
The journal is the authority; those projections are disposable.

```text
command / completed external work
    -> decide and validate against the current projections
    -> append accepted facts durably
    -> apply the same facts to core and plugin projections
    -> expose the new session view / permit the next execution step
```

A command asks for something; a recorded event states what was accepted or
observed. A `skills.loaded` record must contain the selected snapshot, not an
instruction to load a path later. A `compacted` record contains the accepted
replacement, not an instruction to ask the model for a summary during replay.
Core and plugin projections consume facts; they do not interpret the event log
as a script to execute again.

There is one ordering authority per session. Workers can finish concurrently,
but only the session host accepts and appends their results. Related facts, such
as a tool result and its plugin records, need an atomic acceptance boundary.
Projection cursors identify the committed prefix each view covers. No provider
request observes a core view at one prefix and required plugin context at another.

### What changes from current code

Current `Agent::publish` journals Items after `State` has already appended them.
`commit_history` likewise replaces in-memory history before attempting a journal
write, and some write errors only produce frontend diagnostics. That is not the
commit-before-apply contract above. Adding `on_record` beside that path would not
by itself make core event-sourced.

For durable session transitions, validate first, commit facts, then apply them.
A failed or uncertain append must not advance authoritative projected state and
continue execution. If an already committed event cannot be applied by a plugin,
the log still contains that event: stop affected execution and recover/rebuild,
not roll the fact back or act as if it was never committed. Failures after a
successful journal append but during catalog updates need explicit commit outcomes.

Not every implementation detail is an event. Stream deltas, UI animation, locks,
and temporary task handles can remain transient. Durable records must contain the
inputs and outcomes needed to reconstruct logical session state. Any configuration
or external input that affects replayed state/context must be recorded or captured
in an immutable result, rather than reread from today's environment on replay.

### Record callbacks are projectors

Keep the proposed single `on_record` callback. A plugin may use ordinary fields
for accumulated state; core does not require an associated state type or persist
those fields independently. But their meaning must be reconstructable from the
log. Live application and replay use the same deterministic projection behavior.

The callback may update that in-memory projection and replace its owned derived
context. It must not perform external work, append new source facts, or recursively
invoke other record handlers. Derived messages do not cause more `on_record`
notifications. Registration/lifecycle must provide clean instances for reconstruction.

This is a behavioral contract for trusted native code, not a claim that Rust can
prevent a plugin from reading a file. Skills callbacks use the recorded bytes;
load-time filesystem access belongs to the command/tool execution path.

### External work is not replay

Model calls, tool execution, and other external effects live outside event
application. When work needs recoverable tracking, first record its accepted
intent/attempt identity, then dispatch it without holding mutable projection state.
Its completion or failure returns to the session as new input and becomes a
recorded outcome. Replay applies the outcomes; it does not rerun the effects.

Event sourcing does **not** provide exactly-once external execution. A crash can
occur after a tool changed a file but before its result was recorded. Replay
reconstructs that uncertainty. Recovery must distinguish safe retry, work that may
have run, and explicit user-authorized repetition; it must not blindly dispatch
every outstanding intent. Attempt/correlation IDs and recovery policy belong in
the full contract. Tool failures remain model-visible data, not arbitrary errors
that disappear from history.

### Compaction and checkpoints

Conversation compaction is an event changing one projection. It does not truncate
the source log or reset plugin projections. A skills handler receiving it can
reassert its loaded instruction context without reconstructing a removed user or
tool message. Required projection work completes before the next model request.

A future replay checkpoint is a different operation: a disposable cache of a
projection through a known log position and schema/implementation compatibility
boundary. It must be discardable in favor of replay. It is not a second source
of truth, and conversation compaction must not quietly become physical log pruning.

## Constraints established by the discussion

1. **The durable session log is the source of truth for core and plugins.**
   Accepted facts drive state through commit-before-apply, not mutate-then-log.
   No separate plugin session database or authoritative process-global loaded
   set. Sessionless execution follows the same logical ordering without claiming
   crash durability.
2. **Plugin records carry plugin-owned facts.** A core envelope identifies the
   owner and payload schema version. A record is inert data until interpreted;
   it is not itself a provider message or a request to execute a tool.
3. **Plugins need both views.** Read-only access to the unprojected log, including
   superseded entries, and the current accumulated core session state. Own state
   can live in the plugin; no associated state type or serialization service is
   required merely to subscribe to records.
4. **One journal callback.** `on_record(record, cx)` receives core and plugin
   records, not streaming frontend deltas. The plugin may update its own state
   and supply derived context. Replay must reconstruct the same behavior without
   rerunning external actions.
5. **Compaction remains a core transition.** A selected `Compactor` proposes a
   reduction. Core validates and records the replacement; its `compacted` record
   has a meaning independent of plugin availability. Plugins can react to it.
6. **Generated context is a projection.** It does not recursively create new
   source records. Plugin-local keys distinguish owned contributions; normal
   turns must not accumulate duplicate copies or needlessly move prompt prefixes.
7. **Core owns the execution boundary.** All required record processing and
   context assembly finish before the next provider request. A frontend Event
   notification is not an execution barrier or persistence mechanism.
8. **Native plugins are trusted code.** An interface contract is not a sandbox.
   Any later isolated runtime must specify its real capability boundaries rather
   than claiming native Rust registration provides them.

These constraints are not yet a full platform contract. The following sections
are the work required to make one.

## One plugin, several existing kinds of operation

A plugin is the unit of identity, configuration, installation, ownership, and
lifecycle. It can supply tools, commands, execution middleware/policy, and a
session record handler. These are registrations of behavior, not separately
installed "state", "retention", or "context" plugins.

Consolidation must not erase genuine differences:

- A tool or command performs requested work and can produce durable facts.
- A record callback interprets facts, including during replay.
- Model middleware controls a concrete invocation, including retries.
- A tool gate judges the final execution proposal.
- A compactor proposes a conversation reduction; core owns its application.

A single arbitrary event callback cannot replace all of these without losing
request/response lifetimes, final-input validation, or replay safety. Reuse
implemented interfaces where their semantics fit. Do not create a second tool or
model API merely because its implementation is delivered by a plugin.

## Contract areas that must be settled

### 1. Registration and lifecycle

Specify one native registration entry point and ownership of everything it
installs. Define stable plugin IDs, duplicate handling, configuration validation,
API compatibility, and how frontends discover commands without CLI-only logic.

Specify construction, replay, live service, session switch, disable, and shutdown.
Fresh session state must not leak through shared tool objects or an old callback
instance. Runtime-owned background work must have an explicit owning session and
cancellation/delivery policy. Decide whether code/configuration reload is supported
or requires a restart; an undocumented hot-reload path is not acceptable.

**Important unresolved issue:** a model interceptor can remain on the stack while
its `next` reaches journal callbacks. A shared `&mut Plugin` or mutex across these
registrations can deadlock or require impossible re-entry. Choose the component
ownership model before promising that every registration shares one mutable
instance. Do not solve this accidentally with an independent durable KV store.

### 2. Journal contract and replay

Define the neutral journal record model separately from provider-facing Items.
The desired plugin encoding is conceptually:

```json
{"kind":"item","data":{"type":"plugin","plugin":"skills","version":1,"payload":{"event":"loaded","snapshot":"..."}}}
```

The payload belongs to the plugin; the envelope, bounds, ordering, and provenance
belong to core/storage. A model or ordinary tool returning that JSON as text does
not gain permission to append a plugin record.

Define record identity/cursors and consistent read-only views. "Raw log" means
unprojected committed records in journal order, not every callback reparsing a
file or receiving a complete copy. A callback must know which prefix its state
and log view cover. Superseded conversation remains inspectable.

Define host-owned atomic acceptance for an input/tool result and its accompanying
plugin facts. Cover incomplete records, sync failures, partial catalog success,
and restart recovery. The current journal format is version 2; changes need an
explicit codec/migration decision, not incompatible additions under that header.

The callback's live/replay contract must be explicit. Replaying a load restores
recorded bytes; it does not reread a file, rerun a command, or send a notification
again. Plugin schema changes need versioned interpretation or explicit migration.
Current configuration must not silently reinterpret historical facts.

### 3. Callback context and allowed effects

Keep the public shape small:

```text
on_record(record, session_context)
```

Specify what the context exposes and permits, rather than adding one trait per
helper type. The proposed essentials are read-only journal/session access and
replacement of the caller's named, derived user-context contributions.

Record callbacks project facts; they do not initiate live external work. Tools,
commands, and execution middleware provide live execution paths. If the platform
supports autonomous reactions to facts, design their command scheduling, durable
intent, deduplication, and recovery explicitly outside `on_record`. An `is_replay`
flag around arbitrary side effects is not an effect-delivery protocol.

Specify whether record callbacks are synchronous or awaited, their failure and
cancellation behavior, and how no callback observes another plugin's half-applied
context edits. Callback failure after a committed record cannot be treated as if
the record was never written; recovery must reconstruct a valid session.

### 4. Context and execution ordering

Specify one complete main-request timeline covering all entry points:

```text
finish the current model step and settle its tools
accept queued input and accompanying plugin records
process records / update plugin-owned derived context
run model middleware and any proposed compaction
commit core history transitions and process their records
assemble final model context, validate, and enforce execution policy
send the provider request
```

This is a target ordering, not an implementation claim. Middleware retries each
need the same final boundary. Manual compaction must apply the same history and
record-processing rules even when it sends no main request. Auxiliary model calls
need an explicit policy for context, interception, validation, and accounting;
they must not accidentally recurse through compaction or bypass required filters.

Define how generated messages are anchored, identified, replaced, deduplicated,
and presented. They must not split tool exchanges, become the current human task,
or replay invocation arguments after compaction. Decide whether compaction reads
the base conversation or also the assembled plugin context, and how generated
content copied into a summary/replacement remains distinguishable from source
facts. This is a real design question, not something a key alone solves.

Define conflicts: namespaced context contributions cannot overwrite each other,
but text can still contradict text. Execution middleware ordering and gate
composition also need explicit rules. Do not claim one mechanism automatically
resolves all three.

### 5. Failure, trust, and compatibility

Specify which failures block execution and what the user can inspect or recover.
Unknown plugin payloads must remain preserved, but "preserved" does not mean a
required plugin's context was restored. Decide how a session declares required
plugins and how continuation behaves when one is missing or incompatible.

Define record ownership, registration revocation, settings validation, admission
budgets, and who can request a durable fact or live action. Native capability
handles express intended authority but do not confine arbitrary Rust code.

Separate runtime API version, plugin payload schema version, and journal format
version. Changing one does not automatically migrate the other two. Specify how
read-only inspection works when execution support is unavailable.

### 6. Frontends and packaging

Tools, commands, diagnostics, configuration, and plugin failure must work through
frontend-neutral contracts. Core never prints or assumes a terminal interaction.
Define the command/UI boundary rather than hiding dispatch rules inside skills.

Decide the initial installation/transport scope explicitly: trusted statically
linked Rust, dynamically loaded native code, or sandboxed WASM are different
contracts. A full platform design does not require implementing every transport
at once. Conversely, "WASM later" cannot excuse a lifecycle that relies on
unexamined shared-memory or re-entrant calls. Loader/distribution, isolation, and
cross-session project/global data need explicit inclusion or exclusion, not an
implicit session-state KV feature.

## Prove the contract with different plugins

Do not accept an API solely because the skills example fits:

- **Skills:** command/tool activation, durable custom records, plugin-owned state,
  derived instructions, repeated compaction, source deletion, resume and switching.
- **Compaction strategy:** auxiliary model work, accounting on failure, automatic
  and manual application, core history records, and record-hook ordering.
- **Approval or budget policy:** sees final execution input, cannot be bypassed by
  later middleware or retries, and reports denial through the correct channel.
- **Background tool:** runtime-owned task, session switch/cancellation, shutdown,
  and no completion accidentally delivered to a different session.
- **Request redaction:** runs after relevant context assembly on every applicable
  egress path, including auxiliary requests; it must not merely redact the UI.

Use recorded providers and in-memory journal fixtures. Include interrupted writes,
callback failures, missing plugins, namespace conflicts, and deterministic replay.
For every committed prefix, live application and replay with compatible code must
produce equivalent logical core/plugin state and derived context. Verify that a
failed append does not advance that state, replay never executes a tool or model,
and an outcome missing after a dispatched effect produces an explicit uncertain
state rather than automatic repetition. No network in tests.

## Exit criteria before implementation

1. A complete command -> committed facts -> projections -> execution lifecycle,
   including main/auxiliary calls, uncertain effects, and recovery.
2. The smallest registration and callback signatures that implement those traces.
3. Precise journal, replay, derived-context, ownership, and missing-plugin rules.
4. Worked examples above without exceptions specific to their plugin names.
5. Explicit disposition of conflicting parts of RFCs 0001/0002/0012.
6. Relevant specs updated first, with implementation slices and acceptance tests.

This is broader than adding skills and narrower than declaring every feature in
RFC 0002 mandatory. The objective is a coherent platform contract, not a growing
catalog of names for interfaces we have not proved can work together.
