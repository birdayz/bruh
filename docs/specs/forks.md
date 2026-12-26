# Forking

A fork copies a conversation's accepted journal prefix into a new, independently
owned conversation. Web and terminal both use [`ForkConversation`](web.md#forking)
and then open the returned conversation. They do not send a message on open.

The source need not be idle: forking neither interrupts it nor waits for its
turn. A running source continues whether or not a frontend watches it. After
the fork opens, the source follows its host's usual ownership rules: a daemon
may reclaim an idle unwatched conversation; the embedded host closes its
conversations when the terminal exits. Select the source from the ordinary
session catalog (Ctrl-S in the terminal) when it has a journal path. The
socket client can return to an open, save-enabled source before its first
record has created the journal. A known external source whose journal exists
remains selectable after the daemon reclaims its idle conversation. An ephemeral
source has no catalog entry. A saved journal opened read-only by that ephemeral
owner is not selectable through the picker until the owner closes.

## Capture

Core exposes a cloneable read-only snapshot handle. Capture returns an immutable
record prefix together with one coherent publication's source incarnation,
generation, journal identity if any, effective provider/model/effort, and cwd.
Source incarnation is distinct across runtime restarts; publication plus logical
record count identifies the cutoff. Pending desired settings are not effective
settings.

Only accepted publications are visible: an entire grouped commit and its plugin
projections are present or absent. Rejected preflight work, failed appends,
streaming deltas, queued input/actions, and unaccepted auxiliary proposals are not
included. Initial empty, deferred-journal, and persistence-free agents also have
snapshots. Metadata changes and session installation publish a coherent envelope,
even without additional conversation records.

Capture neither borrows the running agent across an await nor acquires its source
writer. Publication and capture locks do not span full-history copying, IO,
replay, or provider work. A captured prefix remains valid after source appends,
compaction, replacement, or close. Data retention does not retain the source's
execution owner.

An active journal cannot supply this contract: bytes can become readable
before sync and runtime acceptance. A saved source can be read under a shared
read lease when no writer owns it. A writer in another process must not be
bypassed. The startup CLI fork also copies saved history read-only.

## Persistence and reconstruction

`bruh-session-store` stages the complete captured logical prefix through the
shared journal codec, outside catalog discovery, with private permissions. It
publishes a new destination without overwriting an existing journal and records
source/cutoff/settings provenance in a local fork metadata sidecar. The source
journal, metadata, writer lease, and live state are never changed. The staged
copy holds one line per record, not one grouped batch: no reader but the fork's
own validation, which reads it complete, sees it before publication, and
separate lines keep its replay parallel, where a single line of a long history
could be decoded by only one thread.

A published destination contains a complete, independently resumable prefix,
never a discovered header-only partial copy. Catalog failure after publication
reports the recoverable destination identity; it is not permission to delete or
repeat a committed fork. Staging cleanup removes only job-owned unpublished data.

Reconstruction uses the ordinary fresh root-session factory: fresh registries,
plugins, task tables, inboxes, agent trees, cancellation scopes, and managed
resource owners. A cloned source registry or runtime is not a fork factory.
Required plugin namespaces must be available; otherwise construction fails
visibly. Shared immutable configuration/provider clients may follow their normal
concurrency policy, but captured session-bound executors cannot be reused.

Attach the destination writer before replay. Existing replay closes unanswered
tool calls only in the destination with conservative may-have-run results and
pauses inherited active goals. No old tool call is automatically executed, no
source operation is stopped, and no source agent request is reissued. Historical
background receipts convey no authority over destination or source tasks.

The codec's durable replay projection is authoritative. Do not preserve skipped
live-only Item images/presentations in the first fork and silently lose them on
reopen. Durable execution presentations and immutable uploaded object references
retain ordinary replay behavior. Ordinary file paths remain shared mutable files;
a fork is not a filesystem snapshot or a Git worktree. A fork gets a fresh
[scratchpad](scratchpad.md), without copying files or rewriting inherited paths;
those paths still refer to the source's shared mutable files, not cutoff-time
snapshots.

The new canonical journal path supplies a fresh provider-routing identity. Current
effective settings and cwd are inherited; effort remains available on reopen via
fork metadata when no newer frontend settings override exists. No source queued
selection or stale header default replaces captured settings.

Historical usage records remain intact. They are inherited accounting, not newly
incurred spend. Destination prompt measurement is unknown until a destination
request measures it; replay must not invent a new measurement from inherited
usage. Family-wide totals cannot sum inherited spend once for every fork.

## Operation identity

Model-facing task receipts and controls use owner-qualified opaque string handles.
Internal per-owner numeric task IDs may remain implementation details. A copied
handle cannot collect, cancel, or observe another owner's task, including when
both tables have internal task 1. A fork copies its source's journal facts, but
never its tasks: the facts name the journal that wrote them. Only a restart of
the same session keeps the handles its journal recorded
([lifecycle](lifecycle.md#background-tasks-across-a-restart)). Bare legacy numeric
controls fail explicitly rather than resolving to unrelated work. This applies
to direct tools, scripts, task lists, and completion notifications.

## Opening a fork

Ctrl-F or `:fork` branches the root conversation shown in the terminal. The
terminal has one watch; it opens the returned conversation through the same
watch replacement as an ordinary client-side session selection. It prepares the
watch while the source remains usable and loads earlier history after opening
when scrollback is bounded. Its new composer
is empty; the source's draft and editor history stay associated with the source,
and queued input remains in the source inbox. It does not regenerate the source's
pending answer. A newer session choice supersedes automatic opening, but not
host-side construction; the saved fork remains in the catalog. A saved fork
has a catalog even when its unsaved source was started with `--no-session`.

Construction belongs to the host, not to the frontend request. Retries with
one creation key reuse the same outcome, including a durable destination if
publication succeeded. A source close after capture does not invalidate the
prefix. Cancelling setup cannot signal the source: cancellation before the
publication gate discards staging; a durable destination may remain if
publication has already begun. See [the RPC contract](web.md#forking) for
idempotency, admission bounds and shutdown.

## Verification

Deterministic tests hold source provider/tool/auxiliary work open while a fork
captures, persists, replays, accepts new input, and submits its own provider
request. Additional tests cover grouped publication/metadata races, failure before
and after destination publication, codec fidelity, task-ID collisions, duplicate
creation requests, independent shutdown, and source history
remaining untouched by destination repairs or input.
