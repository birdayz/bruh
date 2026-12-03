# RFC 0009 — Reactive application configuration

**Status:** draft, partially implemented. `bruh-config` provides the generic
loader/hub, memory and file loaders, the shared schema, and revisioned snapshots;
[managed components](../specs/configuration.md) now own compaction, retry and palette
updates, with typed lifecycle delegation for MCP and computers. Startup selection
and reserved provider definitions have explicit restart-required ownership. Full
post-tool application barriers and reactive provider/selection changes remain
future work.

This RFC makes configuration a live desired-state source. Editing the config
from another editor, from a bruh file tool, or through a future GUI takes effect
in the running process. A file watcher is one implementation of a generic
loader contract; neither the agent nor the rest of core learns about paths,
YAML, inotify, or keypresses.

Builds on [RFC 0007](0007-reactive-tools.md): configuration changes publish new
policy and source state, while each model step and each returned tool call still
use an immutable pinned snapshot.

---

## Why

A startup-only config creates two bad control planes:

1. the file says what should exist;
2. the running process keeps whatever happened to exist when it started.

That is especially wrong for MCP. Adding a server should start it and publish
its tools. Removing one should revoke its tools and stop its process. Changing
its command, arguments, environment, or working directory should replace that
exact server generation. Requiring a restart makes configuration look
declarative while behaving like a one-shot script.

The same split would spread to configured providers, tool policy, plugins, and
UI preferences if each feature added its own watcher. It would also put file
semantics in core and force a future GUI or control plane to impersonate a file.

The desired property is:

> The application continuously reconciles its latest valid effective
> configuration. Every model step pins the newest safely applied state; work
> already in flight keeps the snapshot that started it.

“Live” does not mean mutating an HTTP request already on the wire, changing the
executor underneath a returned tool call, or letting a malformed half-written
file remove every tool. It means changes are publication-driven, observed while
idle and while turns run, and applied at an explicit boundary for each kind of
state.

## Decision

There are four separate pieces:

```text
ConfigLoader<Config>       source-specific read + invalidations
        │
        ▼
ConfigHub                  validate, overlay, revision, last-known-good
        │
        ▼
EffectiveConfigSnapshot    immutable desired state
        │
        ▼
reconcilers                providers, MCP, tool policy, agent selection, UI
```

The loader reports what the source currently says. The hub decides whether a
candidate is valid and publishes complete immutable snapshots. Reconcilers own
resources and move actual state toward the snapshot. Core pins the resulting
provider, tool catalog, and policy at model-step boundaries.

No component receives field-level mutation callbacks. Every value crossing the
configuration boundary is a complete current value. Absence means removal.
Intermediate file events and intermediate configurations are not work that must
be replayed.

## One user-facing configuration

The default source is `~/.bruh/config.yaml`. MCP does not get a second TOML file
or a separate `--mcp-config` control plane:

```yaml
version: 1

selection:
  provider: {type: anthropic, name: default}
  model: claude-sonnet-5-5
  effort: high

providers: {}

mcp:
  files:
    stdio:
      command: npx
      args:
        - -y
        - "@modelcontextprotocol/server-filesystem"
        - .
      cwd: .
      env:
        FILESYSTEM_MODE: readonly

  github:
    stdio:
      command: /opt/mcp/github-server
      args: []
```

`mcp` is a map keyed by stable user-chosen server ID. An absent or empty `mcp`
map means no MCP servers. Renaming a key is one removal and one addition; names
are identity, not labels.

The command is executed directly and `args` are literal argv. There is no shell
or interpolation. Relative `cwd` values are resolved against the directory of
the source that supplied the configuration. The default file loader therefore
resolves them against `~/.bruh`, not against the project that happens to be
running. A non-file loader must supply an explicit base directory or reject
relative paths; it may not silently reinterpret them against process cwd.

The schema remains versioned and denies unknown fields. A typo is a rejected
candidate, not an ignored setting. Environment values and other future secrets
are never copied into diagnostics or equality diffs.

## Generic loader contract

A loader has two operations: read the complete current value, and announce that
the value may have changed. The interface is source-neutral:

```rust
#[async_trait]
pub trait ConfigLoader<C>: Send + Sync + 'static {
    /// A point-in-time complete value and an opaque source version.
    async fn load(&self) -> Result<Loaded<C>, LoadError>;

    /// Invalidation edges. An edge carries no patch and may be coalesced.
    fn changes(&self) -> BoxStream<'static, LoaderEvent>;
}

pub struct Loaded<C> {
    pub source_version: SourceVersion,
    pub value: C,
    pub origin: ConfigOrigin,
}

pub enum LoaderEvent {
    Invalidated,
    Degraded(LoaderDiagnostic),
}
```

The exact Rust spelling may change; these properties may not:

- `load` returns a complete typed value, never a field patch;
- an invalidation is only a reason to call `load` again;
- invalidations are level-triggered in effect: losing or coalescing ten edges
  cannot lose the latest value;
- `source_version` is opaque and only supports equality, not arithmetic;
- source failure is recoverable and does not terminate the stream;
- the loader has no callback into `Agent` and does not apply configuration;
- no path, file notification type, YAML byte range, or OS watcher handle crosses
  this interface.

A memory loader can keep the latest `Config` behind a watch channel. A GUI
loader can publish a validated form value. A remote control plane can return its
latest revision. All satisfy the same contract without pretending to be files.

The loader is generic over the typed value rather than hard-coded to bruh's
schema so tests and future nested configuration domains can use the same
primitive. The production `bruh-config` crate instantiates it with the
application `Config`.

### Reads are authoritative; notifications are hints

A watch event can be duplicated, delayed, or coalesced. It cannot be the value.
The driver responds to any event by reading once, and reads again if another
invalidation arrived while the first read was in flight:

```text
dirty = true
while dirty:
    dirty = false
    candidate = loader.load()
    validate and maybe publish candidate
```

This is the same no-lost-invalidation shape as reactive MCP tool catalogs. A
slow read never queues an unbounded list of filesystem events.

The hub also exposes a bounded `settle()` operation. It asks the loader for its
current value, applies it if new, and waits until safety-critical reconcilers
have acknowledged the resulting application revision. Reactive notifications
are the normal path; `settle` is the causal barrier used after a tool batch, so
an `edit` or `write` of the config cannot race the immediately following model
step. For a file loader the cheap unchanged path compares its file identity and
content fingerprint before parsing again.

`settle` is generic loader behavior, not a filesystem special case. A pushed
loader answers from its current value. An application revision is settled when
revocations are published and generation-fenced, step settings/policy are
published, and every addition has either become ready or completed its first
bounded attempt as degraded. Reaping removed processes may continue afterward;
it cannot restore their authority. Thus a successful MCP addition can appear in
the immediately following step, while a broken one is truthfully absent instead
of blocking forever.

The barrier is bounded: a dead control plane may produce a degraded diagnostic,
but may not wedge every future model request.

## ConfigHub: validation and last-known-good state

`ConfigHub<C>` owns one loader task and publishes immutable snapshots:

```rust
pub struct ConfigSnapshot<C> {
    pub revision: u64,
    pub source_version: SourceVersion,
    pub value: Arc<C>,
}

pub struct ConfigHandle<C> {
    // current(), subscribe(), settle(), diagnostics()
}
```

There are two revisions on purpose. `source_version` belongs to the loader and
may be a file fingerprint or remote ETag. `revision` belongs to this process and
increases only when a distinct effective configuration is accepted. Consumers
compare application revisions and never infer order from an opaque source
version.

Validation has three stages:

1. **Load/schema validation** lets the source adapter decode one complete typed
   value. For the file loader this parses YAML, checks its version and unknown
   fields, and returns `LoadError` rather than a partial `Config`.
2. **Hub semantic validation** checks IDs, resolved paths, and cross-field
   invariants, then applies defaults and fixed overlays. Failure rejects the
   whole candidate.
3. **Runtime reconciliation** applies a valid desired state to independent
   resources. One MCP process failing to start degrades that server; it does not
   make the document malformed or roll unrelated servers back.

A malformed read, unsupported version, unknown field, or invalid server ID
leaves the last accepted effective snapshot current. It emits a bounded,
frontend-neutral diagnostic. In particular, a transient truncate-and-rewrite
must never look like `mcp: {}` and tear down every server.

A valid candidate equal to the current effective value is a no-op. It creates no
new application revision, restarts no process, and prevents bruh's own atomic
selection write from feeding back into an apply loop.

No accepted snapshot is mutated. A lagging consumer skips directly to the
newest one through a watch channel; intermediate desired states are not durable
work. Diagnostics use a separate bounded event stream because rejected
candidates are facts worth displaying even though they never become current
configuration.

## FileLoader is one implementation

The default `FileLoader` owns all filesystem behavior outside core:

- watch the parent directory, not the config inode, because bruh and many
  editors save by rename;
- treat create, remove, rename, metadata, and write events as invalidations;
- coalesce bursts and read the complete file after a short quiescence window;
- bound file size before allocation and YAML nesting during parsing;
- fingerprint contents, not merely mtime, because timestamps can repeat;
- retry a read that races rename or replacement;
- periodically re-arm or verify the watch after watcher overflow/failure;
- emit watcher degradation without discarding the last good value;
- shut its watcher task down explicitly and await it.

A missing file at initial load is the version-1 default. A file that remains
missing after a settled runtime invalidation is also the default, so deliberate
deletion removes configured MCPs and providers. The rename retry/quiescence rule
prevents the tiny gap in an atomic replacement from being published as a
removal.

Bruh writes the file as it does today: serialize a complete value to a sibling,
flush and sync it, atomically rename, then where supported sync the parent
directory. External writers are encouraged to do the same, but correctness does
not depend on them doing so: malformed intermediate states retain last-known-good
configuration.

A file event is not inserted into conversation history and does not wake the
model. It wakes the configuration driver and frontends interested in status.

## Effective configuration and fixed overlays

Command-line flags are a fixed overlay for that process. For example,
`--provider anthropic/default` pins the effective provider against later file edits unless
the user explicitly chooses another provider through the running frontend. It
does not stop the file snapshot from updating, and it does not rewrite the file.
Frontends can show that a changed field is shadowed by a command-line or live
session override.

The layering is deterministic:

```text
loader value -> schema defaults -> process CLI overlay
             -> explicit live session choices -> EffectiveConfig
```

A picker action is a new explicit process-local choice and therefore outranks
the invocation's initial CLI value. It is also persisted through the loader's
writer when available, but its immediate runtime effect does not depend on a
filesystem round trip. This session layer contains only fields a user actively
changed; it is not a second copy of the whole config.

There is no environment-variable layer that changes while running. Environment
variables used to locate the config or establish process credentials are read
when the corresponding loader/resource is constructed. A future live secret
provider must be an explicit loader or reconciler, not repeated ambient reads.

Every new setting must declare one application class:

- **Live:** apply as soon as its reconciler sees the snapshot.
- **Step-boundary:** publish immediately, pin for the current provider/tool step,
  and use the new value for the next one.
- **Startup-only:** reject a runtime change with a visible diagnostic, rather
  than accepting it and silently doing nothing.

“Everything is reactive” means there is one publication and reconciliation
model throughout the app. It does not mean a terminal mode or session-log path
can safely change halfway through a write.

## Reconciliation is desired state, not callbacks

Each subsystem watches the effective snapshot and derives its own complete
section. A reconciler records the last revision it applied. On revision `N`, it
diffs desired state against the resources it owns, performs removals before
additions where authority is involved, and reports one of:

```rust
pub enum ApplyState {
    Applying,
    Ready,
    Degraded { summary: String },
    Rejected { summary: String },
}
```

These statuses are associated with application revision and component ID. They
are not `Item`s and do not become fake user messages.

Application of one snapshot is not a global transaction across subprocesses,
network clients, and a TUI. The desired value changes atomically; actual
resources converge independently. The UI can therefore truthfully show “config
42; MCP files restarting” instead of claiming a rollback that did not happen.

Reconcilers must be generation-fenced. Every async start carries
`(application_revision, component_id, generation)`. Before publishing a tool,
provider, or status, completion checks that this generation is still desired.
A slow server started by revision 40 cannot resurrect itself after revision 41
removed it.

When revisions arrive faster than reconciliation:

1. apply safety removals from the newest revision immediately;
2. cancel obsolete setup work where possible;
3. skip intermediate additions and converge on the newest complete value;
4. await cleanup in the background without allowing stale publication.

This latest-state rule is bounded and deterministic. Config revisions are not a
job queue.

## Core boundary and pinning

Core does not own a `PathBuf` or `Config`. It gains two generic seams.

First, state that can change is represented by immutable snapshots. RFC 0007
already does this for tools. Provider selection and step policy use the same
shape: the next model step pins an `Arc` containing the provider instance,
model, effort, tool catalog, and applicable request policy. The request and all
calls returned by it use that pin until settled.

This requires an `Agent` ownership change. Provider/model/effort cannot remain
values that only an idle caller with `&mut Agent` may replace: `Agent::run` owns
that borrow for the whole turn. The agent instead holds a shared, revisioned
step-settings source. The config reconciler publishes a complete valid
selection into it; `Agent::drive` clones it after barriers settle and before it
constructs each request. Interactive picker changes go through the same
step-settings publisher as explicit live session choices, and persistence writes
the loader's desired config rather than mutating `Agent` behind the reconciler.
A missing selected provider publishes a blocked selection state, not a null
pointer or silent fallback.

Second, the agent accepts host-owned step barriers:

```rust
#[async_trait]
pub trait StepBarrier: Send + Sync {
    async fn settle(&self);
}
```

Immediately before pinning a new model step, `Agent` awaits each registered
bounded barrier. `ConfigHandle::settle` is one such barrier. This closes the
important self-edit race:

```text
model calls edit(~/.bruh/config.yaml)
edit closes/renames the file and returns
current tool batch finishes
configuration barrier observes and reconciles that value
next model step pins the resulting provider/tools/policy
```

The barrier does not let configuration mutate the completed tool batch, cancel
a provider request already on the wire, or reroute calls from an old catalog.
It only makes “the next step” an honest boundary. Barrier failure is reported as
control-plane degradation and uses the last safely applied state; it is not a
tool `Err` and does not silently abort the turn.

The application host exposes frontend-neutral configuration/application status
alongside core's agent `Event` stream. Concrete `Config` and MCP lifecycle types
do not move into `bruh-core`. Core still prints nothing, and neither does the
config runtime. A frontend may redraw while idle, but a configuration change
alone does not enqueue model input or spend tokens.

## MCP reconciliation

RFC 0008's MCP supervisor is the acceptance case. Let `old` be the running map
and `new` the complete `mcp` map from the effective snapshot.

### Add

For every ID only in `new`:

1. reserve generation `(id, config revision)` and an empty reactive tool source;
2. launch the configured process without a shell;
3. negotiate, subscribe, and fetch the complete tool list;
4. if the generation is still desired, publish the complete namespaced set;
5. report ready, or degraded and schedule bounded retry.

A failed addition leaves that server configured but unavailable. The app stays
running so fixing the config can repair it live. This replaces RFC 0008's
startup fail-fast rule, which is incompatible with a recoverable desired-state
control plane.

### Remove

For every ID only in `old`:

1. immediately close its tool-source registration, removing its names from the
   current aggregate catalog;
2. mark the actor generation undesired so no late discovery can republish;
3. stop accepting calls and fail pending ones as ordinary tool-failure data;
4. perform the bounded graceful/terminate/kill/reap sequence;
5. report closed when cleanup finishes.

Removal is a revocation, so publication does not wait for graceful process
shutdown. A provider response pinned before removal may still contain one of the
old names; its pinned executor returns “MCP server removed/reconfigured” rather
than being rerouted to another server.

### Modify

Any change to command, argv, cwd, environment, limits, or future authority is a
new generation of the same configured ID. It is **remove then add**, not a
mutation of the process actor and not a blue/green overlap:

1. revoke the old source and fence its generation;
2. begin old-process shutdown;
3. launch the replacement generation;
4. publish only after the replacement has a complete accepted list.

There may be a short interval with no tools from that server. This is preferable
to keeping an old process with revoked environment or authority alive until its
replacement happens to become ready. Old cleanup and new initialization may
overlap after revocation, but their tool sources may not.

An equal per-server value does nothing. Renaming is remove plus add. Removing
all MCPs is the same algorithm over an empty map; there is no special reset path.

### Rapid changes and stale actors

Actor messages and tool bindings carry server generation. The supervisor checks
it on every publication and status transition. A stale actor can finish cleanup
or answer an already pinned call, but it cannot:

- put its tools back into the live catalog;
- overwrite the status of the replacement;
- consume a request intended for the replacement;
- schedule a restart after its config was removed.

Restart backoff belongs to one desired generation. Editing that server resets
backoff by creating a new generation; editing an unrelated server does not.

## Other reactive domains

The infrastructure is application-wide even though MCP proves it first.

| Domain | Apply boundary | Rule |
|---|---|---|
| persisted provider/model/effort selection | next model step | in-flight request keeps its provider pin; CLI overlay may shadow file |
| configured provider definitions | live resource, next-step visibility | add/update/remove generation-fenced instances; never swap an in-flight request |
| MCP server map | live revocation/setup, next-step tool visibility | reconcile as above |
| tool allowlist/source grants | next catalog publication and next step | persistent transform; removal cannot be bypassed by later source refresh |
| plugin definitions | live resource, next-step visibility | same source lifetime and generation fencing as MCP |
| display-only preferences | next frontend frame | no agent mutation and no conversation item |
| session log destination and frontend mode | startup-only initially | reject live change visibly |

If the selected provider disappears or its definition becomes invalid, the
current request may finish, but no new request is sent through an unconfigured
provider. The agent becomes config-blocked and the frontend names the missing
selection. It does not silently choose a default, because that can change cost,
authority, and wire semantics. Restoring or selecting a valid provider unblocks
the same running session.

A model/effort change while a request is in flight applies to the next request
and reports the usual cache-cold transition. It never changes history or the
opaque provenance of earlier items.

## Editing configuration from bruh

The existing `edit` and `write` tools need no config-specific branch. They write
a path; `FileLoader` observes the replacement, and the post-tool step barrier
makes the accepted result visible before another provider request is built.
Thus an agent can add, remove, or modify `mcp` entries in
`~/.bruh/config.yaml` and the current process reacts without restart or a
`:reload` command.

A future purpose-built config editor should write through a `ConfigWriter`
paired with the loader and await the exact accepted application revision. That
is useful for structured errors and GUI forms, but it is not required for hot
reload and must not become the only reactive path.

Bruh's own selection persistence also waits for the hub to observe its atomic
write. Equal effective values are a no-op, so this acknowledgement cannot form
a feedback loop.

Concurrent writers remain ordinary whole-file concurrency: the last successful
atomic replacement is the source value. `save_selection` rereads before writing
so it preserves unrelated sections, but no read-modify-write helper can merge
two simultaneous external edits safely. A future writable loader may add
compare-and-swap by `SourceVersion`; the live read side does not pretend to solve
that problem.

## Failure and security semantics

Configuration is authority. The safe asymmetry is deliberate:

- **invalid candidate:** retain all last-known-good resources;
- **valid removal or restriction:** revoke immediately;
- **valid addition:** expose only after successful initialization and validation;
- **failed replacement:** old authority stays revoked; do not roll it back;
- **loader unavailable:** retain last-known-good and report stale/degraded;
- **loader explicitly publishes default/empty:** reconcile removals normally.

Diagnostics never include environment values, provider keys, full tool
arguments, or unbounded parser/server output. A diagnostic identifies origin,
application/source revision where available, component ID, and a redacted
reason.

A config source is trusted to request authority but does not bypass policy.
Configured MCP descriptions remain untrusted model-visible instructions;
configured commands still run with the user's process authority. Hot reload
makes revocation faster, not sandboxing stronger.

## Frontend behavior

The hub and reconcilers expose status through a bounded watch/event surface:

```rust
pub enum ConfigEvent {
    Accepted { revision: u64, source_version: SourceVersion },
    Rejected { source_version: Option<SourceVersion>, summary: String },
    Applying { revision: u64, component: String },
    Ready { revision: u64, component: String },
    Degraded { revision: u64, component: String, summary: String },
    Shadowed { revision: u64, field: String, by: String },
}
```

Exact payloads can change. The separation cannot:

- config events are not session `Item`s;
- they do not wake the model;
- the TUI can redraw status while idle;
- Ctrl-M opens a repeatedly refreshed runtime projection of every currently
  configured MCP generation and its applying, ready, or degraded state; removed
  servers disappear, so the panel is not a second rendering of the config file.
  `:mcp` is the fallback where a terminal cannot distinguish Ctrl-M from Enter;
- plain mode can render bounded diagnostics on stderr;
- a future GUI can inspect desired revision and per-component applied state;
- no frontend owns reconciliation or process shutdown.

Status coalesces current state, while rejection/degradation edges use a bounded
queue with a dropped-count notice. A noisy file watcher cannot grow memory or
bury the conversation in repeated messages.

## Shutdown

Shutdown proceeds in ownership order:

1. stop accepting new loader invalidations and barrier requests;
2. freeze the last effective snapshot;
3. close all reconcilers, which immediately revoke dynamic publications;
4. await MCP/plugin/provider cleanup under their bounded shutdown rules;
5. stop and await the loader task;
6. let frontends restore their terminal or window state.

Dropping a watch receiver is not resource cleanup. Every reconciler and loader
has an explicit async close handle, with `Drop` only as an emergency abort path.

## Implementation sequence

1. Move the user-facing schema and atomic selection writer out of the CLI-private
   module into `bruh-config`.
2. Add `ConfigLoader<C>`, `ConfigHub<C>`, immutable revisioned snapshots,
   diagnostics, and an in-memory deterministic loader.
3. Add `FileLoader`: parent-directory watch, bounded stable reads, content
   fingerprints, invalidation coalescing, deletion/default semantics, and
   explicit shutdown.
4. Apply the fixed CLI overlay and expose current effective configuration plus
   per-component reconciliation status to both frontends.
5. Add bounded `StepBarrier` support to core and settle configuration immediately
   before each model-step pin.
6. Convert provider/model/effort selection and tool policy to snapshot-based
   next-step application.
7. Implement the generation-fenced MCP map reconciler and remove the separate
   `--mcp-config` design from RFC 0008.
8. Route config/application events to plain and TUI status surfaces and await
   all reconcilers/loaders during shutdown.

The first vertical slice is memory-loader -> hub -> MCP fake reconciler -> tool
catalog snapshot. Filesystem watching comes after the state machine is proven;
otherwise tests validate an OS watcher while the add/remove/update semantics
remain accidental.

## Proof before use

No test needs the network or a real editor. Deterministic tests cover at least:

1. a loader's initial complete value becomes application revision 1;
2. duplicate invalidations and an invalidation during `load` converge on the
   newest complete value;
3. an equal candidate makes no revision and restarts nothing;
4. malformed, oversized, unknown-field, and unsupported-version candidates keep
   the last good snapshot and emit bounded redacted diagnostics;
5. a missing initial file yields defaults, atomic rename is observed by watching
   the parent, and settled deletion publishes defaults once;
6. truncate/write never transiently removes configured resources;
7. watcher failure retains state, reports degradation, re-arms, and later
   changes still apply;
8. CLI overrides deterministically shadow file selection while unrelated live
   fields continue changing;
9. adding MCP A starts generation 1 and publishes only after its full list is
   accepted;
10. removing A revokes its catalog before shutdown completes, and a late list
    response cannot resurrect it;
11. modifying A fences generation 1, removes its tools, starts generation 2, and
    only generation 2 may publish status or tools;
12. adding broken A does not disturb ready B; fixing only A starts a fresh
    generation without restarting B;
13. rapid add/change/remove while initialization is blocked ends with no A
    process, source, retry timer, or stale ready event;
14. changing one environment value restarts that server without logging the
    value;
15. a provider request pinned before a config change finishes against its old
    provider/catalog, while the following request sees the new snapshot;
16. a tool call selected before MCP removal resolves through its pinned binding
    as unavailable rather than being sent to a replacement actor;
17. an `edit`/`write` of the config followed immediately by the next model step
    is ordered by `StepBarrier` and sees the accepted change;
18. a barrier timeout uses last safely applied state, emits degradation, and does
    not wedge the turn;
19. selection writes preserve `providers` and `mcp`, are observed once, and do
    not create an apply loop;
20. shutdown revokes publications, reaps every fake child, closes the loader,
    and leaves no background task.

The file-loader tests use a temporary directory and the platform watcher behind
a narrow adapter. The hub/reconciler tests use paused Tokio time and an in-memory
loader; no correctness test depends on scheduler luck or arbitrary sleeps.

## Non-goals

- Mutating a provider request or tool batch already in flight.
- Treating every intermediate filesystem event as a configuration revision.
- Feeding configuration diagnostics or MCP stderr to the model.
- Silently falling back to another provider when selection becomes invalid.
- Rolling back revoked authority because a replacement failed to initialize.
- Making startup-only resources hot-swappable before they have a safe boundary.
- Merging simultaneous whole-file writers without source-version compare-and-swap.
- Importing another application's MCP configuration.
- Claiming configured subprocesses are sandboxed.
