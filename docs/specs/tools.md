# Tools

A registered tool source publishes its complete current tool set. Core owns how
that value becomes provider advertisement and executable routing.

## Publication

An ordinary registration returns a cloneable `Definition` handle. A producer may
push its current definition from any thread or task:

```rust
let definition = registry.register(tool, initial)?;
definition.set(current)?;
```

The executor is fixed for that handle; only the `ToolDef` is pushed. A producer
of a complete dynamic set uses the same contract in plural:

```rust
let definitions = registry.register_set(initial_set)?;
definitions.set(current_set)?;
```

`set` is state replacement, not an event. Absence from a new set removes a tool.
Intermediate values need not be observed; the latest accepted complete set is
authoritative. An MCP server uses one source for its entire `tools/list`, so
additions, removals, and schema changes become visible atomically.

`Definitions::close` explicitly revokes the source and its whole current set.
Every clone refers to the same source: closing through one closes them all, and
a stale clone receives `SourceClosed` instead of resurrecting it. Dropping a
publisher is not cleanup because ordinary constant registrations intentionally
discard their handle; resource owners close dynamic sources during reconciliation
and await that shutdown.

A `ToolBinding` pairs one `ToolDef` with the `Arc<dyn Tool>` that executes calls
advertised by that definition. `Tool` itself is execution-only. A source may
reuse one executor across publications or publish a generation-bound executor.

A publication is all-or-nothing. Duplicate model-visible names, whether inside
the source or against another source, reject the new set and leave the previous
catalog current. A publisher whose registry no longer exists is rejected. Tool
selection is a persistent catalog policy: a later publication cannot reintroduce
a name removed by `Registry::retain`.

Proved for a model of the registry's sources
([`proofs/Bruh/Config/Tools.lean`](../../proofs/Bruh/Config/Tools.lean)): no two
live sources publish the same model-visible name, so a snapshot maps each name
to one definition and one executor
([`Bruh.Config.Tools.name_has_one_owner`](../../proofs/Bruh/Config/Tools.lean));
a closed source never publishes again and its identifier is not reused
([`Bruh.Config.Tools.closed_source_stays_closed`](../../proofs/Bruh/Config/Tools.lean));
and a name the selection does not keep is in no catalog, whatever is published
later
([`Bruh.Config.Tools.selection_filters_every_publication`](../../proofs/Bruh/Config/Tools.lean)).
The model keeps the names each source publishes and the selection. It hides
executors, schemas and built-in reconfiguration, and a rejected publication is
no step of it at all, which is what the code's order of checks makes it.

## Results

A settled call is a `Done`. Its body (`text` with `output_kind`) is the
model-facing content and is what history stores: plain text, declared JSON, or
raw text with read metadata. Malformed encodings fail explicitly. Images are
attachments beside the body; `is_error` marks a failure, whose body is the
failure text.

A tool may declare an output schema (`Tool::output_schema`). It describes the
tool's success value only — never a failure branch — and core validates every
successful result against it before any consumer sees it; a violation becomes a
failure. A tool without one makes no promise about its value's shape.

Code — a coordinator's nested calls — receives a call's **value**, which core
derives from the `Done` by one rule for every tool:

1. A failure is not a value: the call fails with the body as its message.
   The exception is a shell command that ran and exited nonzero on its own: a
   shell tool attaches `{exitCode, stdout, stderr}` (`Done::with_shell_result`)
   and code receives that as the value, the failure being data. A local shell
   can also attach its historical `pid` and `pgid` to that value. The direct
   tool's body, and its failure status, are unchanged. Refusals, timeouts,
   signal deaths, launcher statuses (SSH, elevation) and protocol errors carry
   no exit status and stay failures.
2. An explicit value (`Done::with_value`) — structured output whose
   model-facing body differs from it, such as one an output cap shortened.
3. A declared-JSON body, decoded; a raw read as `{text, read}`.
4. Plain text, when the tool declares no output schema and the text is a JSON
   object or array: the parsed JSON. Producers that mean JSON should still
   declare it; this is for tools that print JSON as text.
5. Otherwise the text, or `null` when it is empty.

The value is ephemeral: it is never journaled and never sent to a model, which
receives the body. A wrapper that bounds model-facing output (MCP's
`max_output_bytes`) keeps a structured value of up to 1 MiB as the explicit
value while cutting the body; larger values, and plain text, reach code as the
cut body with its saved-file notice, exactly as the model sees them.

Where a result came from — a built-in, a plugin, an MCP server — is the
producer's detail. Each producer maps its protocol onto this contract at its
own boundary; nothing downstream sees the protocol.

## Exposure

A source requests an exposure: `Direct` (the default) or `Nested`. A direct tool
is advertised to the provider and callable directly; compatible leaf executors
are also callable from a coordinator. A nested tool is not advertised as a
provider tool; it is an operation of every coordinator in the catalog (the
`script` tool), and a direct call to it fails as
tool-failure data that names the coordinator to call it from. Nested exposure
moves a large or fast-changing catalog — every MCP server's tools — out of the
provider's tool list without removing any capability.

`Definitions::set_exposure` replaces the source's exposure atomically, like a
publication: it rebuilds the catalog, keeps the source's current set and applies
from the next model step. It is a property of the source, so a later `set` keeps
it. Selection (`retain`) and exposure are independent.

Nested tools are discovered, never listed. When a snapshot holds nested tools,
core appends a short pointer, rendered by the coordinator, to that coordinator's
advertised description: that more tools exist, in which namespaces, and how to
find and call them from inside it. It never enumerates the tools, so its size
does not grow with the catalog; the model searches for what it needs and reads
one tool's contract on demand. Core composes the advertisement; the coordinator
owns the syntax. The pointer is part of the snapshot, so it changes exactly when
the nested namespaces do.

A nested tool is never unreachable. When a snapshot holds no coordinator — none
registered, or a selection excluded it — nested tools are advertised directly.

An application may additionally supply a managed registry-wide exposure policy:
source exposure (the default), or a set of names eligible for direct exposure.
The latter makes every other nestable leaf tool nested without removing its
definition or executor. Coordinators and executors that refuse nested invocation
remain eligible for direct exposure; application policy must not strand them
behind a coordinator. A source's nested request is preserved separately from
effective exposure: nestable leaves stay nested, but an incompatible request for
a coordinator or non-nestable executor remains effectively direct. Only
coordinators with effective direct exposure carry hidden tools; when none is
reachable, the no-coordinator fallback applies. The policy applies per tool,
including mixed-name sources, later publications and session-owned registrations. A snapshot pins both source and effective exposure; changing the
policy rebuilds the next snapshot, not an in-flight request. An unchanged policy
does not publish a revision, and a closed policy retains the last accepted value.
Selection, source exposure and application exposure remain independent. The
no-coordinator fallback still applies.

A child agent's catalog copies its parent's sources with their source exposure
and shares the managed application policy, rather than copying its current
effective exposure. Existing children therefore follow later policy changes,
including returning to source exposure, and their own late registrations obey it.
Executors are shared by default. A stateful tool may implement
`Tool::fork_for_agent` to supply a fresh executor when inherited by a child;
the hook receives the child's name, so a frontend can address that child's
executor state (the browser's live viewer catalog does). Wrappers forward this
hook and preserve their routing and policy around the replacement. Forking copies configuration, not live state, and must remain
lightweight: processes, tasks and other external resources start only on use.

Proved with exposure as a pure function of a snapshot's entries, which hides how
the snapshot came to be: a coordinator is never nested, nor is an executor that
refuses nesting
([`Bruh.Config.Tools.coordinator_never_nested`](../../proofs/Bruh/Config/Tools.lean),
[`Bruh.Config.Tools.non_nestable_never_nested`](../../proofs/Bruh/Config/Tools.lean));
every tool of a snapshot is advertised to the provider, or nested under a
coordinator of the same snapshot that is advertised
([`Bruh.Config.Tools.no_stranded_tool`](../../proofs/Bruh/Config/Tools.lean)); a
tool is advertised exactly when a direct call reaches it
([`Bruh.Config.Tools.advertised_iff_direct_callable`](../../proofs/Bruh/Config/Tools.lean));
and with no carrying coordinator every tool is advertised
([`Bruh.Config.Tools.no_coordinator_fallback`](../../proofs/Bruh/Config/Tools.lean)).

A source that follows a live producer is not copied. A producer whose
publications outlive the bindings of the moment (an MCP hub mount: a reconnect
replaces every executor) registers itself on the registry it publishes into as
inherited (`Registry::add_inherited`). Deriving a child's catalog skips every
binding of its kind, current or revoked since the creator's snapshot (a revoked
one would collide with the next generation), and asks it to mount itself into
the child instead, after the child's own tools, for the
child's name and narrowed to the child's selection; the child then follows
later publications, revocations and exposure changes exactly as its parent
does. The child's mount lives as long as the child.

## Documentation and delivery

**proposed**, except [strategies](#strategies). A tool is documented once and delivered in the form its exposure
calls for. The documentation is part of the tool's definition:

- a one-line summary;
- the body: what it does, what it returns, how it fails, in prose;
- examples, optional;
- for script, the TypeScript signatures (overloads) when the schema-derived
  declaration is not the shape scripts call (`edit(path, old, new)` rather
  than `edit({path, old, new})`). Absent, the declaration derives from the
  JSON Schema as today ([scripting](scripting.md#schema-derived-sdk)).

There is no second copy: the per-tool sentences now kept beside the script
bootstrap (`NATIVE`) and the prose about individual functions in the `script`
tool description both derive from this, so the forms cannot drift.

Delivery follows effective exposure:

| Exposure | The model reads it as | When |
|---|---|---|
| Direct | the provider tool description (summary, body, examples) and the JSON Schema | every request |
| Nested | a JSDoc comment above the function's TypeScript declaration | on demand, from `describe()` and `search()` |
| Nested and pinned | the same comment and declaration, inside the coordinator's description | every request |

**Pinning** makes a nested function visible without discovery. `tools.pin` in
the configuration lists SDK paths (`edit`, `bash.nothrow`, `mcp.zigbee.set_light`);
in script mode the default pins are the file and shell natives (`read`,
`write`, `edit`, `bash`). The coordinator renders its pinned functions as one
block of declarations with their comments, after its own runtime rules and
before the pointer to the unpinned rest, so what is pinned is exactly what is
promoted. A pin on a direct tool is a no-op (it is already a tool); a pin on an
unknown path is a configuration diagnostic, not an error at request time.
Pins are part of the snapshot: changing them rebuilds the next one, like any
exposure change, and an unchanged list publishes no revision.

The coordinator's own description shrinks to what is about scripts rather than
any one function: the runtime (modules, what a result shows, limits, globals,
backgrounding), how to discover, and the pinned block. Its size is the runtime
rules plus the pins, so it no longer grows with every native's prose.

### Strategies

**implemented.** A tool may have interchangeable implementations of the same
name, each with its own behaviour and documentation, chosen by configuration:
`tools.edit.strategy` selects how `edit` addresses text and what it reports
(`exact`: substring replacement with a one-line summary; `exact-feedback`,
the default: the changed lines with context, a match up to a uniformly shifted
indentation when every line of `new` can be shifted alike, the nearest match
on a miss, and patch bodies; see
[core tools](core-tools.md#strategies)). The selected
strategy's documentation is what every delivery form shows. A strategy is
part of the snapshot, so switching it takes effect at the next model step, and
a benchmark arm is a configuration rather than a separate binary.

The mechanism is general. The application's `tools` value carries
`BuiltinSettings` (the edit strategy, `tools.write.existing`,
`tools.read.max_bytes` and `tools.script.text`, on unless set to `off`) beside the
exposure policy; the registry takes them up at its catalog boundary, as it does
the policy, and asks every registered executor `Tool::configure(settings,
def)`. An executor the settings concern returns a replacement executor and its
revised definition, and the registry swaps that entry; the next snapshot
advertises and routes it, and a snapshot already taken keeps the executor it
advertised. Wrappers (computer routing) forward the hook and keep what they
added to the definition, so a strategy replaces only its own part of the
description. Tools published later, and derived registries (child agents,
which inherit the policy), are configured on publication. Unchanged settings
publish no revision.

Delivery today, until the documentation model above replaces it: each strategy
owns a summary sentence, a body and its input schema (`exact-feedback` adds
the optional `patch` argument and makes `path` optional; `exact` has neither).
The direct description is summary and body; in script mode the `script`
description's pointer to nested tools carries an `edit():` line with the
summary (and the patch call forms when the schema has `patch`), and
`describe('edit')` uses the same summary as its comment.

Strategies are for choosing between designs that are both worth keeping (per
model, per benchmark arm); they are not a compatibility mechanism. When one
design is simply better, the other is removed: no aliases, no deprecated
spellings kept for old scripts.

## Request boundary

Core takes one immutable `CatalogSnapshot` immediately before each model step.
The snapshot supplies the request's `ToolSpec`s and remains alive until every
tool call in the response is settled.

A definition published while a provider request is in flight does not mutate or
cancel that request. Calls from its response resolve against the snapshot that
was advertised, including its executor, `Async`, `Concurrency`, and renderer.
An executor may resolve live state itself; computer-routed tools see attachments
made after the snapshot ([computers](computers.md#attachment)).
The next model step observes the newest accepted snapshot.

Every call of a model step, direct or nested, is routed through the snapshot
whose specs were sent with that step's request, whatever is published meanwhile
([`Bruh.Config.Tools.calls_resolve_against_advertised`](../../proofs/Bruh/Config/Tools.lean);
the model is the loop's pinned snapshot beside arbitrary publications, with a
snapshot as an opaque value). Calls recovered after a restart are routed through
the catalog at recovery, since the advertised one no longer exists. An auxiliary
request that carries the conversation's prefix, such as a compaction summary,
takes its system prompt and its tools from one snapshot too.

A definition change does not itself wake an idle model and does not become a
conversation item. A producer that also needs model attention uses the ordinary
input inbox separately.

## Step refresh

A producer whose definitions can go stale without it noticing (an MCP server
that cannot send `list_changed`) may register a `CatalogRefresher` on the
registry. Registration is weak: dropping the refresher, as its owner does at
shutdown, unregisters it.

Before every model step, after its input is accepted and before the step's
snapshot, core awaits every live refresher concurrently. That includes the
later steps of a turn: a tool call can change what a source should offer (an MCP
server's tools appear once its account is connected), and the next step must
see it. A refresher publishes through its ordinary `Definitions`, so the
snapshot holds whatever it published; there is no separate path into the
catalog. A refresher with nothing due returns at once.

A refresher must bound its own wait and must not fail the turn: it returns
human-only diagnostics, which core emits as `Notice` events under the
refresher's registered source name, never as conversation items or tool results.
Controls are serviced while refreshers run. A child agent's copied sources have
no refreshers; an inherited producer's mount in the child registers its own.

## Turn execution and thread mobility

`Agent` is exclusively owned while a turn runs. `run` (with a `Send` input),
`run_pending`, and `compact` produce `Send` futures, so a frontend can schedule
an owned agent on a multithreaded executor. This does not make `Agent` shared
mutable state: plugin handlers and model interceptors remain `Send`, not `Sync`.

Tool invocation synchronously captures the pinned executor, gate handles, latest
accepted user request, working directory, arguments and task-table handle before
returning its future. No shared reference to the whole agent survives into that
future. Parallel batches await these independently owned invocations, and the
single turn owner commits each result as it returns. Cancellation, panic
handling, tool failure data, and deferred-task ownership are unchanged.

`Concurrency` is a direct-response ordering policy: consecutive `Parallel` calls
share a batch, and each `Exclusive` call forms its own ordered batch. It is not
an execution lock. Once an explicit background invocation settles with a receipt,
continuing work does not exclude later calls. Nested calls and other agents may also run
concurrently. Tool I/O, including edits, is optimistic: no agent-wide or per-file
execution lock supplies isolation, and agents inspect and reconcile overlapping
changes themselves. Explicit sequencing expresses dependencies; execution-capacity
limits and short internal-state synchronization remain separate concerns.

## Owned operations and observation

[Agent scheduling](scheduling.md) uses a typed tool/runtime seam separating
accepted work from observing its result. Registration and, where needed,
per-invocation admission declare whether an operation permits explicit background
execution. Eligible human input can hand off an interactive coordinator even
with an explicit deadline; feedback cannot. Queued input does not release
direct Bash calls, inline-only work or blocking collections. Only explicit
background execution and the
documented [foreground handoff](scheduling.md#foreground-background-and-wait-deadlines)
return an operation receipt without dropping, cancelling or rerunning the work. An opaque
awaited `Tool::run` future and `Async` metadata alone do not provide this ownership.
`ToolOut::Deferred(Pending)` carries the typed admission,
including whether it starts work or observes an existing task. `Pending::map`
preserves that admission through renderers, target routing and output caps. Tool
names, elapsed time and incoming message text cannot supply the capability.

A receipt settles the invocation, not the operation. The operation keeps its
original executor, catalog-generation data, arguments, cwd, execution target,
permissions, leases and cleanup ownership even after the originating request ends
or the registry changes. It cannot be rerouted to a new definition or gated and
admitted a second time. Execution limits count the operation once; explicit
background ownership cannot acquire a second execution slot or suspend
already-running work behind a new queue.

Observing an existing task is a separate capability from executing a new
background tool: blocking `tasks collect` waits for that task's final result,
without creating another task or returning an input-driven receipt. `now:true`
inspects immediately. A tool that requires inline completion does not gain
background capability merely because its future is pending. Providers still see
exactly one result per invocation, committed before input is accepted; only
the runtime owns scheduling. Explicit interruption and
cancellation retain their existing call-repair and ownership semantics.

## Ownership

A producer only publishes its current `ToolSet` and executes calls. It does not
manage catalog revisions, provider timing, name merging, allowlists, stale
request routing, or wakeups. Those belong to core.

Tool failure remains data. If an external service removes a tool after an older
snapshot advertised it, the pinned executor returns an ordinary error result;
core never reroutes the call to a newer definition sharing its name.
