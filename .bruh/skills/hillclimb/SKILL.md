---
name: hillclimb
description: Keep improving one aspect of the harness (cost, edit reliability, a prompt, a tool surface) over many measured rounds, unattended: a ledger, the current best against 1-3 single-change variants per round, a tune set and a held-out set, a fixed decision rule, confirmation before merging, and when to stop. Load for "keep improving X over rounds" / "hill-climb X". Every mechanic (building, arms, running, infrastructure failures, compare_arms.py) is in the eval skill; load that too.
---

# Hill climb

An opinionated loop on top of the **eval** skill. Load eval for every mechanic named here:
building pinned or config arms, running suites, parallelism, infrastructure failures,
`bench/compare_arms.py`.

## Set up once

1. **Goal and guard.** One sentence: what gets better (for example "cheaper script mode") and
   what must not get worse (pass rate).
2. **Ledger.** `bench/hillclimb/<topic>.md`, committed with the harness: goal, model and effort,
   tune and held-out sets, metrics, a **Maxima** table (each accepted best: commit, change,
   numbers, what it was measured on) and a **Rounds** section. `bench/hillclimb/script-mode.md`
   is the worked example.
3. **Tune set.** A suite in `bench/tbench.toml` of tasks where the mechanism matters (long
   tasks for a cost change, editing tasks for an edit change). Many tasks: 40+ × 1-3 attempts.
4. **Held-out set.** A second suite, disjoint, never read to design changes. Its failures are
   not inspected while climbing.
5. **Model.** One model and effort for the whole climb; switching models starts a new series
   in the ledger (numbers are not comparable across it). Prefer a no-cost subscription model.
6. **Tracking.** Publish a panel section (round, arms, state) and patch it per step; for
   unattended rounds, schedule a check (`schedule`) that collects finished runs and starts
   the next step.

## One round

1. Arms: the **current best** and **1-3 variants**, each changing exactly one thing, each a
   commit (pinned build) or a config arm. Record them in the ledger *before* running.
2. Run all arms **in the same Harbor jobs** on the tune set.
3. Exclude infrastructure failures and resume until every trial is scored (eval skill).
4. Compare each variant against the best, pooling every run of the round:
   `uv run --no-project bench/compare_arms.py <best> <variant> 'bench/runs/*-<round>'`.
5. Read transcripts of the variant's differences: did the mechanism fire (edits applied, fewer
   re-reads, smaller results)? Record numbers, mechanism counts and the decision in the ledger,
   kept or not. Commit the ledger.

## Decision rule

A variant becomes the new best only if:

- it is **cheaper** (tokens/cost per trial lower, its ratio interval mostly below 1), and
- its pass rate is **not worse**: the 95% interval of the pass difference includes 0;
- its **mechanism moved** the intended way (the counter the change targets).

A promising variant with too little data gets a confirmation round (the same arms, more
attempts, pooled) before deciding. Never decide on a single attempt.

## Read noise correctly

- 6 tasks × 5 attempts cannot detect a ~10% cost effect: an A/A pair differed by 13 points and
  0.86× cost in such a design. Use many tasks × 1-3 attempts.
- Mechanism counters (failed edits, re-reads after an edit, whole-file writes, script errors,
  result bytes, clipped results) are the **primary** signals: low variance and causally tied to
  the change. Pass and cost are **guards**.
- Effects shrink with more data (0.80× input after one attempt became 0.92× after five).
  Quote the pooled number.

## Accept a new best

1. **Held-out check**: best-before vs new best on the held-out suite (same jobs, 2+ attempts).
2. **Confirmation**: pool all tune and held-out data; the rule must still hold over all tasks.
3. **Full run** of the merged candidate on the full suite before or right after merging.
4. Merge the change (PR), add it to **Maxima**, and make it the next round's best.

## Overfitting (RFC 0033)

- A fix names nothing from a task: no task names, files, data or phrasing in prompts, tool
  descriptions or errors.
- Held-out tasks are never read to design a change.
- A change must make sense for a user who never saw the benchmark.

## Stop

Declare a local maximum in the ledger when two consecutive rounds produce no new best and the
remaining ideas are inside the noise floor, or when the goal metric's target is reached. Write
what was tried, what the noise floor was, and which ideas need a different design
(more tasks, another model) to be measurable.
