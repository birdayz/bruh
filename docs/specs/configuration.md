# Managed application configuration

Configuration has two owners: `ConfigHub` accepts complete validated desired
snapshots; the component runtime applies their typed sections. File observation,
YAML decoding and last-known-good validation remain outside core.

Every application config section has a registered owner. Registration declares a
typed selector and one of three contracts:

- **Managed**: the same factory constructs the initial and replacement instance.
  Factory failure, panic or a 30-second preparation deadline preserves the active
  generation and reports a diagnostic.
- **Reconciled**: an existing stateful controller receives a typed section handle
  and owns application and revocation (MCP and SSH computer providers). This is an explicit
  lifecycle delegation, not an implicit permission to ignore updates.
- **Restart required**: changes are diagnosed and do not claim to have been applied.
  Startup selection and provider settings currently use this contract.

Registration is sealed before attachment to the live source. Missing/duplicate
owners are errors; the application schema's section inventory is exhaustive.
Consumers receive managed handles or typed reconciler inputs, not copied startup
settings. Stateless embedders may explicitly construct fixed handles. Pure view
projections have section ownership and value-based publication too; their selectors
and projection functions must be fast, total, and free of I/O.

## Startup provider settings

The compiled provider factories construct a startup registry in CLI/TUI and
web. `providers` groups named instances by implementation kind:

```yaml
providers:
  anthropic:
    account-1:
      api_key: sk-ant-...
    account-2:
      api_key: sk-ant-...
selection:
  provider:
    type: anthropic
    name: account-1
  model: claude-sonnet-4-6
```

Provider identity is a structured `(type, name)` pair throughout core, selection,
sessions, child-agent settings, TUI and web. Serialized identities are objects
with `type` and `name`, never ambiguous strings. CLI flags and display use the
unambiguous `type/name` spelling; parsing requires both parts. Names are nonempty
ASCII letters, digits, underscores or hyphens. The instance identity is distinct from the
implementation's stable wire identity: native replay data stays tagged by the
leaf provider, not the account name. Each instance is constructed independently,
with its own runtime state and quota cache. Its settings select the credential
source; two names using the same key or ambient defaults still use the same
account. Naming an instance does not create or copy a credential.

An omitted kind retains its built-in `default` instance, so an absent or empty
`providers` section keeps the default registry, with identities such as
`{type: anthropic, name: default}`. A configured kind replaces that default instance
with exactly its named instances; an empty map disables it. There are no bare-kind
aliases or implicit first-account selection. A selected
instance that no longer exists is unavailable, not silently replaced by another
account. Unknown kinds, malformed instance maps and invalid settings fail startup.
The old `providers.<kind>.<setting>` shape is not supported.

Providers that call a model API over HTTP accept an `extra_headers` map of header
name to value template, sent on every completion request of that instance. A
template is literal text plus `{conversation_id}`; `{{` and `}}` are literal
braces. `{conversation_id}` is the request's opaque routing id: one per agent and
session, stable across its turns and auxiliary calls, never a path and never part
of the prompt. A header that uses it is omitted on a request without one. Unknown
variables, invalid names or values, and headers the provider sets itself for
authentication or protocol fail startup (`bruh_core::headers::HeaderTemplates`).

Instance settings are opaque to the shared configuration schema and decoded by
the owning provider's typed schema during startup. Null instance settings mean
an empty settings object. Settings reject unknown keys, and explicitly selected
credential/config paths must be absolute. Authentication, supported options,
environment precedence and compatibility details belong in each provider crate's
README, not the shared schema. Named instances are the foundation for future
routing features; this change does not infer quota exhaustion or automatically
switch accounts, and passive quota metadata remains independent of inference.

Provider definitions are restart-only. Editing the section reports a
restart-required diagnostic, not replacement of the active registry or a change
to an in-flight request. Every session and child agent retains its startup
instances until the process restarts.

## Generations

Managed components declare drain or revoke retirement and a cleanup hook. Each
operation pins one generation. Drain keeps old instances alive until their leases
are released; revoke invokes cleanup immediately even with outstanding leases.
Cleanup is awaited by the runtime and cleanup failures are diagnosed. Constructors
must clean up their own partial work on failure/cancellation and yield rather than
block an async executor. `Values` runs pure synchronous constructors on the blocking
pool; timed-out work may finish there, dropping its unused result. Resource-owning
constructors instead implement the factory's cancellation and retirement contract.
A superseded candidate is retired, never published.

A config section is compared by value. Unrelated revisions do not reconstruct an
instance or discard its state. Desired updates may coalesce. Slow construction
runs outside agent/UI execution; an obsolete build cannot overwrite a newer
selection. The final check and publication are serialized with hub acceptance.
A failed replacement remains distinguishable from the active version; identical
failed settings are not retried on unrelated edits. Reverting to the active value
clears that failure without rebuilding.

Reload changes publication, never conversation history. Compaction engines know
nothing about watchers or config updates. The application factory chooses the
engine; both automatic and manual dispatch pin the same managed compactor handle.
A multi-request compaction keeps its engine/output policy until completion or
cancellation. Engine changes discard its private resumable state only when that
generation retires. Retry policy is pinned for an operation, not changed during a
backoff. Palette publication and the TUI's `resize-scrollback` and
`scrollback-items` policy follow the same section change detection through pure
projections. Changing either applies to subsequent resizes and resumes; it does
not itself rewrite the visible transcript.
`palette.turns.user` and `palette.turns.bruh` are ordered `#rrggbb` background
pools, with turn-rotated preferences and a perceptual-distance heuristic to avoid
similar adjacent blocks. Missing pools use frontend defaults; `[]`
disables a role's background. Both choices are pinned for a turn, so publication
changes subsequent human turns, not a half-written answer or displayed history.
See [`markdown.md`](markdown.md) for rendering and replay semantics.

The `agents` section publishes managed admission settings without rebuilding the
session's agent table. Each creation pins the live-agent limit for its operation.
A lower limit preserves existing and restored agents; it only prevents new
admissions until the live count is below the limit.

The `script` section publishes managed source-admission limits, the wall time
deadlines, the interpreter heap, the host-call limit and the model-facing result cap. Each invocation pins its limits before checking source
or admitting interpreter work. Reload does
not interrupt or retarget an in-flight script; existing sessions and their child
agents use the new limits for subsequent invocations. Omitting the section restores
defaults, and invalid settings leave the last accepted snapshot in place.

The `tools` section selects `mode: script` (the default), `mode: minimal`, or
`mode: standard`. Standard honors each source's compatible exposure. With the
shipped tools, minimal advertises only `bash`, `write`, `read`, `edit`, `tasks`
and `script`, while `script` advertises only `script` itself; all other
registered capabilities remain available inside `script`, with the same
admission, permissions and routing. Custom coordinators and executors that
refuse nesting remain direct rather than becoming unreachable.
This is an exposure policy, not the destructive `--only` allow-list. The managed
policy is shared by existing and future child agents, applies to late tool
registration, and changes at the next model-step snapshot in CLI/TUI and
web. Omitting the section restores standard mode; invalid modes retain the last
accepted configuration. Nestable source-nested tools stay nested in non-standard
modes, and the no-coordinator fallback is unchanged. Minimal and script modes
therefore also override a request to advertise MCP tools directly while `script`
is present. The script tool explains built-in bindings, MCP nesting, discovery,
task handles, skill loading and agent orchestration so hiding direct definitions
does not hide how to reach them.

`tools.read_max_bytes` (default 150,000, positive) caps the text one `read`
returns, direct or nested; see [core tools](core-tools.md). It is published with
the exposure policy and taken up at the same next model-step snapshot.

`tools.edit.strategy` (`exact-feedback` by default, or `exact`) chooses `edit`'s
design and `tools.write.existing` (`warn` by default, or `allow`) what `write`
says when it overwrites a mostly unchanged file; see [core
tools](core-tools.md#strategies). Both travel with the exposure policy: the
registry reconfigures those tools, executor and definition, at the next
model-step snapshot ([tools](tools.md#strategies)). An unknown value retains
the last accepted configuration.

`tools.tasks.poll_wait` (120 by default: a positive integer of seconds, or
`off`) is how long a check of running background work is held before it
answers "not ready", and turns on completion notices that carry results; `off`
answers checks at once and notices only name the task ([core
tools](core-tools.md#held-polls)). It travels with the exposure policy like
`tools.edit`: the `tasks` and `script` definitions change at the next
model-step snapshot.

`tools.edit.lenient` (`true` by default) makes `edit` apply mistakes with
one meaning (a no-op edit, an `old` re-indented as a whole) and `script`
accept `edit(path, [old, new])` and name the files a failed script had already
changed ([core tools](core-tools.md#lenient-edits)). It travels with the edit
strategy and takes effect at the same next model-step snapshot.

`tools.results.stub` (default `{after_steps: 10, min_bytes: 4096,
batch_tokens: 20000}`, `on` for the default, or `off`) sends old, large tool
results as one-line stubs naming a file with the full text; see
[context](context.md#old-tool-results). It travels with the exposure policy and
applies from the next model step. `after_steps` and `min_bytes` must be
positive.

The `featureflags` section holds boolean switches for behaviour being rolled
out; an unknown flag is a validation error, not silently ignored. Each flag has
one consumer. `tools_mcp_only` (default `true`) selects MCP tool exposure; the
section is a pure projection delivered to the MCP reconciler, which applies a
change to running servers without reconnecting them (see [MCP](mcp.md)).

## Application wiring

CLI/TUI and web use the file-backed validated hub. Each agent owns its own
managed compactor generations; separate sessions never share resumable checkpoints.
Headless frontends explicitly declare unused UI/computer settings rather than
silently claiming to apply them.

The runtime's settle barrier covers managed publication, pure projections, and
typed delivery. Delegated controllers have their own readiness barriers; delivery
alone does not claim their external resources are ready.

Diagnostics include source load/validation failures and are frontend-owned.
Terminal UI notifications go through its renderer,
never direct stderr writes while the terminal is in raw mode.

The file loader relies on inotify on the file's parent directory. Its observer
sleeps until inotify reports an entry or the loader closes, which wakes it at
once: an unchanged file costs no wakeups. While that directory does not exist,
it watches the nearest existing ancestor for the next path component instead,
and descends as directories appear; when the directory is deleted, moved or
unmounted, it climbs back the same way. Each re-watch invalidates, since the
file may have come or gone with its directory. Only where inotify itself is
unavailable does it report a degradation and compare the file's signature every
5 s instead.

Application shutdown closes resource controllers, then managed runtimes, then the
hub and loader. Invalid files preserve the last accepted snapshot. Deletion uses
the loader's default config. Tests use memory/file fixtures and scripted factories;
no live provider requests are required.
