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
summary calls (no call is not a cache miss). Cross-boundary counts require
one access before the first compaction and count matching attempts after
it, not repeats that both occur after compaction. Read attempts can fail on
either side; the trace covers file tools and simple shell reads. Rewrites
require successful full writes via `write` or `write.json` on both sides;
this metric does not trace arbitrary shell commands.

Run `20261227-123445-cmp-tune4-r4` stopped after task 6, with six complete
blocks (48 scored trials) and no leftover trial containers. At the five-task
checkpoint, seven arms had passed all five and mask-first was the only arm
cheaper than control. We kept the running sixth block, then reduced the
follow-up from the planned k=2 shortlist to two arms at k=1 to fit quota.

| Arm | Pass | +/− tasks | Input | Uncached | Output | API $ | Steps | Compactions | Cross-boundary re-read attempts | Cross-boundary rewrites | Checkpoint chars | Summary cache hit |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| control | 5/6 | +0/−0 | 2774.4k | 376.1k | 87.5k | 3.44 | 43.5 | 2.67 | 8.50 | 0.33 | 7316 | 91.9% |
| tail-large | 5/6 | +0/−0 | 3127.3k | 381.8k | 89.0k | 3.59 | 43.3 | 2.83 | 9.33 | 0.00 | 7569 | 90.3% |
| reground | 6/6 | +1/−0 | 3167.0k | 447.7k | 83.3k | 3.74 | 43.8 | 2.83 | 9.00 | 0.50 | 40331 | 93.5% |
| mask-first | 5/6 | +0/−0 | 2252.2k | 339.9k | 84.7k | 3.12 | 37.0 | 2.67 | 13.83 | 0.17 | 6631 | 95.8% |
| tail-reground | 5/6 | +0/−0 | 3123.0k | 418.4k | 86.1k | 3.67 | 39.7 | 3.00 | 6.67 | 0.00 | 41776 | 92.5% |
| tail-reground-mask | 6/6 | +1/−0 | 3131.4k | 405.2k | 94.8k | 3.76 | 42.0 | 3.17 | 11.00 | 0.00 | 40306 | 95.4% |
| checkpoint-tail | 5/6 | +0/−0 | 3103.7k | 412.7k | 89.0k | 3.69 | 41.3 | 2.83 | 8.17 | 0.00 | 11309 | 93.4% |
| summary-large-tail | 4/6 | +0/−1 | 2724.8k | 405.5k | 93.7k | 3.62 | 36.2 | 2.67 | 8.67 | 0.00 | 7246 | 89.5% |

The two arms passed the same five of six tasks. Across all six paired tasks,
mask-first used 19% less mean input and 9% lower estimated API cost (ratio
0.91×, 95% task-bootstrap interval 0.77–1.07×), with about five more
cross-boundary re-read attempts per trial. Reground and
tail-reground-mask each gained one pass on the same sixth task, at higher
average cost. The paired pass intervals from `compare_arms.py` are +16.7
points [0, +50] for those two arms, −16.7 [−50, 0] for summary-large-tail,
and 0 [0, 0] for the other arms (no discordant passes; not proof of
equivalence). There is no winner on six tasks at k=1. The defaults stay
unchanged.

### Round 5: mask-first versus control (4a220c8f)

Run `20261227-204728-cmp-tune4-r5` keeps the same pin, trigger, model and
medium effort. It compares `cmp4-control` and `cmp4-mask-first` at k=1 on
the 14 `cmp-tune` tasks not run in round 4, in their original order, one
job per task with at most three trials in flight. It started at 80.6% weekly
usage under the same 87% admission guard. This tests whether the cost gap
and increase in re-reads generalize to different tune tasks, and checks for
any loss of pass rate. It does not replace the natural-trigger holdout.

All 14 blocks completed (28 scored trials, no leftover containers); weekly
usage was 83.4% after the run. Two control trials did not compact
(`happy-dom-abort-pending-body-reads` and `prometheus-transactional-reload-status`),
so the primary comparison is by task, not by whether compaction happened.
Results on the same 14 tasks for both arms:

| Arm | Pass | +/− tasks | Input | Uncached | Output | API $ | Steps | Compactions | Cross-boundary re-read attempts | Cross-boundary rewrites | Checkpoint chars | Summary cache hit |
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

The paired pass difference was −14.3 points (95% task-bootstrap interval
−42.9 to +14.3, sign-test p=0.625). The API cost ratio including auxiliary
calls was 0.83× [0.75, 0.91]. Pooled over both rounds on all 20 tasks, the
comparison is 15/20 versus 17/20, −10 points [−30, +10]; total input ratio
0.77× [0.65, 0.93], API cost ratio 0.86× [0.78, 0.95], using the same paired
task bootstrap as `compare_arms.py`. The pool includes the screening data
that selected mask-first; it is not independent confirmation.

Decision: do not promote mask-first. The observed pass loss is inconclusive,
not a demonstrated regression, but the arm has not shown a clear win under
the pass-rate goal. Cross-boundary re-read attempts and rewrites increased.
Keep the default; do not advance this candidate to a 366k held-out run.

To reproduce the pooled auxiliary-inclusive ratios, run the following from
repo root with `runs` set to the two run directories named above. The
ordinary `compare_arms.py` CLI gives the same pass comparison, but uses
main-loop token totals for its ratios.

```python
from collections import defaultdict
from bench.compare_arms import compare
from bench.hillclimb.compaction_metrics import load

base, variant = "cmp4-control", "cmp4-mask-first"
by_task = defaultdict(lambda: defaultdict(list))
for t in load(runs):
    if t['reward'] is not None and t['arm'] in (base, variant):
        by_task[t['task_key']][t['arm']].append({
            **t['tokens'], 'ok': t['reward'] >= 0.999, 'cost': t['cost'],
        })
blocks = {task: rows for task, rows in by_task.items()
          if all(len(rows.get(arm, [])) == 1 for arm in (base, variant))}
result = compare(blocks, base, variant, seed=2, samples=4000)
print(result['pass_diff'], result['ratios']['input'], result['ratios']['cost'])
```
