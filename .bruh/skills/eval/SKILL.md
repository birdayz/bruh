---
name: eval
description: Measure one change to this harness before shipping it. Covers choosing an eval (offline fake worlds and quick local loops under evals/, Terminal-Bench and DeepSWE through Harbor under bench/, the Hugging Face Harness Leaderboard's setup), building and pinning binaries (incl. the extended binary for Codex subscription arms), running an A/B with both arms in one job, parallelism, infrastructure failures and resume, comparing arms with bench/compare_arms.py, reading failures and reporting honestly. Load for "measure / A-B / benchmark this change". For improving something over many rounds, load hillclimb, which builds on this.
---

# Evaluating a change

An eval answers one question: did this change make the agent better at something, at
what cost? Hold everything else fixed, so the difference between two arms is the change.

## Pick the eval

| question | where | cost |
|---|---|---|
| Does script/SDK discovery, MCP exposure or a tool surface work for models? | `evals/<name>/` (fake MCP servers, local web app, stub adb; graded from side effects) | minutes, a few dollars |
| Does a script-runtime or prompt change move steps and tokens on small tasks? | `evals/script-batching/run.py` (local scenarios, a real model) | minutes |
| Which edit format does a model get right? | `evals/edit-formats/` (one-shot format questions; on the `research/edit-formats` branch) | minutes |
| Does the agent solve real terminal and software tasks? | `bench/`: Terminal-Bench 2.1 through Harbor (`bench/tbench.toml` suites `smoke`, `core`, `full`) | hours, tens of dollars |
| Where would bruh rank on the Hugging Face Harness Leaderboard? | `bench/`: `hlb-*` suites (Terminal-Bench 2.1 + DeepSWE v1.1 at the board's commits, model and task lists) and `bench/hlb_score.py` | a pilot ~$5, a full run ~$30 on DeepSeek-V4.1-Flash |

Each directory's `README.md` (or module docstring) is the reference for its options; read
it before running. Run offline harness tests first: `python3 -m unittest discover -s
evals/<name> -p 'test_*.py'`, `just bench-test`.

Quick local loop, two builds or two configs of one build (`name=binary[:config.json]`):

```sh
uv run --no-project python evals/script-batching/run.py --model codex/default:gpt-6.2-sol \
  --effort medium --arms base=<old binary>,new=target/debug/bruh:<config.json> --reps 3 --out <dir>
uv run --no-project python evals/script-batching/run.py --report <dir>
```

## Models

- **Codex subscription** (`codex/gpt-6.2-sol`, effort medium): no API cost. Needs the
  extended binary (below). The adapter uploads the host's Codex sign-in file
  (`BRUH_CODEX_AUTH` overrides which) **without its refresh token**: a refresh in a
  container would sign the host out. The guest's access token therefore expires about
  3-4 days after the last sign-in on the host; refresh by running `codex` on the host
  before a long run. Trials that fail on an expired token are infrastructure (below).
  Many trial starts at once can hit Codex 429s.
- **DeepSeek** (`deepseek/deepseek-flash`) costs money: check the account balance first;
  a payment error mid-run is an agent failure on paper.
- **Same model version for comparisons.** API aliases move: DeepSeek-V4.1-Flash has dated
  versions (1017, 1214). A leaderboard comparison is valid only against cells measured on
  the same version; record the version a run used.

## Build and pin binaries

`bench/build.sh` builds the static binary the adapter uploads and records its commit.

| variable | effect |
|---|---|
| `BRUH_BUILD_REV=<commit>` | build that commit, exported clean, instead of the working tree |
| `BRUH_BUILD_PIN_ONLY=1` | write only `bench/dist/bruh-<commit>`, leave `bench/dist/bruh` alone |
| `BRUH_BUILD_PROFILE=dev` | unoptimized: an incremental rebuild in about a minute, for iterations |
| `BRUH_BUILD_EXTRAS=<bruh-extras checkout>` | the extended binary with the private providers (Codex, ...); pins get a `-x` suffix: `bench/dist/bruh-<commit>-x` |

An arm pins a binary with `binary = "bench/dist/bruh-<commit>[-x]"` in `bench/tbench.toml`;
the hill-climb arms there (`hc-*`, `hcx-*`) are examples and need their binaries built:

```sh
BRUH_BUILD_REV=<commit> BRUH_BUILD_PIN_ONLY=1 BRUH_BUILD_PROFILE=dev \
  BRUH_BUILD_EXTRAS=<bruh-extras checkout> ./bench/build.sh   # -> bench/dist/bruh-<short>-x
```

When the change is a setting (for example `tools.edit.strategy`), make the variant a config
arm of one binary (`kwargs = { config = { tools = { edit = { strategy = "exact" } } } }`)
instead of a second build.

## Rules that make a number mean something

- **One model, one effort, every arm.** A comparison across models is a model comparison.
- **Pin the binaries.** `tbench.py` refuses a binary that does not match the checkout;
  `--allow-stale` only when HEAD moved for files that are not compiled (`bench/`, docs).
- **Both arms in one job.** Harbor interleaves arms per task, so load, time of day and cached
  images hit both. Pass `--arms base,variant`.
- **Attempts vs tasks.** Single tasks flip between attempts. Between-task variance dominates:
  prefer many tasks × 1-3 attempts over few tasks × many attempts, and report paired
  differences, not two unrelated pass rates.
- **Include controls.** Re-run tasks that failed, *and* a sample that passed.
- **Credentials are visible to the task container.** Use a separate, spend-limited key
  (`--allow-key-in-guest` states that you accept this).
- **Check a task can be passed at all.** Run the reference solution
  (`harbor run -p <task dir> -a oracle`) before blaming the agent for a task it always fails.

## A typical A/B

```sh
BRUH_BUILD_REV=origin/main BRUH_BUILD_PIN_ONLY=1 ./bench/build.sh   # baseline: bench/dist/bruh-<sha>
./bench/build.sh                                                     # the change
uv run bench/tbench.py run hlb-tb-pilot --allow-key-in-guest \
  --arms bruh-pinned,bruh -k 3 --tasks task-a,task-b,control-c --label my-change
uv run bench/tbench.py report bench/runs/<run>
uv run --no-project bench/compare_arms.py bruh-pinned bruh 'bench/runs/*-my-change'
```

`compare_arms.py` pools any number of runs (globs) per task and prints the decision table:
pass with a 95% bootstrap interval of the difference and a sign test, token ratios
(steps, input, uncached, output, reasoning, result bytes) with task-bootstrap intervals,
and mechanism counters (edits, failed edits, re-reads after an edit, whole-file writes,
script errors, clipped results; poll-only steps, not-ready collects, stubbed results, edit
failures and script errors by class). Trials it did not score are listed, never counted.

For the leaderboard's own scoring: `uv run bench/hlb_score.py bench/runs/<tb-run>
bench/runs/<swe-run>`. A subset is labelled an estimate.

## Parallelism

Trials in flight are `-n` (per Harbor job) × `--lanes` (jobs at once); `--chunk` sets tasks
per job. Budget about 2-3 trials per hardware thread and about 1 GB of memory per trial.

- Every trial gets a Docker network. Give the Docker daemon a large `default-address-pools`
  (a big range split into /24s) or starts fail at a few dozen trials in flight.
- After an aborted run, remove leftover networks (`docker network prune -f`) once no other run
  is active.
- Burst starts against one subscription can hit rate limits (429); start fewer lanes.

## Infrastructure failures

Trials that never let the agent work say nothing about either arm: `RuntimeError`,
`CancelledError`, `ApiRateLimitError`, an expired guest token, and
`NonZeroAgentExitCodeError` from a daemon restart. Never count them:

```sh
mkdir -p bench/runs/<run>/infra-excluded
mv bench/runs/<run>/job-NN/<trial> bench/runs/<run>/infra-excluded/
uv run bench/tbench.py resume bench/runs/<run> --allow-key-in-guest --lanes N
```

`resume` re-runs only the missing trials (it drops cancelled ones itself). `compare_arms.py`
skips `infra-excluded/` and lists other unscored trials.

## Learn from failures before changing anything

A pass rate says what happened, not why. For every failed trial, read:

1. the verifier output (`bench/runs/<run>/job*/<trial>/verifier/test-stdout.txt`): which check failed;
2. the agent's final message (`agent/bruh.txt`): what it claimed;
3. the trajectory (`agent/bruh/session.jsonl`) where the two disagree.

Sort failures into harness bugs (a crash, a lost reply), agent behaviour (missed a stated
requirement, verified too narrowly, dismissed a failing test), and tasks the model cannot do
or the task cannot fairly ask. Fix bugs first; change prompts or behaviour only for patterns
seen in several trials, and keep such changes small.

## Report honestly

- Say how many tasks and attempts, and that a subset is an estimate.
- Give cost next to score: tokens per trial, model calls, and a price-weighted figure.
- Name what differs from the reference setup (provider, model version, network policy).
- Check passes for access to the answer (hidden tests, reference solutions, the upstream fix,
  git history that holds it) before claiming them; leaderboards count those as failures.
- Keep results out of the repository: `bench/runs/` is ignored. Commit the harness, not the data.
