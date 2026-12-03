# RFC 0021 — Code review as a skill with pluggable lenses

**Status:** release candidate (2026-10-23). The skill, its tool and the eval are on the
`code-review` branch. Every acceptance criterion holds except two, which need the owner's
decision: 7, precision against codex review, and the part of 6 that compares with the Claude
`/code-review` plugin, measured only on the pilot and without a paired interval; see
[Release status](#release-status).

## Problem

Code review in the repositories bruh works on is scattered, and its final gate is gone.

- A hosted review Action was the final PR gate, and it stopped completing reviews: every
  run failed within seconds.
- Several workflow skills each describe their own review step. The review lenses are
  prompts copied into those skills. The skills use different models and runners and
  different output contracts.
- What a reviewer checks exists only as prose inside those prompts. Rules have no ids, so
  findings cannot name the rule they apply, a repository cannot turn one off, and a second
  repository cannot reuse any of it.

## Decision

One review skill, in two layers:

1. **`bruh-code-review`**, owned by this repository. It contains the review procedure and
   the core rules every repository gets. Its source is `skills/bruh-code-review/` here;
   `just install` copies it to `~/.bruh/skills/`, replacing the previous copy, so every
   session finds it without per-repository setup and it changes only when bruh is
   installed, not on every edit to this checkout.
2. **Repository rules** in `<repo>/.bruh/review/`: lens files for that repository's domains,
   plus a small config. They live under `.bruh/` in every repository, including ones that
   keep other agent files under `.claude/`. The skill reads them at review time; they are
   not skills themselves.

The skill replaces every review gate: the `@claude` Action, `/code-review`, interim
`pr-review` skills, the review prompts embedded in the workflow skills, and the
separate `codex review` gate. A codex review is this skill run on a GPT model; it needs no
skill or procedure of its own. Workflow skills keep their implementation guidance and say "run
`bruh-code-review`" where they used to describe a reviewer.

The skill defines how a review is done, not when or where. Whoever invokes it decides:
a person in a live session (`:skill bruh-code-review <arguments>`, or by asking for a
review), a workflow skill that reaches its review step, or CI running headless bruh
(`bruh [options] "<prompt>"`, which waits for delegated agent replies before exiting). The
skill behaves the same in each and never asks questions. It posts to GitHub only when asked
to (the `post` flag, below).

Neither the skill, nor a lens file, nor a repository config names a model. The agent
running the review chooses each reviewer's provider, model and effort from what is available
to it (`agents` `models`), and the report says which it chose. It may run lenses on
different providers when that gives a more independent review.

Reviewers return structured results (JSON with a fixed schema). Everything mechanical
after that is done by `bruh-review`, a Go program shipped with the skill: choosing lenses,
merging results, computing the verdict, rendering, posting to GitHub and gating CI. The
reviewing agent keeps the judgement: choosing models, writing reviewer prompts, running the
agents, weighing rebuttals. The first version needs no core change; enforced structured
output in bruh is added when it is needed (see "Structured output").

## Concepts

- **Rule**: one thing to check. It has an id, a default severity, what to look for, why it
  matters, how to verify a suspected violation, and what is *not* a violation.
- **Lens**: a set of rules that one reviewer agent applies to the diff, with the
  references it reads to judge them (a spec, an upstream source tree, papers, measurements).
  A lens has path globs that decide whether it runs.
- **Finding**: a rule id, a severity, `file:line`, the evidence, and a suggested fix.
- **Verdict**: ACK or NAK on one exact commit, or on one exact working-tree diff. It is
  computed by `bruh-review` from the findings, never stated by a model.

Named reviewer personas in existing skills become lenses. The rules carry the content, so
a lens needs no persona.

## Layout

```text
bruh/skills/bruh-code-review/
  SKILL.md                 the procedure
  lenses/
    correctness.md         core lens
    tests.md               core lens
    maintainability.md     core lens
    intent.md              core lens
  schemas/
    lens-result.json       what each lens reviewer returns
    verification.json      what the verifier returns
  bruh-review              launcher: builds tool/ once per version and runs it
  tool/                    bruh-review: Go, standard library only
    go.mod
    *.go, *_test.go

<repo>/.bruh/review/
  config.yaml              optional
  <lens>.md                one file per repository lens
```

## Lens file format

Markdown with YAML frontmatter. Each `### <id>` heading is one rule.

```markdown
---
lens: db-client
applies: ["pkg/client/**"]
references:
  - the reference client at /tmp/refclient
    (git clone --branch v1.4.0 https://example.com/db/refclient /tmp/refclient)
---
The reference client is the specification. A behavioural difference from it is a defect
unless its source shows otherwise; cite file:line for every verdict.

### client/error-codes — error codes and channels match the reference client
Severity: high
Check: every error a changed path returns or maps, including read errors carried inline in
a successful reply, and errors absorbed on the read path.
Verify: find the reference site that raises or maps it; compare code and channel.
Not a finding: Go-only errors for Go-only API misuse that the reference cannot express.
```

A repository can add rules to a core lens with a file whose `lens` is a core lens name.
`config.yaml` can disable core rules by id. A lens name is lowercase letters, digits, `-`
and `_`, at most 64 characters, and not `core` or `verifier`: it becomes part of file and
agent names, and a repository under review is untrusted input.

## Core lenses

Each core lens runs as its own agent. `combine_core_below_lines` in `config.yaml` can run
all four in one agent below a diff size; the default, 0, never does, because one agent
holding every lens found less than separate ones (the first pilot evaluation).

| Lens | Rules |
|---|---|
| correctness | `logic` boundaries, inverted conditions, empty/nil/zero/max inputs · `errors` swallowed, wrong or unwrapped errors, partial failure that leaves state inconsistent · `concurrency` races, lock order, leaked goroutines/tasks, cancellation honoured too late or too early · `lifetime` resources released on every path, use after close · `callers` changed contracts checked against callers outside the diff, which the reviewer must find · `compat` persisted formats, wire, public API, config · `security` untrusted input, injection, secrets in code or logs, authorization |
| tests | `claim` each behaviour change is exercised end to end through the real path · `vacuity` the test fails on the old code or with the fix reverted · `determinism` sleeps used as synchronization, timing races, order or shared-state dependence · `weakened` assertions removed, loosened, skipped, or rewritten to match new output without a reason · `isolation` tests sharing mutable state |
| maintainability | `dead-code` left unused or redundant by the change · `duplication` a second mechanism for something that exists · `incomplete` a conversion done at some sites only · `comments` comments or docs that are now false, narrate history, or say what instead of why · `scope` unrelated changes, reformatting, drive-by renames · `naming` names that no longer describe the thing · `complexity` abstraction without a second user |
| intent | `claim` the diff does what its description says, and every claim there is backed by the diff or by evidence · `project-rules` compliance with the repository's instruction files (`AGENTS.md`, `CLAUDE.md` and what they reference), which the reviewer reads · `docs` user-visible changes reflected where the repository records them |

The `project-rules` rule is how a repository's general conventions reach review without
being copied into lens files. Lens files hold domain knowledge that instruction files do not.

## Invocation

Arguments, in the invocation text or the prompt:

- **target** (required): a PR number, a commit range `<base>..<head>`, a commit, or the
  working tree.
- **intent** (optional): what the change claims to do. For a PR the description is read
  from `gh pr view`; otherwise the commit messages are used.
- **previous** (optional): an earlier report, as text or a path. Its presence makes this a
  delta review (step 6).
- **output** (optional): a directory to write `report.md` and `report.json` to, in addition
  to returning the report.
- **lenses** (optional): repository lenses to run on the whole change whatever their
  `applies` globs match (`init --lens`), for a change such as an RFC that no glob
  describes but whose domain a lens covers.
- **post** (optional flag): post the report to the PR as a review (see "Posting to
  GitHub"). Valid only when the target is a PR.

Missing or ambiguous required input ends the review with an error report; the skill never
waits for an answer, because there may be no one to give one.

## Procedure

`bruh-review` below is the launcher next to `SKILL.md`; it builds `tool/` once per version
and needs only a Go toolchain. The skill keeps a run directory (**output**, or a temporary one) holding `run.json` (the target
and, per lens, the reviewer it ran on and its result file), the lens results, the
verification and the report.

1. **Pin the target.** Resolve it to exact commits before reading anything. For a PR, the
   diff is `git diff <merge-base> <head-sha>`, never `gh pr diff` (which shows whatever was
   pushed last). The working tree is pinned by its `HEAD` and a digest of `git diff HEAD`.
2. **Select lenses.** `bruh-review init` pins the target, lists the lenses to run and why
   (all core lenses, plus each repository lens whose `applies` globs match a changed path),
   and writes one prompt per reviewer. A repository lens glob that matches no file in the
   reviewed tree is a warning in the plan, `report.json` (`warnings`), `report.md` and the
   PR review: a mistyped glob must not drop its lens silently.
3. **Fan out.** Start one fresh, read-only agent per prompt, in parallel. Each prompt holds
   the sha, the diff command, the intent, its lens rules in full, its references, the
   earlier reviews and the result schema. The reviewer writes its result file in
   `schemas/lens-result.json` form, runs `bruh-review validate` on it until it passes, and
   replies with one line. Reviewers never edit, commit, push
   or comment. A lens whose share of the diff is too large for one agent splits by file
   across several agents. Sampling is not allowed, and unread files are reported.
4. **Merge.** `bruh-review merge` combines the lens results into `report.json`: it numbers
   the findings, folds findings that are identical word for word, and marks each
   `unverified`. Distinct findings at the same place stay separate; telling semantic
   duplicates apart is the verifier's job. `--reviewer` takes a reviewer name or its
   suggested agent name.
5. **Verify.** One fresh verifier agent receives every finding at or above `verify_from`
   (by default the blocking severity) and confirms or refutes each against the code, with evidence, as
   `schemas/verification.json`, or marks it a duplicate of another. A duplicate must name
   another finding the verifier was given, not itself a duplicate, at least as severe, so
   folding can never close a blocking finding; verdicts on findings the verifier was not
   given are rejected. `bruh-review verify` applies it to the report. Refuted findings stay
   in the report; nothing is dropped silently. The author is not the verifier.
   `verify` then computes the verdict: NAK if any confirmed or unverified finding is at or
   above the blocking severity, or if any lens did not cover its whole scope; otherwise ACK.
6. **Delta.** With a previous report, the author has fixed or rebutted its findings. Each
   lens re-checks its open findings and reviews `git diff <old> <new>`; lenses newly matched
   by the delta review it in full. In a live session the earlier lens agents are reused
   when they are still reachable; otherwise, and always in CI, fresh agents get the full
   prompt plus the previous report. Every new commit makes the previous verdict stale.
7. **Report.** `bruh-review render` writes `report.md`, which the skill returns. Its last
   line is machine-readable: `bruh-code-review: ACK <full sha>` or
   `bruh-code-review: NAK <full sha>`.
8. **Post.** With `post`, run `bruh-review post --report <run dir>/report.json`.

### Severity

| Severity | Meaning |
|---|---|
| blocker | data loss or corruption, a persisted or wire incompatibility, a security hole |
| high | wrong behaviour on a supported path, a race, a test that does not prove the main claim |
| medium | wrong behaviour on an edge path, a fix without a regression, a false comment on a contract |
| low | maintainability, weak but not misleading tests |
| nit | wording and style |

The blocking threshold defaults to medium and is set in `config.yaml`.

### Lens result (each lens agent's reply)

```json
{
  "lens": "db-client",
  "reviewed": "<full sha or working-tree digest>",
  "scope": {"reviewed": ["pkg/client/readpath.go"],
            "not_reviewed": [{"path": "pkg/client/hedge.go", "reason": "..."}]},
  "summary": "Two or three sentences: what was checked and what was found.",
  "findings": [
    {"rule": "client/error-codes", "severity": "high",
     "path": "pkg/client/readpath.go", "start_line": 40, "line": 42,
     "title": "...", "body": "...",
     "evidence": "what was read, with file:line in the code and in the reference",
     "fix": "..."}
  ]
}
```

Every field is required, `null` only where the schema allows it, and severities are the
schema's lowercase names; anything else fails validation. A reviewer does not state a
verdict or its own model; `bruh-review` derives the first and
`run.json` records the second.

## Structured output

**First version.** Reviewers reply with the JSON as plain text, `bruh-review validate`
checks it against the schema, and an invalid reply goes back to the same agent with the
error. This works on every provider and needs no change to bruh.

**Added when needed.** `agents` `create` and `send` take an optional `output_schema`. The
agent works with its tools as usual; when its turn ends, the runtime makes one more request
with tools off and the schema on, as `:goal` does, validates the JSON and returns it as the
reply. A model that cannot produce structured output fails at `create`, so the reviewing
agent chooses another. Headless bruh gets the same as `--output-schema <file>`. The provider
layer already enforces a named JSON Schema per request on providers that support it, such as
anthropic and openai-compat; a provider without it refuses the request.

The schemas use the subset that strict mode accepts on OpenAI and Anthropic: every
property is required, `additionalProperties` is false, and a value that may be absent is
nullable (`start_line`, for example).

## Posting to GitHub

`bruh-review post` turns `report.json` into one pull-request review, in the shape the Codex
GitHub integration uses. It behaves the same
locally and in CI. The skill runs it for `post`; a CI job can also run it directly.

**The review.** One review per run, with `event: COMMENT` and `commit_id` set to the
reviewed sha, so GitHub marks it outdated after a later push. It always uses COMMENT:
GitHub refuses APPROVE and REQUEST_CHANGES on the token owner's own PR, which is the usual
case locally.
- **Body:** a `### bruh code review` heading, the verdict line, the reviewed commit, the
  spend (wall time from `init` to the verdict, tokens and model calls), the lenses with
  the model each ran on, and the scope covered. Findings that cannot be placed
  on a diff line are listed here, and refuted findings go under a collapsed `<details>`.
  The body carries a hidden marker
  `<!-- bruh-code-review sha=<sha> report=<digest of report.json> -->`.
- **Inline comments:** one per confirmed or unverified finding, on `path`/`line` (and
  `start_line` for a range) on the right side. Each starts with a severity badge and the
  title, then the rule id, the finding, the evidence and the fix. GitHub rejects comments
  on lines outside the diff, so the script reads the PR's file patches and moves such
  findings into the body.
- **Mentions:** every `@name` in the text is neutralized (a zero-width space after the `@`).
  A review must never ping people or start bots such as `@claude` or `@codex`.

**Earlier reviews.** Superseded by [RFC 0023](0023-tidy-pull-requests.md): one summary
comment edited in place, a `bruh/review` commit status as the gate, open review threads as the
live finding list (resolved with `Fixed in <sha>.` once fixed), a review only for new findings,
and no hiding.

**Safety.**
- **Idempotent:** if the PR already has a review carrying the same marker, nothing is
  posted, so CI retries and re-runs do not duplicate it.
- **Stale reviews:** if the PR head is no longer the reviewed sha, the script refuses to
  post (exit 3) unless `--allow-stale` is given; a stale review then goes entirely in the
  body, since its lines no longer match the PR's diff.
- **Dry run:** `--dry-run` prints the review JSON it would send and changes nothing on
  GitHub, also for a report that is already posted.

**Auth and target, identical locally and in CI.**
- Token: `GH_TOKEN`, then `GITHUB_TOKEN`, then `gh auth token`.
- Repository: `--repo`, then `GITHUB_REPOSITORY`, then the `origin` remote.
- PR number: from the report.
- API: `GITHUB_API_URL`, default `https://api.github.com`.
- In CI the job needs `pull-requests: write` and a Go toolchain.

**Exit status.**

| Code | Meaning |
|---|---|
| 0 | `post`: posted, or already posted. `gate`: ACK |
| 1 | error |
| 2 | usage |
| 3 | `post`: the PR head is no longer the reviewed sha |
| 4 | `gate`: NAK |

A CI job that gates on the verdict runs the review with `output` and without `post`, then
runs `bruh-review post` and `bruh-review gate` as its own steps. The gate is then a
program's exit status, computed from the report, not something the model says.

### `report.json`

```json
{
  "version": 1,
  "target": {"kind": "pr", "pr": 986, "base": "<sha>", "head": "<sha>"},
  "verdict": "NAK",
  "blocking": "medium",
  "reasons": ["F1 [high] confirmed client/error-codes at pkg/client/readpath.go:40-42"],
  "lenses": [
    {"name": "correctness", "reviewer": "<provider>/<model> <effort>", "summary": "...",
     "scope": 12, "findings": 3, "missing": null, "skipped": null, "complete": true}
  ],
  "findings": [
    {"id": "F1", "lenses": ["db-client"], "rule": "client/error-codes", "severity": "high",
     "status": "confirmed", "path": "pkg/client/readpath.go",
     "start_line": 40, "line": 42, "title": "...", "body": "...", "evidence": "...",
     "fix": "...", "verification": "..."}
  ],
  "verified": true,
  "verifier": "<provider>/<model> <effort>",
  "spend": {"seconds": 1080, "measured": true, "agents": 7, "requests": 112,
            "input": 6200000, "cached_input": 5760000, "output": 91000}
}
```

`spend` is recorded when `merge` or `verify` settles the verdict. Tokens come from bruh's
session journals: bruh gives each agent's commands `BRUH_SESSION`, the path of that agent's
journal; `init` records it and its length, and `spend` adds the orchestrator's usage after
that point to every usage record of the run's own agents (`cr<id>-*` in the `agents.json`
beside the journals). A re-review that reuses an earlier review's agents records their
journals and lengths in `run.json` (`reused`) and counts their usage from then on. `output`
already contains reasoning tokens ([token accounting](../specs/token-accounting.md)).
Without a journal, `measured` is false and only the time is known.
The live status comment shows the spend so far.

`status` is `confirmed`, `refuted`, `duplicate` (with `duplicate_of`) or `unverified`
(step 5); `target.kind` is `pr`, `range`, `commit` or `worktree`. A lens is `complete` when
it reviewed its whole scope; `missing` and `skipped` list what it did not. `report.md` is rendered from the same data.

## `config.yaml`

```yaml
blocking: medium
verify_from: medium          # lowest severity the verifier checks; defaults to blocking
ignore: []                   # globs never reviewed
disable: []                  # core rule ids
combine_core_below_lines: 0  # 0: core lenses always run as separate reviewers
chunk_lines: 3000            # split a lens's files into reviewers of about this size
replicas: 1                  # independent reviewers per lens, 1 to 5
```

## Acceptance criteria

The skill ships when all of these hold, each shown by a test or an eval run, not argued.

**Composability**
1. The skill runs unchanged whether the agent following it is the root of a live session,
   a subagent started by another agent, or the root of headless bruh (`bruh "<prompt>"`).
   It has no opinion about which.
2. Every reviewer and verifier prompt is a self-contained task ("Read <prompt> and follow
   it"). An agent without the `agents` tool completes a review by following the prompts
   itself, and the report records that the reviewer and verifier were the same agent.
3. Two reviews in one agent tree, at the same time, do not interfere: run directories and
   suggested agent names are unique per run.
4. The skill never asks a question and never assumes a person is reading. It returns its
   report to whoever invoked it. It posts nothing unless asked.
5. Everything mechanical is `bruh-review`, a program with a stable command line and exit
   status, usable on its own: CI posts and gates with it without any model in the loop.

**Quality, against `codex review` and Claude review**
6. On an eval set of historical pull requests with known review outcomes, bruh-code-review finds more of the real
   defects than `codex review` and than Claude Code review (both the `@claude`-style review
   and the official `/code-review` plugin flow), each run on the same isolated checkouts.
   "Real defects" is the pooled set: the historical reviewers' findings plus every finding
   from any system that a blinded judge confirms against the code and the later history.
   The difference holds over the cases with a 95% paired bootstrap interval above zero.
7. Precision on the same pool, the share of reported findings the judge confirms, is no
   lower than the best baseline's.
8. No regression on the blocking question: on cases whose pooled set has a defect at or
   above the blocking severity, bruh-code-review returns NAK at least as often as either
   baseline, and on cases with none it returns ACK at least as often.
9. Reported per run: wall time, model calls and tokens per system, so the comparison is not
   bought with unbounded compute without saying so.

**Experience**
10. A person types "review my changes" or "review PR 123" and gets, without further
    prompting, one report: verdict first, blocking reasons, each finding with its location
    and a fix, and nothing that repeats itself.
11. A reviewer that fails, times out or returns invalid output never turns into a silent
    ACK: the lens is reported as not reviewed and the verdict is NAK.
12. Posting is safe to repeat (no duplicate reviews), refuses a stale commit, and never
    mentions a person or a bot.

## Release status

Evidence for each criterion on the first release (`code-review` branch; eval numbers from
a held-out set of 20 cases never used for tuning).

| # | Criterion | Status | Evidence |
|---|---|---|---|
| 1 | Runs as live root, subagent or headless root | met | Headless: every eval run (`bruh "<prompt>"`). Live root: the PR #986 review. Subagent: the release self-review of this branch (16 reviewers and a verifier as the subagent's own agents) and a review of `b508b90`. |
| 2 | Works without the `agents` tool | met | Headless `bruh --only bash,read,write,skills` reviewed `b508b90` by following all four prompts itself; the report records `self` for every lens. |
| 3 | Concurrent reviews do not interfere | met | Run directories and agent names carry a per-run id (`agentName`); the eval ran two reviews at once throughout. |
| 4 | Never asks, posts only when asked | met | 100+ headless eval runs finished without a question; `post` is a separate step the skill takes only when asked. |
| 5 | Mechanical steps are `bruh-review` with exit codes | met | `bruh-review` init/merge/verify/render/post/status/gate; tool tests cover the exit codes (3 stale, 4 NAK). |
| 6 | More real defects than codex review and Claude review | met for codex review and Claude review | Held-out: release − claude [+20%, +32%], release − codex [+58%, +70%]; against three merged Claude runs, weighted recall [+2%, +14%]. The Claude `/code-review` plugin was run only on the pilot (20% recall against 69% for the variant then current), without a paired interval. |
| 7 | Precision no lower than the best baseline | not met to the letter | 97% (8 noise findings) against Claude 94% and three merged Claude runs 93%; codex review 100%, with no noise among the 53 defects it found (13% recall). |
| 8 | NAK on blocking cases, ACK on clean ones, at least as often as either baseline | met | Held-out NAK when blocking 95% (Claude 74%, codex 63%); ACK when clean 100% (both 100%). |
| 9 | Wall time, calls and tokens reported | met | `cost.py` and `compare.py` in the eval; every report and PR review carries its spend (`report.json` `spend`). |
| 10 | One report, verdict first, nothing repeated | met | `report.md` and the PR review: verdict line first, blocking reasons, each finding once with location and fix; the verifier folds duplicates. |
| 11 | A failed reviewer never turns into an ACK | met | `TestMissingResultBlocks` (no result file) and `TestInvalidResultBlocks` (a result that fails validation): the lens is reported as not reviewed and the verdict is NAK. |
| 12 | Posting is idempotent, refuses stale commits, mentions nobody | met | `TestPost`, `TestNeutralize`, `TestPostHidesEarlierReviews`. |

Efficiency: on the held-out set the release uses 1.27 M weighted tokens per review, 41% fewer
than the configuration first evaluated, at the same recall, and 1.2x three merged Claude runs.

## Not in the first version

- Agent profiles in bruh config (RFC 0016) for reviewer tools and preamble.
- Enforced structured output in `agents` and headless bruh, until a reviewer's invalid
  JSON is a real problem (see "Structured output").
- Starting the reviewer agents from `bruh-review`; the reviewing agent starts them.
- A GitHub App identity for CI reviews (tracked in `docs/TODO.md`); until then posts use the
  invoker's token.
- GitLab merge requests.
- An exit status for headless bruh derived from the verdict; CI reads the last line.
- Rules that run tools (linters, benchmarks); a rule can ask the reviewer to run a read-only
  command.
