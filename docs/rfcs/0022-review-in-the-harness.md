# RFC 0022 — Review in the harness: deterministic review operations, script awaits, `bruh review`

**Status:** implemented (2026-10-23): scripts may await agents, and reviewers default to the
caller's model. Spec: [review](../specs/review.md), [agents](../specs/agents.md#awaiting-an-answer). Supersedes the mechanics of [RFC 0021](0021-code-review.md); its lenses,
rules, prompts, verdict and report format stay.

## Problem

RFC 0021 shipped code review as a skill: a model follows `SKILL.md`, runs a separate Go
program (`bruh-review`) for every mechanical step, creates the reviewer and verifier agents,
waits for them, and posts the result. The reviewers and the verifier do model work. The
orchestrating model does none: it plans, starts agents, waits, merges, verifies, renders and
posts, steps whose order and content are fixed. Running that through a model costs and
breaks:

- **Tokens.** About 0.15 M weighted tokens and ~20 requests per review, 14% of its cost
  (code-review eval, release configuration), spent on wake-ups and tool calls that
  decide nothing.
- **Failures seen in the first week**, all in the orchestration layer: polling loops
  instead of waiting; a status line forwarded to the requester on every reviewer reply; a
  silent turn after a task notification, which bruh correctly treats as a failed answer;
  an orchestrator that copied the repository to bypass a refused config instead of
  stopping.
- **Spend.** The Go tool cannot see bruh's accounting, so bruh exports `BRUH_SESSION` and
  the tool parses journals to count tokens.
- **Two implementations.** A Go toolchain is needed at first use; the review mechanics live
  outside the harness that runs every agent involved.

## Decision

1. **Review operations are native bruh code** (Rust, crate `review`): pin the target, load
   config and lenses, plan reviewers and write their prompts, validate a result, merge,
   verify, compute the verdict, render `report.md`/`report.json`, and post to GitHub (the
   PR review, the live status comment, hiding earlier reviews). Behaviour and formats are
   RFC 0021's, ported with its tests. The core lenses are compiled into the binary;
   repository lenses stay in `<repo>/.bruh/review/`.
2. **Scripts can manage agents and await their replies.** The `script` tool gains
   `agents.create` with a task and `agents.ask`, which resolve with the agent's answer.
   Today a script can only queue work and the reply wakes the agent's inbox (scripting.md,
   Harness operations). Review uses this internally; any script can use it.
3. **Review is a script namespace of four calls**, not offered to the model as direct
   tools: `review.plan`, `review.execute`, `review.runVerifier`, `review.post`. A caller
   plans and executes in one call or two, and may change each reviewer's provider, model
   and effort in between. `review` starts and awaits the reviewer and verifier agents
   itself.
4. **`bruh review [target] [--post]`** runs `review.execute` headless, for CI and scripts.
   It detects CI from the environment. Its exit status is the gate.

The Go tool, its launcher and the orchestration half of `SKILL.md` are removed.

## Entry points

**In an agent.** The user says "review", "review PR 123", "review my changes and post
it". The agent runs one of:

```ts
// one call: plan with the defaults, review, verify, post
return await review.execute({ target: "pr:123" }, { post: true });

// two calls: plan, choose models per reviewer, execute
const plan = await review.plan({ target: "pr:123" });
plan.reviewers.find(r => r.lens === "db-client").model =
  { provider: { type: "openai-compat", name: "default" }, model: "gpt-6-sol", effort: "xhigh" };
return await review.execute(plan, { post: true });
```

Agents learn this from the `review` namespace's description in the script tool (and a
short `SKILL.md`, kept for discovery by name). The script runs as background tool work
(`background: true`), so the agent's turn is free while reviewers work, and it gets a task
notification with the report. Delegating works the same way: a subagent runs
`review.execute(...)` without posting and answers with the report JSON; the parent awaits
that answer (`agents.create` with the task) and calls `review.post(report)`.

**`bruh review`.**

```
bruh review [target] [--post]
```

- `target`: a PR number or URL, `<base>..<head>`, a commit, or `worktree`. Default: in
  CI, the event's pull request; locally, the current branch's PR, else the working tree if
  dirty, else `HEAD`.
- `--post`: post the review and the status comment to the PR. Never implied.
- CI detection: `GITHUB_ACTIONS=true` selects the repository from `GITHUB_REPOSITORY`, the
  PR from `GITHUB_EVENT_PATH` (`pull_request.number`), the token from `GITHUB_TOKEN` or
  `GH_TOKEN`, and the API from `GITHUB_API_URL`; the report is also appended to
  `$GITHUB_STEP_SUMMARY`. Other CI systems are added when one is used.
- It is `review.execute({ target }, { post })`.
- Output: `report.md` on stdout, ending with `bruh-code-review: ACK|NAK <sha>`; the run
  directory (prompts, results, `report.json`) under the state directory, its path on
  stderr.
- Exit status: 0 ACK, 4 NAK, 3 the PR moved past the reviewed commit (nothing posted),
  1 error.
- `bruh review validate <file>` is internal, for reviewers: the validating command their
  prompts name, printing the validation message and exiting 0 when the file is valid.

Lenses, replicas and the blocking severity come from `.bruh/review/config.yaml`; models are
`bruh review`'s own (`-p`, `--model`, `--effort`). The in-agent entry point takes all of
these as arguments and plan edits.

## The `review` namespace

Script-only, plain functions over JSON:

| Call | Does |
|---|---|
| `review.plan({target, intent?, previous?, lenses?, replicas?})` | Pin the target, load config and lenses, plan the reviewers and write their prompts. Returns the plan: the run directory, each reviewer (name, lens, scope, prompt, suggested agent name, `model`), the verifier's `model`, warnings, and a digest. `model` is `{provider, model, effort}`, by default the calling agent's own. |
| `review.execute(plan \| {target, ...}, {verify?, post?})` | Plan first if given plan options. Start one agent per reviewer on its `model`, await them, send an invalid result back to its agent once, then (unless `verify: false`) run the verifier, compute the verdict and render `report.md`/`report.json`. With `post: true`, keep the live status comment and post at the end. Returns the report, or the reviewer results with `verify: false`. Deletes its agents. |
| `review.runVerifier(...results)` | Merge one or more reviewer result sets (from `execute` with `verify: false`, possibly several plans or replicas), run the verifier, compute the verdict, render. Returns the report. |
| `review.post(report)` | Post the PR review, finalize the status comment, hide earlier bruh reviews. Refuses a stale PR. |

- **Model choice.** Every reviewer and the verifier default to the calling agent's
  provider, model and effort (for `bruh review`, the command line's). The caller may change
  any `model` in a plan, for example to spread lenses over providers with the general
  `models` catalog scripts already have. Nothing is hardcoded and there is no
  review-specific model listing. Lenses, scopes and prompts determine what is reviewed:
  `execute` refuses a plan whose digest no longer matches them.
- **No merge or validate calls.** Validation happens as results arrive; merging is part of
  `runVerifier` and `execute`.
- **Spend** is the harness's own accounting of the agents `review` started and of the
  calling script's agent, not a journal parse; `BRUH_SESSION` stays as a general feature
  but review no longer needs it.

## Awaiting agents in a script

The core change, to [agents](../specs/agents.md) and [scripting](../specs/scripting.md). It
lifts a deliberate rule: today nothing can wait for an agent's answer, so no turn blocks on
a child. A script may now await, under these rules, which keep that property: the waiting
script is background tool work, not a turn.

- `agents.create({name, task?, provider?, model?, effort?, tools?})` as the tool does;
  `agents.ask(name, message)` sends a request and returns a promise for its answer, the
  final message of the turn that consumes it. `create` with a `task` returns the same
  promise as `ask`.
- **One delivery.** An answer awaited by a live script resolves its promise and is not also
  queued to the caller's inbox. If the script has ended or was cancelled, the answer goes to
  the inbox as today.
- **Time.** Awaiting consumes wall time, not active time. A script that awaits agents runs
  as background tool work and its wall-time limit is the task's, so a 30-minute review
  holds no turn and no execution slot while it waits.
- **Ownership.** Agents a script creates belong to its execution unless it lets them go:
  cancelling the script stops their turns; `review.execute` deletes its agents at the end. The
  agents limits apply unchanged.
- Failure of an awaited agent (it fails, is stopped or deleted) rejects the promise with
  the reason, so a reviewer that never answers becomes a lens reported as not reviewed,
  as today.

## Kept, moved, removed

- **Kept:** `.bruh/review/` (config keys, lens file format, `applies`, `--lens`
  semantics), the core lens texts, prompts, the verifier rules, the verdict computation,
  `report.json`, the PR review and status comment formats, the eval and its cases.
- **Moved into the binary:** the core lenses, schemas and everything `bruh-review` did.
- **Removed:** `skills/bruh-code-review/tool/` and `bruh-review`, the Go toolchain
  requirement, `SKILL.md`'s procedure (it shrinks to "call `review.execute`"), the
  orchestrating model's turns.

## Acceptance

- RFC 0021's criteria hold on the new implementation; its Go tests are ported and pass.
- The pilot set of the code-review eval (12 cases) gives recall within the noise of the
  release configuration, with no orchestrator requests: total cost falls by the
  orchestrator's share.
- The same target gives the same plan and prompts from both entry points.
- `bruh review --post` posts and gates in a GitHub Actions run with only `GITHUB_TOKEN`
  and provider logins.
- Tests for script awaits: an answer resolves the promise exactly once and never reaches
  the inbox too; a script that ends early leaves the answer in the inbox; cancelling the
  script stops its agents; a failed agent rejects the promise.

## Not in this RFC

- A GitHub App identity for CI posts (tracked in `docs/TODO.md`).
- Review in other harnesses: an agent without bruh can still follow the prompts by hand,
  but no standalone tool is kept for it.
- CI systems other than GitHub Actions.
