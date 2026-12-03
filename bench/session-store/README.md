# Session storage experiment

Prototype for [RFC 0011](../../docs/rfcs/0011-session-storage.md), not a new backend
in the application. A standalone Rust workspace isolates the prototype's SQLite
version and lockfile from application dependencies. **No real sessions, credentials, provider calls, or
network are used by the tests or benchmark.** Building dependencies may need the
Cargo registry once.

The application now has a separate experimental metadata implementation in
`crates/session-store/`; see [the session spec](../../docs/specs/session.md).
This experiment still compares the three original designs. Its filename-picker
baseline and recorded results describe the pre-catalog application at `fdcc781`.
`src/legacy_session.rs` freezes that revision's journal codec so the historical
benchmark remains runnable without keeping a historical reader in core or using
the new version-2 runtime codec as if it were the measured baseline.

## Run

From the repository root:

```sh
cargo test --manifest-path bench/session-store/Cargo.toml
cargo clippy --manifest-path bench/session-store/Cargo.toml --all-targets
cargo build --release --manifest-path bench/session-store/Cargo.toml

BIN=bench/session-store/target/release/bruh-session-store-prototype
$BIN seed bench/session-store/runs/10k 10000 2 2048
$BIN bench bench/session-store/runs/10k 24
$BIN cold bench/session-store/runs/10k 24
$BIN plans bench/session-store/runs/10k
```

`seed DIR [sessions] [turns-per-session] [tool-result-bytes]` refuses to touch an
existing directory. The defaults are 10,000 sessions, two turns, and 2 KiB tool
results. Repeat with 100,000 sessions to measure scaling. Use a real filesystem:
`/tmp` on the development machine is **tmpfs**, not the NVMe drive. Allow several
GiB for the largest corpus and both SQL databases. Generated runs are ignored by
git. `rg` must be installed for the warm benchmark; advised-cold mode requires Unix.

The benchmark writes `manifest.json`, `warm.json`, `cold.json`, and `plans.txt` in
the generated directory. Raw timings include sample counts and median/p95/min/max
(median is the upper middle observation; p95 uses nearest rank). Reports record
the SQLite version, pragmas, filesystem, tool versions, and logical
file sizes. [RESULTS.md](RESULTS.md) records an actual run, not expected numbers.

## The three adapters

All implement `SessionStore` in `src/lib.rs`. It exposes bounded listing/search,
compatibility load, replay, rename, and append, with no SQL/file types in those
operations. The production RFC interface is broader; this is the measured subset.

- **jsonl:** actual `bruh_core::session::Session` writes and actual
  `bruh_core::session::load` reads. Metadata-rich queries scan authoritative JSON
  sidecars. This extension is not a claim that the current UI already supports
  names or search. The separate `current-picker-filenames-only` measurement
  performs today's read-dir/stat/sort work without reading metadata or transcripts.
  `picker-stat-once-filenames-only` separately measures the simple improvement of
  caching each mtime for that sort; the shipped `sort_by_key` recomputes filesystem
  metadata during comparisons. This avoids crediting a fixable baseline detail
  entirely to a different storage engine.
- **sqlite:** authoritative metadata and ordered neutral JSON record payloads,
  indexes and FTS5. Fast replay seeks the latest compaction and reads its suffix,
  loading precomputed `Cost` rather than all diagnostic history.
- **indexed-jsonl:** same catalog/search schema, but record rows contain byte
  ranges into the canonical JSONL, not payload copies. Deleting this database and
  calling `rebuild()` reconstructs it from the files. Replay seeks those ranges.

The generated corpus uses flat `sessions/<id>.jsonl` files plus
`metadata/<id>.json`, allowing the current flat-directory picker to be measured
without changing its layout. Both SQL adapters are imported from these exact
files. SQLite-only does not use them to answer queries/replay after import.

## What is measured

- First/deep pages (a cursor about 90% through the catalog), project filtering,
  and project-filtered keysets. Four sessions share each activity timestamp to
  exercise the ID tie-breaker. No SQL OFFSET and no cost to walk earlier pages.
- Rare, common, and absent ASCII whole-word searches. Complete match sets and
  bounded first pages are separate operations. Message hits are deduplicated into
  sessions before pagination. Ordering is activity/ID, **not relevance ranking**.
- `rg --no-config --no-ignore --hidden -F -w -l --glob '*.jsonl'`: a real subprocess,
  including startup, filename-to-ID collection, sorting, and deduplication. It
  returns IDs only, whereas the adapters return rich metadata, so it is also a
  useful lower-work baseline. No in-process reimplementation labelled ripgrep.
- Full compatibility loading, including all usage and auxiliary records, versus
  the narrower replay contract: `Meta`, active `Vec<Item>`, and aggregated `Cost`.
  Both return decoded core types; neither returns cached items or merely byte
  counts. Storage timing includes result destruction, not model calls, agent
  repair, terminal rendering, or provider request encoding.
- Four additional replay cases: a small uncompacted history, 2,000-turn large
  uncompacted and compacted histories, and a compacted history with a superseded
  16 MiB provider-opaque value. It is synthetic serialized state, not a real model
  response. Ephemeral `Item::ToolResult::images` are deliberately NOT serialized by
  today's core; all adapters retain that policy rather than claiming a large
  screenshot was measured when it never reached the file.
  Compacted cases have two checkpoints and seven final turns; lifetime usage and
  diagnostics before the checkpoint must still match the real loader.
- File generation and each index's import time, reported separately. Import scans
  and decodes the source for each backend and commits in 500-session batches;
  these totals are **not** normal per-append latency. FTS construction is included.

Before recording a query/load/replay group, outputs are compared with JSONL. The
shared contract tests also cover tied-key pagination, filtering, naming/clearing,
search deduplication, compaction accounting, opaque state and ephemeral-image
policy, old provenance, invalid/truncated records, failed-transaction rollback,
WAL snapshot consistency,
restart, missing sessions, stale-index detection and full rebuild.

## Cache, durability, and search caveats

Warm measurements do an untimed operation first. A six-sample schedule balances
both execution position and immediate predecessor, including transitions between
samples; rotating only three cyclic orders would favor one SQL adapter following
the other over one following a filesystem scan. Use a multiple of six samples
(24 in the recorded runs). They do not simulate cold startup. `cold` checkpoints WAL, releases SQLite
page caches, syncs only the relevant generated files, and calls
`posix_fadvise(DONTNEED)` before each replay. Preparation is outside the timed
region. This is **best-effort advised-cold data**, not a guarantee about physical
reads: directory/inode caches remain warm, the OS can decline advice, and no
global caches are dropped. Cold catalog discovery/reconciliation is not measured.

Both databases use WAL, `synchronous=FULL`, foreign keys, a 5-second busy timeout,
and a 32 MiB connection cache. No `journal_mode=OFF`, `synchronous=OFF`, or disabled
search maintenance to flatter SQLite. Current JSONL append flushes userspace I/O
but does not fsync the journal. The prototype does not compare unlike durability
modes as append throughput; appending is not the decision workload.

FTS indexes names and original user/assistant text, including superseded history.
Raw rg can match any serialized field; the chosen fixtures/terms put matching
words only in original messages, and complete result sets are asserted equal.
This does **not** establish equivalence for arbitrary JSON escapes, regexes,
substrings, punctuation, or Unicode tokenization. Search accepts one ASCII
alphanumeric word; rich syntax is deliberately rejected. The FTS tokenizer keeps
underscores and disables diacritic folding, but is not claimed to implement every
Rust/PCRE/Unicode word-boundary rule.

## Deliberate prototype limits

- No production `:name` command or session-format migration has been installed.
- The trait is synchronous and lacks production leases/capability negotiation,
  cursor encoding, rich errors, streaming journal export, and a replay head token.
  Host scheduling and multi-process writer ownership remain RFC work.
- The JSONL adapters cannot atomically commit multiple file records. SQLite-only
  can; its rollback test covers records, search, cost, and the head together.
- Indexed appends rebuild that session's index instead of indexing only its tail.
  Rebuild is explicit on out-of-band changes. Length/revision checks protect
  replay from detected stale data; indexed catalog queries assume a caught-up
  index. Same-length external edits/replacements are not detected automatically.
- A failed indexed rename/append can leave a successful authoritative file update
  ahead of the index. Recovery, metadata-write locking, and incremental indexing
  are not production-complete. Full rebuild is tested; this is not an argument to
  ship a cache that silently serves stale state.
- FTS postings can require a large candidate set and temporary sort for common
  words. Query plans and common-term results must be reported, not hidden behind
  an impressive rare-term number.
