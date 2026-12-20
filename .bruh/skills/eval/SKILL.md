---
name: eval
description: Measure a change to this harness before shipping it. Covers choosing an eval (offline fake worlds under evals/, Terminal-Bench and DeepSWE through Harbor under bench/, including the Hugging Face Harness Leaderboard's setup), running an A/B against a pinned baseline binary, reading failures from trajectories, and reporting a result honestly. Use for any request to benchmark, evaluate, A/B, hill-climb or compare bruh against other harnesses.
---

# Evaluating a change

An eval answers one question: did this change make the agent better at something, at
what cost? Hold everything else fixed, so the difference between two arms is the change.

## Pick the eval

| question | where | cost |
|---|---|---|
| Does script/SDK discovery, MCP exposure or a tool surface work for models? | `evals/<name>/` (fake MCP servers, local web app, stub adb; graded from side effects) | minutes, a few dollars |
| Does the agent solve real terminal and software tasks? | `bench/`: Terminal-Bench 2.1 through Harbor (`bench/tbench.toml` suites `smoke`, `core`, `full`) | hours, tens of dollars |
| Where would bruh rank on the Hugging Face Harness Leaderboard? | `bench/`: `hlb-*` suites (Terminal-Bench 2.1 + DeepSWE v1.1 at the board's commits, model and task lists) and `bench/hlb_score.py` | a pilot ~$5, a full run ~$30 on DeepSeek-V4.1-Flash |

Each directory's `README.md` is the reference for its options; read it before running.
Run offline harness tests first: `python3 -m unittest discover -s evals/<name> -p 'test_*.py'`,
`just bench-test`.

## Rules that make a number mean something

- **One model, one effort, every arm.** A comparison across models is a model comparison.
- **Pin the binaries.** The arm under test is the checkout (`bench/build.sh` builds a static
  binary and records its commit); the baseline is a separate build:
  `BRUH_BUILD_REV=<commit> ./bench/build.sh`, then copy `bench/dist/bruh-<commit>` and its
  `.json` to `bench/dist/bruh-baseline` for the `bruh-pinned` arm. `tbench.py` refuses a
  binary that does not match the checkout; `--allow-stale` only when HEAD moved for files
  that are not compiled (`bench/`, docs).
- **Both arms in one job.** Harbor interleaves arms per task, so load, time of day and cached
  images hit both. Pass `--arms bruh-pinned,bruh`.
- **Several attempts.** Single tasks flip between attempts; use `-k 3` for an A/B and report
  paired differences, not two unrelated pass rates.
- **Include controls.** Re-run tasks that failed, *and* a sample that passed, to catch
  regressions and to see what the change costs where nothing was broken.
- **Credentials are visible to the task container.** Use a separate, spend-limited key
  (`--allow-key-in-guest` states that you accept this). Check the balance first: a payment
  error mid-run is an agent failure on paper; drop such trials and re-run them.
- **Check a task can be passed at all.** Before blaming the agent for a task it always fails,
  run the task's reference solution (`harbor run -p <task dir> -a oracle`). If that fails too,
  the setup is broken (resource limits, network, images), and no agent change will help.
- **Infrastructure failures are not scored.** Harbor retries transient ones; anything else that
  never let the agent work is reported, not counted.

## A typical A/B

```sh
BRUH_BUILD_REV=origin/main ./bench/build.sh          # baseline
cp bench/dist/bruh-<sha> bench/dist/bruh-baseline; cp bench/dist/bruh-<sha>.json bench/dist/bruh-baseline.json
./bench/build.sh                                     # the change
uv run bench/tbench.py run hlb-tb-pilot --allow-key-in-guest \
  --arms bruh-pinned,bruh -k 3 --tasks task-a,task-b,control-c --label my-change
uv run bench/tbench.py report bench/runs/<run>
```

For the leaderboard's own scoring of a run (or a pair of runs, one per benchmark):
`uv run bench/hlb_score.py bench/runs/<tb-run> bench/runs/<swe-run>`. A subset is labelled an
estimate; only all tasks with three attempts compare with a published cell.

## Learn from failures before changing anything

A pass rate says what happened, not why. For every failed trial, read:

1. the verifier output (`bench/runs/<run>/job*/<trial>/verifier/test-stdout.txt`): which check failed;
2. the agent's final message (`agent/bruh.txt`): what it claimed;
3. the trajectory (`agent/bruh/session.jsonl`) where the two disagree.

Sort failures into harness bugs (a crash, a lost reply), agent behaviour (missed a stated
requirement, verified too narrowly, dismissed a failing test), and tasks the model cannot do
or the task cannot fairly ask. Compare each task with how often other harnesses solve it when
that data exists (the leaderboard publishes per-trial results). Fix bugs first; change prompts
or behaviour only for patterns seen in several trials, and keep such changes small.

## Report honestly

- Say how many tasks and attempts, and that a subset is an estimate.
- Give cost next to score: tokens per trial, model calls, and a price-weighted figure.
- Name what differs from the reference setup (provider, network policy, versions).
- Check passes for access to the answer (hidden tests, reference solutions, the upstream fix,
  git history that holds it) before claiming them; leaderboards count those as failures.
- Keep results out of the repository: `bench/runs/` is ignored. Commit the harness, not the data.
