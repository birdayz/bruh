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
`compaction.trigger_tokens: 100000`, to expose the strategies before task end.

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
mean cost on the same blocks. Screening does not establish a new default.
The held-out confirmation must expose both arms to compaction at 366k; a
tie with no compaction does not count.

The paired report includes loop and auxiliary tokens; uncached means input
minus cache reads (including cache writes). Steps count loop model calls.
Checkpoint chars are the median length of committed checkpoint messages,
including any files and ledger, and cache hit is the mean read fraction over
summary calls (no call is not a cache miss). Re-reads and repeated full-file
writes after the first compaction are lower bounds from the execution trace:
reads cover file tools and simple shell reads, rewrites repeated full writes
via `write` or `write.json`, not arbitrary shell commands.

Run `20261227-123445-cmp-tune4-r4` stopped after task 6, with six complete
blocks (48 scored trials) and no leftover trial containers. At the five-task
checkpoint, seven arms had passed all five and mask-first was the only arm
cheaper than control. We kept the running sixth block, then reduced the
follow-up from the planned k=2 shortlist to two arms at k=1 to fit quota.

| Arm | Pass | +/− tasks | Input | Uncached | Output | API $ | Steps | Compactions | Re-reads | Rewrites | Checkpoint chars | Summary cache hit |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| control | 5/6 | +0/−0 | 2774.4k | 376.1k | 87.5k | 3.44 | 43.5 | 2.67 | 8.50 | 0.33 | 7316 | 91.9% |
| tail-large | 5/6 | +0/−0 | 3127.3k | 381.8k | 89.0k | 3.59 | 43.3 | 2.83 | 9.33 | 0.00 | 7569 | 90.3% |
| reground | 6/6 | +1/−0 | 3167.0k | 447.7k | 83.3k | 3.74 | 43.8 | 2.83 | 9.00 | 0.50 | 40331 | 93.5% |
| mask-first | 5/6 | +0/−0 | 2252.2k | 339.9k | 84.7k | 3.12 | 37.0 | 2.67 | 13.83 | 0.17 | 6631 | 95.8% |
| tail-reground | 5/6 | +0/−0 | 3123.0k | 418.4k | 86.1k | 3.67 | 39.7 | 3.00 | 6.67 | 0.00 | 41776 | 92.5% |
| tail-reground-mask | 6/6 | +1/−0 | 3131.4k | 405.2k | 94.8k | 3.76 | 42.0 | 3.17 | 11.00 | 0.00 | 40306 | 95.4% |
| checkpoint-tail | 5/6 | +0/−0 | 3103.7k | 412.7k | 89.0k | 3.69 | 41.3 | 2.83 | 8.17 | 0.00 | 11309 | 93.4% |
| summary-large-tail | 4/6 | +0/−1 | 2724.8k | 405.5k | 93.7k | 3.62 | 36.2 | 2.67 | 8.67 | 0.00 | 7246 | 89.5% |

Mask-first matched control on the same five tasks, with 19% less mean input,
9% lower estimated API cost and about five more re-reads per trial. Reground
and tail-reground-mask each gained one pass, both on the same sixth task,
at higher average cost. There is no winner from a single attempt on six
paired tasks. The defaults stay unchanged.

### Round 5: mask-first versus control (4a220c8f)

Run `20261227-204728-cmp-tune4-r5` keeps the same pin, trigger, model and
medium effort. It compares `cmp4-control` and `cmp4-mask-first` at k=1 on
the 14 `cmp-tune` tasks not run in round 4, in their original order, one
job per task with at most three trials in flight. It started at 80.6% weekly
usage under the same 87% admission guard. This tests whether the cost gap
and increase in re-reads generalize to different tune tasks, and checks for
any loss of pass rate. It does not replace the natural-trigger holdout.

All 14 blocks completed (28 scored trials, no leftover containers); weekly
usage was 83.4% after the run. Results on the same 14 tasks for both arms:

| Arm | Pass | +/− tasks | Input | Uncached | Output | API $ | Steps | Compactions | Re-reads | Rewrites | Checkpoint chars | Summary cache hit |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| control | 12/14 | +0/−0 | 1404.2k | 185.2k | 55.3k | 1.89 | 24.9 | 1.07 | 1.29 | 0.57 | 6019 | 90.4% |
| mask-first | 10/14 | +1/−3 | 1044.0k | 159.2k | 46.8k | 1.56 | 19.6 | 1.14 | 1.71 | 0.86 | 5153 | 96.0% |

Mask-first cut mean input by 26% and mean estimated API cost by 17% but
lost three tasks that control passed (`optique-conditional-option-dependencies`,
`sqlite-utils-safe-import-checkpoints`, `effect-sse-httpapi-streaming`) and
won one (`prometheus-transactional-reload-status`). Both failed
`eicrud-keyset-pagination-cursor`. The three losses each reached a masking-only
compaction with no summary. That does not establish cause: on Optique the
model wrote the faulty state guard at step 7 before masking, revisited source
at steps 9 and 14, and missed the failing completion-suggestion case in its
step-16 test. The verifier then failed inside that same guard's call to
`option.complete` (35/36 new tests passed; all 2034 existing tests passed).

Decision: do not promote mask-first. Re-reads and repeated full-file writes
also increased. No new default and no 366k confirmation of this candidate;
this run did not clear the pass guard.
