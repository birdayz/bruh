# RFC 0033 — Benchmark-driven optimization of the harness

**Status:** proposed. Builds on `bench/tbench.py` (Terminal-Bench through
Harbor), `bench/osworld` and `bench/browser`. Nothing here is submitted to a
public leaderboard without the owner's explicit go-ahead.

## Goal

bruh should be the best harness for a given model, measured in public, by
other people's rules. "Best" has three parts, in this order:

1. **Solve rate.** More tasks done, with the same model at the same effort.
2. **Token efficiency.** Fewer tokens and less cost per solved task. Cache
   reads, cache writes, fresh input and output are counted separately, because
   they are priced differently.
3. **Time.** Wall time per solved task. Model time, tool time and harness
   overhead are measured separately, because only the last of them is entirely ours.

A change that wins on cost but loses on solve rate is not a win. A change that
wins on solve rate at a large cost needs a stated reason. `--goal` measured as
no gain at 1.6–2× cost, which is why it is off by default.

## The loop

1. **Sweep.** `bench/grind.sh` runs the whole tuning set against a pinned build
   of HEAD, sweep after sweep, and records every sweep in `bench/runs/ledger.jsonl`.
2. **Find systematic losses.** Look for losses against the reference harness (Claude
   Code, same model and effort, same container) that recur across tasks or
   attempts, never a single unlucky trial. Group them by cause: tool errors,
   timeouts, early stops, refusals, wrong environment.
3. **Name the general cause.** The fix must make sense to a user who has never
   heard of the task (see *Overfitting* below).
4. **Validate on held-out tasks.** The task that found a problem can confirm the
   fix works. Only tasks that played no part in finding it can show it generalises.
5. **Re-measure only what changed.** Claude Code does not change between our
   commits. It is measured once per suite and per Claude Code release, and bruh
   sweeps are compared against that baseline with `tbench.py compare`.
   Iterating on bruh reruns bruh arms only, and only the tasks a change could
   affect, until the next full sweep.

## Benchmarks

The tasks are split by role. A benchmark used to choose changes cannot also
prove them.

| Role | Benchmark | Why |
|---|---|---|
| **Tune** | Terminal-Bench 2.1 (89 tasks; `core` is 16 of them) | The standard harness-and-model leaderboard; already wired in. |
| **Tune** | SWE-rebench, a fixed sample of ~100 | Fresh GitHub issues every month, so models have not trained on them. |
| **Hold out** | SWE-bench Pro (public set) | Hard, current repository work. Run rarely; failures are not debugged one by one. |
| **Hold out** | frontier-harness-eval, harbor-index | Built to compare harnesses rather than models. |
| **Hold out** | long-horizon-terminal-bench-2.0 | Long tasks test context handling, compaction and not stopping early. |
| **Non-coding** | OSWorld-Verified (`bench/osworld`) | Desktop and browser use, with bruh running inside the guest and graded by the task's own checker. |
| **Recheck** | Each new monthly SWE-rebench release | Confirms that gains hold on problems nobody has seen. |

Not used:
- **Aider Polyglot:** it measures a model inside Aider's edit format, not a harness.
- **SWE-bench Verified:** saturated, and models have probably trained on it.

A hold-out set may be looked at in aggregate after a sweep. Once its individual
failures are read in order to choose changes, it has become a tuning set and must
be replaced.

Every Harbor dataset is pinned by digest in `bench/tbench.toml`, so numbers
from different days measure the same tasks.

## Overfitting

Rules (also in `bench/README.md`):

- A fix's text (prompt, tool description, error message) names nothing from a
  task: not its files, its tools, its data or its phrasing.
- It is something a careful engineer, or another harness, would also want.
- It is measured on tasks other than the one that found it.
- When in doubt, leave it out. The look-before-writing prompt rule was removed
  for this reason, even after it had been reworded in general terms (21e70056).

Prompt changes get the strictest scrutiny, because they are the easiest way to
teach the model a benchmark. Tool behaviour that holds for any user is
preferred: bash timeouts that return partial output, long commands moved to the
background, exit 1 read as "no match".

## Compliance

The point of grinding is a result that survives submission. From the first run
we treat every rule of the target leaderboard as binding, so that nothing has to
be undone or re-run once we are ready to submit.

**Unmodified tasks and graders.** Datasets are pinned by digest. Instructions,
tests, verifiers and timeouts are never edited. `override_timeout_sec` and
similar overrides stay unset. A verifier timeout is reported as unscored, never
as a pass.

**No access to the answers.** The agent never sees tests, reference solutions or
graders beyond what the task gives it. Nothing in bruh's prompts or tools refers
to a benchmark or a task.

**Official configuration for submission runs.** These are separate from tuning
runs and are recorded in the ledger as `submission-candidate`:

- Plain task images. A ready image only caches what an agent's setup would
  install anyway, so its content must be identical to an in-setup install. A
  submission run still uses plain images, with setup inside the trial, unless
  the rules allow caching.
- The leaderboard's required number of attempts and concurrency limits. Retries
  happen only for infrastructure failures, and every retry is recorded.
- One stated model throughout. A refusal is reported as the model's answer,
  never retried on another model.
- The access path the leaderboard expects, if it requires one.
- A released, public build of bruh, identified by commit and binary digest, with
  full trajectories kept for review.

**To verify before any submission**, against each leaderboard's current published
rules rather than our memory of them:

| Leaderboard | Listing harnesses | Submission path (to confirm) |
|---|---|---|
| Terminal-Bench 2.x | yes, harness × model | run the official set with Harbor; submit results and trajectories |
| SWE-bench (Verified, Multilingual, …) | yes, agent systems | pull request to the `experiments` repository with patches, logs and trajectories |
| SWE-bench Pro | partly; the commercial set is private | public set ourselves; listing probably through Scale |
| OSWorld-Verified | yes | submit results for verification by the maintainers |
| SWE-rebench | model leaderboard, fixed scaffold | not a submission target |

**Nothing is submitted without the owner's explicit instruction.**

## Statistics

- Solve rate is reported with a task-bootstrap 95% interval, pass@k and pass^k.
  A difference whose interval spans zero is not a result.
- Paired comparisons use the same tasks for both sides, with a sign test.
  Cost and time are geometric means of per-task medians.
- One attempt per task (the `full` suite) finds systematic gaps. Claims use the
  leaderboard's attempt count.
- Token cost uses TTL-aware cost units, so cache writes and reads are weighted
  as they are billed. Raw counts are kept beside it.

## Throughput

Sweeps are slow (a full 89-task pass takes about 10 hours), and slow feedback
makes for few iterations. Trials are isolated containers, so they can run in
parallel. Measured on a 24-core development machine with 62 GB of memory:

- **CPU and memory are not the limit.** 83 of 89 tasks request 1 CPU, and most
  request 2 GB. Two runs at concurrency 2 and 3 left a load average of about 7,
  with 40 GB available.
- **Disk is the limit.** Each task image declares 10 GB of storage, and the
  machine's free disk ran out long before CPU or memory did. This is why a sweep runs in
  chunks of 12 and prunes images between chunks.
- **Chunk barrier.** A chunk ends only when its slowest trial ends (up to the
  task's 1–2 h timeout), and the next chunk's ready images are built only
  afterwards. Most of the time slots sit idle near the end of each chunk.
- **The shared API key.** All trials use one key, so its rate limits cap
  parallelism across every concurrent run. The cap is not measured yet.

Planned, in order of payoff:

1. Free disk: prune only our own stale `tbench-ready-*` images and base images
   (never other sessions' containers), and keep a disk-headroom guard so a run
   pauses rather than fails.
2. Pipeline the chunks: build chunk *n+1*'s ready images while chunk *n* runs,
   and start the next chunk when slots free up rather than when the last trial
   ends. Equivalently, run all tasks as one queue with an image-cache budget.
3. Raise concurrency step by step (4 → 8 → 12), and watch for rate-limit errors,
   CPU steal on timing-sensitive tasks, and solve-rate drift. Concurrency must
   not change the outcome. A sweep that differs only in `-n` is the check.
4. Measure the per-token rate limit, and give tuning runs and the baseline
   separate budgets.

Concurrency is recorded in every manifest. A submission run uses the
leaderboard's settings, whatever is fastest locally.

## Where the time and tokens go

Every bruh journal records per-request `elapsed_ms` and `ttft_ms` and per-tool
elapsed time, so a trial's wall time splits into model, tools and harness. On the
first 11 tasks of the 30 November sweep, harness overhead was 0.5–1.9 s per
trial. Speed work therefore targets:

- **Model steps:** fewer, larger steps (`script` batching).
- **Tool time:** for example a command that waits on a dead network mirror, or an
  install the container did not need.

Token work targets:

- the system prompt and tool descriptions (each sent on every request; cached,
  but still written once per session and expired after the cache's lifetime);
- tool output size (truncation that keeps the head and saves the rest);
- the number of steps.

## Open questions

- How many attempts are needed before a gap on the full suite is believable?
  With k=1 on 89 tasks, one task is 1.1 points.
- Where does OSWorld run: in a nested VM on a local machine, or on a cloud host?
