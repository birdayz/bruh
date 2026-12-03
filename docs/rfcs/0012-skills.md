# RFC 0012 — Skills as a native plugin

**Status:** draft. Research and proposed design only; no implementation.

**Platform design is being consolidated in [RFC 0013](0013-plugin-platform.md).**
The retained-context-map mechanism below is an earlier proposal, not the latest
agreed interface. The current direction is plugin-owned state rebuilt from journal
records, one `on_record` callback, and derived user context; compaction remains a
core journal transition. Do not implement this draft's platform APIs verbatim.
Its skills research and retention requirements remain inputs to the platform work.

Skills should be the first substantive consumer of the native extension seams,
not another feature inside `Agent`. Start with an ordinary linked Rust crate.
Do not require the proposed WASM plugin runtime to exist first.

Builds on [RFC 0002](0002-interceptors.md), [tools](../specs/tools.md),
[input](../specs/input.md), [context files](../specs/context.md), and
[sessions](../specs/session.md). Research sources and revisions are below.

## The distinction that matters

A skill is a directory with `SKILL.md`: YAML metadata followed by Markdown
instructions, optionally accompanied by scripts, references, and assets.
It is neither a new model capability nor a tool implementation. Loading it tells
the model how to use capabilities it already has.

There are four distinct concerns:

| Thing | Authority | Model context | Lifetime |
|---|---|---|---|
| Installed skill files | Filesystem | Not automatically included | Until edited or removed |
| Available catalog | Derived from configured skill roots | Names, descriptions, identifiers, and loading instructions | Current published catalog |
| Loaded-skill state | Session-owned retained context; plugin defines skill identity and content | Determines which exact instruction snapshots must be present | Until an explicit loaded-state change or session reset |
| Attached instructions | Projection of loaded-skill state into conversation | Exact loaded snapshots, without redundant copies | Rebuilt when compaction removes their previous attachments |

**Advertise descriptions; materialize selected instructions; journal what was
materialized.** Do not put every skill body in the system prompt. Do not persist
only paths and reread them to reconstruct yesterday's conversation.

## Required session-state contract

**Which skills are loaded is session state, not a summarizer's choice.** Bruh
must reattach loaded skills after compaction. This is a requirement for Bruh,
not an optional enhancement or a requirement of the portable Agent Skills format.
The invariant is:

```text
loaded_skills(after_compaction) == loaded_skills(before_compaction)
```

Equality includes each skill's identity, selected revision, and exact instruction
snapshot, not just its name. Compaction changes the conversation's representation;
it does not perform an unload. Before the next provider request, every loaded
snapshot must be present in full, either in preserved history or as a reattached
instruction. This applies to automatic, manual, and repeated compaction.

An accepted load updates the session's loaded set. Loading a new revision of the
same source explicitly replaces its active snapshot; older invocations can remain
in historical conversation. Merely mentioning a skill, reading an arbitrary file,
reloading the catalog, or editing/deleting its source does not change loaded state.
Explicit unload/reset semantics still need specifying; compaction is never an
implicit unload. Being loaded means instructions are available when relevant,
not that their original task must be repeated or their tools granted permissions.

The session must retain enough information to restore that set and its exact
snapshots without source-file reads, command expansion, or model inference.
Resume and session switching restore the owning session's state, not a global
cache. A summary saying "skill X was loaded" is not sufficient.

Budgets constrain load admission and request construction, not the truth of
loaded state. Do not silently drop or truncate loaded skills to make compaction
fit, even with an omission notice. Reject an additional load that exceeds the
configured loaded-state budget; if an existing loaded set cannot fit a request,
report the capacity failure rather than send a request missing loaded instructions.

The proposed mechanism is **generic retained context owned by the session**,
separate from conversation history. The native skills plugin supplies identities
and ready-to-attach instruction snapshots; core persists and materializes them.
This replaces the earlier history-derived `SkillsRetention`/`HistoryReconciler`
proposal. The interfaces below are new design, not APIs that already exist.

## What others actually do

### pi

The inspected coding-agent implementation is built-in resource loading, prompt
construction, and command expansion, **not a skills middleware plugin**:

- Discovers personal and project skills, including `.pi/skills` and
  `.agents/skills`, plus explicitly configured paths and packages. Project
  discovery is trust-gated. Other harness directories can be opted into.
- Appends an XML `<available_skills>` catalog to the **system prompt**, with
  name, description, and file location. This is omitted when neither `read` nor
  `bash` is available. `disable-model-invocation` hides an entry.
- Lets the model load instructions with ordinary `read`, or `bash` as fallback.
  The contents become ordinary tool-result history.
- Expands `/skill:name args` into a **user message** containing the Markdown
  body, source location, relative-path guidance, and arguments. The current
  implementation appends arguments directly; its skills guide still describes
  a `User:` prefix.
- Persists those user messages and tool results through its normal session
  writer. The `<skill>` block also supports a collapsed/expanded UI; it is not
  a compaction keep marker.
- The coding-agent's built-in compactor has no skill-specific retention step.
  Its summary serializer truncates tool-result text to 2,000 characters, including
  ordinary reads of `SKILL.md`. Explicit skill invocations are serialized as user
  text, then summarized normally if they fall outside the retained suffix.
  Replay uses summary + retained entries; it does not automatically reattach all
  skill bodies. The catalog remains available for the model to load a skill again.

This is the smallest implementation. Its limitation is not discovery but the
absence of a guarantee that loaded instructions survive compaction verbatim.
**Pi-style skills do not require a reconciler.** Bruh requires the stronger
session-state guarantee above, so this minimal behavior is insufficient for Bruh.
That requirement does not by itself select a particular reconciliation API.

Pi's extension machinery separates compaction from the request-only `context`
transform. Context handlers receive a deep copy and chain in extension load order;
later handlers can overwrite earlier changes. `session_before_compact` results
are not merged: the last returned result wins, while cancellation short-circuits.
There is no general conflict solver in the inspected runner. `appendEntry` can
persist extension data outside model context, with restoration from session/branch
entries. That supports independent retained state plus late request injection,
but is not the built-in skills implementation described above.

### Codex

Current source is more elaborate than the older "append skills to AGENTS.md"
model:

- Local discovery includes `.agents/skills` from the working directory to the
  repository root, personal skills, administrative locations, and bundled
  skills. There are also executor/orchestrator-owned skill sources.
- The available catalog is a **developer-role context fragment**, tagged
  `skills.catalog`, with names, descriptions, and source locators. Current
  world-state integration tracks catalog updates instead of blindly appending
  the complete list on every step.
- Explicit selection, including the UI's structured skill mention, loads the
  document and emits a **user-role fragment**, tagged
  `skills.selected_skill_instructions`, wrapped in `<skill>` with its name and
  path. Tests assert this exact request shape.
- Implicit local use can read the file through ordinary tools. Non-local skill
  packages have `skills.read`/`skills.list`; those are not evidence that every
  local skill is registered as a separate tool.
- Its prompt says not to carry skill *selection* across turns unless mentioned
  again. That is behavioral guidance, not deletion of previous messages.
- Replay reconstructs recorded history and compaction checkpoints. The inspected
  local and remote-v2 client compaction paths distinguish actual user inputs from
  contextual skill fragments: `<skill>` messages are recognized as contextual
  input and excluded from ordinary user-message retention. Initial context is
  rebuilt separately, including the available catalog; that is not restoration
  of all previously selected bodies. Those client paths have no separate step
  reattaching every invoked skill document. Information may survive in a summary
  or remote encrypted artifact, but verbatim body preservation is not guaranteed.
- New explicit selections are materialized after pre-turn compaction. This protects
  that new invocation from the preceding cut; it is not a guarantee for old
  invocations across subsequent mid-turn compaction.

The current public guide budgets the initial catalog at 2% of the model window,
with an 8,000-character fallback when the window is unknown. It can shorten
metadata or omit entries with a warning. `agents/openai.yaml` adds UI metadata,
invocation policy, and tool dependencies beyond the portable format.

### Claude Code

These are **documented behaviors**, not claims based on inspected implementation
source; Claude Code's public repository is not the implementation:

- Personal, project, nested, managed, and plugin skill locations are supported.
  Skills are commands (`/name`) and can also be invoked by Claude through its
  skill mechanism. Description visibility and invocation controls are separate.
- Names/descriptions are advertised, while the rendered body enters the
  **conversation as one message on invocation**. It remains across later turns;
  the file is not reread on each turn.
- An identical model re-invocation produces an already-loaded note rather than
  another full copy. Different rendered content is appended again.
- Auto-compaction reattaches the latest invocation of each skill after the
  summary, most recent first: the first 5,000 tokens per skill and 25,000 tokens
  combined. Larger skills can be truncated and older skills omitted. This is
  explicit bounded retention, not a guarantee that every loaded document survives
  in full. These are Claude's current limits, not portable constants.
- File watching updates available skills without rewriting already loaded
  conversation content.
- `allowed-tools` grants are turn-scoped and separate from instruction lifetime.
  Dynamic shell preprocessing, subagent execution, hooks, and model selection
  are additional runtime features, not inherent to a `SKILL.md` file.

The important lesson is explicit retention. The changelog also records fixes
for skill arguments being rerun after compaction and subagent skills leaking
into the parent's compacted context. Reattachment must not mean reinvocation.

## What Bruh already supports

[RFC 0002](0002-interceptors.md) correctly distinguishes the implemented native
slice from the proposed plugin runtime:

| Surface | Present today | Use for skills |
|---|---|---|
| `Tool` + `Registry::register_set` | Yes | Publish a catalog-bound loader tool |
| `ModelInterceptor` | Yes | Possible system-prompt catalog contribution |
| `Compactor` + `PluginHost::compactor` | Yes | Share the selected reducer across automatic/manual compaction |
| Session-owned retained context and atomic state/item commits | No | Persist loaded snapshots independently of conversation |
| Final retained-context materialization before provider dispatch | No | Reattach missing content after all history transforms |
| `ToolGate` | Yes | Existing execution policy still applies |
| Plugin loader, WASM, manifest, plugin KV | No | Not prerequisites |
| Generic frontend command registration | No | Small host integration is still needed |

`ContextFiles` loads startup instructions into `Agent.system`; those contents
are not stored in session metadata. `Meta` contains provider, model, and cwd.
Conversation items and compaction replacements are journaled separately.

Three existing details constrain the design:

1. `LlmCompactor` bounds old tool results over 2,000 bytes to a 400-character
   preview before asking for a summary. Retention needs access to the original
   instructions, not just the reducer's output or what its summarizer remembers.
2. Mutating `ModelCall.history` is not an append-input API. Core treats it as a
   history replacement. Moreover, current code commits intercepted history after
   the awaited chain returns, despite RFC 0002 describing a pre-provider commit.
   Do not implement skill invocation by exploiting this discrepancy. A generic
   durability correction belongs to that seam, not to skills.
3. `Loaded` currently restores Items, usage, and auxiliary diagnostics, not
   independent retained state. `SessionWriter` has separate item/compaction writes,
   and `Done`/the inbox have no typed retained-context effects. This design needs
   changes at those generic boundaries, not just another crate registration.

## Proposed package

`bruh-skills` is an optional, statically linked native plugin in a separate
crate. "Plugin" initially means a package composing public Rust interfaces,
not a dynamically loaded `.so`, an ABI promise, or a sandbox.

```text
bruh-skills
  catalog/discovery     filesystem + frontmatter + diagnostics
  loader                selected document -> versioned instruction snapshot
  SkillsTool            one model-facing tool: list/load
  retained snapshots    source keys, revisions, and ready-to-attach instructions
  load effects          request session-owned retention through typed native data
  command helpers       list / resolve / prepare an explicit invocation

application
  chooses roots/configuration
  installs the tool binding with a retained-context namespace capability
  dispatches frontend commands and renders diagnostics

core
  owns retained-context state alongside conversation history
  commits Items and retention updates together; finalizes context before dispatch
  knows nothing about SKILL.md, skill names, YAML, or skill directories
```

A small native installation helper may compose these registrations. Do not design
an all-purpose `Plugin` trait or build the rest of RFC 0002 to register one crate.
Skills must also remain usable by another Rust application linking `bruh-core`.

### Put the initial catalog in the tool description

For the first implementation, put loading guidance and the bounded catalog in
one `skills` tool's description, not in a separately mutable system-prompt
interceptor. This is still prompt context: providers send tool descriptions to
the model. There is **one tool, not one tool per skill**.

This takes advantage of a guarantee Bruh already has: a `ToolBinding` couples a
definition to its executor, and a request pins that binding until all returned
calls settle. Publish the catalog description and its generation-bound loader as
one replacement tool set. A catalog published mid-request cannot change which
skill a call from that request loads.

The model selects by description and calls, conceptually:

```text
skills(action="load", skill="<advertised identifier>")
```

A bounded, paginated `list` makes entries omitted by the prompt budget
discoverable. Its cursors bind to a catalog generation. If the tool is
excluded by tool selection, its automatic catalog disappears too. Manual user
invocation can still supply instructions, but cannot grant missing tools.

Include an explicit omission count and `list` guidance when the catalog exceeds
its prompt budget; deterministic omission must not look like an empty install.

A future system-prompt catalog is possible with `ModelInterceptor`; it must
share the request's catalog generation rather than sample an independently
changing value. Do not introduce that synchronization problem in the first slice.

### Keep activation out of the prompt prefix

The catalog is metadata, not a place to accumulate loaded bodies. Activation
appends a tool result or explicit user input once. Normal requests replay that
snapshot in its original history position; they do not move it to the end or
append a fresh copy every step. The system prompt and tool definitions remain
unchanged when a skill is loaded. Catalog reload can change tool definitions and
invalidate prompt-prefix caching; that is an explicit resource change, not a
cost incurred on every invocation.

Compaction necessarily changes conversation history. Reattach retained
instructions once in the resulting checkpoint, then preserve that new prefix
on subsequent requests.

### Discovery and compatibility

Proposed defaults:

- `~/.bruh/skills` and `~/.agents/skills`;
- `.bruh/skills` and `.agents/skills` in cwd and ancestors up to the repository
  root; outside a repository, cwd only;
- additional explicitly configured roots or skill files.

Do not silently import `.claude`, `.codex`, or `.pi` directories. Let users opt
in through the shared configuration. Supporting the portable file format is not
promising to implement each harness's runtime extensions.

Discover `SKILL.md` under those roots with deterministic ordering, bounded
traversal, and canonical-path deduplication/cycle detection. Do not scan the
whole repository looking for skills. The same file reached through two symlinks
is one entry. Different files with the same name remain distinct; a bare name
must be unique or resolution reports the choices. Catalog entries and pickers
carry an unambiguous identifier, not just the friendly name.

Require valid YAML and nonempty name/description; diagnose malformed files
without suppressing unrelated skills. Implement the portable metadata fields.
Warn about compatibility deviations such as a directory/name mismatch instead
of silently changing the skill's identity. Escape metadata when rendering it.

Support `disable-model-invocation` and `user-invocable` as separate controls.
A hidden automatic entry must also be rejected by model-triggered `load`, not
merely omitted from the description. These are invocation controls, not a
filesystem access-control boundary for a model that also has `read` and `bash`.

Do not execute shell preprocessing while discovering or loading a skill.
`allowed-tools` never grants permissions in Bruh's first implementation.
Recognized unsupported execution features such as `context: fork`, hooks, or
model overrides must produce an actionable diagnostic/refusal, not silently run
with different semantics. Benign unknown metadata can be ignored.

The first slice need not template arguments: pass them as a separate, plainly
labeled part of an explicit invocation. Warn about unsupported substitutions;
do not imply full Claude command compatibility.

### Catalog snapshots and refresh

Progressive disclosure is about **model context**, not a requirement to defer
all disk reads. A simple local implementation may parse and retain bounded
`SKILL.md` bytes in an immutable catalog generation. Only metadata is advertised;
body bytes are materialized into conversation when selected. Scripts and
reference files are not eagerly loaded.

This avoids advertising one description and later loading unrelated edited bytes.
If bodies are instead fetched lazily, the loader must validate the advertised
revision and report a stale snapshot rather than silently substitute new text.

Start with startup discovery and explicit `:skills reload`. Reload publishes a
complete catalog, affects future invocations, and does not wake an idle model.
Automatic watching can follow the existing configuration/reconciliation design.
It must not mutate an in-flight binding or an old loaded instruction snapshot.

Use the execution cwd, not a resumed log's historical `Meta.cwd`, for new local
discovery. Bruh currently retains process context when switching sessions; a
future cwd-changing feature must rebuild all cwd-scoped resources together.

## Loading, context, and persistence

### Model-selected load

The loader prepares the full selected instructions as an ordinary `ToolResult`,
plus a typed native retained-context effect. Success is published only after the
host accepts that effect. The text contains a versioned, plugin-owned snapshot
envelope:

```text
format/version
source identifier + advertised path + skill base directory
name + document content digest
exact instruction text
```

The concrete codec should be unambiguous even if Markdown contains delimiter
text; a strict JSON payload is a sufficient first implementation. The text must
remain understandable to the model. A digest identifies bytes; it does not prove
trust or make a deleted source recoverable.

The text is for the model, not the state decoder. The typed effect supplies the
same snapshot as a ready-to-reattach context entry, keyed by namespace and stable
source identity. Only the host commits it, together with the successful result.
Arbitrary tool output containing the same JSON is not a load transition.

Publish this tool as `Async::Never` and `Concurrency::Exclusive` initially.
Loading never runs a bundled script or changes the working directory. Relative
resource paths resolve against the recorded skill directory, not cwd.

A missing, disabled, ambiguous, invalid, or oversized skill is an ordinary error
tool result and does not change loaded state. The same applies when the resulting
loaded set would exceed its budget. Concurrent loads must not independently pass
admission against stale state and jointly exceed that limit; serialized state
commit/admission belongs to the host's session transaction, not an executor-local
size check.
Do not truncate an instruction document and report a complete load.

### Explicit user invocation

Propose `:skills` for local listing and `:skill <name-or-id> [arguments]` for
invocation, following Bruh's existing command convention. Only a single-line
local command is parsed; multiline chat/pastes remain untouched. Do not scan
arbitrary user text for `$name`, which also occurs in shell commands.

A shared command helper resolves the current catalog and prepares **one expanded
user input** containing the original invocation, arguments, source information,
and instruction snapshot, accompanied by the same typed retention effect as a
tool load. Both frontends use a proposed structured native input entry in the
existing inbox; no JSON or magic marker in ordinary user text changes session
state. Expansion is deliberate command behavior, not a rewrite of ordinary chat input.
The snapshot is fixed when queued, just as queued text is fixed today. Loaded-set
admission must be checked against session state at delivery, just as for a tool
load; command preparation alone cannot reserve capacity or mark a skill loaded.
The entry is bound to the session generation for which it was queued; stale
entries must be rejected rather than applied after a session switch. The generic
delivery integration and rejection reporting are not present today.

This preserves the existing boundary: input submitted while tools run is
accepted only after their results. It does not fake an assistant tool call to
pretend the model requested a manually selected skill.

There is no generic command registrar today. Thin CLI/TUI dispatch glue is an
honest first integration; command semantics and expansion stay in the crate.
A future command registry can remove that glue without changing skills' format.

### Session and resume

Core owns a per-session retained-context map alongside conversation history. Its
`skills` namespace is the authoritative loaded set: source identity maps to the
active revision and exact ready-to-attach snapshot. The plugin defines those keys
and contents, but does not keep a separate mutable "loaded" cache.

The journal records both conversation and retained-context changes. Replay reduces
them independently: a conversation compaction replaces conversation only, never
clears the retained map. `Loaded`, resume, and session switching must carry both
projections. No SQLite side table, plugin database, or scan of old chat text is
the authority. In `--no-session` mode the same state exists in memory; resuming
without writes restores it but does not make subsequent changes durable.

- A load takes effect at delivered/recorded input or result, not at discovery or
  command preparation. Queued invocation text alone is not yet loaded state.
- Resume restores the loaded set and exact snapshots from durable records.
  Editing or deleting the installed file cannot rewrite that state.
- New invocations use the current catalog. A new revision replaces that source's
  active snapshot; old and new revisions can coexist in historical conversation.
- A session switch restores the destination session's loaded set; it must not
  import another session's skills through an `Arc` cache.
- Disabling/removing a catalog entry prevents future automatic loading. It does
  not unload its already loaded snapshot or revoke permissions retroactively.
- Resume never executes scripts, expands commands again, or reloads source files
  just because an invocation appears in history.
- With the plugin absent, core can still reattach stored provider-neutral content.
  Discovery and new skill loads are unavailable, not retention of existing skills.
  Unknown generic retained-context schema versions must fail explicitly, not be
  silently skipped.

The existing writer remains the sole journal authority. Atomic state/item commits
and fail-stop handling for uncertain writes require generic storage/core changes,
not a second journal writer opened by the plugin.

## Session-owned retained context

Use a narrow declarative primitive, not a general plugin KV platform or a chain
of arbitrary history rewrites. Conceptual data, not frozen Rust definitions:

```text
RetainedContext {
    namespace,
    key,
    revision,
    content: Item,
}

Session {
    conversation,
    retained: Map<(namespace, key), RetainedContext>,
    materializations,
}
```

`bruh-skills` uses its namespace and stable source identifier as the key. The
revision identifies the exact prepared snapshot. `content` is a standalone,
provider-neutral user message prepared by the plugin, containing the snapshot
and source/base-directory information. Core need not decode skill metadata.
Initially accept only plain text messages without provider `Opaque`, tool calls,
reasoning, or transient images; this is retained instruction context, not replay
of arbitrary executions. All map keys, revisions, and content are bounded.

The plugin renders this message at load time with an explicit explanation that
these are previously loaded instructions, **not a new request to repeat the
original invocation**. Arguments remain part of the original task, not a new
command embedded in reattachment. Core stores the ready-to-use message so resume
and later compaction need neither the plugin's renderer nor its source files.

### A load is one host-owned commit

A native tool result or structured native input can propose a retained-context
upsert alongside its ordinary conversation item. These are typed effects in the
Rust interface, not fields parsed out of model-facing JSON. The host grants a
namespace capability to the tool binding/command integration; ordinary model
messages, `read` output, and unadapted external tool results cannot mint effects
or write another owner's entries. Native plugins remain trusted code.

The agent serializes acceptance at its existing result/input delivery boundary:

```text
prepare item + retained upsert
validate capability, snapshot, and resulting retained-set budget
journal one change containing item + upsert + materialization association
install the committed conversation/state change
publish the successful item
```

The association records that the delivered item contains this revision's complete
instructions. It lets a surviving tool result or explicit invocation count as an
existing attachment. State and association are not inferred from delimiter text.
Replacing the same key updates its active snapshot; a repeated identical upsert
is state-idempotent. A failed, cancelled, denied, or over-budget load changes no
retained entry. Admission failure becomes an ordinary error tool result, or a
frontend command rejection, without publishing the prepared successful body.

An exclusive skills tool avoids needless parallel execution, but the actual
budget guarantee belongs to serialized host acceptance. The first slice supports
these effects only on immediate results and structured input, not deferred task
completion. Reject an unsupported effect-bearing deferred result explicitly.
No tool holds the session writer or mutates session state from its worker task.

### Journal and lifecycle

Add a generic session-change record that can append conversation items together
with retained-context updates and their materialization metadata. A projection
replacement records replacement Items and updated materialization metadata, but
has **no authority to clear or rewrite the retained map**. Replay folds both
projections independently. This is a new neutral `SessionWriter`/`Loaded` contract;
codec details and I/O stay in `bruh-session-store`.

Each accepted load is one complete journal record, not two appends that a crash
can separate. The existing journal writer/lease remains the sole writer for both
storage backends; SQLite remains a metadata catalog, not a second state authority.
A format change needs a new journal version and the existing explicit migration
path. Do not silently add unreadable records under the version-2 header or add a
second runtime historical decoder to the skills crate.

Validate before writing, make the journal change durable, then install in-memory
state and emit success. An uncertain write/sync failure stops execution until
reopen/replay; it is not an ordinary failed load to retry blindly. A catalog error
after a committed journal record must be distinguished from a failed journal
append so the effect is not repeated. Current `publish`/`commit_history` merely
report some write failures and continue; this proposal requires a generic
fail-stop/commit-outcome correction for these stateful operations.

Resume and session switching restore conversation, retained entries, and their
materialization associations as one session value. They do not replay tool code.
A session reset creates an empty retained map. Per-skill unload, if exposed, must
be an explicit retained-state removal, not a compactor decision; its command and
historical-text semantics need a separate decision. It must not claim to erase
instructions from original historical user messages or tool results.

### Final materialization, not model middleware

Core owns one deterministic finalizer at the actual main-provider dispatch
boundary, **after every model interceptor has transformed history**. Manual
compaction calls the same finalizer before committing its result:

```text
model interceptors (including automatic compaction) -> candidate conversation
                                                     |
manual compact -> candidate conversation -------------+
                                                     v
                  materialize(candidate, session.retained, known associations)
                  validate final history, coverage, and capacity
                  journal/install final projection if changed
                  dispatch provider, or return from manual compact
```

The retained map is read-only throughout this operation. Every concrete `next`
invocation, including interceptor retries, passes through the dispatch boundary;
there is no later history interceptor that can discard the attachments. An
unchanged candidate still gets a coverage check. Auxiliary summarization calls
remain separate and do not recursively trigger main-request materialization.
Their usage stays counted if finalization subsequently fails.

This fixes the earlier ordering problem without choosing whether a skills
interceptor goes inside or outside compaction. It also requires moving durable
history finalization from after the awaited provider call to before it. Neither
this finalizer nor retained-context state exists in today's `ModelInterceptor`
contract; merely registering another interceptor is not an implementation.

The finalizer uses generic materialization metadata, not skill parsing:

1. Validate the protected latest user input and its suffix against the original
   conversation. Exclude generated retained-context messages when choosing that
   boundary. Reject a reducer that drops the current task or breaks a tool exchange.
2. Transfer materialization associations only for unchanged original Items in the
   candidate. With today's `Vec<Item>` transform seam, an exact unchanged match
   can retain provenance; changed or summarized content cannot. Compare durable,
   model-visible content, not transient UI presentation. Stable session entry IDs
   can make matching cheaper later, but an ID alone must never certify altered text.
3. For each active key/revision, determine whether a complete, known materialization
   survives. No substring search, copied `<skill>` marker, or claim by the
   summarizer counts. Never reconstruct the retained map from these associations.
4. Remove redundant old **generated** attachments outside the protected suffix,
   and insert missing stored messages after the summary, before that suffix, in
   deterministic namespace/key order. Do not replay original tool calls or argument-
   bearing user invocations. Do not rewrite original history just to deduplicate it.
5. Validate complete coverage and the final protocol shape, then commit replacement
   Items and their associations together. Failure sends no incomplete main request
   and leaves the previously committed projection and retained set intact; uncertain
   persistence failures instead take the fail-stop path above.

Normal turns keep the original attachment position. The finalizer is idempotent:
no changed history means no extra write or copy, and no system/tool-prefix mutation.
After compaction reattaches a snapshot once, later turns reuse that position.
Two context owners cannot overwrite each other's namespaced state. Materialization
is declarative assembly rather than an ordered chain of plugin history edits;
semantic conflicts between different instruction texts are still possible. This
is not a sandbox against arbitrary trusted native code calling a provider itself.

Materialization metadata belongs to neutral session/core structures, not provider
`Opaque` or a skill-specific `Item` variant. Only ordinary Items reach providers.
Generated messages must not become the latest human request for boundary selection
or tool-gate input. Existing runtime notifications need not be reclassified as
part of this change.

### Capacity and diagnostics

Start with named, configurable byte budgets, separate for catalog metadata,
individual documents, and the complete retained instruction set. Initial candidates
are 32 KiB, 64 KiB, and 64 KiB respectively, to be validated against fixtures before
a spec. Admission accounts for the rendered retained content, including wrappers,
not only raw Markdown. Host limits apply to the aggregate across namespaces too.
Catalog omission is allowed with disclosure; omission or truncation of an active
instruction snapshot is not. Refuse a new load rather than evict an existing one.

These are byte limits, not purported tokenizer measurements or proof that a request
fits a particular model. If a model/configuration change or irreducible recent
context makes insufficient capacity known, stop before dispatch. Provider-side
context-limit rejection can still occur; surface it rather than retry without
retained instructions. Do not compact repeatedly without progress or copy Claude's
bounded best-effort retention policy onto this contract.

Because core now owns commit and materialization, failures and state changes can
be exposed as neutral Events; define any new event payloads in the relevant spec.
Events are notifications after the decision, not awaited hooks or persistence.
Neither core nor the plugin prints. References and script outputs remain ordinary
history initially; guaranteeing their retention is a separate policy.

## Trust and non-goals

Skill metadata is instruction-bearing content too. Loading a repository catalog
is a trust decision, not a harmless directory listing. The first slice must make
project discovery explicitly disableable and visible, with an opt-in policy for
untrusted repositories; it must not silently equate "checked into git" with
trusted. Bruh does not currently supply a general workspace-trust service.

A skill cannot alter tool gates, install MCP servers, obtain credentials, execute
setup at discovery, or grant itself permissions. Bundled scripts run only through
ordinary tools and their policy. Native plugins themselves are trusted Rust code;
this proposal does not sandbox them.

Not in the first slice: package installation, marketplaces, remote skill sources,
WASM loading, subagent/fork execution, shell preprocessing, automatic dependency
installation, or full compatibility with vendor-specific frontmatter.

## Alternatives and decision

**Catalog + ordinary `read` only.** Excellent prototype and essentially pi's
minimal path. Rejected as the full design because it cannot reliably distinguish
activation from arbitrary reads or preserve the selected document through Bruh's
current tool-output pruning. Users can still read a skill manually, but that does
not silently opt every read into retention.

**System-prompt injection of all bodies.** Rejected: wastes context, changes the
prompt prefix as skills activate, and conflates startup policy with selected
workflow instructions.

**Dedicated core skill state and journal records.** Rejected in favor of generic
retained-context records. The plugin owns skill identity and rendering; core owns
retention, atomic session commits, and materialization of neutral content. No
`Item::Skill`, skills table, or provider-specific skill protocol is needed.

**History-derived state plus `HistoryReconciler`.** Superseded. It can preserve
snapshots if every rewrite carries complete state checkpoints, but makes state
survival depend on maintaining a second encoding inside the reducible transcript.
An independent retained map gives compaction no authority over loaded state.

**General plugin KV plus arbitrary context hooks.** More general than this feature
needs. Ready-to-attach retained content avoids a plugin-specific replay renderer,
required-plugin availability policy, and ordered history-mutating hook chain.
Introduce general persisted plugin data only when a consumer needs state that
is not retained model context.

**A skills-specific compactor decorator.** The first draft proposed
`SkillsCompactor<C>`, which can implement history retention with today's native
traits. It does not supply independent session state or atomic load commits.
Core's generic finalization handles every selected compactor instead; skills
neither owns the compaction engine nor chooses its position in a middleware chain.

**Finish the plugin platform first.** Rejected: native tool and compactor
composition already exists. Skills should test those seams, not wait on WASM.

## Implementation sequence and acceptance tests

This RFC authorizes no implementation by itself. Once agreed, update the relevant
specs first, then implement in slices:

1. Generic retained-context and session-change contracts in core; journal codec,
   explicit migration, atomic commit outcomes, and replay in session-store. Extend
   resume/switch to carry state and materialization metadata with conversation.
2. Generic finalizer at every main-provider dispatch and manual compaction; fix
   pre-provider durable commit and test with a non-skills retained message first.
3. Typed immediate-result/input effects, namespace capabilities, serialized
   admission, and fail-stop storage handling. Test denied/cancelled/stale effects.
4. Native skills crate: discovery, snapshots, ready-to-attach rendering, catalog-
   bound tool publication, and command helpers. Thin CLI/TUI wiring uses those
   generic interfaces; ordinary/multiline input remains unchanged.
5. End-to-end resume/switch, plugin-absent, and cross-provider fixtures, then
   optional live watching. All tests use temporary files and recorded content.

These are development slices, not independently shippable levels of retention.
Skills support is incomplete until the session-state contract holds end to end.

Required regression cases include same-name skills; symlink duplicates/cycles;
malformed YAML/UTF-8; edited/removed sources; tool-selection exclusions; disabled
invocation; unavailable scripts; catalog omission visibility; load admission and
capacity failures without eviction; delimiters inside Markdown; repeated
compaction; no-progress compaction; and concurrent reload during a model step.
Test that a reducer can remove every old skill body outside the protected suffix
without changing retained state, and that finalization restores complete bodies.
Cover automatic and manual entry points, middleware order, and multiple `next`
invocations. A finalization or journal failure must prevent the main request from
observing an uncommitted replacement.

A journal round trip must restore the exact loaded set, active revisions, bytes,
and source information. Assert loaded-state equality before/after every successful
compaction and complete attachment in the next request. Failed or over-budget
loads must not change the set; concurrent load admission must respect the aggregate
budget. Compaction must preserve complete loaded instructions without orphan calls,
turning a checkpoint into the latest human request, duplicating every prior
checkpoint, or rerunning original arguments. Test load -> edit/delete file ->
compact -> resume, and session A -> B -> A, with no model/network access. Cover
active-revision replacement, failed queued-load admission, and capacity failures
after model/configuration changes; none may silently unload an existing skill.

Crash fixtures must demonstrate item/state atomicity, including a torn final
record and a catalog failure after a committed journal change. Verify that a
plain-text imitation of an effect cannot alter retained state; changed text with
an old materialization identity must not count as complete coverage. Two namespaces
cannot overwrite each other. Resume and compact with the skills plugin absent,
and assert that saved neutral content still reattaches with no source-file reads.
Normal requests must not reappend complete existing attachments or mutate the
system/tool prefix. Test both storage backends and in-memory sessionless operation.

The implementation must leave `cargo build`, `cargo test`, and
`cargo clippy --all-targets` clean. No provider network calls in tests.

## Sources

Inspected 2026-09-13. Public documentation can change; source links are pinned
where implementation code is available.

- [Agent Skills format](https://agentskills.io/specification): portable directory
  layout, metadata, and progressive disclosure.
- pi at `71dca871bc80b6bc97be37f0ca3189399d651fff`:
  [skills guide](https://github.com/badlogic/pi-mono/blob/71dca871bc80b6bc97be37f0ca3189399d651fff/packages/coding-agent/docs/skills.md),
  [catalog loader/formatter](https://github.com/badlogic/pi-mono/blob/71dca871bc80b6bc97be37f0ca3189399d651fff/packages/coding-agent/src/core/skills.ts),
  [system prompt](https://github.com/badlogic/pi-mono/blob/71dca871bc80b6bc97be37f0ca3189399d651fff/packages/coding-agent/src/core/system-prompt.ts),
  [command expansion and session writes](https://github.com/badlogic/pi-mono/blob/71dca871bc80b6bc97be37f0ca3189399d651fff/packages/coding-agent/src/core/agent-session.ts),
  [coding-agent compactor](https://github.com/badlogic/pi-mono/blob/71dca871bc80b6bc97be37f0ca3189399d651fff/packages/coding-agent/src/core/compaction/compaction.ts),
  [summary serialization](https://github.com/badlogic/pi-mono/blob/71dca871bc80b6bc97be37f0ca3189399d651fff/packages/coding-agent/src/core/compaction/utils.ts),
  [session projection](https://github.com/badlogic/pi-mono/blob/71dca871bc80b6bc97be37f0ca3189399d651fff/packages/coding-agent/src/core/session-manager.ts),
  [extension runner](https://github.com/badlogic/pi-mono/blob/71dca871bc80b6bc97be37f0ca3189399d651fff/packages/coding-agent/src/core/extensions/runner.ts),
  [extension API and persistence](https://github.com/badlogic/pi-mono/blob/71dca871bc80b6bc97be37f0ca3189399d651fff/packages/coding-agent/docs/extensions.md).
- Codex at `1715e55076737158ba61d43158ede504de6d4ce1`:
  [context fragments](https://github.com/openai/codex/blob/1715e55076737158ba61d43158ede504de6d4ce1/codex-rs/ext/skills/src/fragments.rs),
  [turn contribution](https://github.com/openai/codex/blob/1715e55076737158ba61d43158ede504de6d4ce1/codex-rs/ext/skills/src/extension.rs),
  [catalog policy](https://github.com/openai/codex/blob/1715e55076737158ba61d43158ede504de6d4ce1/codex-rs/ext/skills/src/catalog_prompt.rs),
  [catalog updates](https://github.com/openai/codex/blob/1715e55076737158ba61d43158ede504de6d4ce1/codex-rs/ext/skills/src/world_state.rs),
  [request tests](https://github.com/openai/codex/blob/1715e55076737158ba61d43158ede504de6d4ce1/codex-rs/core/tests/suite/skills.rs),
  [local compaction](https://github.com/openai/codex/blob/1715e55076737158ba61d43158ede504de6d4ce1/codex-rs/core/src/compact.rs),
  [remote-v2 retention](https://github.com/openai/codex/blob/1715e55076737158ba61d43158ede504de6d4ce1/codex-rs/core/src/compact_remote_v2.rs),
  [contextual skill classification](https://github.com/openai/codex/blob/1715e55076737158ba61d43158ede504de6d4ce1/codex-rs/core/src/context/contextual_user_message.rs),
  [user-message classification](https://github.com/openai/codex/blob/1715e55076737158ba61d43158ede504de6d4ce1/codex-rs/core/src/event_mapping.rs),
  [turn injection ordering](https://github.com/openai/codex/blob/1715e55076737158ba61d43158ede504de6d4ce1/codex-rs/core/src/session/turn.rs),
  [replay](https://github.com/openai/codex/blob/1715e55076737158ba61d43158ede504de6d4ce1/codex-rs/core/src/session/rollout_reconstruction.rs).
  [Public skills guide](https://developers.openai.com/codex/skills/).
- Claude Code: [skills documentation](https://code.claude.com/docs/en/skills),
  especially **Control who invokes a skill**, **Skill content lifecycle**,
  **Edit a skill during a session**, and **Skill descriptions are cut short**;
  [public changelog](https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md).
