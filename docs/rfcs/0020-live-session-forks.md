# RFC 0020 — Fork a live session without stopping it

**Status:** accepted; implementation follows [live session forks](../specs/forks.md).
The first slice provides Fork and open for independently hosted roots, while
fork-and-send, historical cutoffs, cross-process live capture, child promotion,
and workspace isolation remain later extensions. This RFC records the rationale
and broader rollout, not process cloning or in-place session switching.

## Decision

A human can fork a session **while its model is generating, its tools are running,
or it is compacting**, open the fork, and pursue a different thought immediately.
The source keeps running. Fork creation never waits for its turn to end, submits
an idle-only action to it, cancels it, or redirects its output.

A fork is an independent session with a fresh root agent, reconstructed from one
immutable snapshot of the source's committed records. It is not another view of
the same agent and is not a child owned by the source's agent tree.

```text
source:  [committed prefix P] ─── generating / tools ─── later source records
                    │
                    └── snapshot P ─── new session ─── new thought ─── new work
```

Most work belongs in storage, application/session hosting, and frontends. Reuse
ordinary agent construction, replay, input delivery, provider calls, and teardown.
Permit a small provider-neutral **read-only committed-snapshot interface** in core
and require owner-safe operation handles before shipping live forks. Neither is a
fork-aware inference state machine: do not add a fork phase, clone a running agent,
or introduce `Action::Fork` into its ordered input queue.

## Why

The useful moment to branch is often before the current answer finishes:

- Another approach occurs while the model is still thinking.
- A tool has a long wait, but its preceding results are enough to explore an
  alternative.
- The user wants two agents to pursue different next steps from the same context.

An idle-only fork makes that moment wait behind exactly the work the user is
trying to branch around. Cancelling the source loses the parallel exploration.
Appending the new thought to the source's inbox changes that conversation rather
than creating an independent one.

This proposal concerns conversation state. Both sessions still see the same
working files and external services. A separate workspace-isolation feature may
build on it later.

## Existing pieces and the actual gaps

- [`main.rs`](../../crates/cli/src/main.rs) already treats `--resume SOURCE
  --session DESTINATION`, when the paths differ, as a journal fork: create the
  destination, append the complete loaded records, and resume a fresh agent.
  There is no need to invent another history format.
- [`SessionStore`](../../crates/core/src/session_store.rs) separates read-only
  `load` from leased writers. The local backends share the
  [journal codec](../../crates/session-store/src/journal.rs), atomic record batches,
  and private [file writer](../../crates/session-store/src/file_writer.rs).
- [`commit_records`](../../crates/core/src/agent.rs) writes a record group, applies
  its records, then publishes the accepted log. The
  [`Commands`](../../crates/core/src/plugin.rs) handle already holds a shared,
  copy-on-write `Arc<Vec<SessionRecord>>` and a session generation behind a
  read/write lock. Commands can inspect that snapshot without borrowing the agent
  across a provider or tool await. There is no dedicated public snapshot accessor,
  and publication currently extends/clones the log while holding the write lock;
  its hold time is not guaranteed short.
- [`Agent::resume`](../../crates/core/src/agent.rs) reconstructs fresh state and
  repairs unanswered tool calls. Its idle restriction applies to the **new agent**,
  not to the source from which its records came.
- The [web conversation hub](../../crates/web/src/conversation.rs) already owns
  multiple live roots. The TUI currently drives one root and replaces its session
  in place. Retaining several live session owners is a frontend/application gap.

**Reading an active journal is not yet the complete live-snapshot contract.**
The reader captures a file extent and tolerates an incomplete final record, but
can also accept a syntactically complete, unterminated final JSON record. A reader
may observe bytes before the writer's sync and before runtime acceptance and
publication. A read-only load is useful for saved replay; it must not silently be
advertised as an atomic snapshot of an active agent's accepted state.

Relevant contracts: [sessions](../specs/session.md),
[input](../specs/input.md), [scheduling](../specs/scheduling.md),
[plugins](../specs/plugins.md), [agents](../specs/agents.md),
[lifecycle](../specs/lifecycle.md), and [web](../specs/web.md).

## Goals and non-goals

Goals:

- Capture a live prefix without waiting for model, tool, or auxiliary work.
- Accept the alternative thought into the new session, never the source.
- Keep both agents and their independently owned work running.
- Preserve canonical history and replay behavior, not a frontend reconstruction.
- Work for live sessions whose journals are deferred or persistence is disabled.
- Give the fork a durable, independently resumable identity before acknowledging
  a persistent fork as ready.
- Make cutoff, pending work, ownership, and failure behavior explicit and testable.

Not in the first slice:

- Copying an in-flight provider request, token generator, tool future, process,
  browser tab, task table, or whole subagent tree.
- Including unfinished streamed text or private reasoning in a fabricated
  completed assistant message.
- Forking at an arbitrary historical message or editing old messages.
- Git branches/worktrees, filesystem snapshots, merges, or automatic comparison
  of the answers.
- A new model-visible fork tool, automatic branching, or ACP protocol extensions.
- A constant-time persistence guarantee for an arbitrarily large history.

## 1. The fork point is a committed publication

Capture the source's most recent fully published record group when the host
handles the fork request. This is the linearization point, not the browser's last
rendered token, a client timestamp, or the later time at which copying completes.
The returned cutoff identifies that publication. Do not chase subsequent source
appends while persisting the fork.

Capture is valid during `AwaitingProvider`, `RunningTools`, stop checking, retries,
compaction, and idle. An atomic batch is either wholly included or wholly absent.
No preflight projection, rejected proposal, uncommitted write, or half-applied
plugin update can enter the snapshot. A committed compaction is included normally;
an auxiliary compaction request still in flight is not.

The snapshot contains the complete logical record prefix, not just current
context Items or the rendered transcript. Preserve superseded history,
compaction records, plugin facts, usage and auxiliary accounting, execution traces,
durable attachment references, and opaque provider replay data in their original
order. Use the journal codec's replay projection, not extra transient fields that
happen to be present in an in-memory Item.

Live text and reasoning deltas are not canonical history. If the source has
accepted the user's question and is streaming its response, the fork includes
the question and preceding records, not that unfinished response. Its UI says so.
A partial/error response already committed under the normal protocol remains an
ordinary recorded fact; this feature does not reinterpret it.

Queued but unaccepted human messages, controls and actions, unsent drafts,
completion notifications, and current provider/auxiliary attempts are not copied.
A later source result never flows into the fork implicitly.

## 2. A small neutral snapshot seam, not a fork-aware core

Expose an immutable capture handle through the existing read-only agent/command
handle, or an equivalently narrow neutral interface. Illustrative shape only:

```rust
struct SessionSnapshot {
    source_incarnation: String, // opaque; cannot alias another host incarnation
    source_generation: u64,
    session_path: Option<PathBuf>,
    publication: u64,
    record_count: usize, // explicit logical cutoff, including non-Item records
    records: Arc<Vec<SessionRecord>>,
    settings: Settings, // effective provider, model, explicit effort
    cwd: PathBuf,
}
```

The host supplies the public source session/agent identity; the snapshot also
binds its runtime/log incarnation and optional canonical journal identity. This
prevents an in-place source replacement being mislabeled with the previous
session's identity. These are not provider identities, and host paths are not web
response fields. `publication` identifies a captured state within that source
lifetime, including metadata changes that need not append a journal record.
The incarnation must remain unambiguous across host restarts; today's process-local
`LogId` counter alone is not sufficient. Persist the explicit record cutoff with
lineage: a metadata-only publication number is not a durable journal position.
Exact type, backing representation, and method names are implementation choices.

Requirements:

- Capture clones a shared immutable handle under a short lock. Serialization,
  filesystem operations, replay, and provider/catalog lookups happen after that
  lock is released, outside the UI executor. This requires auditing/changing the
  current publication critical section: a retained snapshot can force a deep
  `Arc::make_mut` copy there. An accessor alone cannot deliver the promised capture
  latency. Prepare expensive publication work outside the capture lock, or use an
  immutable/chunked backing that keeps both snapshot and publication costs bounded
  appropriately, without whole-log copies on every commit.
- Records, effective settings, cwd, and generation describe one coherent accepted
  state. Do not combine a record snapshot with a racing inbox snapshot or a stale
  journal header. Pending desired settings are not effective settings.
- Publish only after successful acceptance. Publish initial empty-session state,
  successful replay/session installation, and effective settings/directory changes
  too, even if they add no conversation record. Session installation must publish
  its new identity, records, and metadata together, not the current separate
  Commands-log and Inbox-path updates. A failed append must not advance the
  snapshot; a post-commit catalog error follows existing committed-journal semantics.
- A snapshot survives later source appends, session replacement, or close without
  retaining the source's live execution owner. Captured data is sufficient to
  finish the fork after the source disappears.
- Fresh fork handlers and publications cannot mutate or publish into the source's
  `Commands` handle. Construct fresh runtime state; copying internal runtime
  structs is not a substitute for replay.
- Retain the existing copy-on-write discipline. Do not copy the entire log on
  every publication to optimize a feature requested rarely. Account for retained
  snapshots and release them after construction or cancellation.

This is the proposed core snapshot addition; operation-handle isolation below is
an additional prerequisite. Core still does not create fork files, allocate fork
IDs, know frontend navigation, or launch another session. It keeps no fork graph
and does not acquire a second input authority.

A strict zero-core-change implementation is possible only if an existing public
boundary can provide these guarantees. Do not use a journal read, a long-held
agent lock, or a dummy plugin command merely to avoid a small honest interface.

## 3. Create an independent session

The application owns a fork job, bound at submission to the selected source
identity and generation, not to whichever conversation happens to be visible
when IO completes.

1. Validate the human request and reserve a fresh destination identity.
2. Capture the immutable prefix and effective settings immediately. Reject a
   stale source selection instead of forking a different session.
3. In background work, construct an independent destination using the normal
   configured root-session factory. Inherit cwd and effective provider/model/
   effort unless the request explicitly and successfully overrides them. Install
   all required root plugins; the existing child-agent factory is not equivalent
   and can omit namespaces present in a root journal.
4. Persist the captured records into a private destination journal, replay the
   codec-normalized records into the fresh agent, and persist any destination-only
   recovery facts with the destination writer attached. Never let replay repair
   fall back to a source writer.
5. Finish destination settings, provenance, and catalog publication. Register the
   ready session with its own runner and resource owner.
6. Open the fork. If the user chose **Fork and send**, submit that request's thought
   once to the new inbox, retain its delivery obligation through durable journal
   acceptance, and let the new runner start immediately. Enqueue alone is not the
   acceptance acknowledgment described below.

The source does not participate in steps 3–6 and is never paused for them.
Creating the new agent does not automatically resubmit the source's last user
message or continue an inherited goal. Without an explicit initial thought, the
new agent remains idle and ready for the user.

Fork setup is independent of the source turn, not free: copying, fsync, replay,
and required destination setup take time. The UI can show a new session/composer
as initializing immediately; input belongs to that destination and must not be
lost if setup fails. Do not add an avoidable network metadata lookup, whole-turn
barrier, or inference request just to fork. Reuse already-known validated settings
where possible and show any genuine destination/provider admission wait.

## 4. Running tools are history, not inherited execution

At the cutoff, some recorded calls can lack results. Keep completed results that
are already in the prefix. Close only unanswered calls in the destination before
its next provider request, using existing replay/repair behavior.

These are **may-have-run** repairs, never proof that a tool did not execute. The
current core repair uses `Synthetic::MayHaveRun`; retain that conservative meaning.
The original tool may still be running and may still produce side effects. Never
restart it automatically, cancel it in the source, or append the fork's repairs
to the source journal.

A copied result can mention a background `future_id` even though its call is
already answered. That handle remains owned by the source. **Today's task tables
start numeric IDs independently at 1**, so a fresh table alone is insufficient:
an old receipt can alias a new destination task. This is a known prerequisite,
not a question a warning banner can solve.

Use owner-qualified/otherwise provably nonaliasing operation handles, with checks
across direct tools, scripts, collection, and cancellation. The implementation
spike must specify schema and legacy-numeric compatibility. In particular, copied
legacy IDs must never resolve to unrelated new destination operations. Merely
resetting a counter, allocating process-global counters that restart next launch,
or parsing arbitrary tool-output strings to rewrite IDs is not sufficient.
Do not ship live forks until this invariant has a machine-enforced solution.

Any provider-visible fork notice must make the lack of transferred execution
clear; neutral lifecycle context belongs to application wiring, not invented tool
output or a fake human message. The notice supplements handle validation; it does
not replace it.

Do not restore the source's agents manifest or delivery queue. Historic agent
messages remain history, not pending requests to reissue. Do not send replies,
notes, or completion notices back to old requesters simply because the copied
history names them. Replay builds fresh plugin state; the existing stop-policy
recovery pauses inherited active goals until explicitly resumed in the fork.
Unknown required plugins fail construction visibly rather than losing their facts.

## 5. Persistence, provenance, settings, and accounting

Implement destination construction in `bruh-session-store` and application
wiring, using the shared codec. Do not copy a mutable file with `cp`, hard-link
source and destination, invent a frontend journal encoder, or reinterpret only
`Loaded.items` as the original log.

A persistent fork is a deliberate new session, not a lazy empty chat. Creation
must refuse existing destinations, retain private permissions, and expose either
a complete resumable fork or an explicit construction failure. Stage construction
outside normal catalog discovery, complete data/settings writes, and publish only
after success. The current `create` plus `append_records` composition alone does
not guarantee atomic publication: `create` already registers a header-only journal.
The storage implementation must address that gap rather than hide it in the UI.

Failures cannot alter the source. Remove only known-unpublished job-owned staging
artifacts. An uncertain or already-committed destination is not blindly deleted or
rewritten. A post-commit catalog failure is reported as a recoverable fork identity,
not permission to repeat the creation under a different ID.

Record lineage as local storage/application metadata: source session identity,
optional source agent, publication/cutoff, creation time, and the new identity.
For the web, extend its frontend-owned settings/provenance representation rather
than overloading provider/model fields. The implementation must decide its shared
storage representation before adding lineage to the picker; no new conversation
Item or provider-specific journal field is needed. Destination settings preserve
current effective settings, not pending source actions or old header defaults.
A suggested title such as “Fork of …” is frontend metadata, not a model naming call.

V1 deliberately matches saved-session replay for transient Item fields. The
current [Item codec](../../crates/core/src/item.rs) skips some live images and
presentation fields. Do not retain those in the first in-memory fork only to lose
them after its first reopen. Normalize through the shared journal codec and
rebuild supported presentation from durable execution records. Durable uploaded
objects/file references remain available; transferring additional live-only image
payloads requires an explicit durable representation, not an accidental Rust clone.

The new canonical journal path gives the fork a fresh provider-routing identity
under the existing session contract. Do not copy a provider connection's mutable
continuation state or promise prompt-cache affinity/cache hits. Provider replay
validation remains provider-owned.

Preserve inherited usage records and normal replay accounting in v1. No provider
work is performed again merely to recreate history; copied usage is historical,
not newly measured spend. Fork-local usage begins after the cutoff. Across a fork
family, do not sum each session's full cumulative cost as distinct spend. A UI can
label inherited versus newly incurred work without rewriting the accounting log.
In-flight source usage not yet recorded stays with the source when it arrives.
Inherited usage is not a fresh measurement of a destination provider request;
show current context measurement as unavailable until measured there. If existing
replay cannot express that independently of historical totals, add a narrow
neutral replay/accounting option rather than erase usage or invent a measurement.

Attachments already referenced by copied records must remain readable. Existing
immutable uploaded objects can be referenced without re-uploading them; any future
cleanup must respect both sessions. Unsent attachment drafts do not transfer unless
explicitly supplied with Fork and send. Ordinary file paths still refer to shared,
mutable files; the fork does not freeze their contents.

## 6. Frontends own concurrent session lifetimes

### Web

Add a human-only `ForkConversation` operation to the existing service, taking the
source identity, a request/idempotency key, optional initial input/attachments, and
validated optional settings overrides. Resolve one pinned snapshot per request.
The operation returns the destination identity or a queryable creation outcome;
retries with the same key reuse that job and cutoff, never create another session
or submit the initial thought twice. Reject reuse of a key with different
arguments. Persist the key/destination/cutoff association with published fork
provenance; bound retention of in-progress jobs and transient outcomes. Define a
finite retry window using expiring/verifiably time-bounded request keys or creation
tickets. An expired or retired key returns an explicit expired/unknown-outcome
result; forgetting a key must never make its old retry a new creation request.
Retained published-fork metadata can still resolve an existing destination after
an in-memory cache entry is evicted. The exact representation is a spike decision.

Creating the session and admitting its initial thought are distinct milestones.
A queued inbox receipt is not durable acceptance. Within a live host, one job owns
one submission; retries observe its delivery state. After a crash, never infer
acceptance from matching message text or a metadata bit written separately from
the message. Either use a durable request marker committed atomically with the
initial input through the existing grouped-input machinery, or report uncertain
initial-input delivery and require explicit inspection/retry. An incomplete job
whose captured data cannot be recovered fails explicitly; it cannot silently
recapture a later source prefix under the same key. Exactly-once admission does
not promise exactly-once model/tool execution across process crashes.

A `Watch` stream for the source continues unchanged. The browser can navigate to
the destination and watch it while another tab still watches the source. Follow
normal authentication, project validation, opaque IDs, and input-size bounds;
never accept a client-supplied host journal path or forged snapshot records.

Show **Fork** during generation and tool execution, not a disabled idle-only
button. The source draft is preserved by default; the fork starts a separate
composer. An explicit Fork and send captures its supplied thought/attachments.
Clear a source draft only after destination acceptance and only if the draft
revision still matches, so newly typed text is not erased by a late response.

### TUI

Add a frontend session host owning multiple independent session runners and their
resources. It retains each session's driver, agent tree, process/task authorities,
MCP/config resources, drafts, and per-session view state. The selected session is
a view/input target, not the sole lifecycle owner. Drain nonselected sessions'
events into their own projections and activity indicators, never into the visible
session's transcript or inbox.

`:fork` opens an independent branch immediately, including during provider/tool
work. A separate explicit Fork and send affordance can submit the alternative
thought. Switching between these live views does not call `Agent::switch_session`,
`Action::Resume`, or `Agents::attach_root` on the source. Those existing operations
remain destructive/in-place session replacements, not view selection.

The user can return to the source and see the answer it finished in the meantime.
Stop targets the selected session's current turn. Closing a session gracefully
ends only its owned subtree; quitting the TUI drains/terminates all hosted sessions
under the existing bounded graceful-then-hard shutdown policy. A background view
is not permission to leak work after the terminal exits.

### Saved-session CLI behavior

Keep the existing explicit-source/destination startup fork working. A convenience
flag can reuse the same construction helper, but must distinguish saved journal
replay from a live owner's committed snapshot. Cross-process live snapshots require
an owner IPC or a separately specified storage snapshot protocol; a plain file
read must not silently claim the stronger live-publication semantics. Live
in-process forks, including sources without journals, are the first target.

Forking an existing child into a new root can follow once the same source capture
and identity rules are exposed by the agents host. Copying its sibling/descendant
tree or creator obligations is still outside this proposal.

## 7. Cancellation, isolation, and bounded work

- Cancelling fork setup cancels only that job and its not-yet-adopted destination
  resources. It cannot signal the source's turn, processes, agents, or controls.
  After adoption by the live-session host, a dropped HTTP request is not ownership
  of the destination run; use its explicit Stop/Close operations instead.
- Closing the source after capture does not invalidate owned snapshot data.
  Closing it before capture yields an explicit stale/gone-source failure.
- Closing a view does not necessarily close its live session; make the frontend's
  stop/close/quit distinctions visible and preserve the existing ownership rules.
- Two forks from one prefix receive different identities and independent writers.
  Two conflicting destination creations never overwrite one another.
- The job is owned by the application session host, not an untracked detached
  task. Bound concurrent fork construction and retained snapshot memory; reject
  overload clearly rather than waiting behind the source's model request.
- Shared configuration/provider clients may be reused where their concurrency
  contract permits. Mutable execution owners and cancellation scopes are not
  shared. In particular, `Registry::clone` shares executors, and `Agent::new`
  retains an existing `tasks` registration: passing the source registry can expose
  its task-control tool in the fork. Use fresh session-bound registrations and
  review every reused executor for captured source authority. Expose real provider
  admission limits; do not add a global agent lock.
- Files, external accounts, browser/service state reachable through the same
  configuration, and tool side effects are not isolated by copying a conversation.
  Existing gates/permissions still apply; a fork grants no new authority.

## Alternatives rejected

**Wait for idle, enqueue Resume, or stop and then copy.** Prevents the intended
parallel exploration or changes the source's work.

**Clone `Agent`, `State`, `PluginRuntime`, or a running driver.** Copies runtime
ownership or shared publication state, not an independent session. Reconstruct
fresh handlers and execution owners from immutable facts instead.

**Copy the visible transcript or streamed text.** Loses canonical records, native
replay data, compaction/plugin semantics, and protocol boundaries. Draft reasoning
and partially formed tool calls are not completed conversation facts.

**Call ordinary read-only `load` and assume it is a published live snapshot.**
The source file and its accepted runtime publication have different boundaries.
Storage-only live snapshots remain possible future work, but need an explicit
committed-prefix contract and effective-settings story.

**Share a base journal indefinitely in v1.** Persistent prefix sharing/reflinks
might reduce large-history copy cost, but introduce lifetime, cleanup, migration,
lease, and accounting questions. Start with independent journals; preserve an
immutable cutoff so a later storage optimization need not change semantics.

## Rollout

1. Add and test the neutral committed-snapshot read boundary, including coherent
   effective settings and publication after complete groups. Specify and enforce
   nonaliasing operation-handle ownership, including legacy receipt behavior. No
   fork-aware agent phase or queue action.
2. Add tested private destination construction, independent identity, recovery,
   settings/provenance, codec-normalized root replay, and fresh registrations.
3. Ship live web Fork and open through its existing multi-conversation host.
   Show creation progress and source activity; do not wait for the source turn.
   Durable Fork and send remains a separate extension.
4. Introduce TUI multi-session ownership and live-view switching, then wire
   `:fork` to the same service. This is not “done” if the TUI stops the source.
5. Unify the existing CLI startup fork with the helper and document the distinction
   between saved-source replay and live capture. Consider child-root capture,
   historical cutoffs, and worktree isolation separately.

The accepted contract in `docs/specs/forks.md` and the session, lifecycle, web,
and panel specs record these decisions. This RFC preserves the alternatives and
extension proposals; the specifications define the implemented first slice.

## Acceptance tests

Use deterministic in-memory providers, recording writers, local fixtures, and
explicit latches. No network or timing-dependent sleeps to prove concurrency.

- Hold a source provider request open indefinitely. Fork, durably admit a new
  thought, and observe a destination provider request **before releasing the
  source**. The source still completes normally afterwards.
- Hold a foreground tool, a handed-off background operation, a stop check, and a
  compaction request in separate tests. Each permits independent fork progress.
- Race capture with grouped commit, failed append, plugin preflight/rejection,
  plugin application/publication, settings change, and cwd change. Observe a
  complete coherent publication, never a mixed or speculative snapshot.
- Grow, compact, replace, and close the source after capture. Destination records
  remain exactly the selected prefix, followed only by its own repair/new records.
- Verify drafts/deltas and queued source input are excluded; committed source
  user input and completed tool results are included.
- Fork an unanswered call after its side effect has actually started. No second
  execution occurs; only the destination receives may-have-run repairs. The source
  receives its genuine result and no fork-caused cancellation.
- Copy a background receipt and create a destination task with a colliding local
  numeric ID. The old reference cannot collect or cancel the new task. Test agent
  request IDs similarly: no copied obligation can deliver into the source tree.
- Verify full durable-record fidelity, opaque data/attachment references/traces,
  compaction replay, required-plugin failures, inherited paused goals, and
  historical/new accounting. Compare the first fork request with its post-restart
  replay projection so skipped transient image/presentation fields cannot cause
  different history after reopening. Verify source task executors are not reused.
- Fork a deferred unsaved session and a persistence-free source without forcing a
  source journal into existence or acquiring a source writer lease.
- Fail destination writes, settings persistence, replay, catalog publication, and
  resource setup; cancel construction and lose its response. Preserve the source,
  report uncertain committed destinations, and retry a request without duplicate
  forks or initial input. Never expose a partial fork as a ready empty chat.
- In TUI and web, switch to the fork while the source continues; route input,
  streamed output, drafts, diagnostics, Stop, and completion to the correct owner.
  Test stale UI responses and source-generation changes explicitly.
- Close either session and verify the other survives. Quit the host and verify
  both roots and all their owned work are reaped, including during construction.
- Verify attachments remain usable, no extra authority is granted, and fresh
  session/provider-routing identities do not alias the source's runtime handles.
- Measure capture/creation/replay/input-submission separately on large logs. Capture
  work must not scale with log size on the UI path or wait for a provider await;
  background persistence/replay cost is allowed to scale with the snapshot.

## Questions to settle during the implementation spike

- Exact placement/name of the read-only snapshot handle and effective-metadata
  publication, without expanding it into a general mutable agent-control API.
  Identify any narrow replay options needed for destination context-measurement
  invalidation and a truthful fork-local unanswered-call explanation.
- The backend-owned atomic publication and lineage representation shared by
  SQLite+JSONL and JSONL-only storage, including uncertain-commit recovery.
- The smallest backwards-compatible operation-handle identity fix for the known
  historical numeric-ID aliasing problem. Owner isolation is mandatory, not a
  frontend string-rewriting workaround.
- TUI navigation and explicit close affordances for concurrently live sessions;
  a fork must not silently change ordinary saved-session resume semantics.
- Fork creation idempotency/outcome retention bounds and durable initial-input
  markers versus explicit uncertain-delivery recovery; no content-based dedup.
- Resource admission limits and later non-root source capture after root forks
  satisfy the same identity and lifecycle contracts.
