# Session storage results

Measured on 2026-09-07, using the standalone prototype in this directory.
This is evidence for [RFC 0011](../../docs/rfcs/0011-session-storage.md), not a
production storage change or a general claim about SQLite versus files. This
report predates the metadata-only production implementation; see the
[current session spec](../../docs/specs/session.md) for what has since been implemented.

## Takeaway

**Prefer JSONL authority plus a rebuildable SQLite catalog/search/replay index
as the direction to develop next, behind the pluggable interface.** It retains
direct agent/Unix-tool access to the actual logs without giving up fast catalog
queries or checkpoint-based replay. These measurements do not justify removing
the readable files in exchange for SQLite-only storage.

That is not permission to ship this prototype. Common-term search still needs
work, and incremental index maintenance, freshness guarantees, writer ownership,
and partial-failure recovery must be made production-ready. See the
[prototype limits](README.md#deliberate-prototype-limits).

The biggest wins come from **an indexed catalog and a bounded active projection**,
not from changing the payload container alone. Small replay is already faster
through JSONL, large uncompacted replay is approximately tied, and SQLite-only
full compatibility loads are slower in this implementation.

## Machine and protocol

- A 12-core desktop CPU (24 threads), 64 GB RAM. A development machine, not an isolated runner: no CPU
  pinning or governor control. No other agent-started builds or dataset generation ran concurrently
  with measurement.
- Linux x86_64, XFS on an NVMe SSD. Datasets are on that disk, **not `/tmp`**,
  which was tmpfs.
- Release Rust 1.96.0; bundled SQLite 3.50.2; ripgrep 15.2.0. SQLite uses WAL,
  `synchronous=FULL`, foreign keys, a 5-second busy timeout and 32 MiB connection
  caches. See the checked-in lockfile and report metadata.
- 10,000 and 100,000 regular sessions, **plus four special replay cases** each.
  Regular sessions have two turns, 2 KiB tool results, original message text,
  reasoning/opaque state, usage and diagnostics, spread across 32 projects.
  The same generated files feed all three adapters.
- **24 samples per metric**. Each query/load/replay group checks output
  equivalence before timing. Results are decoded core types, consumed and
  destroyed within the timer. There is no cached transcript vector.
- Warm-up precedes timing. All six backend permutations run in a schedule that
  balances both position and immediate predecessor, including sample boundaries.
  A test checks the balance. Earlier exploratory 21-sample runs used cyclic
  rotation, which balanced position but not predecessor; those results are
  superseded, not mixed into these reports. Treat tiny catalog differences
  between the two SQL adapters cautiously: they use the same catalog queries.
- Full match sets are distinct from first-50 queries. `rg` is an actual process
  including startup, filename collection and sorting, but returns IDs rather
  than rich metadata. Only the controlled ASCII whole-word subset has equivalent
  match sets; this is not a regex/Unicode/JSON-escaping equivalence claim.
- Advised-cold replay checkpoints WAL, releases SQLite caches and calls
  `posix_fadvise(DONTNEED)` after syncing relevant generated files. Preparation is
  outside timing. Directory/inode caches remain warm, the OS may decline advice,
  and global caches are never dropped. **This is not guaranteed physical-disk
  cold startup.** Cold catalog discovery/reconciliation is not measured.

All latency cells below are **median / p95, in milliseconds**. Median is the
upper middle observation (13th of 24); p95 uses nearest rank (23rd of 24).
`—` means not measured, not zero. Reports retain sample count, min and max as well.

## Catalog and keysets

The JSONL metadata-rich baseline scans JSON sidecars. Those sidecars supply the
proposed metadata contract; the shipped picker does not already implement naming
or these queries. Indexed pages do not walk earlier pages or read transcripts.

| Corpus | Operation | JSONL scan/load | SQLite-only | Indexed JSONL |
|---|---|---:|---:|---:|
| 10k | First 50 | 55.142 / 60.101 | 0.111 / 0.125 | 0.108 / 0.120 |
| 10k | 50 after a 90%-deep cursor | 55.677 / 57.018 | 0.129 / 0.140 | 0.132 / 0.146 |
| 10k | Project: first 50 | 55.650 / 56.526 | 0.141 / 0.150 | 0.140 / 0.154 |
| 10k | Project: deep keyset | 55.941 / 56.957 | 0.134 / 0.143 | 0.135 / 0.149 |
| 100k | First 50 | 515.713 / 545.166 | 0.126 / 0.137 | 0.127 / 0.135 |
| 100k | 50 after a 90%-deep cursor | 515.605 / 530.555 | 0.140 / 0.153 | 0.139 / 0.149 |
| 100k | Project: first 50 | 514.490 / 548.593 | 0.159 / 0.169 | 0.157 / 0.171 |
| 100k | Project: deep keyset | 511.185 / 548.845 | 0.171 / 0.184 | 0.169 / 0.184 |

The actual filename-only picker is a different baseline. Its current
`sort_by_key` stats files during comparisons. Storing each mtime once is a large
improvement without a new storage engine, but still scans every filename and
returns less information than the catalog API:

| Corpus | Current filename picker | Stat once, then sort |
|---|---:|---:|
| 10k | 323.154 / 345.456 | 22.904 / 24.387 |
| 100k | 4034.537 / 4151.020 | 197.946 / 206.450 |

The query plans use `sessions_recent` for global pages, `sessions_project` for
project pages, and indexed seeks for deep cursors. No SQL `OFFSET` or temporary
catalog sort. Keysets include the ID tie-breaker; tests exercise tied timestamps.

## Search: selectivity matters

`rareterm` occurs in original messages of sessions divisible by 997;
`sessionword` occurs in every session; `absenttokenqz` occurs nowhere. FTS indexes
original user/assistant text and names, not tool blobs. Raw `rg` could search those
blobs too, but these terms do not occur there. Complete ID sets are checked.

| Corpus | Operation | JSONL scan/load | SQLite-only | Indexed JSONL | `rg` (IDs only) |
|---|---|---:|---:|---:|---:|
| 10k | Rare: all matches | 343.341 / 349.001 | 0.271 / 0.302 | 0.273 / 0.340 | 49.932 / 52.468 |
| 10k | Absent: all matches | 330.897 / 345.545 | 0.248 / 0.282 | 0.247 / 0.269 | 49.238 / 53.483 |
| 10k | Common: all matches | 114.071 / 114.526 | 21.310 / 21.584 | 21.360 / 21.705 | 35.954 / 37.962 |
| 10k | Common: first 50 | 114.579 / 115.556 | 12.888 / 13.179 | 13.043 / 13.328 | — |
| 10k | Common: project, first 50 | 56.232 / 57.472 | 10.252 / 10.580 | 10.354 / 10.481 | — |
| 100k | Rare: all matches | 2594.723 / 2742.055 | 0.593 / 0.643 | 0.592 / 0.627 | 189.218 / 194.751 |
| 100k | Absent: all matches | 2635.366 / 2746.539 | 0.332 / 0.355 | 0.333 / 0.356 | 189.981 / 197.312 |
| 100k | Common: all matches | 1115.183 / 1145.906 | 261.448 / 286.224 | 226.646 / 234.920 | 302.777 / 311.361 |
| 100k | Common: first 50 | 1075.686 / 1174.662 | 152.676 / 163.286 | 116.004 / 123.620 | — |
| 100k | Common: project, first 50 | 553.534 / 574.028 | 133.377 / 135.816 | 95.561 / 96.922 | — |

Rare/absent indexed searches are fast; common-term searches are not uniformly
sub-millisecond. The current FTS plan builds a global candidate set, deduplicates
sessions and uses a temporary B-tree to order by activity. `LIMIT 50` does not
bound the posting-list work, and the project filter does not avoid global
candidate construction. This needs a better query/index strategy before claiming
consistently instant search. The raw reports also include rare/absent bounded and
project-filtered searches.

## Replay is not full compatibility loading

These are single-session operations; the surrounding corpus is 100k. The 10k
reports contain the same cases. Small is 12 turns; the large histories have
2,000 initial turns. The compacted cases have two checkpoints and seven final
turns. The opaque case includes a superseded 16 MiB persisted opaque value, not
screenshots: current JSONL intentionally skips ephemeral tool-result images.

Replay returns metadata, the active `Vec<Item>` and aggregated `Cost`. Full
compatibility load additionally returns **all** usage and auxiliary diagnostics,
including those before compaction. Both are checked against the real core loader.

### Warm active replay

| Corpus | Operation | JSONL scan/load | SQLite-only | Indexed JSONL |
|---|---|---:|---:|---:|
| 100k | Small | 0.073 / 0.082 | 0.139 / 0.147 | 0.153 / 0.163 |
| 100k | Large uncompacted | 28.799 / 29.061 | 29.300 / 29.844 | 29.431 / 29.677 |
| 100k | Compacted | 9.656 / 11.302 | 0.225 / 0.336 | 0.218 / 0.337 |
| 100k | Compacted + old opaque | 20.660 / 22.294 | 0.231 / 0.248 | 0.238 / 0.261 |

The suffix query seeks the records primary key at the checkpoint and reads only
the active item/compaction range; aggregate accounting is already indexed. JSONL
uses the production loader, which still scans the old bytes. There is no major
uncompacted speedup: the active payload must still be read and decoded.

### Advised-cold active replay

| Corpus | Operation | JSONL scan/load | SQLite-only | Indexed JSONL |
|---|---|---:|---:|---:|
| 100k | Small | 0.202 / 0.283 | 1.500 / 1.914 | 0.667 / 0.982 |
| 100k | Large uncompacted | 32.114 / 35.269 | 35.059 / 39.874 | 36.184 / 41.345 |
| 100k | Compacted | 14.342 / 16.501 | 1.536 / 1.602 | 0.873 / 0.912 |
| 100k | Compacted + old opaque | 22.587 / 23.573 | 1.412 / 1.487 | 0.799 / 0.845 |

The extra database/file accesses are a loss for small histories, while avoiding
superseded history still helps compacted replay. These results should not be
presented as “SQLite always resumes faster.”

### Warm full compatibility load

| Corpus | Operation | JSONL scan/load | SQLite-only | Indexed JSONL |
|---|---|---:|---:|---:|
| 100k | Small | 0.075 / 0.076 | 0.328 / 0.346 | 0.211 / 0.224 |
| 100k | Large uncompacted | 30.222 / 32.593 | 77.013 / 88.826 | 35.109 / 39.096 |
| 100k | Compacted | 8.839 / 9.077 | 47.537 / 48.322 | 4.336 / 4.440 |
| 100k | Compacted + old opaque | 21.741 / 26.643 | 28.345 / 34.630 | 4.424 / 6.247 |

Do not attribute the narrower replay-contract win to the old full-load API.
SQLite-only's full compatibility path is substantially slower here despite using
`records_kind` for historical usage/diagnostics. Its schema/access pattern merits
separate investigation if full-history loading is important. Indexed JSONL skips
superseded item bytes but still reads all required usage/auxiliary records.

## Construction and size

These are single bulk-construction observations, not repeated latency samples.
Imports independently scan/decode the JSONL, include FTS construction and commit
in 500-session batches. JSONL generation includes sidecar file/directory syncs;
current journal append itself does not fsync. **These are not durability-equivalent
per-append throughput numbers.** The slow prototype indexed append rebuilds the
session's index; production needs tail indexing.

| Corpus | Generate JSONL + metadata (s) | Build SQLite-only (s) | Build offset index (s) |
|---|---:|---:|---:|
| 10k | 32.68 | 4.03 | 2.93 |
| 100k | 271.38 | 34.40 | 33.30 |

Logical file sizes in MiB (not allocated filesystem blocks, peak WAL size, or
backup size). Both SQL figures include search documents and FTS:

| Corpus | JSONL | JSON metadata | Offset index | Files + offset index total | SQLite-only |
|---|---:|---:|---:|---:|---:|
| 10k | 117.21 | 1.56 | 13.84 | 132.61 | 178.61 |
| 100k | 630.92 | 15.72 | 121.45 | 768.08 | 1218.85 |

SQLite-only needs only its database after import; the fixture leaves the source
files in place to test the other adapters. Indexed JSONL needs both the canonical
files and the derived index for these latencies. An index rebuild/discovery cost
cannot be hidden inside a claim about an already caught-up catalog lookup.

## Evidence and next gate

- [10k warm](results/10k-warm.json), [10k advised-cold](results/10k-cold.json),
  [10k plans](results/10k-plans.txt).
- [100k warm](results/100k-warm.json), [100k advised-cold](results/100k-cold.json),
  [100k plans](results/100k-plans.txt).
- Reproduction commands and correctness/semantic limitations are in
  [README.md](README.md). The standalone suite has 16 storage contract/fault tests
  plus the execution-schedule test. No network or real sessions are used.

Proceed by resolving the production interface and indexed-file consistency
protocol, improving common-term query planning, and measuring startup discovery
and incremental catch-up. Keep JSONL accessible to other agents and Unix tools;
keep the SQL implementation behind the storage seam. Neither the application's
storage nor its `:name` command has been changed by this experiment.
