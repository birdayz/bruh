# Hill climb: the compactor

Goal: when bruh compacts, the work after it goes on as if it had not: pass
rate not below the uncompacted reference, and fewer tokens than not
compacting. Guard: pass rate.

Model: Claude Sonnet 5.6 (Claude subscription), effort medium, tool mode
script. Numbers from another model start a new series.

Tune set: `cmp-tune` (bench/tbench.toml), 20 DeepSWE tasks of
`script-tune-x2` whose median peak context in hc7
(20261224-195308-script-tune-x2-hc7, Sonnet 5.6) was over ~115k tokens, the
two with no pass in six hc7 trials left out. All compacting arms use
`compaction.trigger_tokens: 100000`, so every trial compacts at least once.

Held-out: long TB 4.1 tasks (`tb41-sonnet-long`) at the natural 366k trigger,
and long DeepSWE tasks of `script-holdout-x2`; not read while climbing.

Metrics per arm: pass; input, uncached (input minus cache reads), output and
auxiliary tokens; $ at API prices (Sonnet $3/M input, cache read 0.1x, write
1.25x, output $15/M); compactions, summary size, the summary call's cache hit;
steps after the first compaction; after compaction: re-reads of files read
before it, repeated identical failing commands.

## Maxima

| Version | Commit | Change | Measured on | Pass | Cost |
|---|---|---|---|---|---|

## Rounds

### Round 1: engines (71515000)

Arms (config only, one binary): `cmp-off` (no compaction on these tasks),
`cmp-default` (default engine, 100k), `cmp-chunked` (chunked engine),
`cmp-structured` (default engine, structured_output). k=2.

Stopped after about one attempt per task (quota), 10 tasks scored in all four
arms. Paired by task against `cmp-off` (ratios: geometric mean of per-task
ratios; summary cost and cache hit are of the summary requests):

| Arm | Pass (10 tasks) | +/− | $ | Input | Uncached | Steps | Re-reads/trial | Summary chars | Summary $/trial | Summary cache hit |
|---|---|---|---|---|---|---|---|---|---|---|
| off | 6.5 | | | | | | | | | |
| default | 8.0 | +2/−0 | 0.97× | 0.67× | 1.19× | 1.33× | 4.4 | 8.5k | 0.27 | 0.90 |
| chunked | 9.0 | +3/−0 | 1.11× | 0.69× | 1.43× | 1.70× | 10.8 | 6.6k | 0.46 | 0.00 |
| structured | 7.0 | +1/−1 | 1.27× | 0.67× | 2.15× | 1.39× | 9.6 | 7.9k | 1.09 | 0.01 |

Readings: pass differences are noise (one attempt, 10 tasks). Solid: the
default engine's summary request reads ~90% from cache; structured output
(a response schema) and chunked (a fresh request) read none, so their summaries
cost 1.7–4×. Compacting at 100k costs 1.3–1.7× steps; with the smaller
contexts the default engine ends at about the cost of not compacting. In the
trajectories read, compaction fired right after exploration, and the model
re-read and rewrote whole files the summary had only described.

Decision: structured output and chunked are not candidates for the default
(cost, re-reads). Default stays the base.

### Round 2: shape (3dcc3480)

Arms: `cmp2-default`, `cmp2-checkpoint` (sectioned checkpoint prompt),
`cmp2-tail` (64 items / 128 KiB verbatim). Stopped part-way (quota), 13–15
tasks paired:

| Arm | Pass (paired) | +/− | $ | Input | Uncached | Steps | Re-reads/trial | Summary chars |
|---|---|---|---|---|---|---|---|---|
| default | 9.0 / 15 | | | | | | 2.4 | 6.5k |
| checkpoint | 9.0 / 14 | +1/−1 | 1.03× | 0.95× | 1.06× | 0.97× | 4.7 | 9.3k |
| tail | 8.0 → 11.0 / 13 | +3/−0 | 0.97× | 0.90× | 1.04× | 0.88× | 2.5 | 6.6k |

Readings: no interval excludes zero. The larger tail is the only arm with a
consistent direction (fewer steps, cheaper, +3/−0 tasks); it needs the full
round. The checkpoint prompt writes longer summaries without fewer re-reads.

### Round 3: re-grounding and masking (c0e11cd3)

Arms: `cmp3-default`, `cmp3-reground` (file ledger + current content of
modified files, 32 KiB / 12 KiB + transcript pointer), `cmp3-mask` (previews
first, summary when that frees under 30%). Stopped after 4–5 tasks (quota):
mechanisms fired as designed (mask compacted without a summary request;
reground's checkpoint carried the ledger and transcript path, ~39k chars with
files attached), numbers are not interpretable yet. The ledger misses files
read through shell commands (most reads in script mode are `cat`/`sed`).

All strategies ship as settings (PR from `hc/compactor`), defaults unchanged,
so the rounds can resume as config arms on one binary.

### Round 4: config screening (4a220c8f)

`cmp-tune4`, Sonnet 5.6 medium, k=1, three concurrent trials, one job per
`cmp-tune` task. One statically linked extended release pin from public
`4a220c8f` and extras `ad300104`; every arm uses the default engine and a
100k trigger. The only other differences are:

| Arm suffix | Config over control |
|---|---|
| `control` | None |
| `tail-large` | 64 items / 128 KiB verbatim tail |
| `reground` | File ledger, up to 32 KiB of modified files (12 KiB/file), transcript pointer |
| `mask-first` | Preview large old tool results first, summarize if masking frees under 30% |
| `tail-reground` | Large tail + re-grounding |
| `tail-reground-mask` | Large tail + re-grounding + mask-first (no grounding until a summary is written) |
| `checkpoint-tail` | Checkpoint prompt + large tail |
| `summary-large-tail` | 24k-character summary target (vs 12k) + large tail |

Assess pass on task blocks with a score and journal for every arm; compare
mean cost on the same blocks. Advance at most three candidates to fresh k=2
trials against control, ranking first by paired pass and then by cost. This
screen is not evidence for a new default. The holdout must also expose the
strategies to compaction at 366k; a tie with no compactions does not count.

The paired report includes loop and auxiliary tokens; uncached means input
minus cache reads (including cache writes). Steps count loop model calls.
Checkpoint chars are the median length of committed checkpoint messages,
including any files and ledger, and cache hit is the mean read fraction over
summary calls (no call is not a cache miss). Re-reads and repeated full-file
writes after the first compaction are lower bounds from the execution trace:
reads cover file tools and simple shell reads, rewrites repeated full writes
via `write` or `write.json`, not arbitrary shell commands.
