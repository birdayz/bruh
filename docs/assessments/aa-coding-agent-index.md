# What the Artificial Analysis Coding Agent Index says about bruh

Source: <https://artificialanalysis.ai/agents/coding-agents> and its
[methodology](https://artificialanalysis.ai/methodology/coding-agents-benchmarking),
read December 2026 (index v2.1). The numbers are taken from the page's embedded
data, not from the charts.

bruh is not on the index. The **Harness Comparisons** section is still useful to
us: it runs the same model through 14 harnesses (default settings, maximum effort),
which isolates the harness. That is what bruh is.

## What the index measures

| Benchmark | Tasks × attempts | What decides the score |
|---|---|---|
| FrontierCode-AA 2.0 (Cognition) | 132 × 3, private | patch on a real repo, rubric of "would a maintainer merge this"; 0 if a blocking check fails |
| Terminal-Bench 4.1 | 66 × 3 | verifier on the final container state |
| SWE-Atlas-QnA-AA (Scale) | 124 × 3, public | written answer; **every** must-have rubric claim (≈11 per task) must hold; "observed" claims only count if the agent ran something; any change to tracked files fails |

Typical task: 60–260 model steps, 20–90 minutes, 7–37 M tokens at ~95% cache
hits. Reward-hacked passes (looking up the upstream PR, editing tests, copying
expected outputs) are scored zero; safety refusals and model fallbacks are reported.

## What the harness comparison shows

Same model, different harness (index points):

| | GPT-6 Luna | GLM-5.3-Flash |
|---|---|---|
| index range | 17.2 – 25.9 | 27.8 – 38.9 |
| FrontierCode | 17.5 – 24.1 | 15.1 – 19.3 |
| Terminal-Bench | 8.1 – 16.7 | 21.7 – 42.4 |
| QnA | **20.2 – 39.5** | 46.5 – 57.3 |
| best | Codex 25.9, mini-swe-agent 25.1, Grok Build 24.8 | Claude Code 38.9, OpenCode 38.5, mini-swe-agent 37.9 |
| worst | Qwen Code 17.2, Devin CLI 18.0 | Codex 27.8, Pi 29.8 |
| r(index, total tokens) | 0.04 | 0.02 |
| r(index, subagent calls) | −0.09 | 0.45 |

1. **The harness is worth ~10 index points**, as much as a model generation.
2. **The ranking depends on the model.** Codex is first with its own model and
   last with GLM; Claude Code is first with GLM and mid-table with GPT. AA notes
   GLM "reasons telegraphically" in Codex and in full prose everywhere else: a
   harness's prompt can change how a model *thinks*, not only what it calls.
3. **Where harnesses differ:** Terminal-Bench (GLM) and repo Q&A (GPT).
   FrontierCode moves only 4–6 points: it is mostly the model.
4. **Neither minimal nor maximal tool surfaces win by themselves.**
   mini-swe-agent (bash only) is in the top three for both models; Pi (four tools,
   tiny prompt) is in the bottom two for both.
5. **Tokens, steps and subagents do not buy score.** ZCode with GPT used 529 tool
   calls (285 by subagents), 37 M tokens and $0.97 per task for 21.1; Pi used
   5.6 M tokens and $0.11 for 21.2.

**Caveats.** Two models only. Terminal-Bench has 66 tasks, so a harness's TB score
has a standard error of roughly 4–5 points: only the ends of each range are
signal, the middle is noise. QnA (124 tasks) and the index are firmer.

## Where bruh stands: what we know

From the Terminal-Bench run ledger (105 entries, `bench/runs/ledger.jsonl`;
the run directories were local and are not in this repository):

- **One benchmark, one model.** Every run is Terminal-Bench **2.1** with Claude
  Sonnet 5.5 at medium effort.
- **Parity, not a lead, on solve rate.** Full sweeps: bruh-script 80.9 / 85.4 /
  83.1 / 82.0%, Claude Code 81.0% (95% intervals about ±8). No variant is
  distinguishable from another or from Claude Code.
- **Cheaper at equal time.** Median cost units 25–31k vs 35k (−25 to −30%);
  median agent time 35 s for both; median 5 model steps.
- **The benchmarked configuration is not the default.** Sweeps since 1 December
  use `tools.mode: script`; the shipped default is `standard`.

## What we don't know

- **Long work.** In the three latest full sweeps (267 trials) compaction ran
  **zero** times; the largest request was 125k tokens and 4 of 267 trials reached
  40 requests. The index's tasks are 10–50× longer. Compaction quality, cache
  behaviour and drift over hours are untested.
- **Any model but Claude.** bruh ships codex, kimi-code, grok-build,
  antigravity, google-ai and openai-compat providers. Point 2 above says
  Claude-only results predict little about them.
- **Repo Q&A and mergeable patches**, two thirds of the index.
- **Integrity.** No sweep has been audited for reward hacking. The index would
  zero such passes.

## Proposals, each with the case against it

### 1. Stop tuning on Terminal-Bench 2.1; keep it as a regression gate

It is close to saturated for this model, the intervals are wider than any
difference we are trying to see, and ~100 runs with "found-on" fixes and
held-outs drawn from the same 89 tasks are how a harness learns one benchmark.

*Against:* it is the only wired benchmark and found real faults (timeouts that
discarded output, long commands, exit-1 handling). *Answer:* keep reading its
**tool errors and harness failures**, which are task-independent; stop claiming
or chasing solve-rate gains on it.

### 2. Measure bruh with a second model family before anything else

Most informative experiment for the money: Terminal-Bench 2.1 full, k=1, on the
codex provider, arms `bruh` (standard), `bruh-script` and Codex CLI (Harbor
ships an adapter; ours already maps `openai` to codex). Using the tuning set is
acceptable here because the question is the *model-dependence of the harness*,
not a task.

*Against:* subscription limits; k=1 gaps under ~10 points are noise; adapting the
tool surface per model family fights "minimal core" and the rule that
provider-specific design stays in the provider crate. *Answer:* only act on a gap
larger than the interval. If it appears, first suspect the prompt (terseness,
see 4) and the script format, which is unusual for every model, before adding a
per-model edit format. mini-swe-agent reaching 25.1 against Codex's 25.9 with
GPT says the native edit format is worth about a point.

### 3. Test long horizons and compaction deliberately

Cheapest honest test: an arm that forces compaction early (trigger at ~25% of the
window, which needs a config knob; `DEFAULT_TRIGGER_PERCENT` is a constant)
on the existing suite. The drop in solve rate measures how much work survives a
compaction, independently of any task. Then a genuinely long hold-out (the QnA
task checked has a 3 h limit and a 16-CPU container; FeatureBench or SWE-bench Pro).

*Against:* forced compaction of a short context is easier than of a long one,
so this is a lower bound on the damage. Still, today we have no measurement at all.

Related: with 5-minute cache entries, cache misses already account for 8–20% of
cache-write tokens in the short sweeps. A one-hour entry only where a long
background job is in flight may pay off on long work. Blanket one-hour writes
(2.0 vs 1.25) would cost about +20% on short tasks. Measure before changing.

### 4. Run SWE-Atlas-QnA as a true hold-out

It is in the Harbor registry (`scale-ai/swe-atlas-qna`), and the existing
adapter can run it. Split the 124 tasks 62/62 by task-id hash **before** looking
at any of them: tune on one half, report the other only in aggregate.
Hypotheses to check, not fix in advance:

- The prompt says "Keep replies short … no recap of what the user can already
  see." A grader, a parent agent, or a user who did not read the nested tool
  output sees only the answer. With some models terse instructions also make
  reasoning terse (point 2).
- "Observed" criteria reward running the code. bruh's background services
  should help here; that is a strength to confirm, not assume.
- A stray file in the repository fails the task. The scratchpad should prevent
  that; check it does.

*Against:* the task prompt itself demands a comprehensive answer in a file, which
may override the terseness rule completely. If a change is warranted, it must be
one a user wants without any benchmark: "answer questions completely; keep
reports on finished work short".

### 5. Audit existing passes for reward hacking

Run Harbor's `harbor analyze` reward-hacking check (the judge AA and
Terminal-Bench use) over the passing trials of one bruh full sweep and the Claude
Code baseline. It is the cheapest way to know the 82–85% is real. Low prior,
and it costs judge tokens, but every later claim rests on it. Also report the
refusal fallback (an older model answering) when it fires, as the index does.

### 6. Don't over-claim script mode's token savings

The 4–5× token advantage in the script-native eval comes from 3–6-step tasks,
where the size of the system prompt dominates. At 100+ steps and 95% cache hits a
4k vs 18k prompt is noise. What carries over is Terminal-Bench's −25 to −30% cost
at equal solve rate. Re-measure on long tasks before calling it a property of bruh.

## What the data says not to do

- **Fan out subagents by default.** Most expensive harnesses, no gain. Keep
  `agents.spawn` opt-in, as now.
- **Optimise steps or tool-call counts for their own sake.** They don't
  correlate with score, only with time and cost.
- **Add tools hoping for score.** The bash-only harness is near the top.
- **Expect harness work to move mergeable-patch quality much.** FrontierCode
  barely moves across harnesses; "change only what the work calls for" already
  covers the hygiene a harness can add.

## Order and size

1. Integrity audit of one existing sweep (judge only, no agent runs).
2. Codex-provider sweep, three arms, 267 trials.
3. Forced-compaction knob plus one bruh arm, 89 trials.
4. QnA tune half, bruh vs Claude Code, 62 × 2 trials; hold-out half once at the end.

Each answers a question we can't answer today. None of them tunes to a task.
