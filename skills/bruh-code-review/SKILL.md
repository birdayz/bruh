---
name: bruh-code-review
description: Review a code change — a GitHub PR, a commit or range, or the uncommitted working tree — with reviewers that apply core and repository rules (`.bruh/review/`), a verifier that confirms or refutes their findings, and an ACK/NAK verdict computed by the harness. Can post the result to the PR as a review. Use for any request to review code or a PR, as the review gate before merge, and in CI. Replaces @claude, /code-review and codex review; a codex review is this skill with GPT reviewers.
---

# bruh code review

The harness runs the review; you call it from the `script` tool. It plans reviewers,
starts and awaits them, verifies their findings, computes the verdict and posts. Do not
start reviewer agents yourself, and do not add, drop or re-rate findings. Never stop to ask
a question; there may be no one to answer.

## One call

Run with `background: true`, so your turn is free; a task notification brings the result.

```ts
return await review.execute({ target: "pr:123" }, { post: true });
```

- `target`: `pr:123`, `#123` or a PR URL; `<base>..<head>`; a commit; `worktree`. Leave it
  out for the current branch's PR, else the working tree if dirty, else `HEAD`; say which.
- Plan options, beside `target`: `intent` (what the change claims beyond its PR or commit
  text), `previous` (an earlier run's `report.json`, for a re-review after fixes: reviewers
  review the delta, and a lens's coverage of files unchanged since carries over), `lenses`
  (repository lenses for a change their paths do not match, such as an RFC: `["api-client"]`),
  `replicas` (`2` for a risky change: each lens twice, independently). By default one
  reviewer owns each applicable lens's entire scope, regardless of change size.
- `post: true` only when asked to post, and only for a PR. Posting keeps one summary
  comment on the PR, sets the `bruh/review` commit status, re-checks the PR's open bruh
  threads (resolving the fixed ones) and posts a review of new findings only. On GitHub a
  rate-limited status is only a warning in the log and leaves the commit's previous one, possibly an
  earlier `success`: report the verdict, not the status.

## Choosing models

Every reviewer and the verifier run on your model unless you change it between plan and
execute, for example to spread lenses over providers (`models` lists what is available):

```ts
const plan = await review.plan({ target: "pr:123", post: true });
for (const r of plan.reviewers)
  if (r.lens === "correctness") r.model = { provider: { type: "openai-compat", name: "default" }, model: "gpt-6-sol", effort: "high" };
plan.verifier = { provider: { type: "anthropic", name: "default" }, model: "claude-opus-5-5", effort: "high" };
return await review.execute(plan, { post: true });
```

Plan with `post: true` when the plan will be posted, so its reviewers re-check the PR's open
threads. Only models may change; `execute` refuses a plan whose lenses, scopes or prompts changed.
`review.runVerifier(...results)` merges `execute(plan, { verify: false })` results from
several plans into one verified report; `review.post(result)` posts a result later.

## Acting on a NAK

When you fix findings and re-review, the review judges the change, and so do your fixes:

- Fix each blocking finding with the smallest change that removes the failure.
- Do not answer a finding with a new concept (a layer, state machine, protocol, persisted
  marker or format). When only that would fix it, document the limitation (spec,
  `docs/TODO.md`) and say so in the re-review's `intent`; reviewers weigh it as declared.
- Findings the verifier marks `preexisting` are already on the base: they do not block and
  are not this change's to fix. Note them in the TODO list if they matter.
- If a re-review keeps finding new problems in code your earlier fixes added, the change is
  growing: cut it back to its intent rather than adding more.

## Returning

Return the verdict line (`bruh-code-review: ACK <sha>` or `NAK <sha>`), the blocking
reasons, the report path (`<run>/report.md`) and, when posted, the summary URL (and the
review URL when new findings were posted). If you work
for another agent, your final message is that summary.

## Elsewhere

`bruh review [target] [--post]` runs the same review headless, for CI and scripts: exit 0
ACK, 4 NAK, 3 when the PR moved past the reviewed commit. A repository tunes reviews in
`.bruh/review/`: `config.yaml` (`blocking`, `verify_from`, `ignore`, `disable`,
`combine_core_below_lines`, `replicas`) and one Markdown file per repository
lens, with `applies` globs and rules (`### <id> — <title>`, `Severity:`, `Check:`,
`Verify:`, `Not a finding:`). Legacy `chunk_lines` is ignored with a configuration warning;
reviewers decide how to work through their full scopes. See `docs/specs/review.md` in the bruh
repository.
