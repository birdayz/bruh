# RFC 0007 — Reactive tool catalogs

**Status:** partially implemented. The core publication and request-snapshot seam and [MCP integration](../specs/mcp.md#live-tool-catalogs) are built; plugin bindings are not.

Supersedes [RFC 0004](0004-async-tools.md) §Tools are defined once, at
registration. It keeps that RFC's `ToolDef`, host-derived advertisement,
duplicate-name rule, and asynchronous execution contract. What it rejects is
that a definition is immutable for the lifetime of an agent.

---

## Why

A tool definition is not always configuration.

- An MCP server discovers its tools after `initialize`, and may send
  `notifications/tools/list_changed` later.
- A long-lived tool can learn which operations, resources, enum values, or
  capabilities are currently available.
- A plugin can finish background discovery while the agent is using some other
  tool.

Reading `Tool::def()` once makes all three impossible. Reading it again before
an arbitrary selection of calls is worse: it is polling without a freshness
contract, and a name, description, schema, `Async`, and `Concurrency` read at
separate moments need not describe one tool that ever existed.

The thing that is true is narrower:

> One provider request sees one immutable tool-catalog snapshot. The next
> provider request sees the newest accepted snapshot.

A request already on the wire cannot be edited. A response produced from an old
schema must still be routed against that old schema. Reactivity therefore does
not mean mutating a request in flight; it means making change publication-driven
and choosing an exact boundary at which the newest value takes effect.

## Decision

**Register sources; publish complete snapshots; pin one snapshot per model
step.**

A static tool is a constant one-entry source. An MCP server is a source whose
set can change. A plugin exposing several related tools is one source, so it can
replace them atomically.

The whole ordinary-tool producer contract is:

```rust
let definition = registry.register(tool, initial)?;
definition.set(current)?;
```

The executor is fixed; the tool only pushes its current `ToolDef`. The plural
form is the same contract for a source such as MCP:

```rust
let definitions = registry.register_set(initial_tool_set)?;
definitions.set(current_tool_set)?;
```

`set` means “this is my complete current value now”; it is not an add/remove
event and does not ask the producer when core should apply it. A static tool may
discard the returned handle.

The properties are:

1. **The published value is complete.** Absence means removal. There is no
   add/update/remove event log to lose or replay in the wrong order.
2. **Definition and executor move together.** A source never advertises a new
   schema while leaving the registry to guess which implementation answers it.
   Reusing the same `Arc<dyn Tool>` is normal; a source may instead publish a
   generation-bound executor.
3. **Replacement is atomic.** The model sees all of an MCP `tools/list` result
   or none of it, never half the old list and half the new one.
4. **The aggregate is immutable and revisioned.** Readers clone an `Arc`, not a
   lock guard. A revision identifies the exact routing and advertisement view
   used for one model step.
5. **Publication updates current state; core does not poll `def()`.** A lagging
   consumer only needs the newest complete value. Intermediate catalogs are not
   work that must be replayed.

`Tool` is execution-only:

```rust
#[async_trait]
pub trait Tool: Send + Sync {
    fn renderer(&self) -> Option<&dyn ToolRenderer> { None }
    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOut;
}
```

Existing tools expose their initial `ToolDef` from an inherent `definition()`
constructor-side method and register it beside the executor. There is no
`Tool::def()` for core to poll.

### Why a source owns a set rather than one tool

MCP invalidates a list, not an individual definition. One refresh can add two
tools, remove one, and change another's schema. Publishing those as four
operations exposes states the remote server never advertised.

It also gives ownership a precise meaning. Dropping or explicitly closing an
MCP source removes every tool from that server in one publication. A single-tool
plugin pays no conceptual cost: its set has one member.

### A definition really can all change

`name`, `description`, `parameters`, `asyncness`, and `concurrency` belong to the
same publication. The host reruns `advertise()` for every accepted binding, so
its injected `background` argument and standard description always correspond
to the published `Async` value.

A name change is an atomic remove plus add. Names are routes, not durable tool
identities. Source identity and source revision are host metadata and are never
sent as provider-specific fields.

## The boundary called “as soon as possible”

There are three clocks here, and conflating them is where a reactive design
becomes nondeterministic.

### Catalog clock

`Definitions::set` validates and commits one new aggregate snapshot immediately,
even while the agent is idle, a provider request is in flight, or tools are
running. No model-loop callback has to happen first.

Concurrent publications are serialized. A successful return means the new
snapshot is the registry's current value; a rejected return means the prior
value is still current.

### Model clock

Core clones the current `CatalogSnapshot` **immediately before constructing each
new `ModelCall`**. It must not cache `Registry::specs()` once per turn, as
`Agent::drive` does today. Provider metadata lookup, inbox draining, and a
previous tool batch may all have taken time; the snapshot is acquired after
those and at the last point before model interception begins.

That snapshot supplies the `ToolSpec`s for the request. Model interceptors still
receive an owned list and may filter or amend it for that request. Adding an
invokable name remains possible only when that name has a binding in the pinned
snapshot; a transform cannot manufacture an executor by writing a schema.

An update does **not** cancel a provider request. Cancellation can discard paid
output, can leave already displayed text behind, and still cannot make the
remote request observe a body it was not sent. The next model step is the first
safe visibility boundary.

An update also does not wake an idle model by itself. A catalog is request
metadata, not conversation input. Treating every MCP list change as a user
message would spend tokens and let a noisy server drive the agent without being
asked. A source that has information requiring attention uses the ordinary input
inbox as a separate, explicit act; changing what may be called and asking the
model to act are different powers.

### Tool clock

The response is resolved against the same `CatalogSnapshot` that was advertised.
Each returned call gets its pinned `Arc<Entry>` before batching begins. Its
executor, `Async`, `Concurrency`, and renderer cannot be swapped underneath it.
A later catalog may remove or redefine that name, but the old entry remains
alive until every call from the old response is settled.

This is both the honest and the simple rule:

```
request N advertises catalog 12
catalog 13 is published while N is in flight
response N calls x              -> execute x from catalog 12
request N+1                     -> advertise catalog 13
```

All calls in one provider response still execute and receive results before the
next request, as required by [`docs/specs/input.md`](../specs/input.md). A catalog
change is not an interrupt and does not create synthetic `NeverRan` results.

A source is responsible for keeping a published executor usable while the host
holds it. Usually `Arc` gives this for free. If validity lives outside the
process, it cannot be guaranteed: an MCP server may remove a tool after it was
advertised and reject an old call. That rejection is an ordinary error
`ToolOut`, naming that the remote catalog changed, and the next model step sees
the fresh list. Core must not silently reroute the call to a new definition with
the same name.

A deferred `ToolOut` pins the binding with the task. Later changes do not change
how an already-started task is collected or rendered.

## Validation and conflicts

A dynamic control plane cannot turn every bad update into an agent outage.
Candidate snapshots are validated before commit:

- source revision moves forward;
- names are non-empty and unique within the source;
- the argument schema is an object the host can derive an advertisement from;
- host-reserved injected arguments do not have incompatible definitions;
- the source stays within configured count and serialized-size limits;
- no effective model-visible name collides with another committed source.

A candidate is all-or-nothing. On failure the source's last accepted snapshot
stays live, the publisher receives a structured rejection, and core emits a
frontend-neutral catalog diagnostic. This is not a tool failure — no tool was
called — and it is not inserted into conversation history.

The existing duplicate-name decision survives unchanged. A changing MCP source
cannot replace `bash`, another server's tool, or a plugin tool by publishing the
same name. Deployments with several MCP servers need stable configured prefixes
or another explicit name mapping; “last update wins” is not a naming policy.

Source registration order remains deterministic. Simultaneous conflicting
updates are serialized; the first accepted candidate occupies the name and the
other receives a rejection. No accepted source is evicted because another
source became invalid.

### Policy is reactive too

`Registry::retain` cannot remain a one-time destructive edit. If `--tools read`
removes everything else at startup, a later source publication must not
reintroduce `bash` or a newly discovered MCP tool.

Tool allowlists, source grants, schema-size limits, and any future capability
policy are persistent transforms applied while deriving every aggregate
snapshot. The registry has two views:

```
source snapshots -> validate and merge -> configured policy -> CatalogSnapshot
```

Only the last value reaches providers or dispatch. Approval gates still judge
each concrete call immediately before execution; a reactive catalog does not
weaken them.

Remote descriptions and schemas are model-visible instructions. Registering an
MCP source therefore carries the same trust decision as installing a plugin,
not the weaker trust decision of letting a subprocess return inert data. Limits
prevent request amplification; user grants decide whether the source is present
at all.

## Lifecycle and observability

A source is a resource with an explicit lifetime. Its owner keeps a registration
handle; closing that handle publishes the empty set and removes the source. A
constant source is retained by the registry itself. Cloning a publisher for a
background job does not accidentally keep a dead source installed forever.

The set of sources is itself live. [RFC 0009](0009-reactive-configuration.md)
defines the generic desired-state reconciler that may register a new MCP/plugin
source, close a removed one, or replace a changed generation while the agent is
idle or running. `Registry` does not read configuration and a source publisher
cannot keep a removed configuration generation alive.

The registry exposes a watchable status stream separate from conversation
history:

```rust
pub enum CatalogEvent {
    Changed {
        revision: u64,
        source: SourceId,
        added: Vec<String>,
        removed: Vec<String>,
        changed: Vec<String>,
    },
    Rejected { source: SourceId, reason: Rejected },
    Closed { source: SourceId, reason: CloseReason },
}
```

Exact payloads can change. The separation cannot: frontends may show catalog
health, while core does not print and the model does not receive control-plane
diagnostics as fake user prose.

Session history does not store tool definitions. A resumed conversation uses the
catalog that exists now, just as a process started without an optional plugin
does today. Diagnostics and provider-call logs should carry the aggregate
revision so a request can be correlated with the exact catalog event stream;
revision numbers themselves never enter `Item`.

## MCP is the acceptance case

An MCP connection owns one source. After initialization, the adapter fetches
`tools/list`, follows every pagination cursor, maps the complete result into
`ToolBinding`s, and publishes once. Each binding's executor routes `tools/call`
over that same host-owned session.

When the server advertises list-change support and sends
`notifications/tools/list_changed`, the notification is an invalidation, not a
new definition. The adapter re-fetches the list and publishes only after a full
successful response. If another notification arrives during that fetch, a dirty
bit forces one more fetch after it completes; otherwise the classic
notification-during-refresh race loses the newest list.

Refreshes coalesce. Ten notifications may produce one accepted catalog because
only the newest complete set is state. The implemented MCP policy supersedes the
original keep-last-good proposal: a failed refresh revokes the connection,
removes its tools, reports degradation, and retries with bounded backoff. A closed
transport also revokes discovery. Restart and reinitialization publish a new
complete set; see the [MCP lifecycle contract](../specs/mcp.md#live-tool-catalogs).

MCP's `inputSchema` maps to `ToolDef.parameters`. `description` and the chosen
stable, collision-safe name mapping are published with it. Output schemas and
structured results follow the separate [MCP result contract](../specs/mcp.md#calls-and-names),
not a lossy text conversion. The reactive transport carries the whole definition
value, so a schema update and its executor replace the prior binding atomically.

MCP servers that send no list-change notifications retain their initial snapshot
until reconnect. Modern peers without an advertised list-change capability are
not subscribed. Core does not poll all servers before every model request.

## Native and WASM plugins

A native plugin can keep a `Definition` or `Definitions` handle and call `set`
from any task. That is enough for discovery jobs, file watchers, and host-managed sessions.
Publication requires no active turn.

A WASM guest still cannot grow an ambient thread, socket, or timer. This RFC does
not undo RFC 0002's sandbox to make “push” literal. Its host binding is
value-in/value-out: while entered, a guest can replace its source's tool set; a
host-owned session or timer can schedule a later guest entry, or a native
adapter such as MCP can publish directly. The host remains the thing that runs
while the loop is idle.

The future guest capability is therefore closer to:

```wit
set-tools: func(tools: list<tool-binding>) -> result<u64, catalog-error>
```

than to an export the host polls before every request. Dynamic names still route
to a declared tool export of that plugin; publishing a name does not grant a new
capability or let a guest bind another plugin's implementation.

Rate limiting and coalescing happen at the source boundary. A plugin that
publishes on every filesystem event may make the latest state available quickly,
but it may not force every intermediate schema through a provider request or
unbounded diagnostic queue.

## What changes

1. `Registry` becomes shared reactive state and produces immutable revisioned
   `CatalogSnapshot`s.
2. An ordinary registration yields `Definition`; a set source yields
   `Definitions`, which atomically replaces its complete `ToolSet`.
3. `Tool` becomes execution-only. Existing tools publish their initial
   definitions beside their executors rather than implementing `Tool::def()`.
4. `Agent::drive` snapshots tools per model step, not once before its loop.
5. Tool calls resolve to pinned entries from the advertised snapshot; batching,
   invocation, deferral, and rendering use those entries rather than live name
   lookups.
6. Tool-selection and capability policy become persistent catalog transforms,
   so later publications cannot bypass startup restrictions.
7. Catalog changes and rejections get a frontend-neutral status stream and do
   not become conversation items.
8. An MCP client is implemented as one reactive source per server, with atomic
   paginated refresh and a no-lost-invalidation loop.
9. RFC 0009's config reconciler may add, close, or replace whole source
   registrations live; generation fencing prevents obsolete owners from
   republishing after removal.

## Proof before integration

One deterministic test can settle the boundary:

1. Publish `lookup` revision 1 with argument `old` and executor A.
2. Start a mock provider request and assert it received revision 1's schema.
3. While that request is blocked, publish revision 2 with argument `new` and
   executor B.
4. Return a call using `old`; assert executor A runs with revision 1's
   `Concurrency` and `Async` declarations.
5. Let the resulting tool step continue; assert the next provider request sees
   only `new` and routes to B.
6. Remove `lookup` while another revision-2 request is blocked; assert its call
   still reaches B and the following request omits it.
7. Publish a set colliding with a builtin; assert the whole candidate is
   rejected and the prior aggregate revision and routes are unchanged.

The MCP fixture adds the race: a `list_changed` notification arrives while the
first paginated `tools/list` refresh is in flight. The adapter must fetch again
and publish the second complete list, with no network in the test.

## Non-goals

- Editing a provider request that is already in flight.
- Waking the model merely because the catalog changed.
- Guaranteeing that an external MCP server honors a call after removing it.
- Persisting schemas as conversation items.
- Defining MCP transport ownership, structured output, resources, prompts, or
  every other MCP feature.
- Giving WASM plugins ambient background execution.

## Unresolved

- **Status delivery while idle.** The registry can always expose a watch
  receiver; whether the eventual GUI consumes that directly or all long-lived
  core diagnostics move behind one agent event bus belongs to the frontend
  architecture.
- **Source naming.** Configuration needs one portable rule for mapping several
  MCP servers' names into the global model-visible namespace without baking a
  provider's restrictions into core.
- **Schema validation depth.** Structural JSON checks are cheap. Full JSON
  Schema dialect validation may be provider-dependent, and rejecting a schema a
  provider would accept is also a compatibility bug.
- **Freshness in the description.** Some discovered enum values are hints rather
  than hard validity constraints. Tool authors need guidance on when to update a
  schema, when to return current data from a call, and when a rapidly changing
  fact does not belong in a request-sized definition at all.
- **WASM re-entry.** Host-owned sessions make unsolicited events possible, but
  the scheduling and deadline contract for invoking a guest because of one is
  still the open half of RFC 0003. Reactive catalogs require that callback only
  for guests that compute their own update; MCP itself does not.
