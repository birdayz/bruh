# RFC 0008 — MCP tool sources over stdio

**Status:** draft, partially implemented. `bruh-mcp` contains the
generation-fenced desired-map reconciler and its transport-neutral connector
seam. The stdio transport and MCP protocol described here are not built yet.

Builds on [RFC 0007](0007-reactive-tools.md): one MCP server owns one reactive
tool source and publishes complete snapshots, and on [RFC 0009](0009-reactive-configuration.md):
the live application configuration adds, removes, and replaces those server
sources. This RFC fills in the MCP protocol, transport, process, cancellation,
and per-server decisions those generic RFCs leave out.

The protocol target is the released MCP revision **2026-07-28** and the released
**`io.modelcontextprotocol/tasks`** extension snapshot for that revision. The
2026 revision is materially different from the initialization-based protocol:
it is stateless, puts version and client capabilities on every request, uses
`server/discover`, and requires a `subscriptions/listen` stream for tool-list
notifications. Treating it as “the old client with a newer version string” would
not interoperate.

---

## Scope

The first MCP integration is a **client of local stdio servers** and exposes
only their tools:

- launch and supervise configured subprocesses;
- speak newline-delimited JSON-RPC over stdin/stdout;
- negotiate the 2026-07-28 protocol, with a legacy stdio fallback;
- discover, paginate, namespace, and reactively publish tools;
- invoke `tools/call` and translate its result into `ToolOut`;
- expose agent-controlled 2026-07-28 Tasks snapshot and cancellation operations;
- close, kill, reap, and optionally restart server processes;
- surface lifecycle diagnostics outside conversation history.

It does **not** expose MCP prompts or resources, implement Streamable HTTP,
provide roots, sampling, or elicitation, or make MCP a core concept. The core
sees `ToolSet`, `Tool`, `ToolOut`, and source events. MCP method names and wire
types stay in a new outer crate, `bruh-mcp`.

“Latest” means the named released revision, not `draft`. Supporting an MCP
revision means implementing its behavior, not deserializing arbitrary future
fields. A later release gets an explicit compatibility change and fixtures.

## Why an outer crate

MCP is a producer and executor at the tool seam, not part of the agent state
machine:

```text
live effective config
    -> MCP generation reconciler
    -> configured process
    -> bruh-mcp transport actor
    -> MCP tools/list
    -> ToolSet publication
    -> ordinary CatalogSnapshot
    -> ordinary provider request
```

Each published binding contains a small executor that retains the remote MCP
tool name and a handle to the server actor. Its model-visible name is the
namespaced bruh name. Calling it sends `tools/call` through the actor and returns
an ordinary `ToolOut`.

`bruh-core` must not acquire JSON-RPC IDs, MCP capabilities, subprocesses, or
poll intervals. Conversely, `bruh-mcp` must not decide when a changed catalog
enters a model request. RFC 0007's immutable model-step snapshot remains that
boundary.

## Configuration and naming

MCP commands are code execution with the user's own authority. bruh therefore
never scans editor configuration, imports another client's servers, or launches
a default MCP server. Servers are explicit entries in the live application
configuration from RFC 0009:

```yaml
version: 1
mcp:
  files:
    stdio:
      command: npx
      args: ["-y", "@modelcontextprotocol/server-filesystem", "."]
      cwd: .
      env:
        FILESYSTEM_MODE: readonly

  github:
    stdio:
      command: /opt/mcp/github-server
      args: []
```

There is no separate MCP TOML file or `--mcp-config` lifecycle. With the default
loader this section lives in `~/.bruh/config.yaml`; another `ConfigLoader` may
supply the same typed map without pretending to be a file. An absent or empty
`mcp` map means no servers.

The map key is a stable, user-chosen server ID. `command` is passed directly to
`tokio::process::Command`; `args` are literal argv entries. No shell parses
either field. The child inherits the frontend's environment and entries in
`env` replace or add named values. A relative `cwd` is resolved against the
configuration source's declared base directory, not whichever project happens
to launch bruh. The default file source therefore uses the directory containing
`~/.bruh/config.yaml`. A source with no base directory rejects relative paths.
Relative commands still use the child's configured `PATH` in the ordinary OS
manner.

The first format intentionally has no interpolation, shell fragment, implicit
secret store, transport selector, or remote URL. Those are separate features,
not extra interpretations of these fields.

Every model-visible tool name is:

```text
<server-id>.<remote-tool-name>
```

Thus two servers may both expose `search`, while the model sees `docs.search`
and `issues.search`. The mapping is stored on the binding, so the original name
is sent back on `tools/call`. Server-reported `serverInfo.name` is never used as
a namespace: MCP explicitly says it is self-reported and not unique.

Server IDs must use MCP's recommended tool-name alphabet
`[A-Za-z0-9_.-]`, must be non-empty, and may not end in `.`. A remote name that
cannot produce a non-empty name of at most 128 bytes in that alphabet is not
representable by bruh's providers and is omitted with a source diagnostic. The
remaining representable list is still published atomically. Two remote entries
mapping to one visible name reject the whole candidate; no “last one wins” rule
exists.

The configured prefix is always present. There is no unprefixed convenience
mode that works until a second server happens to collide. `--only` names the
prefixed names and remains a persistent transform over later publications.
Startup validation distinguishes a configured-but-applying source from an
unknown name, so `--only files.read_file` is not reported as a typo merely
because discovery is still running.

A configured server that cannot launch, negotiate, or complete its initial list
is **configured but unavailable**, not a fatal application startup error. Its
tools remain absent, its component status is degraded, and it retries with the
bounded policy below. Exiting would make the live config impossible to repair.
The frontend must not display the server as ready or claim its tools exist.
Editing that entry creates a fresh generation and retries immediately.

### Live add, remove, and replacement

The MCP supervisor reconciles the complete effective `mcp` map from RFC 0009.
Adding an ID starts an empty source and publishes tools only after full discovery.
Removing an ID closes its source immediately, fences every late actor message,
and then performs bounded process shutdown. Changing command, argv, cwd,
environment, limits, or authority is remove-then-add for that ID: old tools are
revoked before the replacement starts, and no blue/green overlap preserves
revoked authority.

Every actor, binding, retry timer, and source publication carries the configured
ID plus a supervisor generation. A completion from an obsolete generation may
finish cleanup or fail an already pinned invocation, but cannot republish tools,
overwrite replacement status, or schedule another restart. Equal config is a
no-op; a rename is one removal and one addition. The full reconciliation and
step-barrier contract is specified by RFC 0009.

## One actor owns one process

One actor owns the child handle, stdin writer, stdout parser, stderr drainer,
request table, subscription state, and task state for a configured server. Tool
executors clone only a command handle to that actor.

The actor is required rather than one mutex around stdin because stdout is one
multiplexed channel. Responses may arrive out of order, notifications may
arrive between them, and `subscriptions/listen` deliberately remains pending
while ordinary requests complete. The actor assigns monotonically increasing
integer JSON-RPC IDs and routes responses through a pending map. IDs are unique
among outstanding requests; wraparound waits or fails rather than reusing a
live ID.

Wire rules are strict:

- every stdin/stdout message is one UTF-8 JSON object followed by one newline;
- an embedded newline is escaped by JSON serialization, never written literally;
- stdout containing a non-message is a protocol fault, not a log line;
- stderr is drained continuously and never interpreted as failure merely
  because it is non-empty;
- incoming lines, JSON nesting, pending requests, catalog pages, tool count,
  schemas, content, and stderr line length all have configured hard bounds.

A bounded decoder must reject an overlong line while reading it; calling
`read_line` and checking the size afterward has already allowed the allocation.
No server-controlled diagnostic queue is unbounded. Dropped stderr diagnostics
are counted and the next event reports the count.

Modern 2026 MCP servers never send JSON-RPC requests to the client. In legacy
mode the client advertises no roots, sampling, or elicitation capability, so a
server request is invalid; the client responds with JSON-RPC `Method not found`
and continues. The era-specific distinction matters: modern stdio clients must
not send response messages at all.

## Protocol-era selection

The client is dual-era because a latest-only stdio client would reject nearly
all currently deployed initialization-based servers. Modern behavior is still
the primary contract.

On each fresh process:

1. Send `server/discover` first, with 2026-07-28 request metadata.
2. A valid `DiscoverResult` identifies a modern server. Select 2026-07-28 if it
   appears in `supportedVersions`.
3. `UnsupportedProtocolVersion` (`-32022`) also identifies a modern server.
   Retry only if the server advertises a modern revision implemented by this
   client; otherwise fail with the requested and supported versions. Never fall
   back to `initialize` after a recognized modern error.
4. Any other JSON-RPC error, or a bounded probe timeout, identifies a legacy
   server. Retire the probe ID and send `initialize` on the same process.
5. Request legacy revision 2025-11-25, accept only the explicit compatible
   legacy revisions implemented by the adapter, then send
   `notifications/initialized`.

The initial implementation accepts the basic tool shapes from 2024-11-05,
2025-03-26, 2025-06-18, and 2025-11-25. It does not advertise or implement the
legacy experimental/core Tasks APIs; their wire contract is different from the
2026 extension. A legacy tool marked as requiring task execution is omitted with
a diagnostic. Optional task execution is called without legacy task opt-in.

A timed-out discovery response may arrive after `initialize` starts. Its retired
ID is ignored; it can neither satisfy another request nor switch the selected
era. Era is fixed for the life of that child process and re-probed after a
restart.

### Modern request metadata

Every modern request, including discovery, listing, calling, task snapshots,
cancellation, and subscription requests, carries:

```json
{
  "_meta": {
    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
    "io.modelcontextprotocol/clientInfo": {
      "name": "bruh",
      "version": "<build version>"
    },
    "io.modelcontextprotocol/clientCapabilities": {}
  }
}
```

The Tasks extension is added to `clientCapabilities.extensions` only after the
server advertised the same extension in discovery. The same negotiated
capability is repeated on every task-related request; modern MCP forbids
inferring it from an earlier request.

No roots, sampling, elicitation, or logging capability is advertised. In
particular, bruh does not claim it can ask a terminal user a question from deep
inside a tool future. The 2026 MRTR `InputRequiredResult` is accepted as a valid
snapshot shape and reported to the agent, including a bounded description of an
`inputRequests` entry. Bruh does not fulfill it or advertise support it does not
have. The agent may inspect or cancel the task; there is no automatic retry or
cancellation loop. Adding real elicitation and `tasks/update` requires a
frontend-neutral input flow and is a later RFC.

## Discovery and reactive publication

After era selection, the source obtains one complete list:

1. If a modern server advertises `tools.listChanged`, first open one
   `subscriptions/listen` request for `toolsListChanged` and wait for
   `notifications/subscriptions/acknowledged` carrying that request ID.
2. Fetch `tools/list`, following `nextCursor` until absent.
3. Convert every representable tool into a binding.
4. Publish the resulting `ToolSet` once.

Subscribing before listing closes the “changed between list and subscribe”
race. In legacy mode list-change notifications need no subscription, so the
reader begins tracking them before the first list request.

A modern list-change notification is accepted only on the acknowledged
subscription and only when its
`io.modelcontextprotocol/subscriptionId` matches the outstanding listen request.
A legacy list-change notification is accepted directly only if the server
advertised `listChanged`. The notification is an invalidation, not a patch.

RFC 0007's dirty-bit algorithm applies:

```text
notification -> dirty = true
if no refresh is running:
    while dirty:
        dirty = false
        fetch every page
        publish one complete set
```

A notification received during page 2 therefore forces another full fetch
after the first publication. Notifications coalesce, but the newest invalidation
cannot be lost. A repeated cursor, excessive page count, malformed page, or
request error rejects that refresh and leaves the last known-good catalog live.
It emits a degraded diagnostic and retries with bounded backoff; it does not
publish a partial list.

The modern `tools/list` result also contains required `ttlMs` and `cacheScope`.
For this process-local cache, `cacheScope` changes no behavior. The minimum TTL
across all pages schedules a refresh when the snapshot expires, even when the
server does not support list-change notifications. A notification refresh
resets that timer. This **amends RFC 0007**, which called a no-notification MCP
source constant: that is true for legacy lists without a freshness hint, not
for a 2026 list whose TTL expires.

When a modern server does not acknowledge the requested list-change filter, the
source remains usable but is degraded and relies on TTL refresh. The long-lived
`subscriptions/listen` request has no ordinary request timeout. It is cancelled
on source shutdown and re-established after process restart.

Each binding maps:

- namespaced name -> `ToolDef.name`;
- `description`, or a short neutral fallback when absent ->
  `ToolDef.description`;
- `inputSchema` -> `ToolDef.parameters`;
- `Async::Never` and `Concurrency::Exclusive`.

MCP annotations are untrusted hints. `readOnlyHint` is not enough evidence to
run two calls concurrently, and the latest Tasks extension does not make a tool
a bruh background tool. A remote task handle is returned as ordinary tool data
and is not exposed as `ToolOut::Deferred`; no synthetic `background` property is
inserted into the remote schema. MCP task IDs and bruh-local `future_id`s are
different namespaces with different owners. This also preserves arbitrary JSON
Schema 2020-12 objects, including closed and composed schemas.

The optional `instructions` returned by modern discovery or legacy initialization
is retained for source inspection but is not inserted into the system prompt,
conversation, or every tool description. It is server-controlled model-visible
instruction with a different lifetime from a tool catalog. Supporting it needs
a separately reviewable, reactive prompt-source policy; duplicating it onto
every tool would hide that authority and amplify request size.

## Calling and result translation

A binding strips no model arguments and sends the original JSON object as
`tools/call.params.arguments`, together with its stored remote name. Calls share
the actor and may be multiplexed at the transport level, although
`Concurrency::Exclusive` keeps model-selected MCP calls serialized until a
stronger trustworthy declaration exists.

MCP follows bruh's existing failure rule: a tool's failure is data. A successful
MCP result with `isError: true`, a JSON-RPC error response to `tools/call`, a
failed remote task, malformed tool content, timeout, or lost process becomes
`Done { is_error: true, ... }`. It does not abort the agent turn. A catalog or
transport control-plane failure for which no tool was called remains a source
diagnostic rather than fake conversation prose.

The first adapter preserves the result shapes bruh can carry today:

- text blocks remain text in their original order;
- image blocks become neutral `Image` values and are subject to the same
  provider capability checks as native tool images;
- `structuredContent`, resource links, and textual embedded resources are
  rendered into an explicit, deterministic JSON/text section rather than
  silently dropped;
- audio and binary embedded resources, which `Done` cannot represent, make the
  translated result an error that names the unsupported media type. Any usable
  text alongside it is retained.

This is an explicit compatibility projection, not a claim that MCP resource or
audio blocks are equivalent to prose. Adding neutral audio/resource variants to
`Done` and teaching every model provider to carry or reject them can replace the
projection later. `outputSchema`, titles, icons, and annotations are retained by
the adapter only for validation and diagnostics; current provider `ToolSpec`s
cannot advertise them. No field is silently presented as though the provider
had received it.

Result text and decoded image sizes are bounded before they enter conversation
history. Invalid base64 is a tool error. The adapter does not fetch a resource
link: that would silently add a resources client and authority outside this
RFC.

## The Tasks extension

Tasks here means the released extension
`io.modelcontextprotocol/tasks` for 2026-07-28, not bruh's local `tasks` tool and
not the different Tasks API embedded in legacy 2025-11-25 MCP.

If both peers advertise the extension, any `tools/call` may return either a
normal `CallToolResult` or a flat `CreateTaskResult` with
`resultType: "task"`. The server decides per call. The client therefore cannot
infer task behavior from a tool definition.

A task result completes that bruh tool invocation with ordinary, model-visible
handle data containing at least:

```text
server: <configured-server-id>
task_id: <opaque MCP taskId>
status: working | input_required | completed | failed | cancelled
poll_interval_ms: <optional server guidance>
created_at / ttl: <when supplied>
next: call <server-id>.__task_get when you choose to check again
```

The adapter does **not** sleep and poll inside the original invocation. MCP
`tasks/get` is a nonblocking snapshot request with only `taskId`; it has no wait,
timeout, or long-poll parameter. `pollIntervalMs` tells a client how frequently
it should check, not that the adapter owns an automatic loop. The agent may do
other work, use bruh's ordinary `sleep` tool, check immediately when justified,
or never check again.

When Tasks is negotiated, the source adds host-generated control tools beside
the discovered remote tools:

- `<server-id>.__task_get { task_id }` sends one `tasks/get` and returns one
  current snapshot;
- `<server-id>.__task_cancel { task_id }` sends one `tasks/cancel` and returns
  its acknowledgement/current state;
- a future `<server-id>.__task_update` may send `tasks/update` once bruh has the
  corresponding real input/elicitation capability.

The `.__task_*` suffixes are host-reserved within each configured namespace. A
remote tool that would map to one is omitted with a diagnostic rather than
being allowed to impersonate control-plane behavior. These generated bindings
exist only for a generation that negotiated the extension and route through
that exact actor generation.

Each `__task_get` is one MCP request. It translates a completed nested
`CallToolResult` through the ordinary result path; otherwise it returns the
current status, status message, timestamps, TTL, and updated `pollIntervalMs` as
bounded data. `working` and `input_required` are successful snapshots, not
adapter retries and not automatic cancellation. `failed` and `cancelled` are
reported explicitly. An impossible status/payload combination is tool failure
data naming a protocol error.

Because no elicitation, sampling, or roots capability is advertised, bruh cannot
satisfy an `input_required` request in v1. It still reports the snapshot to the
agent, which may inspect it or cancel the task; it does not claim a capability,
deadlock a frontend, or silently cancel work. `tasks/update` remains a wire type
until a separately specified frontend-neutral input flow makes it usable.

Remote task IDs are visible opaque strings because the agent needs them for the
server-scoped operations. They are never converted to integer bruh
`future_id`s, never inserted into bruh's local task registry, and never accepted
without the configured server namespace. The adapter bounds and treats them as
opaque; it does not parse meaning from an ID.

V1 does not persist MCP task handles as structured session state. Their text may
remain in conversation history like any tool result, but reconnecting a stdio
server does not prove that its task namespace survived. A task operation against
a replaced server generation returns a clear unavailable/stale-generation error
rather than guessing. Durable resume would require persisted server identity,
generation semantics, and explicit reattachment; that is a separate
session-format change.

Optional `notifications/tasks` through `subscriptions/listen` can later update a
host-side task-status cache, but it must not cause automatic model input or
adapter-owned polling. `__task_get` remains a single agent-selected snapshot even
when a fresher subscribed value is available.

## Cancellation has two meanings

MCP request cancellation and MCP task cancellation are distinct and must not be
collapsed:

- dropping an in-flight `tools/call`, `tasks/get`, or `tasks/cancel` RPC sends
  `notifications/cancelled` for that JSON-RPC request ID;
- the agent-selected `<server-id>.__task_cancel` tool sends
  `tasks/cancel { taskId }`, which asks the server to cancel the underlying
  remote work. Cancelling the snapshot RPC itself never substitutes for this.

Rust future drop cannot await cleanup. An invocation sends a nonblocking control
message to the process actor, which owns the writer and serializes any request
cancellation after the caller is gone.

There is one special race before a task handle reaches the model. If the initial
`tools/call` future is abandoned and a late response creates a task, no agent can
receive its ID to manage it. The pending entry therefore records abandonment and
the actor sends `tasks/cancel` for that late handle. If request cancellation wins
first, it sends `notifications/cancelled`. A handle already returned to the
model is not automatically cancelled merely because the original invocation is
over; that is the point of agent-owned task lifecycle.

`tasks/cancel` is cooperative and eventually consistent. The explicit control
tool waits only for a bounded acknowledgement and reports that response; it does
not automatically poll until status becomes `cancelled`. Failure to acknowledge
is tool failure data plus source diagnostic context.

Timeout applies per RPC. A timed-out ordinary call or task snapshot sends
`notifications/cancelled` for that request and returns tool failure data. There
is no adapter-owned overall task timeout once the handle has been returned. TTL
and `pollIntervalMs` remain visible server guidance for the agent.

Removing or replacing an MCP config entry makes its outstanding task handles
unreachable through that generation. During generation shutdown the actor makes
a bounded best-effort `tasks/cancel` attempt for nonterminal handles it created,
then continues the ordinary close/terminate/kill/reap sequence without waiting
for terminal task status. This cleanup does not turn remote IDs into bruh local
tasks or promise that a durable remote service honored cancellation.

## Failure, restart, and shutdown

When stdout reaches EOF, parsing fails, writing fails, or the child exits, the
actor atomically:

1. fails every pending tool invocation with one transport failure value;
2. retires every outstanding request ID;
3. publishes the empty tool set, so the next model step cannot select a dead
   server's tools;
4. emits a source event containing server ID and cause;
5. reaps the process and schedules a restart with capped exponential backoff.

A successful restart repeats era detection, subscription setup, and complete
listing before republishing. It never assumes a task or subscription survived.
The configured server ID keeps names stable. Calls selected from an older pinned
catalog may still reach their pinned executor; while disconnected that executor
returns a normal “MCP server unavailable” tool error, exactly as RFC 0007
requires.

A protocol fault is not restarted in a tight loop. Backoff resets only after a
complete discovery and accepted publication, and grows to a fixed maximum while
failures continue. Retries continue while that exact config generation remains
desired, whether or not it has ever become ready. A valid live config must remain
repairable without restarting bruh. Removal fences the timer; modification
creates a new generation with fresh backoff. A temporary server failure removes
its currently unusable tools but does not mutate the desired `mcp` map.

Frontend shutdown is deterministic:

1. stop accepting actor commands;
2. cancel the active subscription and pending requests where possible;
3. close the child's stdin, the portable graceful-shutdown signal;
4. wait a short configured grace period;
5. terminate the process if it remains;
6. after another bounded wait, kill it;
7. await/reap it in every case and finish draining stdout/stderr tasks.

On POSIX the child is placed in its own process group and escalation targets the
group, so a server that spawned helpers does not leave them behind. On Windows
the equivalent implementation uses a Job Object or documents the weaker
fallback before claiming support. Killing only the immediate child is not a
complete supervisor.

Dropping the public source handle initiates this sequence through the actor; it
does not rely on an async `Drop` implementation completing. The CLI explicitly
awaits all configured source shutdown handles before its runtime exits. A final
owner-drop is only the emergency kill path.

## Observability

MCP server output does not become conversation input. A server can put arbitrary
prompt-like text in stderr and status messages; inserting it as a user message
would grant the subprocess a second, undisclosed way to drive the model.

The adapter emits frontend-neutral source events for:

- connecting, ready, degraded, restarting, and closed state;
- selected protocol era and revision;
- omitted tools and rejected catalog publications;
- stderr lines at a configured display level;
- malformed messages, timeouts, and cancellation failures.

These feed the same frontend event boundary as catalog diagnostics but are not
serialized as `Item`. Core still prints nothing. Plain CLI may render them on
stderr; a TUI or GUI may show source state elsewhere. Credentials and full tool
arguments are never copied into diagnostics by default.

A task snapshot's `statusMessage` is returned as bounded tool data by
`__task_get`. A future task-notification subscription may also expose the newest
message through source status, but it does not rewrite an earlier tool result,
print directly, or synthesize model input.

## Security

A configured stdio server is not a sandboxed plugin. It has the same filesystem,
network, environment, and user privileges as any other child process. The CLI
help and configuration error messages must say this plainly.

The boundary still enforces useful rules:

- no shell interpretation;
- no implicit discovery or launch;
- stable mandatory namespaces;
- bounded wire and catalog data;
- stdout is protocol-only and stderr is never fed to the model;
- remote descriptions and schemas are treated as untrusted model-visible
  instructions;
- annotations do not relax concurrency or approval policy;
- `--only` remains a persistent registry policy and applies to later refreshes;
- an MCP server cannot replace a builtin or another source by changing its
  list.

Environment inheritance is intentional for stdio credentials, as the MCP
specification recommends, but it is broad. A future per-server environment
allowlist or OS sandbox can narrow it. This RFC does not describe inherited
environment as isolation.

## Implementation sequence

1. Add `bruh-mcp` with protocol types, bounded NDJSON codec, request
   multiplexer, and in-memory transport tests.
2. Add modern discovery metadata and the explicit legacy probe/initialize
   fallback.
3. Add paginated listing, namespacing, source publication, subscription/TTL
   refresh, and source events.
4. Add tool-call result projection and limits.
5. Add agent-visible task handles, generated server-scoped `get`/`cancel`
   bindings, and request/task cancellation as separate paths.
6. Add process supervision, restart, and fully awaited shutdown.
7. Add RFC 0009's generation-fenced live `mcp` map reconciler, preserve
   `--only` as a reactive catalog policy, and join shutdown from both plain and
   TUI frontends.

The order is deliberate: the CLI must not expose a process path before the codec
can be bounded and the child can be reaped.

## Proof before use

No test uses the network. A deterministic fixture stdio server and paused Tokio
time cover at least:

1. every modern request contains version, client identity, and exact
   per-request capabilities;
2. discovery selects 2026-07-28 and a recognized `-32022` never falls back to
   legacy initialization;
3. an unknown discovery method and a probe timeout do fall back, then
   `initialize`/`notifications/initialized` occur in order;
4. two request responses arrive out of order around notifications and reach the
   correct waiter;
5. the modern subscription is acknowledged before the first list publication;
6. paginated listing publishes only after the final page;
7. a list-change notification during pagination forces a second full fetch and
   the newest complete snapshot wins;
8. TTL expiry refreshes a modern list without a notification;
9. a failed refresh keeps the last good snapshot and emits degraded state;
10. two servers exposing `search` become distinct names, while an invalid or
    colliding candidate cannot overwrite another source;
11. direct text, image, structured, `isError`, JSON-RPC error, malformed, and
    oversized results all take their specified projection path;
12. a task result returns a model-visible server/task handle without issuing
    `tasks/get`, and each agent-selected `__task_get` makes exactly one snapshot
    request;
13. working, input-required, completed, failed, cancelled, malformed, TTL, and
    changing poll-interval snapshots are returned with their specified bounded
    shape, including the nested result on completion;
14. dropping an RPC sends `notifications/cancelled`, explicit `__task_cancel`
    sends `tasks/cancel`, and abandonment before handle delivery cancels a late
    created task without starting a poll loop;
15. server EOF removes its source, fails pending calls, restarts, re-subscribes,
    and republishes;
16. stderr large enough to fill a pipe never blocks stdout handling;
17. graceful shutdown first closes stdin, and an uncooperative fixture is
    terminated, killed if necessary, and reaped with no surviving process
    group;
18. configuration passes literal argv without a shell and resolves `cwd`
    against its loader origin; live add/remove/modify obey generation fencing,
    revocation-before-shutdown, and no stale republish.

The process tests use a compiled fixture child checked into the test target, not
an installed MCP package. Protocol tests drive byte streams or recorded JSONL
fixtures. All sleeps use paused time or explicit synchronization; no test races
process backoff or protocol deadlines.

## Non-goals

- Streamable HTTP, OAuth, remote server registries, or HTTP+SSE.
- MCP prompts and resources as first-class bruh features.
- Roots, sampling, elicitation, logging, or arbitrary server-to-client requests.
- The legacy Tasks protocol.
- Task notification subscriptions in v1; the agent explicitly chooses each
  snapshot request.
- Persisting remote task handles across bruh restarts.
- Trusting MCP annotations to grant parallelism or skip approval.
- Converting remote task IDs into bruh `future_id`s or automatically polling
  them in an adapter-owned invocation.
- Making catalog changes wake an idle model.
- Importing Claude, VS Code, or another application's MCP configuration.
- Injecting server-wide `instructions` into the model prompt.
- Claiming the spawned process is sandboxed.

## Specification references

- MCP 2026-07-28 overview and per-request metadata:
  <https://modelcontextprotocol.io/specification/2026-07-28/basic/index>
- Versioning and dual-era compatibility:
  <https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning>
- stdio framing, cancellation, shutdown, and fallback:
  <https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/stdio>
- Server discovery:
  <https://modelcontextprotocol.io/specification/2026-07-28/server/discover>
- Tools, pagination, TTL, and list changes:
  <https://modelcontextprotocol.io/specification/2026-07-28/server/tools>
- Subscriptions and cancellation:
  <https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/subscriptions>
  and
  <https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/cancellation>
- Released Tasks extension:
  <https://modelcontextprotocol.io/extensions/tasks/overview> and
  <https://github.com/modelcontextprotocol/ext-tasks/blob/main/specification/2026-07-28/tasks.md>
