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
  and owns application and revocation (MCP, SSH computer providers, and model
  provider instances). This is an explicit lifecycle delegation, not an
  implicit permission to ignore updates.
- **Restart required**: changes are diagnosed and do not claim to have been applied.
  Startup selection currently uses this contract until
  [setup](setup.md#what-else-is-written) saves one on this host; new conversations
  then follow local setup and embedded picker saves, not external edits.

Registration is sealed before attachment to the live source. Missing/duplicate
owners are errors; the application schema's section inventory is exhaustive.
Consumers receive managed handles or typed reconciler inputs, not copied startup
settings. Stateless embedders may explicitly construct fixed handles. Pure view
projections have section ownership and value-based publication too; their selectors
and projection functions must be fast, total, and free of I/O.

## Provider settings

The compiled provider factories construct the process's provider registry at
startup, and it is reconciled on reload (below). `providers` groups named
instances by implementation kind:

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
account. Unknown kinds, malformed instance maps and invalid settings fail startup,
and are rejected without effect when they arrive by reload.
The old `providers.<kind>.<setting>` shape is not supported.

Providers that call a model API over HTTP accept an `extra_headers` map of header
name to value template, sent on every completion request of that instance. A
template is literal text plus `{conversation_id}`; `{{` and `}}` are literal
braces. `{conversation_id}` is the request's opaque routing id: one per agent and
session, stable across its turns and auxiliary calls, never a path and never part
of the prompt. A header that uses it is omitted on a request without one. A provider
with an `api_key_command` setting also offers `{api_key}`, the command's output: the
command and a header that uses it require each other, and such a value is treated as
a secret. Unknown variables, invalid names or values, and headers the provider sets
itself for authentication or protocol fail startup
(`bruh_core::headers::HeaderTemplates`).

Every instance of every kind also accepts `max_request_bytes`, a positive integer:
the encoded request size that whatever stands in front of the provider, such as a
gateway, accepts. It is written beside the kind's own settings and lowers the
provider's own byte limit, never raises it; compaction and image fitting stay
under the result.

Where a provider exposes an output token limit, configure it under
`providers.<kind>.<name>`; it is not a shared setting. See the owning provider's
README for the key, default, and how the model limit constrains it.

The remaining instance settings are opaque to the shared configuration schema and
decoded by the owning provider's typed schema during startup. Null instance settings mean
an empty settings object. Settings reject unknown keys, and explicitly selected
credential/config paths must be absolute. Authentication, supported options,
environment precedence and compatibility details belong in each provider crate's
README, not the shared schema. Named instances are the foundation for future
routing features; this change does not infer quota exhaustion or automatically
switch accounts, and passive quota metadata remains independent of inference.

Provider definitions are reconciled live. One reconciler per process (the
daemon, the [embedded host](daemon.md#the-embedded-host) of an interactive
terminal, or the plain line reader) owns the registry; every conversation, model
picker (Ctrl-P, the web UI's model selector), child-agent factory, resume and
fork shares it, and a session's own components only acknowledge the section.
Throughout, the section is taken with the keys [setup](setup.md#where-a-key-is-stored)
stored put into it, which the process reads when it starts. A key it saves itself
it has at once, and that asks for a pass like an accepted edit. An existing
server that declares a setup key keeps its active settings across an address
change until the local setup that made it supplies the matching key or its
absence. Other moves require a restart; the host reports this rather than
using a half-written pair.
An accepted edit builds the next set of instances off the async executor: an
instance whose settings are unchanged keeps its handle (its clients, quota cache
and sign-in state), an added or changed one is constructed, a removed one leaves
the registry. Publication orders the settings plugins decode and the sign-in
bindings before the registry, so an instance anyone can find already has both;
only the reconciler publishes, so a build abandoned at the deadline that finishes
later changes nothing. A factory error, panic or the 30-second deadline keeps
the whole active registry and reports one diagnostic; identical failed settings
are not retried on unrelated edits. A build the hub has overtaken is not
published: the reconciler checks the section and swaps the active registry
under the hub's acceptance lock
([`Bruh.Config.Providers.publish_only_current`](../../proofs/Bruh/Config/Providers.lean)).
If the section changed, it discards the build
and reconciles the latest section instead. Once the reconciler has seen the
effective section (the hub's providers with stored keys and any pending server
moves held back as above) and is not building, the registry is built from that
section, or exactly that section is recorded as failed and the
previous instances remain
([`Bruh.Config.Providers.quiescent_converged`](../../proofs/Bruh/Config/Providers.lean),
[`Bruh.Config.Providers.failed_build_keeps_applied`](../../proofs/Bruh/Config/Providers.lean)).
The model keeps the section's value, the build in flight and the remembered
failure, nothing of what an instance is.

Reload changes what later selections find, never an operation in flight. A
running conversation keeps the instance it holds until it selects one again; a
new conversation, child agent, resume or fork resolves its instance at that
moment. A removed instance stays usable by whoever holds it and is unavailable
to everything else. A terminal's provider list is a cache of its host's,
re-listed with every readiness refresh, so an open picker adds instances
configured since it was opened.

## Mode-specific settings

Settings for one execution mode, tool, or policy belong under that mode, tool,
or policy. Overrides use the same sub-structs as the section they override.
The already published `tui.theme` and `tui.colors` paths are retained for
compatibility even though only full-screen terminals use them. New mode-only
settings belong in a mode-specific block.
`script.execution.foreground.wall_time_ms` is the foreground default, not a
ceiling on a request for more time. `script.execution.background.wall_time_ms`
is the task maximum (also the background default). Both default to 24 h.
A foreground script without `timeout_ms` gets the smaller of the two; an explicit
positive `timeout_ms` replaces the default up to the maximum. A handoff never
resets the clock. These paths preserve existing configuration files;
the other script limits are shared. `tools.read.max_bytes` belongs to `read`,
and `tools.one_shot.background_wait_secs` applies only to one-shot runs.
`retry.backoff.initial_ms` and `retry.backoff.max_ms` configure local exponential
backoff; `retry.max_retries` also governs retries that follow provider advice.
`speech.capture.terminal.source` selects the terminal microphone; browser
capture never uses it. Omitted settings keep their defaults. The old flat keys
are errors, and the configuration loader reports where to move them.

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
nothing about watchers or config updates. The `compaction` section is published
as one managed value: the triggers, the strategy settings and their overrides,
and the strategy selector. The engine kind and summary output policy are
resolved from the selected strategy for the provider and model.
Automatic and manual dispatch pin that value once per operation, so the trigger
that decides and the engine kind, strategies and output policy that compact come
from one generation, and a multi-request compaction keeps them until it
completes or is cancelled.

The engine is not part of the managed value. Each agent owns its engine, built
for the engine kind and output policy it last pinned. Agents never share an
engine: one agent's compaction neither waits for another's nor touches its
resumable state. An agent replaces its engine, and with it the engine's private
resumable state, only when the engine kind or the output policy it pins differs
from the one its engine was built for. It does so when it next starts a
compaction, never during one. A config change that leaves the resolved output
policy and engine kind unchanged does not replace the engine or reset its
checkpoint. On retry, the chunked engine reuses completed
fragments only if the new operation still summarizes in fragments and the
transcript begins with the completed prefix.

Retry policy is pinned for an operation, not changed during a backoff. The
terminal reads the palette, `tui.renderer`, `resize-scrollback`, `scrollback-items`
and the full-screen `theme` and `colors` at startup. A change applies to the
next terminal (RFC 0037, stage 2). Their sections are still owned here,
so an edit to them is accepted, not reported as needing a restart.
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
web. Omitting the section restores script mode; invalid modes retain the last
accepted configuration. Nestable source-nested tools stay nested in non-standard
modes, and the no-coordinator fallback is unchanged. Minimal and script modes
therefore also override a request to advertise MCP tools directly while `script`
is present. The script tool explains built-in bindings, MCP nesting, discovery,
task handles, skill loading and agent orchestration so hiding direct definitions
does not hide how to reach them.

`tools.one_shot.background_wait_secs` optionally bounds how long a one-shot
run waits, once the model is idle, for its own background tasks to report back
([lifecycle](lifecycle.md)). Omitted or null (the default) means no deadline;
`0` stops them at the final answer.

`tools.read.max_bytes` (default 150,000, positive) caps the text one `read`
returns, direct or nested; see [core tools](core-tools.md). It is published with
the exposure policy and taken up at the same next model-step snapshot. It is
part of the catalog snapshot: a read uses the cap of the snapshot its call was
routed through.

`tools.edit.strategy` (`exact-feedback` by default, or `exact`) chooses `edit`'s
design and `tools.write.existing` (`warn` by default, or `allow`) what `write`
says when it overwrites a mostly unchanged file; see [core
tools](core-tools.md#strategies). Both travel with the exposure policy: the
registry reconfigures those tools, executor and definition, at the next
model-step snapshot ([tools](tools.md#strategies)). An unknown value retains
the last accepted configuration.

`tools.script.text` (`on`/`off` or a boolean, `on` by default) gives
`script` its `text` parameter; `tools.script.text: off` opts out (see
[scripting](scripting.md#text-blocks)). Only the opt-out is saved. It travels
the same way.

`prompt.integrity` (`on`/`off` or a boolean, `off` by default) adds the
integrity paragraph to the system prompt ([context](context.md#prompt-shape)).
The system prompt is composed when a session starts, so a change to `prompt`
requires a restart.

`scratchpad.dir` (unset by default) is the directory holding every session's
scratchpad in place of `~/.bruh/scratch`, absolute or starting with `~/`
([scratchpad](scratchpad.md)). Its parent must exist. The host reads the directory at startup. Even new conversations and child
agents use that same directory until the host restarts. Changing the setting
does not move existing roots.

`skills.claude` chooses which Claude Code skill folders are discovered
([skills](plugins.md#skills-reference-plugin)). `skills.claude.project` (`on`
by default) discovers `.claude/skills` from the working directory up to the
repository root; `skills.claude.home` (`off` by default) adds
`~/.claude/skills`. Both are `on`/`off` or a boolean, and only a change from
the defaults is saved. Skills are discovered when a session starts, so a change
to `skills` requires a restart.

The `featureflags` section holds boolean switches for behaviour being rolled
out; an unknown flag is a validation error, not silently ignored. Each flag has
one consumer. `tools_mcp_only` (default `true`) selects MCP tool exposure; the
section is a pure projection delivered to the MCP reconciler, which applies a
change to running servers without reconnecting them (see [MCP](mcp.md)).

## Guarantees

These are proved for abstract models of the code in
[`proofs/Bruh/Config/`](../../proofs/Bruh/Config.lean). A model keeps one
section's value, the steps that read or change it and the lock that makes each
step atomic. It hides YAML decoding, the file observers and whatever a component
does with its settings, and it assumes the loader reports an invalidation after
every change of its source.

**Acceptance.** The accepted snapshot has always loaded and passed validation
([`Bruh.Config.Hub.current_always_valid`](../../proofs/Bruh/Config/Hub.lean)). A
candidate that fails either changes neither the accepted value nor its revision
([`Bruh.Config.Hub.rejected_candidate_is_noop`](../../proofs/Bruh/Config/Hub.lean)),
and a revision changes exactly when the accepted value does
([`Bruh.Config.Hub.revision_tracks_value`](../../proofs/Bruh/Config/Hub.lean)).

**Convergence.** When the hub is at rest, with no load in flight and no
invalidation queued, the last content it examined is the source's present
content, and if that content is valid it is the accepted snapshot
([`Bruh.Config.Hub.quiescent_matches_source`](../../proofs/Bruh/Config/Hub.lean)).
With no further writes the hub comes to rest within nine of its own steps
([`Bruh.Config.Hub.driver_rank_decreases`](../../proofs/Bruh/Config/Hub.lean),
[`Bruh.Config.Hub.quiescent_or_enabled`](../../proofs/Bruh/Config/Hub.lean)).

**Settle.** `ConfigHandle::settle` returns only after a read of the source that
began after the hub received the request, so every write completed before the
call has been accepted or rejected
([`Bruh.Config.Hub.settle_is_causal`](../../proofs/Bruh/Config/Hub.lean)).
`Runtime::settle` returning `Ok` for revision `r` means each managed handle
holds a generation built from its section in an accepted revision no older than
`r`
([`Bruh.Config.Runtime.settle_sound`](../../proofs/Bruh/Config/Runtime.lean)).

**Publication.** A managed handle only receives a generation built from its
section in the hub's current snapshot at the instant of the swap: an obsolete
build is never published
([`Bruh.Config.Runtime.publish_only_current`](../../proofs/Bruh/Config/Runtime.lean)).
A failed construction leaves the handle as it was
([`Bruh.Config.Runtime.failure_keeps_generation`](../../proofs/Bruh/Config/Runtime.lean)).
Settings that failed are not built again until the section changes
([`Bruh.Config.Runtime.same_settings_not_rebuilt`](../../proofs/Bruh/Config/Runtime.lean)),
and returning to the active settings clears the failure without a build
([`Bruh.Config.Runtime.revert_clears_failure`](../../proofs/Bruh/Config/Runtime.lean)).
At rest the handle reflects the latest accepted section, or exactly that section
is recorded as failed
([`Bruh.Config.Runtime.quiescent_current`](../../proofs/Bruh/Config/Runtime.lean));
the runtime comes to rest within seven of its own steps
([`Bruh.Config.Runtime.task_run_bounded`](../../proofs/Bruh/Config/Runtime.lean),
[`Bruh.Config.Runtime.quiescent_or_enabled`](../../proofs/Bruh/Config/Runtime.lean)).

**Leases.** `pin` returns the generation current at that instant, and a lease
refers to that generation until it is dropped
([`Bruh.Config.Managed.pin_gets_current`](../../proofs/Bruh/Config/Managed.lean),
[`Bruh.Config.Managed.lease_generation_stable`](../../proofs/Bruh/Config/Managed.lean)).
The lease counter equals the number of live leases
([`Bruh.Config.Managed.lease_count_exact`](../../proofs/Bruh/Config/Managed.lean)),
and a retired generation gains none
([`Bruh.Config.Managed.no_new_lease_on_retired`](../../proofs/Bruh/Config/Managed.lean)).
Under drain retirement the cleanup hook never runs while a lease exists and runs
at most once
([`Bruh.Config.Managed.drain_no_use_after_cleanup`](../../proofs/Bruh/Config/Managed.lean),
[`Bruh.Config.Managed.cleanup_at_most_once`](../../proofs/Bruh/Config/Managed.lean)).
Under revoke retirement it may run with leases outstanding
([`Bruh.Config.Managed.revoke_use_after_cleanup_reachable`](../../proofs/Bruh/Config/Managed.lean)):
such a component fences its own use.

**Release.** Every generation is the current one or has been retired
([`Bruh.Config.Managed.generation_accounted`](../../proofs/Bruh/Config/Managed.lean)).
If every lease is eventually dropped, every retired generation is eventually
cleaned up, and after close every generation is
([`Bruh.Config.Managed.Exec.retired_eventually_cleaned`](../../proofs/Bruh/Config/Managed.lean),
[`Bruh.Config.Managed.Exec.closed_all_eventually_cleaned`](../../proofs/Bruh/Config/Managed.lean)).
The wait for the last lease cannot miss its wakeup
([`Bruh.Config.Drained.no_lost_wakeup`](../../proofs/Bruh/Config/Drained.lean),
[`Bruh.Config.Drained.rank_decreases`](../../proofs/Bruh/Config/Drained.lean)).
Closing a runtime therefore returns only once every lease on a drain-retired
component has been dropped; a revoke-retired one is cleaned up at once.

**Writers.** bruh's own edits of the configuration file take an advisory lock,
read the file at the write point and replace it by rename. An edit made under
the lock applies to the content at that moment, so concurrent edits by bruh
serialize and none is lost, and a refused edit writes nothing
([`Bruh.Config.Writers.locked_edit_applies_to_latest`](../../proofs/Bruh/Config/Writers.lean),
[`Bruh.Config.Writers.refused_edit_is_noop`](../../proofs/Bruh/Config/Writers.lean)).
The lock does not bind other programs: a save by an editor between a writer's
read and its rename is overwritten
([`Bruh.Config.Writers.external_edit_can_be_lost`](../../proofs/Bruh/Config/Writers.lean)).

**Not guaranteed.** Sections are applied independently: two handles pinned by
one operation may come from different accepted revisions, and a snapshot whose
construction fails in one section is applied in the others.

## Application wiring

CLI/TUI and web use the file-backed validated hub. The agents of a conversation
share its managed `compaction` value and each owns its engine. Separate agents,
and separate sessions, never share an engine or a resumable checkpoint.
Headless frontends explicitly declare unused UI/computer settings rather than
silently claiming to apply them.

The runtime's settle barrier covers managed publication, pure projections, and
typed delivery. Delegated controllers have their own readiness barriers; delivery
alone does not claim their external resources are ready.

Diagnostics include source load/validation failures and are frontend-owned.
Terminal UI notifications go through its renderer,
never direct stderr writes while the terminal is in raw mode.

On Linux the file loader relies on inotify on the file's parent directory. Its observer
sleeps until inotify reports an entry or the loader closes, which wakes it at
once: an unchanged file costs no wakeups. While that directory does not exist,
it watches the nearest existing ancestor for the next path component instead,
and descends as directories appear; when the directory is deleted, moved or
unmounted, it climbs back the same way. Each re-watch invalidates, since the
file may have come or gone with its directory. Only where inotify itself is
unavailable does it report a degradation and compare the file's signature every
5 s instead.

On macOS the observer uses kqueue: it watches the parent directory (entries
coming and going) and the file itself (writes in place), reopening both after
every wakeup, and compares the file's signature on each event. kqueue cannot
watch a missing directory's ancestors for the next component, so while the
directory is missing, and as a safety net otherwise, it also compares every 5 s.

Application shutdown closes resource controllers, then managed runtimes, then the
hub and loader. Invalid files preserve the last accepted snapshot. Deletion uses
the loader's default config. Tests use memory/file fixtures and scripted factories;
no live provider requests are required.
