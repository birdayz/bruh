# RFC 0011 — Queryable sessions, replayable logs, replaceable storage

**Status:** experimental metadata database + file journal implementation. The
current slice is specified in [session.md](../specs/session.md): one
`~/.bruh/state.sqlite` owns mutable metadata, while version-2 JSONL files are
canonical conversation journals. Historical files require `bruh storage migrate`;
only that one-shot converter understands their formats. The storage implementation
and codecs are outside core, whose trait boundary is a requirement, not an experiment.
The CLI defaults to `--storage sqlite-jsonl` for indexed metadata and persistent
names; `--storage jsonl` selects journals only. Both share the current codec and writer leases.
This supersedes the prototype's authoritative JSON metadata sidecars; the whole
database is no longer a disposable index.
The broader search/replay API below remains a proposal, not a claim that every
prototype feature has shipped. [Measurements](../../bench/session-store/RESULTS.md)
remain evidence for the read-side design.

## The workload

The session picker needs fast listing, filtering, and searching. Resumption
needs fast, correct reconstruction of the active conversation. Appending happens
roughly once every few seconds: optimizing raw append throughput at the expense
of reads would optimize the wrong workload.

A name is mutable session state, not an item to replay into the model. More state
will follow. Rewriting a megabyte transcript to change its first line, or scanning
that transcript to discover its last rename, is the wrong relationship between
these two things.

There is another requirement: today another agent, `rg`, or a shell script can
be pointed at the sessions directory and find things. An on-demand export is not
an equivalent replacement for always-readable files. SQLite-only must be compared
with **files as authority plus a rebuildable SQLite index**, not simply assumed
to be the destination.

## Three kinds of data

1. **Authoritative metadata.** Stable session ID, user-set name, creation time,
   project, and eventually pin/archive state. Losing a name loses user data; it
   cannot be reconstructed from the conversation. Rename does not change identity,
   project, or conversation activity time. Metadata has its own revision.
2. **Authoritative ordered records.** Neutral `Item`s, per-step `Usage`, auxiliary
   diagnostics, and compaction records. The existing JSONL contains durable domain
   records, not every frontend `Event` or streamed character. Preserve that
   distinction and all provider-opaque values verbatim.
3. **Derived read models.** Search postings, session previews, item counts,
   accounting aggregates, and indexes into the active projection. These can be
   rebuilt. A derived summary or checkpoint names the log head it covers.

Compaction replaces the *active item projection*, not durable history or past
usage. The latest valid compaction and subsequent items are sufficient for model
replay. They are not sufficient for forensic export or lifetime accounting.
`Cost::record` remains the accounting authority: context is the latest input
size, not a sum; auxiliary diagnostics must not count their usage again.

## A pluggable seam

The agent and frontends address a session ID, not a file path or SQL connection.
Put the neutral contract beside core session types. Implementations live outside
core, constructed by the application. No provider-specific types, SQL expressions,
SQLite row handles, or terminal concepts cross this boundary.

Sketch, not a frozen Rust API:

```text
SessionStore
  capabilities() -> StorageCapabilities
  create(metadata) -> SessionId
  list(ListQuery, PageCursor?) -> Page<SessionSummary>
  search(SearchQuery, PageCursor?) -> Page<SearchHit>
  metadata(id) -> SessionMetadata
  patch_metadata(id, expected_revision, patch) -> SessionMetadata
  open_writer(id) -> SessionWriter
  replay(id) -> ReplaySnapshot
  journal(id, after_sequence, limit) -> Page<StoredRecord>
  export(id, sink)

SessionWriter
  append(expected_head, records) -> Head
```

- A metadata patch changes specified fields, not a stale copy of the whole row.
  Its revision is distinct from the journal head; a new message must not conflict
  with an unrelated rename.
- Appends are ordered by sequence, not wall-clock time. Expected-head checks
  detect stale writers. Production additionally permits only one active agent
  writer per session: database transactions alone cannot prevent two agents from
  executing conflicting tool side effects before they append.
- A replay is a consistent snapshot through an explicit head. Items, compaction,
  and accounting must describe that same head. Diagnostics and the complete usage
  series remain available separately; ordinary replay need not materialize them.
- Errors distinguish not found, revision/head conflict, busy, unsupported query,
  corruption, and I/O failure. Never silently return an empty history on error.
- No interface promises asynchronous I/O merely by returning a future around a
  blocking driver. The host runs blocking catalog/replay work off the UI executor;
  connections belong to that worker. The prototype uses a synchronous interface.
- Backends must advertise limitations, not silently reinterpret a query. The
  prototype deliberately implements a narrow common subset and shares contract
  tests across its three adapters.

## Fast reads

### Catalog and keyset pagination

Store frequently filtered fields as typed columns. Unqueried extension state can
remain versioned JSON; it is not an excuse to extract every predicate from JSON.
The list query fetches bounded summaries, never transcript payloads, counts over
all records, or screenshot bytes.

Use a total order `(last_activity_at DESC, id DESC)` and keyset pagination:

```sql
WHERE (last_activity_at, id) < (:last_activity, :last_id)
ORDER BY last_activity_at DESC, id DESC
LIMIT :page_size_plus_one
```

Index the global order and `(project, last_activity_at DESC, id DESC)`. Add other
indexes when a supported query and its measured plan require them. Avoid optional
`(:project IS NULL OR project = :project)` predicates when separate prepared query
shapes give the planner a usable index. No deep `OFFSET` pagination.

A production cursor binds its key to the filter, sort, and format version. A live
list is not a frozen traversal: if a session receives new activity and moves ahead
of the cursor, it may not appear on subsequent pages until refresh. Keysets avoid
offset shifts, not mutation itself. Frozen export/enumeration uses a read snapshot.
Duplicate activity timestamps are normal; ID is the mandatory tie-breaker.

### Search

FTS5 indexes names and selected human-readable conversation text. Initially search
is over the durable conversation, including records superseded by compaction;
"active model context only" is a different filter. Opaque blobs and images are not
search documents. Tool output indexing needs an explicit scope/size policy.

Word, phrase, prefix, substring, and regex search are not interchangeable. The
prototype compares an ASCII whole-word subset with equal result sets. Production
must define Unicode tokenization and escaping before exposing richer syntax.
Parameterized queries prevent SQL injection; raw FTS operator syntax is not a
user-facing query language by accident.

Returning sessions requires deduplicating message hits. Common terms can make that
and chronological sorting expensive. Measure rare, common, and absent terms,
including project-filtered search. Do not promise constant-time search or infer
search performance from a first-page metadata query. Relevance ranking would need
its own ordering and pagination contract, not a reuse of chronological cursors.

### Replay

Index the latest valid compaction and item positions after it. Keep accounting
aggregates current in the same index/database transaction as the indexed head.
Replay reads a checkpoint plus its suffix, or all items for an uncompacted session.
Never recover a small live projection by parsing all historical tool payloads.

There are two distinct measurements:

- **Compatibility load:** equivalent to today's `session::load`, including all
  usage samples and auxiliary diagnostics, not just items.
- **Replay snapshot:** items plus aggregated `Cost`, metadata, and a head. Compare
  this with the current loader followed by `Cost::record`, not with merely reading
  bytes or returning a cached `Vec<Item>`.

Large uncompacted histories still cost proportional to the live payload. SQLite
cannot remove JSON decoding or allocations for items the model actually needs.
Timing storage replay is not timing terminal rendering, provider encoding, or
agent tool-call repair; report those boundaries honestly.

## Storage candidates

### A. Existing JSONL

Use the real production writer and `bruh_core::session::load` as the replay
baseline. Today's picker only scans filenames and modification times. Record that
cheap, less capable baseline separately from a metadata-rich list/search adapter.
Metadata sidecars in the prototype extend the baseline for equivalent queries;
they are **not** an already-shipped name feature.

### B. SQLite authoritative

A local database in WAL mode, with indexed session rows and ordered record rows.
Record payloads retain their neutral JSON representation and format version.
Compaction pointers and aggregate cost update with record commits. Search has a
normal content table and an FTS5 external-content index maintained transactionally.
Renames update only metadata and its search document, not conversation activity.

Short transactions, a bounded busy timeout, and explicit foreign keys. Use FULL
synchronous mode when acknowledging power-loss-durable commits on correctly
behaving storage. NORMAL has a different durability promise and must not be
benchmarked as though it were equivalent. Existing JSONL `flush` is not `fsync`.

Keep JSONL import/export for portability. Do not simultaneously treat an exported
JSONL mirror and SQLite as independent authorities. A live human-readable mirror
would be another derived view with lag/recovery semantics, not a free substitute
for authoritative files.

### C. Files authoritative, SQLite as index

Conceptual layout:

```text
sessions/<id>/metadata.json
sessions/<id>/events.jsonl
sessions/index.sqlite
```

The prototype keeps flat `<id>.jsonl` files and metadata in a separate directory
so the existing flat-directory picker remains directly measurable. Layout is not
part of the core interface.

Metadata is atomically replaced with a revision; the journal is append-only.
SQLite stores catalog/search data, record byte ranges, the latest compaction,
aggregate cost, and an **indexed-through byte offset**. Ordinary replay seeks to
indexed ranges in the authoritative file. It does not store a second authoritative
copy of the journal. Index deletion must lose performance only.

The write/recovery protocol is more complex than B:

1. Own the session writer. Append complete journal records. For durable commits,
   sync the authoritative file before acknowledging durability; newly created files
   and metadata replacements also require appropriate directory synchronization.
2. Update index rows and indexed-through position in a SQLite transaction. Index
   failures leave recoverable lag, not permission to discard a successful append.
3. On reopen, verify file identity and the indexed prefix; reconcile an unindexed
   complete tail before declaring the session caught up. Ignore/quarantine a
   truncated last line according to the existing compatibility policy.
4. Truncation, replacement, metadata revision changes, or detected non-append edits
   invalidate the corresponding index. Rebuild that session from its files.

File length and mtime alone cannot prove an arbitrary external edit did not change
an earlier record. Normal operation requires owned append-only writers. External
editing requires explicit refresh/reindex; production must define its detection
policy and index freshness guarantees. Read-only tools such as `rg` are harmless.
A global directory crawl on every keystroke would defeat this design. Discovery
and reconciliation run at startup/refresh or through notifications, with their
latency measured separately from a caught-up indexed query.

A rename updates the authoritative metadata first and then its index. Cross-file
atomicity is not magically supplied by SQLite: report/reconcile partial success.
The prototype supports rebuilding and demonstrates stale-tail detection; it is
not yet a complete multi-process reconciliation implementation.

## Prototype and benchmark protocol

Keep this outside production dependencies in a standalone benchmark crate. No
real user sessions, network, provider calls, or global cache dropping in tests.
Generate deterministic fixtures shared by all adapters; use the actual core Item,
Usage, Cost, writer, and loader. Assert output equivalence before accepting timings.

Measure:

- filename-only current picker versus metadata-rich first page;
- first and deep keyset pages, including equal timestamps;
- project filtering and project + search;
- rare, common, absent full-text terms, with actual `rg` as an additional baseline;
- uncompacted and compacted replay, including large old payloads;
- full compatibility loads separately from the smaller replay contract;
- index construction time and on-disk sizes, including FTS overhead;
- rename and append correctness, restart, rollback, corrupt-tail handling, and
  rebuild equivalence (append throughput is not the primary decision metric).

Use release builds. Record CPU, filesystem, corpus dimensions, SQLite version,
pragmas, sample count, median/p95, and query plans. Balance execution position and
immediate predecessor: cyclic rotation alone does not balance cache carryover. Report warm-cache measurements
and explicitly labelled best-effort advised-cold replay measurements. Reopening a
connection does not make the OS page cache cold. Do not use `/tmp` for disk claims
on machines where it is tmpfs, nor global `/proc/sys/vm/drop_caches` on a user's
machine. Bulk fixture import timing is not per-append durable commit timing.

Raw `rg` searches serialized files, including fields FTS does not index. Use a
controlled corpus and query subset where results coincide, assert those results,
and disclose the difference. Measure complete match sets separately from a bounded
first page; making one backend return fifty IDs while another returns all matches
would not be a throughput comparison.

## Migration and non-goals

Existing files remain readable and untouched by the prototype. Production needs a
versioned, restartable import/reindex operation, verification of replay/usage and
opaque preservation and the existing ephemeral-image policy, stable identity
mapping, and an explicit backup and rollback procedure before changing the default.
SQLite backups use its backup API or a coordinated checkpoint/snapshot, not a live
copy of only the main DB file.
Indexed-file backups include metadata and journals; the index is optional.

Not part of this RFC's prototype: automatic titles, `:name` UI integration,
transparent production backend switching, remote/cloud storage, arbitrary SQL from
models, branch copy-on-write storage, or a complete GUI. Large external blob stores
and incremental search indexing policies can follow measurement; do not invent
another storage system merely because attachments might grow.

## Decision gate

Choose a default only after measurements and contract tests. SQLite-only may win
raw replay or query latency, but indexed JSONL may retain direct Unix-tool access
at a small enough read cost. Both must demonstrate that superseded history does
not dominate replay and transcript size does not dominate ordinary listing.
Metadata, transcripts, indexes, and backups require the same restrictive file
permissions: a derived search index can disclose conversation content too.
The interface is required regardless of the winner. The benchmark is evidence,
not permission to turn an isolated prototype into production storage silently.
