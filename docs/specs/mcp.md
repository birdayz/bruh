# MCP lifecycle and transports

`bruh-mcp` owns configured MCP connections and publishes their tools through one
reactive `Definitions` source per configured server.

## Startup

Each configured stdio `mcp.<name>` generation with `enabled: true` (the default)
starts its subprocess with piped stdin, stdout, and stderr. `enabled` is
server-wide. The process-specific `command`, `args`, `cwd`, and `env` fields live
under `stdio`; they are not transport-neutral MCP server fields. `enabled: false`
retains the configuration and a DISABLED runtime entry, but no process or tools;
toggling the field reconciles like removal or addition. A configuration has at most 64 MCP
server entries, bounding reconciliation and runtime-panel work. On Unix the subprocess is the leader
of a new process group. The client
performs `initialize`, sends `notifications/initialized`, fetches every page of
`tools/list`, and publishes the complete translated catalog. Initialization
has a 20-second bound. A failed or timed-out initialization publishes no tools
and reports the generation as degraded.

The CLI starts the config hub and MCP reconciler for every frontend: one-shot,
plain REPL, and TUI. A command-line one-shot waits for the initially configured
generations' bounded first setup attempt before its model step. Before either
initialization or interactive authorization, the reconciler allows up to five
seconds for the connector to snapshot local authorization state. A timeout
reports the generation as degraded and schedules a retry without starting the
connection or sign-in. Cancelling an attempt also stops waiting for that
snapshot. A blocking credential read may outlive its wait. Retries wait for
any outstanding read of that same file rather than starting a duplicate. The
transport's own initialization or sign-in deadline applies after preflight.

If a connector panics, its attempt reports the generation as degraded and
schedules a retry, so the panic does not leave the one-shot waiting on that
attempt. Interactive frontends start immediately and show generations as applying while setup runs;
an unresponsive MCP server never delays the prompt or keyboard handling.
Subsequent valid config revisions reconcile live.

MCP process I/O, initialization, calls, health checks, config decoding, and
runtime-view projection run outside the TUI event/render loop. Potentially large
JSON and YAML decoding uses the blocking pool. The UI reads an immutable,
precomputed runtime projection and never waits for an MCP process or lock.
The daemon shares one immutable runtime projection among its conversations.

## One set of servers per host

MCP servers belong to the process that hosts conversations, not to a
conversation. The daemon (`bruh web`, `bruh daemon`) starts one reconciler with
the server, before it accepts a client, and closes it only after every
conversation it hosts has closed. Each configured server therefore has one
generation, one connection and, for stdio, one process group, however many
conversations are open. An interactive terminal's embedded host gives each
conversation its own servers; plain and one-shot runs are their own host.

A conversation mounts the host's sources into its own registry. The mount
publishes every server's current catalog at once and follows later
publications, exposure changes and revocations. Building a conversation
(create, reopen or fork, any profile) never waits for MCP: a server that is
still applying publishes when it becomes ready, and an unreachable one costs
nothing but its own degraded status. Closing a conversation removes its mount,
so its registry stops offering those tools, and never touches a connection.
A child agent's registry follows the host's sources as its conversation's does.

A publication is all-or-nothing per registry, and a name collision is a
property of one mount, not of the server. When another source of a
conversation's registry already owns one of a server's names, that mount keeps
the server out of its registry: it withdraws the server's tools there, reports
the collision once as a notice before the conversation's next model step, and
retries at the server's next publication. Every other mount publishes the
catalog as usual; the generation stays READY, its connection is not revoked
and conversations without the collision are unaffected. A collision present in
every mount, such as two servers whose names meet (`github` publishing
`issues.list` and `github.issues` publishing `list`), is reported the same
way, as each conversation's notice; the server stays READY rather than
reconnecting in a loop it cannot win. Only a catalog that is invalid on its own
(two tools with one name) fails the generation.

Each child agent of a conversation gets a mount of its own: the same secret
broker, with the tools wrapped for the child's name, narrowed to the child's
`tools` selection when it has one. A child's MCP tools are never a copy of the
root's executors, which the next reconnect, call timeout or config edit would
leave bound to a closed connection; and a tool a server adds later reaches
every child. Deleting the agent drops its mount.

Proved for a model of the host's sources with any number of mounts, of
conversations and of child agents
([`proofs/Bruh/Config/Mcp.lean`](../../proofs/Bruh/Config/Mcp.lean)): a mounted
registry holds the host's current catalog of a server, or it holds nothing of
the server and its mount has the collision on record for the notice
([`Bruh.Config.Mcp.Mounts.mount_follows_or_has_diagnostic`](../../proofs/Bruh/Config/Mcp.lean));
a new catalog reaches every mounted registry in which no other source owns one
of its names, and leaves each of the others with nothing of the server, the
previous catalog included, and with the collision on record
([`Bruh.Config.Mcp.Mounts.publication_is_per_registry`](../../proofs/Bruh/Config/Mcp.lean));
a collision that was reported is not reported again while the mount keeps it
on record on the same name
([`Bruh.Config.Mcp.Mounts.told_diagnostic_is_not_repeated`](../../proofs/Bruh/Config/Mcp.lean)),
while a withdrawal of the server, a reconnect included, leaves no record, a
collision recorded where there was none is unreported, and so the same
collision is reported again after a reconnect
([`Bruh.Config.Mcp.Mounts.diagnostic_is_told_again_after_reconnect`](../../proofs/Bruh/Config/Mcp.lean));
and the server takes the same steps whatever the mounts hold or refuse, so no
registry makes a publication fail, revokes a connection or changes what the
others are given
([`Bruh.Config.Mcp.Mounts.mounts_do_not_steer_the_server`](../../proofs/Bruh/Config/Mcp.lean)).
The model assumes that only the host closes a mount's sources, and lets the
other sources of a registry take or give up a name at any time. It does not
tell a child agent's mount from a conversation's: the catalog a registry holds
stands for the part its mount publishes, which for a child is its selection.
That a child copies no MCP tool from its creator is not in the model.

What depends on the caller stays per conversation. Each mount wraps the tools
it publishes with that conversation's secret broker, inside the output cap, so
handles resolve against the caller's grants and output is inspected before
anything is saved. A parked script-mediated elicitation belongs to the agent and
conversation that made the call. Elicitation-capable calls (`elicitation.call` /
parked elicitations) share the server's single slot and exclude ordinary MCP
tool calls across all conversations: while an elicitation-capable call is active
or parked on a server, both further `elicitation.call` requests and ordinary
tool calls on that server are refused with
`"an elicitation-capable call is already active for MCP server \`<server>\`"`
until it completes; while any ordinary tool call is in flight on a server,
`elicitation.call` is refused with
`"an ordinary MCP tool call is already in flight for MCP server \`<server>\`"`.
Unsolicited `elicitation/create` requests outside an active elicitation slot
are declined immediately. A parked elicitation (and its server reply wait)
expires after 120 seconds, cancelling the request, aborting the call task,
freeing the server slot, and causing a later `elicitation.respond` to fail with
`"unknown or expired elicitation id \`<id>\`"`. Dropping the owning
conversation's `ElicitationTools` (or dropping an awaiting `elicitation.call` /
`elicitation.respond` future, or revoking the server peer) immediately cancels
the parked or active call and frees the slot. If `tools/call` finishes while an
elicitation is still parked, its result is retained until `elicitation.respond`
delivers it or the park timeout or owner drop reaps it.

An unspecified stdio `cwd` is the host's working directory (`--cwd`), not a
conversation's. Management actions (authenticate, reconnect, cancel, enable,
disable) act on the shared generation, and every conversation sees the result.
Status changes are logged once by the host, not once per conversation. TTL
rediscovery is shared: a model step in any conversation refreshes an expired
catalog for all of them.

## Calls and names

A remote tool named `x` from configured server `s` is model-visible as `s.x`.
`--only s.x` is accepted while that configured source is still applying and the
persistent registry policy filters later publications. Its `inputSchema` is the neutral `ToolDef` parameter schema. Calls use
`tools/call` on the session that discovered the definition. A result maps onto
core's [tool contract](tools.md#results): non-null `structuredContent` on a
success is a declared-JSON result, so the model receives it as compact JSON and
code receives the object; otherwise text blocks are joined in order as plain
text. A tool's `outputSchema`, when bruh's validator accepts it, is its declared
output schema: code gets its type, and core validates structured results
against it. A schema the validator cannot compile is dropped rather than
blocking the tool, which then makes no promise about its value. A success
without structured content from a tool with a schema breaks MCP's contract: it
fails with a message saying so, followed by the server's text.
Do not include both representations, the MCP result envelope, or a "structured
content" label. Empty structured objects are still authoritative. Image blocks
remain neutral image attachments, and `isError` is preserved independently of
which textual representation is selected. Stdio and HTTP/SSE share this mapping.

A tool's optional `annotations` set its `Effect` ([core tools](core-tools.md#effect-class)),
which decides whether recovery may rerun a call cut off by an exit. The hints
come from the server and are untrusted, so only explicit booleans relax the
default: `readOnlyHint: true` is read-only; `idempotentHint: true` together with
`destructiveHint: false` (the spec's default is `true`) is idempotent; anything
else, including missing annotations and non-boolean values, is effectful. Stdio
and HTTP/SSE share this mapping.

With `featureflags.tools_mcp_only` (default `true`), every MCP source is published
with [nested exposure](tools.md#exposure): the model reaches MCP tools only from
`script`, where each published MCP executor carries its `(server, tool)` origin
and is mounted natively under `mcp[server].tools[tool](args)` (for example
`mcp.warehouse.tools.list_orders(args)` or `mcp['my-mcp'].tools['my-tool'](args)`),
discoverable as callable tool handles via `mcp.search(query)`,
`mcp[server].search(query)`, and `tools.search(query)`. Legacy `<server>.<tool>`
bindings and `tools.call` remain supported. With `tools.mode: standard`, `false`
advertises them as ordinary provider tools. Minimal and `script` modes keep them
nested regardless of this flag while `script` is present; restoring direct MCP
tools requires standard mode too.
The flag is live: the reconciler changes the exposure of every running source
without reconnecting a server, and new generations start with the current value.
Without a coordinator, the ordinary direct-exposure fallback still applies.

The text is capped at `mcp.max_output_bytes` (default 30,000). A log query or
trace dump can be megabytes: four Loki queries once took a session past a
1M-token window, and its compaction with it. Passing that through whole costs
more context than the answer it contains. The default is below `bash`'s because
MCP servers often return JSON re-escaped inside a JSON string, which runs near
1.5 bytes per token. A longer result is written in full to a private (`0600`)
file under the system temp directory (`$TMPDIR`, usually `/tmp`), named
`bruh-mcp-<tool>-*.txt`. The model receives the head of the text, cut on a
character boundary, followed by a notice giving the shown and total byte counts
and the file's path, so it can `read` or `rg` the rest. The file is not deleted
when the session ends. If the file cannot be written, the notice says the full
output was not saved. The cap only shortens the text: it leaves `isError` and
image attachments alone.

The reconciler applies the cap by wrapping every tool it publishes, whichever
connector built it, so transports stay a pure protocol mapping. The limit is one
live value shared by those wrappers. A new limit applies to the next call, and
changing it reconnects no server, because it is not part of any server's
configuration.

## Reconciliation and revocation

Adding a server creates a fresh generation and publishes only after complete
initialization. Removing or changing one aborts any in-progress setup, closes
its source, and synchronously fences its connection before the closed status is
visible. An obsolete generation can never publish after that boundary. A
changed server starts a new generation without disturbing unchanged servers.

Pinned executors from an old catalog are also fenced at removal: an invocation
that starts after removal returns tool-failure data instead of reaching the
removed subprocess. A call already past its check at that moment may still be
handed to it; revocation signals the process group immediately, interrupting an
in-flight stdio call so cleanup never inherits the call timeout.

Proved for a model of the reconciler's loop for one server
([`proofs/Bruh/Config/Mcp.lean`](../../proofs/Bruh/Config/Mcp.lean)): what a
server's source publishes is the catalog of the current connection of the
current generation, and that connection has not been handed to cleanup
([`Bruh.Config.Mcp.published_is_current`](../../proofs/Bruh/Config/Mcp.lean));
it was published while the connection's fence was open
([`Bruh.Config.Mcp.publish_requires_unfenced`](../../proofs/Bruh/Config/Mcp.lean));
a connection the reconciler revoked is never published again
([`Bruh.Config.Mcp.revoked_connection_never_published`](../../proofs/Bruh/Config/Mcp.lean));
and the step that removes a server leaves nothing published and its connection
revoked with its close under way
([`Bruh.Config.Mcp.removal_fences`](../../proofs/Bruh/Config/Mcp.lean)). On a
stdio connection no call is admitted after revocation, and at most the calls
already admitted at that instant can still be handed to the server
([`Bruh.Config.Mcp.Call.no_admission_after_revoke`](../../proofs/Bruh/Config/Mcp.lean),
[`Bruh.Config.Mcp.Call.sends_after_revoke_bounded`](../../proofs/Bruh/Config/Mcp.lean)).
The model lets a setup attempt end only in a connection or an error, takes
health reports only from the entry's live health task, and takes one iteration
of the reconciler as a step: its statements are about the states between
iterations. What it calls published
is what the host holds for the server; whatever a mounted registry holds of
the server, a conversation's or a child agent's, is that catalog, never an
earlier one or that of a connection the entry no longer has
([`Bruh.Config.Mcp.Mounts.held_catalog_is_current`](../../proofs/Bruh/Config/Mcp.lean)).

## Process ownership

A stdio server leads its own process group, adopted as a `process::Group` into
the root scope ([lifecycle](lifecycle.md#process-groups-and-scopes)), so the
host's shutdown and the crash reaper reach it as they reach every other owned
group. Normal close shuts stdin and ends the group with `Group::terminate`:
`SIGTERM` to the whole group, a wait of up to `process::GRACE` (2 s) until
every member is gone while the direct child is reaped, then `SIGKILL` for
whatever is left, however soon the leader itself exited. The stderr
drain task is joined or aborted. Hot removal and application shutdown cancel
initialization cooperatively and wait for this teardown. Dropping an
initialization future remains an emergency path that synchronously kills the
process group.

A monitor detects an unexpected direct-child exit. It synchronously fences the
connection, removes that generation's tools, and reports the generation as
degraded. A transport failure or call timeout does the same. While the exact
configuration generation remains desired, failed setup and lost connections
retry with exponential backoff from 250 milliseconds to 30 seconds. Editing the
entry creates a fresh generation and resets backoff; disabling or removing it
fences the retry timer. A JSON-RPC error
returned by an individual tool call is failure data for that call and does not
close an otherwise healthy session. The monitor task is owned and joined by its
connection.

Application shutdown first closes the reconciler, which revokes all sources,
aborts setup and health tasks, and waits for all connection cleanup. This
comes before the root process scope's shutdown, so each server ends through
its own close rather than a signal from the root while it could still be
reconnected. It then
closes the config hub and file loader. No frontend result returns before this
teardown completes.

Proved for the same model: at most one setup attempt carries the current
generation, so a finished setup never replaces a live connection
([`Bruh.Config.Mcp.one_setup_per_generation`](../../proofs/Bruh/Config/Mcp.lean));
every connection a connector ever handed back is the entry's current connection
or has a close in progress, and at most one per server is not being closed
([`Bruh.Config.Mcp.connection_owned_or_closing`](../../proofs/Bruh/Config/Mcp.lean),
[`Bruh.Config.Mcp.at_most_one_live_connection`](../../proofs/Bruh/Config/Mcp.lean));
once a reconciler has stopped, every connection has a close in progress and no
entry appears again
([`Bruh.Config.Mcp.stopped_all_connections_closing`](../../proofs/Bruh/Config/Mcp.lean),
[`Bruh.Config.Mcp.stays_stopped`](../../proofs/Bruh/Config/Mcp.lean)). What a
close does to the processes is outside the model.

## Live tool catalogs

All transports handle standard `notifications/tools/list_changed` notifications.
The existing default SDK legacy initialization/version negotiation is unchanged.
For legacy protocols the SDK client handler receives them: stdio continuously
reads notifications, as does the legacy HTTP+SSE event stream. Streamable HTTP
uses the SDK's standalone GET SSE stream when supported, including while no
request is in flight. If the negotiated protocol
is 2026-07-28 or newer and the server advertises `tools.listChanged`, the client
instead opens an SDK `subscriptions/listen` stream requesting only
`toolsListChanged`. Its acknowledgment must accept that filter within the setup
deadline. The owned consumer starts before initial discovery and continuously
drains tagged subscription notifications, including over a long-lived HTTP POST
SSE response; unexpected stream termination/failure degrades and revokes the
connection. A rejected filter fails setup rather than silently missing changes.
This does not change startup to modern `server/discover` negotiation. Production
connections therefore still negotiate legacy versions with conforming servers;
the newer subscription path is readiness for a future lifecycle change, tested
separately through explicit SDK Discover/listen contract checks, not a claim that
production currently negotiates 2026-07-28.

Discovery and publication run promptly while idle; a catalog change alone does
not wake an idle model or start a model turn. The handler and subscription
consumer only signal a bounded, coalescing refresh worker; neither performs
discovery or waits for a tool call on the SDK reader. Each connection has at most one discovery request in flight, with a
20-second deadline for the complete refresh. Notifications received during a
refresh cause another pass, including notifications received during initial
discovery. There is no background polling; a server that cannot notify is
rediscovered before a model step once its [catalog TTL](#catalog-ttl) has expired.

Every pass fetches all pages using the same translation and schema policy as
initial discovery (at most 100 pages and 2,000 tools, with duplicate names and
repeated cursors rejected). Only a complete validated catalog can replace a
server's definitions, atomically including removals and schema changes. An
identical translated catalog on the same live connection updates freshness
(including the server's
TTL hint) without replacing executors or republishing to healthy mounts. Mounts
with a recorded collision still retry. The mount model proves that this retry
restores a mount whose collision cleared without changing the catalog version
([`Bruh.Config.Mcp.Mounts.retry_restores_cleared_collision`](../../proofs/Bruh/Config/Mcp.lean)).
Reconnects always publish fresh executors, even if the server
advertises the same tools. Core observes replacements at the next model-step
boundary; pinned snapshots keep their original executors on the discovering
session. Exposure and output caps remain live policy on every publication.
READY tool counts track replacement catalogs.

A failed, malformed, or timed-out refresh degrades and revokes the connection,
removes its tools, and uses the existing bounded reconnect backoff; it never
publishes a partial catalog. Removal, reconfiguration, connection loss, and
shutdown cancel refresh work and fence queued publications by generation and
source ownership. Old connections cannot republish into a replacement source.

## Catalog TTL

Notifications are not enough: a stateless Streamable HTTP server, a process
restarted behind the same URL, or a proxy may change its tools without ever
sending `list_changed`. A long conversation would keep the old catalog, hide new
tools and reject results against an outdated `outputSchema`. Every discovered
catalog therefore has a time to live.

Each connection records when its catalog was last fetched. Every successful
discovery updates it: initial setup, a reconnect, a `list_changed` refresh, and
a TTL rediscovery. The configured TTL is `mcp.catalog_ttl_seconds` (default
300), overridden per server by `mcp.servers.<name>.catalog_ttl_seconds`. `0`
rediscovers before every model step; `never` sets no configured TTL for that
server. Both values are read live before each step: changing them reconnects
nothing.

The server's own freshness hint counts too. A `tools/list` result may carry
`ttlMs` (SEP-2549); the catalog keeps the shortest `ttlMs` of its pages, and
each discovery replaces it. A server's TTL is the shorter of the configured TTL
and that hint, so `ttlMs: 0` rediscovers before every step even under
`never`. A gateway uses this for a catalog that changes with the caller's
state, such as a `connect_account` placeholder that real tools replace once the
account is connected. A catalog with no `ttlMs` keeps the configured TTL alone:
older servers never send it, and treating its absence as `0` would rediscover
every one of them at every step. Without either, only notifications and
reconnects refresh the catalog.

These TTLs are the only freshness there is: the SDK's response cache is off.
Every discovery sends `tools/list`, also while the server's `ttlMs` has not
expired (a shorter configured TTL applies), and a failed request is a failed
discovery, never answered with an earlier list.

The reconciler registers one [step refresher](tools.md#step-refresh) on the
registry its sources publish into. Before core takes each model step's catalog
snapshot, it rediscovers every server whose catalog is due: the server is READY
with a live connection (servers that are connecting, degraded, awaiting
authorization or disabled are left alone), it has a TTL, and at least that TTL
has elapsed since the later of its last successful discovery and its last
failed TTL attempt. Due servers are rediscovered in parallel, each bounded by 5
seconds, so one slow server cannot stall a step by more than that.

A TTL rediscovery is a request to the connection's existing refresh worker, not
a second discovery path. It shares that worker's single in-flight discovery and
its 100-page/2,000-tool limits; a pending notification and queued TTL requests
are served by one pass. TTL requests arriving during discovery do not join it,
since its list may predate the change they are meant to see; one later pass
serves all of them. A successful pass goes through the same bounded,
acknowledged catalog channel as a notification, so generation and publication
fences, exposure, output caps and READY counts apply unchanged and publications
keep discovery order. The refresher waits for the reconciler to acknowledge the
discovery. The next step therefore sees the replacement if the catalog changed,
or retains the current definitions (including any recovered mount) if not.
Stdio and HTTP share this mechanism.

A failed or timed-out TTL rediscovery keeps the connection and its previously
published catalog: no tools are dropped and the step is not failed. It produces
one human-only diagnostic (a frontend notice naming the server, never model
context; HTTP details also reach the transport's diagnostic sink) and the next
attempt waits another TTL. When the 5-second bound elapses, a pass that only TTL
requests asked for is cancelled rather than published later, while the step it
was meant for is already running. A broken transport is still detected by
the connection's monitors and failing calls, which take the existing
revoke-and-reconnect path; its fresh setup discovers the current catalog. A pass
that a notification also triggered keeps the notification's failure semantics.

## Current boundary

The transports implement tools over stdio, Streamable HTTP, and legacy HTTP+SSE. They do
not yet implement MCP resources, prompts, sampling, elicitation, or task APIs.
The client advertises no capability for those features.

## HTTP transports and authorization

HTTPS verifies servers against the system's trust roots. A machine without any
(a minimal container image with no CA bundle) still starts: the HTTP clients are
then built with no trust roots at all, so plain-HTTP servers work and every
HTTPS server fails its certificate check, rather than bruh refusing to start
over servers it may not even have configured.

A server has exactly one transport block: `stdio: {command, args, cwd, env}` or
`http: {url, headers, transport, allow_insecure_http}`. Existing YAML remains
valid. HTTP URLs must have no userinfo or fragment and normally use HTTPS;
`localhost`, `127.0.0.1`, and `[::1]` also permit HTTP. To allow plain HTTP
to another host, explicitly set `http.allow_insecure_http: true` on that server.
For example, on a private container network:

```yaml
mcp:
  servers:
    browser:
      http:
        url: http://playwright-mcp:3080/sse
        transport: sse
        allow_insecure_http: true
```

Plain HTTP provides no confidentiality or server authentication. Anyone with
access to the connection can read configured headers, tool inputs and tool
results, or tamper with them. Use this only on a trusted network. Configured
headers are sent as configured; bruh never loads or sends stored OAuth
credentials for a plain HTTP server, even on loopback. OAuth discovery,
registration and token exchanges require HTTPS (the inbound loopback login
callback is not an outbound OAuth request). A configured Authorization header
bypasses OAuth. MCP and OAuth requests do not follow redirects.

Stdio and HTTP use the official `rmcp` SDK for the MCP protocol. Bruh retains
subprocess ownership, catalog conversion, generation fencing, and credential
persistence. The HTTP transport selector is `auto` by default. Per MCP's
[backwards-compatibility guidance](https://modelcontextprotocol.io/specification/2025-03-26/basic/transports#backwards-compatibility),
`auto` POSTs initialize to the configured URL as Streamable HTTP first. If
that POST is rejected with a transport-level 4xx other than authentication,
permission, or rate-limit failures (401, 403, 407, 429), it tries the same URL
with a legacy GET and expects an
`endpoint` event. A JSON-RPC error response, a network failure, or a failure
after the initialize POST succeeded does not trigger a transport switch. Set
`transport: streamable_http` to disable fallback, or `transport: sse` to
start directly with the legacy GET. For compatibility probes, `bruh --help`
reports `MCP HTTP transport: legacy SSE supported`.

Both modes perform the same bounded initialize/initialized/tools-list exchange.
Streamable HTTP accepts both JSON and SSE POST responses; session IDs and the
negotiated MCP protocol version accompany subsequent requests. Legacy HTTP+SSE
keeps one GET open, POSTs JSON-RPC to the announced endpoint, and receives all
server messages on the GET stream. Any successful (2xx) POST acknowledges
receipt; its response body is not interpreted as JSON-RPC. Each POST has a
20-second acknowledgment deadline, independent of responses on the GET stream.
Relative endpoints resolve against the configured URL. All endpoints must stay
on the same origin (scheme, host and port), without userinfo or fragment. A server-closed legacy
stream revokes the connection; the reconciler starts a new session with a
fresh GET and endpoint. It never resumes the old one or replays calls.

SSE events, stdio lines, pages and catalogs are bounded. Removal cancels
in-flight work, fences pinned executors and closes the stream. Streamable HTTP
also attempts a bounded session DELETE; legacy HTTP+SSE has no DELETE.
Transport errors revoke discovery; individual JSON-RPC tool errors remain
call-failure data.

HTTP failures also emit a human-only diagnostic with the configured server name,
request method (and remote tool name for `tools/call`), and the SDK's underlying
error, including HTTP status and response body when retained by the SDK. Capture
send failures before the SDK can replace them with a closed-transport error;
reconnection and the 512-byte runtime summary must not erase this evidence.
Frontends route these reports to diagnostics, never model-facing tool results.
JSON-RPC errors include their code, message and data in diagnostics; tool failure
text includes only code and message, not the diagnostic data. OAuth failures stay
classified; transport authorization challenge headers and HTTP 401/403 transport
error bodies are not logged. The current SDK discards attached-session HTTP 404
bodies and HTTP 401/403 challenge bodies; diagnostics report those status codes
but cannot recover their bodies. It also does not retain the HTTP status for a
response mapped to a JSON-RPC error, so such errors cannot be classified or
redacted by HTTP status; their protocol error data remains diagnostic-only.
Reports over 32 KiB show a character-boundary head and save the complete report
to a private temporary file, with the path in the diagnostic. Frontends render
remote control characters visibly rather than executing terminal escapes; the
saved report retains the original text. Diagnostic sinks must be non-blocking and
installed before starting connections, including the first setup attempt.

An HTTPS 401 with an OAuth challenge triggers RFC 9728 protected-resource discovery: the Bearer challenge's
`resource_metadata` URL, or path-specific then origin-root well-known URLs. A
successful unauthenticated server needs no discovery or authorization state.
Only discovered OAuth metadata (a matching protected-resource document or
authorization-server metadata) offers interactive authorization. The SDK's legacy
synthetic-endpoint fallback is deliberately not treated as authorization support. Missing/broken
metadata or static credentials that fail are DISCONNECTED with an explanation,
not an endless request to log in. Authorization metadata uses RFC 8414 / OpenID
well-known discovery with issuer validation.

Login is explicit, never an automatic browser popup. It uses dynamic client
registration (RFC 7591), a random-port loopback callback, cryptographically random
state, authorization code with S256 PKCE, and RFC 8707 `resource` on authorization,
code exchange, and refresh requests. Callback path/state and OAuth errors are
validated; cancellation, reconfiguration, and a five-minute deadline close the
listener. Tokens and the public DCR client identity are stored atomically with private
permissions beneath `~/.bruh/mcp/auth/`, keyed by the exact resource URL, never in
config or runtime status. Expiring tokens refresh automatically; invalid grants
return to AUTHORIZATION_REQUIRED. While authorization is required, watch the
shared credential file for the exact resource URL using a size-bounded local
content check, waiting one second between completed checks. Watch checks and
preflight snapshots share a process limit on blocking reads, with at most one
outstanding read per file. Snapshot the file before each connection or login
attempt so a concurrent login cannot be missed between failure and watching. A changed file
triggers one silent connection attempt (including discovery and tool publication),
not a browser login or an optimistic READY status. Unchanged/rejected credentials
do not trigger repeated network attempts; unrelated files and identical rewrites
are ignored. Removal, disabling, reconfiguration, explicit login, and shutdown
cancel the old generation's wait. Healthy connections and active logins are not
restarted by another instance's credential writes. Static Authorization headers
continue to bypass OAuth persistence. OAuth error bodies and credentials never enter
runtime diagnostics. No tokens are sent to metadata endpoints. The SDK may silently refresh and retry
a request once after a 401; session-loss (404) replay is disabled. Cleanup makes
a best-effort session DELETE with a two-second host wait bound.

## MCP management

Ctrl-M and `:mcp` open a navigable list, including disabled entries. Enter opens
the selected server's details (state, transport/URL, config location and auth
status). Stable visible states are CONNECTING, READY, DISCONNECTED,
AUTHORIZATION_REQUIRED, AUTHORIZING, and DISABLED. From details, Enter selects an
action: Authenticate when required, Reconnect when disconnected/ready, Cancel
while authorizing, and Disable/Enable. A ready server's current tools (name and
the first line of the description, cut to the width) are listed on the same
screen below the actions; Up/Down and PgUp/PgDn walk the actions and then the
tools. The tool table scrolls only enough to keep the selected tool visible.
Enter on a tool opens a scrollable view with its name, full description, and
input and output schemas as two-space-indented JSON. If the tool declares no
output schema, the view says so. Escape returns to the same table selection.
The list follows the published catalog on reconnect and `list_changed` refreshes.
Enable/Disable persist the server-wide
flag through the frontend's config writer. Escape goes back, then closes the
list; it does not accidentally submit the chat prompt. A pending login can
continue while the panel is closed. The browser opens only for a requested
login, and the URL is also displayed for manual use.

The browser's home page offers the same management for the host's servers
([web](web.md)), and more: it edits every option of a server (`enabled`,
`catalog_ttl_seconds`, and the whole `stdio` or `http` block), adds and
removes servers, and edits the section-wide `max_output_bytes`,
`catalog_ttl_seconds` and `featureflags.tools_mcp_only`. A server is
written whole under the config lock and validated as the hub would validate
it before anything is written; only that server's entry changes in the file.
Header and environment values never leave the daemon: the browser sees their
names, and a name it sends back without a value keeps the configured one. A
relative stdio `cwd` stays relative when it is saved unchanged.

Management actions are generation-checked. Reconnect/login create a fresh
revocable generation; removal or disabling invalidates stale UI actions and
late login completions. Auth-required generations do not busy-retry. Runtime
I/O and login work stay outside the render loop. Ordinary tests use recorded
HTTP responses and in-memory transports without sockets. Run the loopback
wire fixture explicitly with `cargo test -p bruh-mcp loopback_sse -- --ignored`.
Live interoperability checks are also explicit runs.
