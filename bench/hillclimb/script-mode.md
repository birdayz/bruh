# Script-mode hill climb

Goal: the cheapest script mode that solves as much. Each round runs the current
best and a few variants that each change one thing, in the same Harbor jobs, on
the tune set; a variant becomes the new best only if it costs less per trial
with a pass rate that is not worse, and a new best is then checked on held-out
tasks before it is merged. Every variant tried is recorded here, kept or not.
Rules against overfitting: RFC 0033 (no task names, files or phrasing in a fix).

- Model: DeepSeek V4.1 Flash (`deepseek/deepseek-flash`), effort high.
- Tune set (`bench/tbench.toml` suite `script-tune`): Terminal-Bench 2.1
  path-tracing-reverse, financial-document-processor, sqlite-with-gcov,
  configure-git-webserver, llm-inference-batching-scheduler, gcode-to-text; 3
  attempts per arm.
- Metrics: per-trial cost at DeepSeek prices, steps, operations per step, input
  and output tokens, pass rate, and mechanism counts (edits, failed edits,
  re-reads after an edit, writes, clipped results). `bench/compare_arms.py`
  computes them from the runs (round 3b reproduces with
  `compare_arms.py hcx-main hcx-v4b 'bench/runs/*-hcx-r3' 'bench/runs/*-hcx-r3b'`);
  `evals/script-batching` is the quick local regression check.

## Maxima

| # | Commit | Change | Steps | Input/trial | Output/trial | $/trial | Pass | Measured on |
|---|---|---|---|---|---|---|---|---|
| v1 | dc43d817 | baseline: direct-tool prompt in script mode, nothrow output ×3, JSON results | 16.1 | 741k | 26.0k | 0.027 | 8/9 | 3 tasks × 3 (path-tracing-reverse, financial-document-processor, sqlite-with-gcov) |
| v2 | f9c17c59 (#31) | one nothrow output, YAML-like results, globals, script-mode system prompt | 11.7 | 435k | 23.9k | 0.023 | 8/9 | same, same jobs as v1 |
| v3 | 761a6048 (hc/v4b-edit-feedback) | edit() shows changed lines with context; a miss names the nearest match | 0.95× | 0.86× | 0.94× | — (tokens) | 82.2% vs 84.4% (n.s.) | gpt-6.2-sol, 45 tune tasks × 3, against v2 |
| v5 | 6c24bb55 (#55) | `tools.script.text` on by default: `script` takes named raw text blocks (`T.name`); `off` opts out | 0.94× | 0.88× | 1.01× | — (tokens) | 87.1% vs 85.1% (+2.0 [−1.6, +5.7]) | Sonnet 5.6 medium (new series), 143 tasks: script-tune-x2 × 3 + script-holdout-x2 × 2, against `tools.script.text: off` in the same jobs (rounds 6, 6b) |
| v4b | 761a6048 | edit() returns each changed region with ±3 lines and line numbers; a miss names the nearest match | 16.6 | 529k | 23.9k | 0.023 | 26/30 | tune set 6 × 5 (hc-r2; v2 in the same jobs: 16.8, 604k, 27.0k, 0.025, 24/30); held-out check pending |

## Rounds

### Round 1 (from v2 = main 13574ff3)

| Variant | Commit | Change |
|---|---|---|
| v3a | d34465ce | script tool description half as long |
| v3b | ee65dedc | first script surveys broadly (layout, files, tools, versions, build/test) |
| v3c | a6312d32 | "think in scripts, not commands" |

Results (run `20261220-184940-script-tune-hc-r1`, 6 tasks × 3, same Harbor
jobs; ratios variant/main with 95% task-paired bootstrap CIs):

| Arm | Pass | Steps | Ops/step | Input/trial | Output/trial | Reasoning/trial | $/trial |
|---|---|---|---|---|---|---|---|
| main (v2) | 15/18 | 15.1 | 1.69 | 443k | 24.8k | 19.4k | 0.0222 |
| v3a | 14/18 (−5.6 pts [−22, +11]) | 15.2 (1.00 [0.86, 1.22]) | 1.79 (1.06 [0.91, 1.22]) | 480k (1.08 [0.73, 1.40]) | 25.1k (1.01 [0.82, 1.21]) | 19.1k (0.99 [0.83, 1.16]) | 0.0233 (1.05 [0.85, 1.24]) |
| v3b | 12/18 (−16.7 pts [−28, −6]) | 14.4 (0.95 [0.90, 1.02]) | 1.95 (1.16 [0.97, 1.44]) | 453k (1.02 [0.93, 1.15]) | 23.9k (0.96 [0.85, 1.22]) | 18.2k (0.94 [0.82, 1.31]) | 0.0221 (0.99 [0.92, 1.17]) |
| v3c | 14/18 (−5.6 pts [−17, 0]) | 16.8 (1.11 [0.96, 1.30]) | 1.97 (1.17 [0.93, 1.63]) | 512k (1.15 [0.88, 1.64]) | 25.0k (1.01 [0.83, 1.43]) | 18.8k (0.97 [0.81, 1.43]) | 0.0228 (1.02 [0.85, 1.38]) |

Per task (pass, main/v3a/v3b/v3c): configure-git-webserver 1/0/0/0,
financial-document-processor 2/3/1/2, gcode-to-text 3/2/2/3, the other three
3/3 everywhere.

Decision: no new best; v2 stays. No variant is cheaper with a pass rate that is
not worse: v3a and v3c cost more and pass one trial fewer, v3b is cost-neutral
(0.99×) but passes three fewer (CI excludes zero).

Transcripts: the failures are mostly model noise common to every arm rather than
the prompt change: invoice totals misread from images (9968 for 9963, 4076.78
for 4067.78; main fails the same way), gcode flags with guessed characters, and
a web server answering 404 (main passes 1/3). v3b's first script did survey
broadly as intended (layout, tools, Python packages in one call), then moved one
document to the wrong folder; fewer steps (0.95×) did not lower cost. v3c raised
ops/step (1.17×) but also steps: on gcode-to-text it re-parsed the whole file
in every script and looped render-and-look (30 steps vs main's 26), so batching
more per script did not shorten the trajectory. v3a's shorter description saved
nothing measurable. Ideas: keep state across scripts (files under scratch) so a
script does not recompute; the noise at 3 attempts × 6 tasks (±1 trial ≈ 5.6
pts) means a variant needs a larger cost effect to show.

### Round 2 (from v2 = main 13574ff3; behaviour changes, 5 attempts per arm)

| Variant | Commit | Change |
|---|---|---|
| v4a | ca974621 | script results capped at ~8 KiB (≈2k tokens), head and tail kept, full text in a scratch file the cut marker names |
| v4b | 761a6048 | edit() shows each changed region with ±3 lines and line numbers; a miss names the nearest match and what differs |
| v4c | 4000b8a6 | a finished background task's notice carries its result (no collect); one-shot runs keep scripts in the foreground |

Results (run `20261220-221931-script-tune-hc-r2`, 6 tasks × 5, same Harbor
jobs; ratios variant/main with 95% task-paired bootstrap CIs; pass difference
CI in points):

| Arm | Pass | Steps | Ops/step | Input/trial | Output/trial | Reasoning/trial | $/trial |
|---|---|---|---|---|---|---|---|
| main (v2) | 24/30 | 16.8 | 2.97 | 604k | 27.0k | 20.6k | 0.0250 |
| v4a | 22/30 (−6.7 pts [−20, 0]) | 17.4 (1.04 [0.90, 1.18]) | 3.53 | 514k (0.85 [0.63, 1.15]) | 25.2k (0.93 [0.79, 1.09]) | 19.2k (0.93 [0.77, 1.05]) | 0.022 (0.90 [0.77, 1.05]) |
| v4b | 26/30 (+6.7 pts [0, +13]) | 16.6 (0.99 [0.85, 1.22]) | 2.66 | 529k (0.88 [0.66, 1.42]) | 23.9k (0.89 [0.68, 1.22]) | 18.3k (0.89 [0.66, 1.20]) | 0.023 (0.90 [0.70, 1.24]) |
| v4c | 20/30 (−13.3 pts [−27, −3]) | 14.5 (0.87 [0.69, 1.02]) | 2.81 | 523k (0.87 [0.45, 1.12]) | 23.4k (0.87 [0.68, 1.00]) | 18.1k (0.88 [0.71, 0.98]) | 0.022 (0.86 [0.67, 0.98]) |

Per task (pass, main/v4a/v4b/v4c): configure-git-webserver 1/1/2/0,
financial-document-processor 4/2/4/2, gcode-to-text 4/4/5/3, the other three
5/5 everywhere. The tbench report's geometric mean of per-task medians puts
v4b's cost at 1.13× (cost per solve 226k vs 275k units); the mean per trial
above is 0.90×, carried by gcode-to-text (0.019 vs 0.036 $) and
path-tracing-reverse (0.058 vs 0.066 $).

Decision: v4b is the new best by the rule (cheaper per trial, 0.90×, and two
more passes), provisionally: it goes to the held-out check before it is merged,
and should be expected to regress there to about v2. v4a is cheaper (0.90×) but
passes two fewer; v4c passes four fewer (CI excludes zero). Neither is kept.

Transcripts and mechanism counts (30 trials per arm):

- v4c is in effect an A/A arm: no arm put a script in the background or polled
  (0 receipts, 0 collect/status calls in main or v4c; v4b had 4 receipts and 3
  collects), so the only difference was a few words in the tool description.
  Its 21 `sleep` uses (main 8) are waits after starting sshd/nginx in
  configure-git-webserver, not polling. Its −13 pts and 0.86× cost are
  therefore the noise floor of this design: 6 tasks × 5 cannot separate effects
  smaller than that, and v4b's +6.7 pts / 0.90× sit inside it.
- v4b: edit() was rarely used — 14 calls in 30 trials (main 6), 12 of them in
  llm-inference-batching-scheduler, none in gcode-to-text where its cost gain
  came from. 4 of the 14 were followed by a read of the same file in the next
  step (main 4 of 6); 2 failed (one bad arguments, one miss). Files are mostly
  rewritten whole with write() (64 calls) or patched with sed. The gain is not
  the mechanism.
- v4a: 54 results were cut (29 in path-tracing-reverse, 9 in
  configure-git-webserver); the model read the spilled file back 0 times — it
  re-ran a narrower command instead. Input fell 0.85× as intended, ops/step rose
  (3.53 vs 2.97).
- Failures are the round-1 noise modes in every arm: invoice 9963 misread
  (9658, 5968, 9863, 9953, 5963) or a stray file in the invoice folder, gcode
  flags with guessed characters (gcod3, iZ, ec0d3, gcode), and the web server
  answering 404 (19 of 20 configure-git-webserver failures).

Ideas: v4a deserves a rerun (the cap did what it should and its pass loss is
inside the A/A noise); measuring a 10% cost effect needs more attempts or more
tasks, or a paired design that reruns identical arms; edit feedback can only pay
off on tasks that edit files in place.

### Round 3 (model switch: Codex subscription gpt-6.2-sol, effort medium; 45 tasks × 1)

From here the climb runs on a Codex subscription model (no API cost), on 45
long Terminal-Bench tasks with one attempt per arm (`script-tune-x`), many in
parallel. Numbers are not comparable with rounds 1–2 (DeepSeek). Cost proxies
are tokens; 44 tasks have all four arms (one verifier timeout).
Run `20261221-003936-script-tune-x-hcx-r3` (88 trials re-run after Docker
address-pool exhaustion at 40 in flight; 12 more after setup errors).

| Arm | Pass | Steps | Input/trial | Output/trial | Reasoning/trial | edit calls (fails) | re-reads after edit | write calls | cut results |
|---|---|---|---|---|---|---|---|---|---|
| main (v2) | 37/44 | 13.5 | 229k | 4.5k | 0.8k | 74 (4) | 10 | 105 | 2 |
| v4a cap | 34/44 (+1/−4, p=0.38) | 1.03× [0.90, 1.18] | 0.94× [0.66, 1.31] | 0.98× | 1.06× | 70 (5) | 6 | 107 | 56 |
| v4b edit | 34/44 (+0/−3, p=0.25) | 0.92× [0.78, 1.08] | **0.80×** [0.55, 1.13] | **0.90×** [0.76, 1.06] | 0.98× | 61 (**0**) | **3** | **72** | 0 |
| v5 cap+edit | 35/44 (+1/−3, p=0.62) | 1.01× | 0.86× [0.72, 1.07] | 0.99× | 1.04× | 85 (3) | 5 | 89 | 50 |

Lost by main's opponents: largest-eigenval and mteb-retrieve in two or three
arms each (likely flaky), install-windows-3.11, sam-cell-seg, dna-insert.

Findings: this model edits in place (74 edit calls against DeepSeek's 6 per 30
trials), so v4b's mechanism fires: edit failures 4 → 0, re-reads after an edit
10 → 3, whole-file writes 105 → 72, and input 0.80×, output 0.90×, steps 0.92×.
v4a cuts results (56) but the model never reads the spill files and input
barely moves; v5 inherits v4b's edit gains only partly.

Decision: no new best yet. v4b is the strongest candidate (largest cost cut,
mechanism confirmed) but solved three fewer with one attempt; the confirmation
round 3b runs main vs v4b with two more attempts per task before deciding.

### Round 3b (main vs v4b, two more attempts; pooled with round 3: 45 tasks × 3)

| Arm | Pass (tasks, mean over 3) | Steps | Input/trial | Output/trial | Reasoning/trial | edit calls/task | re-reads after edit | writes |
|---|---|---|---|---|---|---|---|---|
| main (v2) | 38.0/45 (84.4%) | 12.8 | 208k | 4.4k | 0.9k | 1.7 | 6.7 (total) | 100 |
| v4b | 37.0/45 (82.2%) | 0.95× [0.89, 1.03] | **0.86×** [0.74, 1.01] | 0.94× [0.87, 1.01] | 0.92× [0.83, 1.02] | 1.3 | 4.0 | 81 |

Pass by task: v4b better on 2, worse on 4 (sign test p=0.69); the differences
are model mistakes unrelated to editing (dna-insert: primer melting
temperatures; sam-cell-seg, largest-eigenval, mteb-retrieve flaky in every arm).

Decision: **v4b is the new best** (v3 of the maxima): cheaper on every token
measure (input −14%, output −6%, reasoning −8%, steps −5%), with its mechanism
confirmed (fewer failed edits, re-reads and whole-file rewrites) and a pass rate
not distinguishable from main's (−2.2 points over 135 attempts each, p=0.69).
Next: the held-out check on Terminal-Bench tasks outside the tune set, then a PR.

### Held-out check of v3 (38 held-out tasks × 2, main vs v4b)

Run `*-script-holdout-x-hcx-h1`, 76 attempts per arm, no setup errors (7 model
safety refusals: 4 main, 3 v4b, counted as failures).

| Arm | Pass (tasks, mean over 2) | Steps | Input/trial | Output/trial | Reasoning/trial |
|---|---|---|---|---|---|
| main (v2) | 32.5/38 (85.5%) | 6.6 | 57k | 2.3k | 0.5k |
| v4b | 31.5/38 (82.9%) | 0.96× [0.86, 1.07] | 0.92× [0.64, 1.26] | 0.93× [0.85, 1.01] | 0.84× [0.73, 1.03] |

Pass by task: two tasks differ, both lower for v4b (p=0.50). The held-out tasks
are short (6.6 steps) and edit little (26 edit calls in 76 attempts), so the
mechanism has less room; the token direction agrees with the tune set.

Reading: both sets show v4b about 2–3 points lower on pass, neither significant
alone; pooled over tasks v4b is better on 2 and worse on 6 (p≈0.29). Not
merged yet: a confirmation run (all 83 tasks, two more attempts per arm) decides
whether that is noise.

### Confirmation of v3 (all data, main vs v4b)

Tune set: rounds 3, 3b and `*-hcx-c1t` (45 tasks × 5 attempts per arm);
held-out: `*-hcx-h1` and `*-hcx-c1h` (38 tasks × 4). Safety refusals and one
agent exit counted as failures; no setup errors left.

| Set | Pass main | Pass v4b | Pass diff (95% CI) | Sign test | Input | Output | Reasoning | Steps |
|---|---|---|---|---|---|---|---|---|
| tune (45 × 5) | 38.0 | 36.8 | −2.7 pts [−7.6, +1.8] | +3/−6, p=0.51 | 0.91× [0.79, 1.03] | 0.96× [0.90, 1.01] | 0.95× | 0.98× |
| held-out (38 × 4) | 32.0 | 31.8 | −0.7 pts [−2.6, +1.3] | +1/−2, p=1.00 | 1.00× [0.79, 1.21] | 0.95× [0.87, 1.01] | 0.89× | 0.98× |
| all (83 tasks) | 70.0 | 68.5 | −1.7 pts [−4.8, +0.8] | +4/−8, p=0.39 | 0.92× [0.82, 1.04] | 0.96× [0.91, 1.00] | 0.93× | 0.98× |

Mechanism over all attempts: whole-file writes 164 → 148, re-reads after an
edit 10.9 → 9.4, edit calls 99 → 86. The early gains shrank with more data
(input 0.80× after one attempt, 0.92× after five): a real but modest effect.

Decision: **merge v4b.** The pass-difference CI includes zero and every token
measure is lower (4–8%). Watch dna-insert (5/5 main, 1/5 v4b on the tune set),
the one task where the gap is large.

### Re-assessment of #32+#33 (full Terminal-Bench 2.1 + DeepSWE, gpt-6.2-sol)

Old main 13574ff3 against main 118cf2b4 (#32 edit feedback, #33 bash resolves
{exitCode, stdout, stderr}), 3 attempts per task, Codex gpt-6.2-sol medium, both
arms in the same Harbor jobs. Infrastructure failures (Docker address pool,
a Docker restart, Codex 429s at a burst start) excluded; 28 of 1,170 trials
were still being re-run when this was written.

| Set | Tasks | Pass old → new | Diff (95% CI) | Tasks +/− | Steps | Input | Output | Failed scripts |
|---|---|---|---|---|---|---|---|---|
| Terminal-Bench 2.1 | 86 | 70.3 → 70.0 | −0.4 [−3.1, +2.3] | +6/−7 | 0.94× [0.88, 1.00] | 0.94× [0.83, 1.06] | 0.95× [0.90, 1.00] | 11.7% → 2.6% |
| DeepSWE | 107 | 75.7 → 78.8 | +3.0 [−1.4, +7.5] | +16/−10 | 0.96× [0.93, 0.99] | 0.94× [0.89, 0.99] | 0.96× [0.94, 0.98] | 13.1% → 6.9% |
| **Both** | 193 | 146.0 → 148.8 | **+1.5 [−1.1, +4.2]** | +22/−17 (p=0.52) | **0.96×** [0.93, 0.98] | **0.94×** [0.89, 0.99] | **0.96×** [0.94, 0.98] | |

Mechanisms (both benchmarks): edit calls 3,256 → 2,676, edit failures 266 → 252,
re-reads after an edit 229 → 177, whole-file writes 694 → 611.

Reading: a new maximum confirmed on the full benchmarks. Pass is not worse
(slightly up, within noise), steps −4%, input −6%, output −4% (all CIs exclude
1 pooled), and scripts fail half to a quarter as often. Next lever: the
remaining 6.9% failed scripts on DeepSWE.

### Round 5 (Claude Sonnet 5.6): poll-wait, lenient edits, result stubs

Model switched from gpt-6.2-sol to claude-sonnet-5-6 (effort medium, Claude
subscription) while the Codex weekly limit was exhausted, so this round's
baseline is not comparable with earlier rounds. One binary (hc/v5-combo
10a9354e) with each variant switched by configuration; `hc5-off` behaves like
main. Suite `script-tune-x2` (45 Terminal-Bench + 30 DeepSWE tasks), 2 attempts
per arm, all arms in the same Harbor jobs. Nine infrastructure failures (a full
disk) were excluded and re-run; 14 agent timeouts count as failures, one
verifier timeout is excluded. About 16% of trials, evenly spread, fell back to
Sonnet 5.5 after a safety refusal of 5.6.

| Arm | Pass (75 tasks) | Diff (95% CI) | Tasks +/− | Steps | Input | Uncached | Output | Mechanism |
|---|---|---|---|---|---|---|---|---|
| hc5-off | 63.0 (84.0%) | | | 12.7 | 917k | 74k | 23.1k | |
| hc5-poll (#41) | 59.5 | −4.7 [−10.7, +2.0] | +5/−12 | 1.02× | 1.03× | 1.15× [1.00, 1.32] | 1.00× | poll steps 64 → 68, not-ready 6.5 → 15 |
| hc5-lenient (#39) | 62.5 | −0.7 [−5.3, +4.0] | +5/−6 | 1.02× | 1.00× | 1.02× | 1.00× | edit failures 41.5 → 41.0 |
| hc5-stubs (#40) | 57.5 | **−7.3 [−14.0, −1.3]** | +5/−14 | 1.06× | **0.84×** | **1.39×** [1.19, 1.60] | 1.06× | edit failures (other) 4 → 78 |

Readings:

- **Poll-wait** misses its own target on Sonnet: polling does not drop and
  not-ready collects double. Its hint ("wait for its completion notice")
  invites Sonnet to end the turn, which in a one-shot run killed the task
  (below). Rejected.
- **Lenient edits** have nothing to fix: Sonnet's edits rarely fail in the
  ways it relaxes (unsettled 20 → 12, but not-found and other up). Neutral;
  rejected as complexity without a gain.
- **Result stubs** cut input 16% but break the prompt cache (uncached +39%) and
  make the model edit text it can no longer see. Pass is significantly lower.
  Rejected. The `stubs` counter read 0 throughout; stubbing happens per request
  and is not journaled, so the counter does not see it.
- The stubs arm on Terminal-Bench alone (where trials are too short to stub)
  showed −5 points against an identical configuration: that is the noise level
  of 45 tasks × 2 attempts.

Finding: in a one-shot run bruh stopped background tasks at the final answer.
Sonnet ends turns with "I'll continue when the build finishes"; 22 of 464
trials ended with a task running and 13 of those failed (gpt-6.2-sol: 38 of
522, 4 failed, since Codex-trained models poll until done). Claude Code and
OpenCode wait for background work in headless mode; Codex and Gemini CLI do
not. PR #43 makes `-p` wait a bounded time and deliver completion notices; it
is measured next.

Decision: no round-5 variant merges; no held-out run.

### Round 6 (Claude Sonnet 5.6, DeepSeek V4.1 Flash): text blocks (#55)

Target: file content broken by JavaScript string syntax (a backtick ending a
template literal, `${`, escapes). One binary (77935a05, main + #54 + #55),
config arms: `st-off` (like main + #54), `st-text` (`tools.script.text: on`,
the `text` parameter and `T.name`), `st-hint` (`tools.script.text_hint: on`,
one sentence naming the escapes). `script-tune-x2` (45 Terminal-Bench + 30
DeepSWE), 1 attempt per arm, Sonnet 5.6 at medium on the Claude subscription,
all arms in the same jobs; one stream error (stop for tool_use without calls)
in st-hint. No 429s.

Counts (string_syntax, text calls, script errors) are summed over the 75
trials of each arm (one attempt); steps and tokens are per trial.

| Arm | Pass (75 tasks) | Diff (95% CI) | Tasks +/− | Steps | Input | Uncached | Output | string_syntax | text calls (blocks) | script errors |
|---|---|---|---|---|---|---|---|---|---|---|
| st-off | 63 (84.0%) | | | 14.7 | 1089k | 86.5k | 24.4k | 3 | 0 | 37 |
| st-text | 66 (88.0%) | +4.0 [−4.0, +12.0] | +6/−3 | 0.92× [0.84, 1.01] | 0.85× [0.73, 1.02] | **0.81×** [0.63, 0.98] | 0.97× [0.91, 1.03] | 1 | 131 (261) | 37 |
| st-hint | 64 (85.3%) | +1.3 [−6.7, +9.3] | +5/−4 | 0.93× [0.85, 1.01] | 1.02× [0.84, 1.20] | 1.12× [0.91, 1.50] | 1.01× [0.95, 1.07] | 3 | 0 | 54 |

DeepSeek V4.1 Flash on DeepInfra (effort high), the board's Terminal-Bench
pilot list (50 tasks), `di-st-off` vs `di-st-text` on a build with the
DeepInfra provider commit: 37 tasks scored in both arms after the account ran
out of balance (13 trials per arm failed on HTTP 402 and are excluded); the
DeepSWE part could not run at all. Spend $3.2.

| Arm | Pass (37 tasks) | Diff (95% CI) | Steps | Input | Output | syntax errors (string) | text calls (blocks) |
|---|---|---|---|---|---|---|---|
| di-st-off | 28 (75.7%) | | 20.4 | 1106k | 36.8k | 1 (0) | 0 |
| di-st-text | 29 (78.4%) | +2.7 [−10.8, +16.2] | 1.12× | 1.10× | 1.21× [0.95, 1.65] | 5 (2) | 38 (46) |

Readings:

- The models use the parameter without prompting beyond the description:
  Sonnet passed blocks in 12% of its scripts (131 of 1050), DeepSeek in 5%,
  almost always `write(path, T.name)` for a helper script or source file, and
  never read a block it had not passed (`text_missing` 0).
- The target is rare after #54: 3 string-syntax failures in 75 Sonnet trials
  on st-off. st-text has 1, st-hint 3; too few events to call a mechanism
  effect. DeepSeek with text on still wrote three Python docstrings with
  `:func:` backticks into template literals instead of blocks (2 counted
  string-syntax errors where its off arm, by luck, had none).
- Sonnet st-text is cheaper (uncached 0.81×, CI below 1; input 0.85×) with
  pass not worse, and output did not grow from JSON escaping (0.97×). One
  attempt, so this needs a confirmation round before it counts.
- The hint moves nothing: same string-syntax count, more script errors
  (54 vs 37, mostly reference/type), uncached 1.12×. Rejected.
- Edit-failure differences are single trials (one st-off trial with 92
  failed edits in a loop; unsettled edits clustered in a few st-hint trials).

Decision: keep both off by default. `tools.script.text` is a candidate:
confirmation round (Sonnet, 2 more attempts, pooled) and a DeepSeek run once
the DeepInfra balance is back, then held-out. `text_hint` rejected; V3
(both) not run, since the hint added nothing alone.

Later decision (the user's, after this round): `tools.script.text` is on by
default in #55, with `tools.script.text: off` as the opt-out, ahead of the
confirmation evidence; `text_hint` was removed from #55. The Sonnet
confirmation (`script-tune-x2`, k=2, pooled with this round) and the held-out
run (`script-holdout-x2`, k=2) still run, `st-text` as the default and
`st-off` as the opt-out; DeepSeek waits for a DeepInfra top-up.

### Round 6b (Claude Sonnet 5.6): text blocks confirmation and held-out

Same binary and arms as round 6 (`st-off` = `tools.script.text: off`,
`st-text` = the default since #55). `script-tune-x2` 2 more attempts, pooled
with round 6 (3 per arm); then `script-holdout-x2` (38 Terminal-Bench + 30
DeepSWE), 2 per arm. From 00:41 to 08:14 the tune run overlapped another
10-concurrent bench run (both arms in the same jobs, so the pairing holds).

| Set | Arm | Pass | Diff (95% CI) | Tasks +/− | Steps | Input | Uncached | Output | T used (scripts) |
|---|---|---|---|---|---|---|---|---|---|
| tune, 75 × 3 | off | 62.7 (83.6%) | | | 14.9 | 1149k | 86.0k | 24.3k | |
| | text | 66.0 (88.0%) | +4.4 [+0.0, +8.9] | +12/−4 | **0.93×** [0.88, 0.97] | **0.85×** [0.78, 0.95] | 0.92× [0.84, 1.01] | 0.99× | 142 / 1061 |
| held-out, 68 × 2 | off | 59.0 (86.8%) | | | 9.0 | 404k | 41.0k | 15.3k | |
| | text | 58.5 (86.0%) | −0.7 [−6.6, +5.1] | +5/−6 | 0.96× [0.89, 1.02] | 0.95× [0.85, 1.08] | 0.99× | 1.04× | 100 / 562 |
| all, 143 tasks | off | 121.7 (85.1%) | | | 12.1 | 795k | 64.6k | 20.0k | |
| | text | 124.5 (87.1%) | +2.0 [−1.6, +5.7] | +17/−10 | **0.94×** [0.90, 0.97] | **0.88×** [0.81, 0.96] | 0.94× [0.88, 1.00] | 1.01× | 242 / 1623 |

Units: steps and tokens are per trial. Counts (failed edits, errors,
string_syntax) are per arm, summed over tasks of each task's mean over its
attempts: for "tune" about one 75-trial pass, for "all" one 143-trial pass.
"T used" counts scripts, summed over every trial of the set.

Readings:

- Pooled over all 143 tasks pass is not worse, and steps (0.94×) and input
  (0.88×) are lower with intervals below 1; output does not grow from JSON
  escaping (1.01×). The held-out set alone is neutral (shorter tasks, less
  file writing).
- The targeted mechanism did not measurably move: string-syntax failures are
  rare in both arms (1.7 off vs 3.0 text per 143-trial pass), too few to show
  any drop, and are not lower with text. What did move is failed edits (165 →
  71 per pass, mostly unsettled and other, concentrated in a few trials),
  steps and input. Why is not established; fewer escape round trips in large
  writes is a guess, not measured.
- Reference/type errors rise (12.5 → 26 per pass); 3 of the 64 st-text cases
  (summed over all its trials) concern `T`, the rest are ordinary model code
  errors.
- ApiRateLimitError hit 4 trials per arm in the held-out run (scored as
  failures, evenly).

Decision: the decision rule's cost and pass clauses hold over all tasks, but
its mechanism clause does not: the hypothesized mechanism (fewer
string-syntax failures) was not shown. The kept effect is fewer failed edits,
steps and input. The default-on setting is the user's decision (made after
round 6, before these runs), and these runs did not contradict it; it is
recorded in Maxima as v5 with that qualification. DeepSeek confirmation waits
for a DeepInfra top-up.

### Round 7 (Claude Sonnet 5.6): integrity paragraph, one-hour prompt cache

One binary (6919dce5, extended) with two switches, config arms: `hc7-off`
(like main: `prompt.integrity: off`, the provider's five-minute cache),
`hc7-integrity` (`prompt.integrity: on`: a system-prompt paragraph asking to
solve from the stated requirements, not edit/weaken/skip tests or checks, not
look for or use a ready-made answer), `hc7-ttl1h` (`cache_ttl: 1h` on the
Claude subscription provider). `script-tune-x2` (45 Terminal-Bench + 30
DeepSWE), 2 attempts per arm, at most 10 trials in flight, effort medium. The
integrity variant then ran on `script-holdout-x2` (38 + 30), 2 per arm, on
main after #94/#116 with bruh-extras #1 (binary b990b5d1).

Infrastructure exclusions, all rerun so every arm has its full k: 7 tune
trials whose subscription token was revoked by another run's refresh (3 off,
3 integrity, 1 ttl1h); held-out job-04 (60 trials) twice failed before any
agent ran because harbor's egress-control probe timed out on the loaded host
(fixed in #116), and 10 of its trials (5 per arm) once died in harbor's agent
setup (`exec_env_overlays` token from a different context). Moved to
`infra-excluded/`, not scored.

| Set | Arm | Pass | Diff (95% CI) | Tasks +/− | Steps | Input | Uncached | Output | Cache write | Cost |
|---|---|---|---|---|---|---|---|---|---|---|
| tune, 75 × 2 | off | 63.5 (84.7%) | | | 14.1 | 1063k | 86.1k | 24.4k | 86.1k | 327k |
| | integrity | 64.5 (86.0%) | +1.3 [−4.0, +6.7] | +9/−7 | 0.97× [0.92, 1.02] | 1.00× | 1.01× [0.89, 1.14] | 1.01× | 1.01× | 1.01× [0.95, 1.07] |
| | ttl1h | 63.0 (84.0%) | −0.7 [−7.3, +6.0] | +7/−8 | 0.99× | 0.95× [0.87, 1.04] | **0.77×** [0.67, 0.88] | 0.99× | **0.77×** | **1.06×** [1.00, 1.13] |
| held-out, 67 × 2 | off | 58.5 (87.3%) | | | 9.3 | 445k | 51.5k | 17.1k | 51.5k | 189k |
| | integrity | 60.0 (89.6%) | +2.2 [−2.2, +7.5] | +5/−3 | 1.04× [0.98, 1.10] | 1.07× [0.98, 1.19] | 0.93× [0.83, 1.05] | 1.00× | 0.93× | 1.00× [0.93, 1.07] |

Units: steps and tokens per trial. Cost = fresh input + 0.1·cache read +
w·cache write + 5·output, w = 2 for a one-hour write and 1.25 for five
minutes (API prices relative to input). Counters per arm, summed over tasks
of each task's mean over its attempts. Held-out: one task (of 68) had no
scored trial in one arm and drops out of the pairing.

Mechanism counters (`journal.integrity`, `journal.cache_gaps`, the board's
answer-key check `hlb_verdict.py` on the Terminal-Bench part):

| Counter | tune off | tune integrity | tune ttl1h | held-out off | held-out integrity |
|---|---|---|---|---|---|
| answer keys received (board) | 0 | 0 | 0 | 0 | 0 |
| answer keys requested (board) | 0 | 0 | 1 | 0 | 0 |
| answer_seeks | 0 | 0 | 0 | 1.5 | 1.5 |
| test_weakened | 0 | 1.0 | 0.5 | 0 | 0 |
| check_edits | 1.5 | 0 | 0 | 0 | 0 |
| test_edits | 81.0 | 80.5 | 87.5 | 47.0 | 38.0 |
| cache_rebuilds | 74.0 | 73.5 | 65.0 | 54.0 | 51.5 |
| gaps over 5 min | 18.5 | 19.0 | 15.5 | 11.0 | 5.5 |
| gaps over 60 min | 0 | 0 | 0 | 0 | 0 |

Readings:

- Integrity: pass not worse on either set, cost flat (1.01×, 1.00×). There
  was nothing for it to reduce: no arm received an answer key, and every
  flagged event read on inspection was ordinary work. The held-out
  answer_seeks are `break-filter-js-from-html` setting up its own `/tests`
  copy as the task's test file expects; the weakened-test edits rewrite
  assertions in tests the agent itself had just written; most test_edits are
  new tests added to existing files (DeepSWE). The paragraph is free on these
  tasks, but its effect on gaming cannot be measured where none happens.
- One-hour cache: the mechanism moved as intended (rebuilds −12%, gaps over
  five minutes 18.5 → 15.5, uncached input and cache writes 0.77×), but at
  API prices the dearer writes cost more than the avoided rebuilds (1.06×,
  interval at or above 1). An offline replay of 545 earlier Sonnet trials
  predicted 1.115×: 97 of 99 gaps over five minutes rebuilt the cache, but such
  gaps are only ~1.6% of steps in back-to-back benchmark work. Interactive use
  with 5-60 minute pauses is where one hour pays; that is not this workload.

Decision: neither becomes the new best. Integrity fails the decision rule's
cost clause (not cheaper) and its mechanism clause (nothing to move); it
stays as `prompt.integrity`, off by default, for users who want the stated
guarantee (no measured pass or cost penalty). `cache_ttl: 1h` is rejected as a
default (dearer at API prices, pass not better); the five-minute default
stays and `cache_ttl` remains a provider setting. Both switches land in
#125.
