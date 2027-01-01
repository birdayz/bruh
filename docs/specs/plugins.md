# Native plugins

Native plugins are statically linked Rust, identified by a stable namespace.
There is no dynamic loading, sandbox or binary ABI: the plugin is trusted code
in the bruh process. A CLI binary supplies `bruh_cli::Extensions`, the set of linked
plugins, and calls the same startup entry point as the stock binary. The entry
point removes inherited credentials before starting threads, so its call from
`main` requires single-threaded startup (see the Rust safety contract).

## Process registration

A `NativePlugin` may register process capabilities once through
`ProcessPluginHost` before any provider or session is constructed. Named provider
kinds supply a Serde settings type, a per-instance factory, an explicit opt-in
to an implicit `default` instance, what [setup](setup.md#what-a-provider-declares)
may ask for, and optional credential actions. Stock and
out-of-tree kinds are registered here without precedence or fallback. Invalid
and duplicate plugin namespaces or provider kinds are errors, never replacements.

`bruh-config` validates the shared configuration shape without knowing provider
kinds. The process registry validates kinds and decodes each
`providers.<kind>.<name>` settings object. Null and implicit defaults decode as an
empty object. Only omitting the entire kind enables its implicit default; a map
(even empty) defines exactly its contained instances. The factory receives the
exact identity, returns a provider with matching `Provider::kind()`, and does not
check readiness or do network I/O. All frontend selection, catalogs, readiness
and requests use those same [provider instances](provider.md). Changing provider
settings or the set of linked plugins requires restarting the owning process;
attached terminals use the daemon's instances.

`bruh providers <kind>/<name> <action>` resolves the exact configured instance
without requiring readiness. `help` lists registered actions and descriptions;
`login` and `logout` are reserved credential actions. Additional named actions are
kind-owned, receive the exact identity and decoded settings and do not receive
other accounts or unspecified CLI arguments. Unknown actions are errors.

An optional interactive sign-in hook uses the same identity and settings as
CLI actions. The provider owns authorization protocol, state, timeouts and
persistence. It can publish one browser authorization URL (HTTPS or HTTP on
loopback) and wait for one user-entered redirect/code alongside any local
callback. Frontends own presentation and cancellation, not credential
protocol. Authorization URLs and manual input never enter model prompts,
session history or diagnostics. On failure, only a credential-free result
crosses the interactive hook boundary.
The terminal CLI uses this hook for login when no explicit CLI login override
exists; the picker and authenticated web UI use it without running a raw CLI
command. Dropping the flow cancels it. Only one interactive flow may be active
per exact instance within a process. A successful flow lets the existing
provider use its ordinary credential reload mechanism; it does not switch
models or accounts. A frontend can open an unauthenticated instance to offer
sign-in. For these instances every inference attempt, including fallback and
auxiliary inference, checks readiness before the transport receives any
conversation. See [daemon](daemon.md) for remote ownership.

## Session installation

`NativePlugin::install` installs fresh registrations through `PluginHost`
before replay or execution on each agent, including child agents, resumed
sessions, and forks. Terminal, daemon/web and review use the same installer.
When the terminal picker opens a different saved journal, the host prepares
that journal's fresh agent and registrations before retiring the source. It
never rebinds an existing agent from one journal to another; an already-live
destination merely gets focus. A failed open leaves the source in place.
Built-in goal and skills adapters use it too, preserving their ordinary scope:
goal is root-only and is not installed for the review harness; skills depend on
the available catalog and the agent's tool selection.

`SessionPluginContext` provides the agent's initial working directory and
provider identity and the process's provider registry, which follows the
`providers` section (docs/specs/configuration.md). Trusted plugin code can
request typed settings for any exact configured instance, including an opted-in
implicit default, decoded from the revision the registry was built from; there
is no fallback to another account. One published tool
may bind several exact instances. Credentials are not automatically published
as tool arguments or output and plugins must not expose them there. The context
is for construction, not a live view of the agent's mutable selection.

Tools go through the ordinary catalog, exposure policy, admission and script
paths. A plugin that uses the machine's files or other local resources registers
its tool with `PluginHost::machine_tool`. On frontends with computer routing, a
machine tool has the same optional `computer` argument and result metadata as
ordinary machine tools. It has only a local implementation: a remote attachment
or pin refuses the call before running the executor, with no controller fallback.
Without a computer catalog the tool runs locally only when no explicit target
is supplied. An explicit `computer` argument is refused before invocation, even
if the tool's schema admits additional properties. A tool whose implementation
is independent of the selected computer uses `PluginHost::tool`. Coordinators
are not machine tools; they run host operations through the existing dynamic
policy instead of a single machine-tool admission.
Child agents install their own plugin bindings rather than borrowing a
root plugin executor. Each static or reactive publication is limited to the
same plugin namespace and tool names visible in the creator's effective catalog
at delegation, narrowed by any explicit tool selection. Reopening also checks
the actual creator catalog and cannot exceed a saved delegation's scope. Child
bindings get the same no-sudo projection as copied tools. These tool restrictions
do not disable commands, interceptors or journal handlers. The review harness
retains its restricted reviewer and verifier tool selection.
`PluginHost` registers tools, commands, model interceptors, tool gates, a selected
stop policy, a selected compaction strategy, and factories for a session record
handler. Registrations are independent objects: no mutable handler lock is held
while a tool or interceptor awaits `next`.

## Journal authority

`SessionRecord` is the neutral unprojected journal vocabulary: conversation Items,
plugin records, main/auxiliary usage, auxiliary diagnostics, and core compaction
replacements. Auxiliary usage contributes to cost but never overwrites the main
conversation's context measurement, including after replay.
`PluginRecord` contains a namespace, positive payload schema version, and arbitrary
JSON payload. It is never a model-facing Item. JSON in ordinary tool output or user
text cannot manufacture a plugin record. Tools installed under a namespace may
propose records only for that namespace; commands have the same ownership check.

Related items and plugin facts are accepted in one atomic journal batch. Core
validates the proposed transition, makes the record durable, then installs the
new state and notifies handlers. Uncertain writes and callback failures stop
execution; reopening/replaying, not blind retry, is the recovery boundary. A
post-commit catalog failure is explicitly distinguishable from an append failure.

Both stores use journal version 3, including an atomic `batch` envelope. The
`storage migrate` command explicitly converts v1/v2 journals with an exact
version-named backup. Runtime readers do not silently upgrade journals. `Loaded`
includes all logical records in order, including items superseded by compaction;
atomic batches are flattened into that logical sequence for record callbacks.

## One record hook

`SessionPlugin::on_record(record, cx)` runs synchronously, in journal order, on
live acceptance and replay. Factories create fresh instances on resume/switch.
A plugin can keep arbitrary state in its own fields. The callback must be replay
safe: no filesystem reads, model calls, external side effects, or appending more
source records. Core neither serializes plugin fields nor supplies durable KV.

`SessionCx` exposes read-only logical journal records through the current record,
the current base conversation, and replacement of the caller's named user-context
messages. Context changes are scoped to the owner and buffered until the callback
succeeds. Required handlers must process the committed prefix before another model
request. A missing handler for a recorded plugin namespace blocks continuation;
read-only journal inspection still preserves unknown payloads.

A record handler may also replace or clear one owner-scoped `PluginStatus`
(label, description, semantic state). Like generated context it is buffered until
the callback succeeds. The shared command/session snapshot publishes these
statuses only after live commit or installed replay, never during admission
preflight. Frontends can read them while a run owns the agent, without parsing
plugin JSON or transient notices. They are presentation projections, not model
context or a separate source of journal facts.

Plugin-record admission is preflighted using fresh handlers replaying the committed
prefix and proposed records. Invalid schema/budget data can therefore reject a load
before publishing a successful result, without requiring cloneable plugin state.
Regular committed-record callback failure poisons the live session until replay.
Native panics are reported as failures; this is not confinement of arbitrary Rust.

## Derived context and compaction

Base conversation and generated user context are different projections of the
same journal. Generated messages are not appended as source records and cannot
recursively trigger record hooks. Stable owner/key identities preserve their
positions during normal turns. Changed/removed contributions replace only their
owner's output. Host-wide context byte limits reject excess, never silently evict.

New context is anchored at its introducing record's base-conversation boundary;
assembly moves it past any still-open tool exchange. A control committed while a
request is in flight is journaled before that request's response, which never saw
it. The work the control wakes therefore re-anchors the owner's context at the
boundary where it resumes: after that response or tool batch, before newer input.
A wakeup with no new input then ends in that context, never in an assistant
message, which models without prefill reject. This placement is live; replay
anchors at the record boundary, so a resumed session can differ there until the
owner next changes its contribution. `Compactor::compact` receives
**base conversation** for retention and replacement. Its context separately exposes
the materialized request for summarization; generated messages must never become
replacement base history. On a committed compaction, context anchors move before
the latest retained user input, after any summary. Record
callbacks can reassert contributions; unchanged keys do not duplicate them.
Recent-human-input selection uses base conversation. For tool gates, a record
handler may project an owner-scoped explicit user request from a user-issued
control. Its source journal position competes with the latest human message; the
newer one wins. Resuming a goal retains its original set position rather than
overriding a later human restriction. Only explicit user intent belongs here,
never model-produced feedback or arbitrary generated context. Clearing/completing
a goal removes its contribution.

The built-in compactor preserves the latest human input verbatim, or the latest
non-checkpoint user-role input when base history contains no human input (as in
an agent-only child conversation), but not an unbounded tool loop following it.
Agent/runtime messages never displace a human instruction when one is present;
current and legacy checkpoints are not retention instructions. It retains a
recent suffix (target: at most 32 items and 32 KiB of serialized content, including
image payloads), cutting
only between complete tool exchanges and never between reasoning and its output.
The newest exchange is always retained even if it exceeds that target. Short
latest turns remain intact. Checkpoints can be compacted again within the same
turn; both current and historical checkpoint markers are recognized on resume.
Core validates the latest user input and the newest complete exchange, rather
than requiring the entire latest turn to survive every replacement.

Core has one compaction dispatch and commit path through the selected `Compactor`
trait implementation. `compaction.strategy` selects how history is compacted;
engines never silently switch to one another on failure. Native plugins
can supply other implementations of the same trait.

Application compactor instances are managed by the shared
[configuration runtime](configuration.md), not by a compactor-specific watcher.
Automatic and manual compaction pin the same managed handle for the entire
operation. The managed value holds the triggers, the strategy settings and the
engine's settings, not the engine: each agent owns its engine and builds it from
the engine kind and output mode it pins. An engine/output-mode change replaces
the agent's engine when its next compaction starts; in-flight fragments continue
unchanged. Changes that leave the engine kind and resolved output mode unchanged do not
replace the engine.
Agents never share an engine, within a session or across sessions.

The `default` engine makes **one logical auxiliary generation request**, subject
to core's ordinary same-request retry policy. It uses the
current model, unchanged system prompt, tool definitions, and full materialized
conversation (including generated context and provider-native replay data), then
appends a user instruction to summarize rather than continue the task. Tools stay
advertised to preserve the prompt prefix, but tool use is disabled. The response
is private auxiliary work; neither its instruction nor its raw output becomes a
conversation item. Only the validated checkpoint is committed. This preserves
prefix-cache eligibility, not a guarantee of a cache hit or generation speed.
It keeps the conversation's reasoning effort too: a provider may cache the
effort as part of the prefix, and a summary request at another effort then
writes the whole context again instead of reading it. The `chunked` engine sends
a different prompt, with no prefix to share, and uses the provider's default
effort.

### Strategies

`compaction.strategy` selects exactly one key in `compaction.strategies`:
`summary` (the default, a cache-friendly single request), `chunked` (bounded
requests), or `mask` (previews before falling back to summarization). An
unknown selector is a configuration error that names the valid choices. The
selected `strategies.<name>` block is optional; its defaults apply when absent.
Other strategy blocks can be configured ahead of time; they are validated but
do not affect a compaction run while inactive.

- `strategies.summary` and `strategies.chunked` each take `prompt` (`default`
  or `checkpoint`), `chars` (12000, at most 24000), and `structured_output`
  (false; strict JSON on supporting providers). The `checkpoint` prompt covers
  requirements, verified and unverified state, knowledge needed verbatim, dead
  ends and next steps.
- `strategies.mask.min_freed_percent` (30, between 1 and 100) is the minimum
  share of history masking must free to skip summarization. Masking previews
  old tool results over 2000 bytes, retaining messages, calls and replay data.
  If masking frees too little, `strategies.mask.fallback` controls the summary:
  its `strategy` is `summary` (the default) or `chunked`, and its `summary`
  block takes `prompt`, `chars`, and `structured_output` with their usual
  defaults. `fallback: null` performs only masking; if it frees too little,
  history is unchanged. Masking never adds a checkpoint on its own.

`compaction.checkpoint` holds settings shared by all strategies. A shared key
with a mapping (even `{}`) enables it, and `null` disables it. `tail` is on by
default, and the other shared keys are off:

- `tail.items` and `tail.bytes` bound the recent suffix kept verbatim (32 items,
  32 KiB). `tail: null` keeps just the newest exchange and latest user
  instruction, which are kept whatever their size. Masking respects this suffix.
- `file_ledger: {}` appends the last 60 files read and the last 60 files modified
  through the file tools, oldest first, from the session's tool calls rather
  than the summarizer. Files touched only through shell commands, or after a
  script's journal trace was full, are not in the ledger. The ledger is
  cumulative over the session.
- `reattach: {bytes: N}` appends current content of recently modified local
  files, up to N bytes in all (32 KiB by default, at most 64 KiB) and
  `reattach.file_bytes` of any one (12 KiB by default). A remote file is listed
  in the ledger, not attached.
- `transcript: {}` saves the replaced history (messages, tool calls and up to
  64 KiB per tool result; no reasoning) to `compaction/transcript-<ms>.md` in
  the local session scratchpad, and points to it from the checkpoint. Without
  a local scratchpad there is no transcript.

An override can set `strategy`, replace any `strategies.<name>` block, and
replace or disable any `checkpoint.<name>` block. An omitted block inherits
from the next wider matching override or the global config. Replacement is
per block, not per field: omitted options inside a replacement use that
block's defaults. These settings are resolved per request for its provider
and model. State such as the file ledger lives with each agent.

The ledger, reattached files and transcript pointer are appended after the
summary's own 32 KiB check, so they are bounded by these limits instead, not by
it: a grounded checkpoint can be up to about 100 KiB.

None of these changes the default engine's summary request before its final
instruction: the prompt settings change only that last user item, and the
ledger, files and transcript are appended to the validated summary after the
request, so the request keeps its cached prefix. Like the triggers, the settings
reload with the `compaction` section from the next model step.

The `chunked` engine is an explicit alternative for already oversized sessions.
Its requests preview old tool output and omit native replay data; they are bounded
to 64 KiB of serialized Items after repairing old exchanges, including repair and
JSON-escaping bytes. Oversized prefixes become successive transcript fragments
with a rolling checkpoint. Neither a huge tool argument nor an already oversized
session requires an oversized chunked-engine request. The default engine has no
64 KiB input cap: a rejected request leaves history unchanged and reports the
error, without launching a second strategy.
The chunked engine caches completed fragments for the life of the agent's
engine. After failure or cancellation, it can reuse them when the retry still
summarizes in fragments and the transcript begins with the completed prefix,
even after new input or a strategy edit. A process restart discards the cache.

Both engines report completed/total transcript bytes for automatic and manual
compaction. Each summarizer request has a five-minute deadline; cancellation
still drops it immediately. Failure or an oversized checkpoint aborts the
operation without replacing history. Completed auxiliary work remains accounted
when a later request is cancelled; incomplete summaries never enter history.

#### Migrating from flat compaction options

Keep a copy of the old configuration. The error lists destination paths, not
values to copy one key at a time. Work out the old effective values for each
match before assembling replacement blocks; formerly, individual fields
could inherit from wider scopes. A legacy optional `null` meant unset: drop
that key rather than copying the `null`. In the new checkpoint blocks, an
explicit `null` means off. Remove any override that then sets nothing.

- Where masking was off, select `summary` for the old `default` engine or
  `chunked` for the old `chunked` engine. Put the effective prompt, character
  limit, and output mode in that strategy's block.
- Where masking was on, select `mask`. Each replacement mask block needs the
  effective `min_freed_percent`, the old effective engine (named `summary`
  or `chunked`) as `fallback.strategy`, and all three effective summary
  options in `fallback.summary`. This applies even to a legacy override that
  changed just the threshold or just the mask switch.
- Carry both effective tail limits into a replacement `checkpoint.tail`.
  Where the old effective reattachment total was positive, carry both the
  total and per-file limits into `checkpoint.reattach`. Where it was zero,
  leave reattachment off; use `null` to turn off a broader scope's enabled
  block. For the ledger and transcript, replace `true` with `{}` and `false`
  with `null` to keep their previous meaning.

An instance-only and a model-only override may combine to give one match
options that neither supplies on its own. Add or update the intersection
entry (one that names both the instance and model) using that match's old
effective options. Include any explicit old options already present in the
intersection, and retain unrelated settings such as its trigger.

For example, assume the old global tail used the defaults and the **only**
old tail overrides were `tail_bytes: 4096` for `anthropic/office` and
`tail_items: 8` for model `m` on all Anthropic instances. The migrated
model-wide entry uses `checkpoint: {tail: {items: 8, bytes: 32768}}`; the
`office` + `m` entry uses `checkpoint: {tail: {items: 8, bytes: 4096}}`.
If the old intersection explicitly limited `tail_items` to 4, its block
would instead use 4 items and 4096 bytes. Do the same for any other block
whose old effective options or enablement varied at an overlap.

#### Automatic triggers

Automatic compaction always runs; only its limit is configurable. It runs when
a level reaches its trigger: the last measured input against the model's window
(its max input tokens), the images in history against the provider's image
count, or the request's size against its byte limit (both from
`Provider::request_limits`). By default every level triggers at 80% of its
limit, so a 1M-token window compacts at 800k. A configured trigger is exactly one
of:

- `trigger_percent: P`: each level at P% of its limit (1–100);
- `trigger_tokens: N`: the token level once the measured input reaches N tokens,
  and the request levels at the default 80%.

Setting both is a configuration error, as are a percentage outside 1–100 and a
zero token count. A token trigger exists because the window is the limit, not
the cost: every request resends the whole context, so a long task on a 1M window
pays for up to 800k tokens per request before the first compaction. A count
belongs well above what a compacted history measures (system prompt, tools,
checkpoint, latest instruction and recent suffix): below it, every step would
summarize again.

**The ceiling.** The summary request reads the whole context, plus whatever the
last step added since it was measured and the summary instruction, and then
writes the summary, reasoning included; all of that has to fit the window. So no
trigger fires later than the ceiling, 90% of the limit: the effective percentage
is `min(P, 90)` for every level, and the effective token count is
`min(N, 90% of the window)`. The remaining 10% is the room for that step's
growth and the summary's output (100k of a 1M window, 20k of a 200k one). A
token count above a model's window is therefore not an error: the window is
often known only at run time, from the provider's catalog, and a count set for a
provider applies to all its models, so it is clamped there, per request. Without
a known window a token count applies as given and a percentage has nothing to
measure the token level against. The default, 80%, is below the ceiling and
unchanged by it.

The trigger is resolved for each request from the provider instance and model
it is about to call. A model-level setting beats a provider-level one, which
beats the global one:

1. a `compaction.overrides` entry naming the provider type, instance and model;
2. one naming the provider type and model;
3. one naming the provider type and instance;
4. one naming only the provider type;
5. the global `compaction` setting;
6. the default: 80%.

```yaml
compaction:
  trigger_percent: 80                 # global; the default when nothing is set
  overrides:
    - provider: {type: claude-subscription}          # every instance of the type
      trigger_tokens: 366000
    - provider: {type: claude-subscription}
      model: claude-haiku-5-5                        # beats the provider entry
      trigger_percent: 70
    - provider: {type: deepseek, name: deepinfra}    # one instance
      trigger_tokens: 200000
```

An entry replaces the whole trigger, it does not combine with a less specific
one. Matching is exact on type, instance name and model id; an entry needs a
type and a trigger or a strategy setting, and may not repeat another entry's
provider and model. The selector and each strategy or checkpoint block
resolve independently, so a model entry can change the trigger without
replacing its provider’s strategy options.
Providers do not supply triggers of their own: the defaults are the same for
every provider. A session that switches provider or model gets the trigger for
the new one from its next request.

**Reload.** The triggers are part of the `compaction` section, which the
[configuration runtime](configuration.md) owns like the engine: an accepted edit
to the global setting or any override builds the next compactor generation, and
every running session uses it from its next model step, without a restart. Each
automatic check pins one generation and uses it for both the decision and the
compaction it starts, so a compaction already in flight finishes under the
generation that started it; the new trigger applies from the next step. A
rejected edit (both a percentage and a count, a value out of range) keeps the
generation in use and reports a diagnostic.
The size is what
history serializes to plus its image data — each image as fitted for that
provider ([core tools](core-tools.md#images)), not as history holds it — the
system prompt and the tool definitions, leaving out provider-native payloads minted for another model,
which are never replayed. Counting another provider's encrypted reasoning made
a session switched mid-way measure half again its real size; without it, every
session in the lab, up to 220 MB, came within 2.1% of the body the provider
actually built, and never under it. These request levels are counted from the call
about to be sent, not measured after the fact, so they are never stale. The
escaped JSON length of a shared tool-result body is measured once per payload.
A changed view, such as a fitted image with an output note, has a new length. The
percentage matters for them as much as for tokens: the default engine resends
the conversation, images included, so it has to run while that request still
fits. Its recent suffix counts image bytes, so the images that survive are the
newest exchange's. Automatic compaction that cannot reduce history stops with
an actionable error when the context window or request size has reached its
full limit, except that request size can be checked after the image backstop
when count also overflows.

**Image-count backstop.** For every provider that declares an image-count
limit, core checks the final fitted ordinary request after compaction, even
if it left history unchanged. At the exact limit no omission is needed.
Above it, irreducible image-count overflow no longer stops the turn: core
omits only tool-result images, oldest first, on the outgoing copy. It may
trim images even within the newest retained result. It replays admissions in
order: each crossing of the limit cuts the count back to the default trigger's
share (rounded down), then admits the remaining images until the next crossing.
This batches cuts so an unchanged prefix is not rewritten for every additional image. Call IDs, result
text, and all other inputs are preserved; core annotates the affected results
and emits a notice with the omitted count. Neither live history nor the journal
receives that projection. A provider with a byte limit still gets a byte
check after fitting the count, with notices, JSON escaping, and room for
provider framing. If the estimated size exceeds the byte limit, core stops
locally with advice to split the input rather than silently dropping more.

One step can still carry history past a limit — a model reading two dozen large
images at once — and a summary request that resends it would break the same
limit on every retry: a session that can neither continue nor compact. So every
auxiliary request, automatic or manual compaction alike, is fitted to 95% of the
provider's request limits before it is sent, by leaving out its oldest images
and putting a sentence where each was. The conversation never loses an image to
a limit; a summary request is a one-off view, and the summarizer still reads
every word that came with the images it does not see.

Seen live on a model limited to 100 images and 32 MiB: reading 90 small images
ten at a time compacted after exactly 80; reading 60 images of just under 500 KB
five at a time compacted after 45, the byte level, with a 30.2 MB summary
request; reading them 25 at a time took history to 33.5 MB, over the cap, and
every fitted summary request completed. All three answered questions about
images read before the compaction correctly.
Below that limit, a short irreducible turn may continue. Auxiliary usage never resets the main context
measurement. Original journal records remain available after every checkpoint.

All concrete main-provider invocations, including middleware retries, commit any
history replacement and process its record before assembling generated context.
Manual compaction and script-requested `context.compact` use that same
commit/projection path. Script requests wait for complete tool exchanges, not
for the assistant turn to end; they never replace history inside a tool call.
Auxiliary completions remain separate work with their own recorded
diagnostics/usage; they do not
recursively compact or implicitly acquire session plugin context. A compactor may
explicitly supply the current materialized snapshot to its auxiliary request.
Provider encoding receives
ordinary Items only. Measured main-provider attempts are accounted separately,
including attempts a middleware retries or discards. Their usage is committed
before a subsequent provider leaf, or with the final accepted result; an error
after a completed attempt does not erase its usage. Completed main attempts also
survive cancellation while middleware awaits a retry or auxiliary check. Their
usage is committed when interrupting, before another session or request can begin;
unaccepted response items remain absent from history. Cancellation never reruns
prior skill invocations.

## Commands and lifetime

In addition to queued `PluginInput`, commands may return a `PluginControl`:
owner-scoped facts, an acceptance message, and a request/withdrawal of work. Unlike `PluginInput`, it uses the
[immediate control path](input.md#immediate-plugin-controls), not the conversation
FIFO. No user Item is appended. Admission is preflighted against the live journal,
and all callbacks/status publication still follow the same durable commit path.

Commands receive a coherent read-only journal snapshot and prepare a response and
optionally structured queued input carrying plugin records. `Agent::snapshots` also
exposes a read-only committed-session capture handle without borrowing a running
agent. A capture contains one immutable logical record prefix together with its
effective provider/model/explicit effort, working directory, optional writer path,
session generation, globally unique runtime-log incarnation, and publication
number. Initial empty, deferred-unsaved, and persistence-free sessions are valid.
Queued input, desired settings, unfinished streamed deltas, and in-flight work are
not records and are excluded.

Publication advances only after a complete group has been durably accepted and
all record callbacks have succeeded, never during admission preflight. Replay or
session installation publishes identity, records, and effective metadata together;
effective settings, directory, and writer changes also publish even without new
records. Failed acceptance does not advance the snapshot. Captured data remains
unchanged after later appends, replacement, or owner shutdown and retains no live
execution authority. Capture clones shared immutable data under a short lock;
whole-log copy-on-write and preparation happen outside that lock. Publication
retains the ordinary two-log copy-on-write discipline rather than copying the
whole log on every commit. Serialization, replay, and filesystem work belong to
the capture's consumer, after the lock is released.

Only single-line colon commands are recognized. The core-owned inbox
preserves delivery order after the current tool batch; multiline chat remains
ordinary text. Input is bound to the session generation at preparation, and stale
entries cannot activate a plugin in another session. Commands and immediate tool
results propose data, not direct journal writes. Immediate tools called inside a
coordinator use an acknowledged core-owned settlement channel: the agent commits
their owner-validated facts and execution trace before the nested call resolves.
That channel is serviced independently of queued conversation input, survives
outer execution failure/cancellation once submitted, and never creates a user
message. See [scripting](scripting.md#native-plugin-facts). Deferred tools may not
return plugin facts in this slice.

Prepared input may contain records without text; accepting those facts does not
create a human message or provider request. Text input may explicitly carry
runtime provenance. `Agent::run` recognizes installed single-line colon commands
for frontends that do not prepare them themselves. Stop-policy continuations use
the same runtime provenance and normal request loop. See [goals](goal.md) for the
single selected native stop policy, atomic acceptance, and recovery contract.

Code installation is startup-only; hot code unloading and WASM are not implemented.
`PluginHost::tools` supplies owner-scoped reactive tool bindings. Replacement
publishes the schema and immutable executor together, not a mutable executor
hidden behind an older model-request schema. Command change notifications wake
open frontend views after accepted session or tool-source changes. Session switching creates
fresh record handlers and replays the destination log; plugin state never leaks
between sessions. Configuration/provider selection keeps its existing process
lifecycle; this slice does not claim a durable replay of every UI or configuration
change. External tool execution is not exactly once: unanswered calls retain core's
`MayHaveRun` recovery semantics.

## Skills reference plugin

`bruh-skills` is a separate native crate. It registers one `skills` list/load tool,
`:skills` and `:skill <name-or-id> [arguments]` commands, and one record handler.
Both invocation paths capture the exact prepared instructions/source directory
in the same versioned `loaded` fact. Ordinary file reads are not activations.
The handler maintains its loaded map and supplies user context from saved bytes;
compaction and resume never reread SKILL.md or rerun invocation arguments.

Discovery includes personal `.bruh/skills` and `.agents/skills`. Project
`.claude/skills` is discovered by default from the working directory up to the
repository root; personal `~/.claude/skills` is never discovered unless opted in.
Both follow `skills.claude` ([configuration](configuration.md)): `project` on
and `home` off by default. Project `.bruh/skills` and `.agents/skills` remain
opt-in; extra paths can be supplied explicitly. Discovery is bounded, deterministic, and
canonical-path deduplicated. YAML frontmatter is optional: missing names use the
containing folder's name, and missing descriptions use the first body paragraph.
Documents up to 64 KiB are discoverable; aggregate generated context admission
still applies and never truncates loaded instructions. If strict YAML parsing
fails, plain one-line `name`/`description` values can be quoted and parsed again
for compatibility with Claude skill files containing unquoted colons. Explicit
YAML strings, collections, tags, aliases, flags, and execution metadata are not
reinterpreted by that fallback. Same-name sources require disambiguation. YAML
metadata is parsed without shell preprocessing; runtime features we cannot honor
are rejected. `allowed-tools` never grants permissions. Hidden automatic skills
are also rejected by model load. Tool snapshots own advertised document revisions.

Documents and aggregate generated context have explicit byte limits; admission
failure is an ordinary error result, not truncation. The context limit applies when
a record is accepted, never when a saved one is replayed: a release that words
the same skills at greater length must still open the session. A session that is
over the limit can compact and unload, but not add context. Catalog descriptions are
bounded, with list/pagination guidance. Skill activation changes neither the system
prompt nor tool schema. A loaded skill stays loaded until `:skill unload` removes it,
and the model is told so where it looks: the retained context names the skill as
loaded and says not to load it again unless the user asks for a reload, as do the
load result, the catalog description and the system prompt's sentence on skills.
The catalog names the exceptions: a skill that was unloaded, and a reload the user
asks for, such as one that picks up an edited file. A load of a skill already
loaded at the same revision changes no context: it costs the call, a journal record
holding the whole snapshot, and a card. The `skills` tool runs without session
state, so it neither refuses nor marks such a reload itself. Skill directories are watched for changes. Native file
notifications are debounced, ignore unrelated files, and trigger bounded reads
only after relevant changes; platforms without native support check cached file
and directory metadata periodically, not document contents. Missing roots are
observed through existing ancestors, and new directories/atomic saves update the
watch set. One owned worker is stopped and joined when the plugin is dropped.
Changed files publish a new immutable tool binding for subsequent model requests
and wake command views. Requests already in flight keep their old advertised
instructions. Loaded session instructions are never overwritten by file changes.

A load by the `skills` tool, direct or from a script, adds a skill load to its
result (`SkillLoad`, in a `skills` presentation or a script's
`CodeExecution::skills`): the instruction body the conversation now retains,
as the `loaded` fact records it. It names the skill, its source and directory,
its description as the catalog resolved it (front matter, else the body's first
paragraph, else `Instructions from <name>`; the fact does not keep it), the
SHA-256 revision of the instructions, their whole size, and the first 8 KiB of
them for a frontend; the fact keeps the whole body. Source, directory,
name and description are kept whole within the plugin's own bounds. A script
lists its first 16 loads by the order its calls reached the host and counts
the rest (`skills_omitted`); the agent keeps a load as it accepts its fact.
A refused load shows nothing, live or replayed. Known limitation
(docs/TODO.md): a script whose result is built before the agent accepts a load
it submitted (it timed out meanwhile) keeps the load in the conversation but
may show no card for it. A list adds none,
and nor does a `:skill` command, which is not a tool call. The load is journaled
with its result, since the call cannot rebuild it on resume. The web shows each
load as a card under the call ([web § Protocol](web.md#protocol) carries it as a
`SkillLoad` effect): "Skill loaded", the name, the short revision, the size and
the directory in one row; open, the description, the source and the
instructions, with how much more is retained than shown.

Ctrl-K opens a table using the same frontend furniture as Ctrl-M. It shows skill
names, availability/load status, descriptions and paths, with a detail page for
unclipped text. Paths inside the working directory are relative; other home paths
use `~/`. Command results may include a frontend-neutral table alongside plain
text. Views redraw on input or a command-change notification, not a polling loop.
The panel is read-only; `:skill` loads/unloads and `:skills` also lists the same
state in plain mode. Ctrl-S and `:sessions` open the session picker.
