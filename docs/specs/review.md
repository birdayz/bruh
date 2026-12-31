# Review

Code review in the harness ([RFC 0022](../rfcs/0022-review-in-the-harness.md)): the
deterministic operations — pin the target, plan reviewers and write their prompts,
validate results, merge, verify, decide, render, post — are native code (crate
`bruh-review`, RFC 0021's behaviour and formats). Reviewing and verifying are agents'
work; the harness starts those agents, awaits their answers through the agents' await
API ([agents](agents.md#awaiting-an-answer)) and runs every other step itself. No model
orchestrates.

Status markers: **implemented** — the code does this and there is a test.

## The `review` namespace

**implemented.** Four nested, script-only operations (`crates/review-harness`), given to
every agent whose catalog has a coordinator, beside its `agents` tool, and acting as that
agent: the agents they start are its children, under the agents limits.

| Call | Does |
|---|---|
| `review.plan({target?, intent?, previous?, lenses?, replicas?, post?})` | Pin the target, load config and lenses, plan the reviewers and write their prompts into a new run directory. With `post: true` (a run to post; the target must be a PR), list the PR's open bruh threads once the target is pinned and give each to the reviewer that has its rule and file (see [Posting](#posting)). Returns the plan: `run_dir`, `id`, `target`, every reviewer (`name`, `lens`, `scope`, `prompt`, `result`, suggested `agent`, `model`), `verifier_agent`, the verifier's `model`, `warnings` and `digest`. |
| `review.execute(plan \| {target?, …}, {verify?, post?})` | Plan first when given plan options (with `post: true`, planned to post). Refuse a plan whose digest no longer matches. Start one agent per reviewer, await all of them, send an invalid result back to its agent once; then, unless `verify: false`, merge, run the verifier the same way, verify, decide and render `report.md`. With `post: true`, show the run's checklist in the PR's summary and post at the end ([Posting](#posting)); a run that fails after it took the summary sets the status `error`. Attempt to delete its agents. Returns `{run, verdict, report_md, report}` (plus `summary_url`, and `review_url` when a review of new findings was posted), or with `verify: false` the reviewer results. |
| `review.runVerifier(...results)` | Merge one or more `execute(…, {verify: false})` results (several plans or replicas of one target), run the verifier, decide, render. Returns `{run, verdict, report_md, report}`. |
| `review.post(result)` | Post the run of an `execute` or `runVerifier` result to its PR as [Posting](#posting) says. Refuses a stale PR. Returns `{review_url, summary_url, log}`. |

- **Targets** are strings: `pr:123`, `mr:123`, `#123`, `!123`, `123` or a PR/MR URL
  (`https://github.com/owner/name/pull/123` or
  `https://<host>/<group>/<project>/-/merge_requests/123`); `<base>..<head>`;
  `worktree` or `worktree:<base>`; anything else is a commit. Without one: the current
  branch's PR/MR (`gh pr view` or `glab mr view`), else the working tree if dirty, else
  `HEAD`. The repository is the one containing the calling agent's working directory. A
  PR/MR is reviewed at the checkout's `HEAD` when the checkout is on the PR/MR's own branch
  (GitHub/GitLab may not have seen a push yet; posting an unpushed commit is refused as
  stale), and at the PR/MR's head otherwise (another branch, CI's detached merge commit).
  When the target URL, `GITLAB_CI`, or the repository's `origin` remote points at a GitLab
  host (including SSH remotes on a `ssh.<host>` subdomain), the MR's metadata and commits
  (`refs/merge-requests/<iid>/head` and the target branch) are fetched through GitLab REST
  API v4 (`/api/v4/projects/:id/merge_requests/:iid`), reading the token from
  `GITLAB_TOKEN`, `GLAB_TOKEN` or `CI_JOB_TOKEN` when they belong to the API's host, else
  `~/.config/glab-cli/config.yml`'s token for that same host. GitHub reads `GH_TOKEN` or
  `GITHUB_TOKEN`, else `gh auth token --hostname <host>` for the API's host. Tokens go only
  to that host over HTTPS (plain HTTP only on loopback): a GraphQL URL or any absolute URL on
  another host is refused.
- **Rename-aware scope.** Planning uses `git diff --numstat -z --find-renames`:
  a detected rename contributes only its added/deleted content delta, not a full
  deletion plus addition (a pure move costs zero lines; binary changes stay zero).
  Both old and new names remain change context in the owning reviewer's scope.
  Repository lenses matching either retained endpoint still run. Ignore globs apply
  independently to each endpoint; a move is skipped only when both names are ignored.
  Ignored endpoints may still appear solely as rename context in the diff command,
  not as required scope or coverage. Scoped reviewer and verifier diff commands
  explicitly enable `--find-renames` and include both names so Git shows the actual
  rename delta. Every non-ignored endpoint still requires coverage.
- **Reviewer population.** One reviewer owns the entire applicable scope of each lens,
  regardless of the number of changed lines. It decides how to inspect that scope;
  the planner does not create agents for size-based chunks. An explicitly requested
  replica is another independent reviewer of that same full scope. Applicable lenses,
  their rules, and required file coverage are never dropped to reduce fanout. Legacy
  chunk-size configuration does not split reviewers; a plan using it warns that it is
  obsolete. Progress reports lenses and reviewer agents, not implementation chunks.
- **Models.** Every reviewer's and the verifier's `model` (`{provider, model, effort}`)
  defaults to the calling agent's own selection. A caller may change any `model` between
  `plan` and `execute`; a `null` model is the caller's again. Lenses, scopes and prompts
  are fixed by the digest.
- **Agents.** A reviewer is created with its plan's suggested agent name, tools `bash`,
  `read` and `write`, working directory the repository root, its model, and the task
  `Read <prompt> and follow it.` The verifier likewise, on the verifier's model. Each is
  held by the operation: cancellation stops their turns. Cancellation and normal
  completion both attempt to delete them. A [delete that fails before commit](agents.md#durable-agents)
  can leave a reviewer in the table; dropping ownership still stops its turn. An
  unaccepted durable deletion reply can replay when the caller reopens.
- **Results.** A reviewer's (or the verifier's) result file is validated when its answer
  arrives. An invalid or missing result goes back to the same agent once, as a request
  carrying the validation message; whatever the file holds after that answer is final. A
  reviewer whose turn failed, was stopped or was deleted gets no second request; its lens
  is reported as not reviewed, as is one whose result stays invalid. Whether a file has
  anything to review is the reviewer's call, not the harness's: the prompt says a file with
  nothing in it to review (a binary, for instance) is reviewed once the reviewer has seen
  that, and goes under `scope.reviewed`. `scope.not_reviewed` is for a file that needed
  review the reviewer did not give, and leaves its lens incomplete. A verifier that never
  writes a valid `verification.json` leaves the merged report unverified, and the result
  says why (`verifier_error`), also as a blocking reason in the rendered report. The
  harness persists each completed reviewer/verifier
  outcome under `outcomes/<name>.json` before deleting agents, including its identity,
  final validity, exact safe error/validation message and ordered create, turn,
  validation and (when needed) repair-request/repair-turn/repair-validation attempts.
  Failed turns are not retried. The original failed attempt and the final outcome
  both survive a repair; a failed turn is not made successful by a leftover result
  file. Merge, live progress, `runVerifier`, `report.json` and the CLI's rendered
  report use these durable outcomes, preserving failure phases and underlying errors
  instead of replacing them with a generic missing-file message. Runs predating
  outcome files retain file-validation behavior. Provider error messages follow the
  normal model-safe diagnostic convention; private diagnostic reports and credential
  material are not exposed by review results or posting.
- **Interrupted reviews.** [Ending a session](lifecycle.md) also ends its review;
  a restart does not resume it. If a report can still be written, `report.md` marks
  missing reviewer coverage or a failed verifier as incomplete, distinct from any
  findings. It keeps the blocking reasons and verdict, and advises checking the target
  and prior posts before starting a fresh review. No automatic retry or repost.
- **Re-reviews and carried coverage.** With `previous` the run is a delta review:
  `delta_base` is the previous report's head, pinned to a full sha, and each reviewer's
  prompt gives the delta since it and the previous report's open findings under its rules
  and files to re-check. Coverage carries over. A file a reviewer lists under
  `scope.not_reviewed` still counts as covered for its lens when all of these hold:
  - its tree entry (blob id and mode) is the same at `delta_base` and at the reviewed
    head, or it is absent at both (a deletion already reviewed): a rebase that leaves the
    file alone still carries; a rename, or any content or mode change, does not;
  - the previous report's lens of the same name covered it: every reviewer of that lens
    (all replicas) in the previous run had it in scope, did not leave it missing, and had
    no error. A file the previous report carried is not missing there, so carry-over
    chains across rounds. The scopes come from the `run.json` beside the previous
    `report.json`; without it, or for a lens whose previous reviewers it cannot all
    resolve, nothing carries;
  - no earlier open finding or open PR thread on the file is given to this reviewer to
    re-check: an unfixed finding in an unchanged file must not drop out unseen.

  The plan pins these files per reviewer (each reviewer's `carry` in `run.json`; the run's
  `previous_run` is the previous run's id); the prompt lists them apart from the files to
  review and says their coverage carries, so the reviewer spends its effort on the delta.
  Everything else still needs the reviewer: changed files, files new to the lens's scope,
  every file of a lens that fails or whose result is invalid in this round, and every full
  (non-delta) review. A carried file is never reviewed in this round: `report.json` lists
  it under the lens's `carried` with `carried_from` (`run` id, its reviewed `head`, its
  `report`), not under `missing` or `skipped`; `report.md` and the PR summary say per lens
  how many files were carried and from which run and commit; and a thread on a carried
  file is not re-checked by this run, so it stays open.
- **Introduced defects only.** Reviewer and verifier prompts name the base
  (`git show '<base>:<path>'`). A reviewer reports only defects the change introduces: a new
  instance in new code, or an old defect the change newly makes reachable. A limitation of a
  mechanism the change merely uses, or an old defect in code it touches, is not a finding.
  The verifier gives a real defect the base already has the status `preexisting`: it does
  not block, `report.md` and the PR summary list it under "Already on the base", a re-review
  tells reviewers not to report it again, and an open thread re-checked as above is resolved
  with `Not introduced by this change: the verifier found it already on the base <short>.`
- **Proportion.** Reviewers weigh likelihood and impact against what a fix costs. A finding
  whose only fix adds a new concept (a layer, state machine, protocol, persisted marker or
  format) for a marginal or rare gain is low at most; the suggested fix is the smallest one
  that removes the failure. A change that itself adds such a concept without a proportionate
  reason is a `maintainability/complexity` finding at medium, and the change as a whole is
  weighed once against its intent (`intent/proportion`), not edge case by edge case inside
  machinery it did not need. Security keeps its severity.
- **Blocking by lens.** `config.yaml`'s `lens_blocking` (a list of `<lens>=<severity>`)
  raises the blocking severity for findings whose rule id starts with that lens. This
  repository blocks on tests and maintainability findings only from high.
- **Review prose.** Reviewer and verifier prompts ask for concise, direct criticism of
  the code, never the author: lead with the concrete failure, its trigger and impact;
  use short titles and compact summaries, evidence and actionable fixes. No praise,
  walkthroughs, filler hedging or process narration. Genuine uncertainty and unknown
  or failed verification must remain explicit: never imply certainty beyond the
  evidence. Keep all evidence needed to verify a finding; brevity never changes its
  severity, drops a finding or changes coverage.
- **Spend** is wall time from `execute`'s start (for `runVerifier`, from the earliest
  `execute` it merges) and the token accounting the harness keeps for every agent the
  review started — requests, input, cached input, output, summed from the agents table
  before they are deleted. If a started agent is missing from the table (for example,
  during session teardown), even a merged run records `spend.measured: false`:
  the time and agent count remain known, but partial token and request counts are
  not totals. No journal is read; `BRUH_SESSION` is not involved.
- **Validation without the Go tool.** Prompts tell reviewers to run
  `<bruh> review validate <file>` (the running binary, quoted), and cite the core lenses
  and result schemas in a resource directory bruh writes once per content version under
  `~/.bruh/review/resources/<digest>/`, when a review is first planned: nothing is written
  until then. Run directories are new directories under `~/.bruh/review/runs/`.

## Posting

**implemented** ([RFC 0023](../rfcs/0023-tidy-pull-requests.md)). Per pull request bruh keeps
one summary comment, a `bruh/review` commit status, its open review threads as the live
finding list, and a review only for new inline findings. It hides nothing.

- **Markers.** Only items carrying bruh's markers are edited, deleted or resolved: an issue
  comment whose last line is `<!-- bruh-code-review summary -->` (the summary), and a thread
  whose first comment ends with `<!-- bruh-finding rule=<rule> path=<path> line=<line> -->`
  (the path percent-encodes `%`, `>` and whitespace) in a review whose body ends with
  `<!-- bruh-code-review sha=<head> report=<digest> -->`. A person quoting a marker matches
  neither.
- **Older PRs.** What bruh posted before RFC 0023 (status comments, full-body reviews,
  hidden items, threads without a finding marker) carries none of these markers and is left
  as it is: nothing is migrated, deleted, edited, un-hidden, re-checked or resolved.
- **Threads.** A bruh thread is open while unresolved. A person replied when any later
  comment does not end with bruh's `<!-- bruh-code-review fixed -->` (or the thread has more
  comments than the query lists). A finding is in a thread when the rule and file are the
  same and the lines are within ten (the thread's current line, else the marker's).
- **Plan.** A run planned to post records in `run.json` (`threads`) the open bruh threads and,
  for each, the reviewer whose prompt lists it under "Open findings on this pull request"
  (the first with its rule that owns its file, as `previous` findings are handed out); none
  when no reviewer has its rule.
- **While a run works** (`execute` with `post: true`): the summary shows the run's checklist,
  spend so far and the history, and holds it with `<!-- bruh-code-review live run=<id>
  since=<unix> -->`; the first update sets `pending` on the reviewed head. Another run that
  finds the summary held, written within the hold limit (default two hours, `Hold`), waits
  until it is released, then holds it itself. On GitHub it polls that one comment, after 30 s
  and then backing off to 2 min; on GitLab it lists the MR's notes, every `Hold.poll` or every
  15 s, whichever is shorter. A hold not refreshed within the limit is a gone run's and is ignored.
  - **Progress updates** (GitHub). The first one reads the PR and keeps the summary's node
    id in `status.json`. A later one does not edit within 60 s of the last edit. After that
    it skips an edit that would change only times and spend, unless a quarter of the hold
    limit has passed; otherwise it reads that one comment (to keep its history, and to wait
    if another run holds it) and edits it. A summary that was deleted or has lost its marker
    is found or created again, and nothing cached for another repository is used. A `pending`
    status that failed for anything but a rate limit is set by the next update, edit or not.
    An update is a later `status` call: `execute` fails when its first one does, before any
    reviewer starts, and the summary it took stays held until the hold limit.
    The post at the end writes the last state whatever the throttle skipped.
- **Post** (end of `execute`, or `review.post`): refuse a stale head first — nothing is
  posted, no status set, no thread changed; a summary this run holds is released, saying
  the review was not posted. Otherwise wait out another run's hold and take it, delete any
  summary but the oldest (two runs that raced to create it), and sort the threads. On GitHub
  they are those of the last read before this run took the hold (made again after a wait), so
  a reply that arrives between that read and the hold does not count; the summary's list is
  read once more after posting or resolving.
  - **fixed** — given to a reviewer that finished without an error and reviewed the file
    (a carried file was not reviewed), and not reported again: reply
    `Fixed in <short sha>.` (once) and resolve;
  - **still open** — reported again: left open, not posted again;
  - **not a defect** — reported again and refuted by the verifier, and re-checked as above:
    reply `Not a defect: the verifier refuted it on <short sha>.` (once) and resolve;
  - **already on the base** — reported again and marked `preexisting` by the verifier, and
    re-checked as above: reply `Not introduced by this change: the verifier found it
    already on the base <short base>.` (once) and resolve;
  - **a person replied** — left alone whatever the run found: not resolved, replied to or
    edited;
  - **not re-checked** — left open.

  Open findings in no open thread are new. New findings on a commentable line of the PR's
  diff go in one review, event `COMMENT`, body `bruh code review: N new findings on <short>
  — see the [summary](<url>).` and the review marker; others are listed in full in the
  summary. Inline comments and non-inline findings use GitHub Markdown: the issue
  and actionable fix stay visible; nonempty evidence and verification are in
  well-formed `<details>` blocks with blank lines around Markdown, escaped summary
  text, and intact fenced snippets and links. Missing optional details create no
  empty block. Execution errors retain their complete phase/error details, collapsed
  in the summary rather than repeated in its compact blocking list. Rendering does
  not truncate, rewrite or re-rate the raw findings retained in `report.json`.
  No new inline finding, no review. A report already posted (its review marker is
  on the PR) posts no review again. GitHub refusing the review as unprocessable (an inline
  position it cannot resolve, or the viewer's own pending review) lists those findings in the
  summary instead; any other failure, a rate limit among them, fails the post. Then the summary gets the outcome — verdict and commit,
  spend, configuration warnings, blocking reasons, every open bruh thread with a link, the
  findings not on a changed line, lenses, refuted findings, and the history (one line per
  run: time, commit, verdict, new / fixed / still-open counts; a re-post of the same run
  replaces its line) — and the status `success` (ACK) or `failure` (NAK), description
  `ACK: nothing blocking` or `NAK: N blocking reasons`, target the summary. A failure after
  the hold sets `error` and says so in the summary. A run's `status.json` marks it done, so
  a late progress update leaves the outcome alone. `--allow-stale` (library only) posts the
  summary and the reviewed commit's status, no review and no thread change.
- **Calls.** On GitHub everything is GraphQL except two things it has no answer for: the
  commit status, which has no mutation, and the files' patches. A run that goes well and
  posts an inline finding sends `POST statuses/{sha}` twice (`pending`, then the outcome) and
  `GET pulls/{n}/files` once per 100 files; a caller's later update can try a failed
  `pending` again. The token needs `pull-requests: write` and `statuses: write` (Actions'
  `GITHUB_TOKEN` can have both).
  - **Read.** One query returns the PR's node id and head, the issue comments, the reviews,
    the review threads and `rateLimit`. Only connections with more pages are asked again.
    A first page whose head is not the reviewed one refuses the post without reading another.
    Planning asks for the threads alone.
  - **Write.** `addComment`, `updateIssueComment`, `deleteIssueComment`,
    `addPullRequestReview` (event `COMMENT`, `threads`), and per finished thread one request
    with `addPullRequestReviewThreadReply` and `resolveReviewThread`. GitHub adds a reply
    to the viewer's unsubmitted review when there is one. A draft known before a reply is
    sent (the read saw it, or the review was refused for it): nothing is sent, and a thread
    that needs a reply stays open. A draft found in the answer (the reply comes back
    `PENDING`): that one reply is in the draft, its thread can be closed without it showing,
    and a warning says so; later threads wait. GitHub runs the resolve even when the reply in
    front of it fails; that is reported.
  - **Commentable lines.** From `GET pulls/{n}/files`, read only when a new finding names a
    line.
  - **Releasing a hold.** A run that fails or is refused as stale while it holds the summary
    releases it under the run's lock, so that no progress edit lands after it; a failed run
    sets `error`, a stale one no status. When that fails through GraphQL, a spent quota for
    one, it lists the issue comments and edits the summary it still holds through REST (`GET
    issues/{n}/comments`, `PATCH issues/comments/{id}`), saying the open threads could not be
    listed. Without the lock nothing is released.
  - **Writes are checked.** A comment mutation that answers without the comment's id and URL
    is a failure.
  - **Known limit: stale head beside an error.** A GraphQL answer that carries a new head
    together with an error on another field counts as a failed read, not as stale: a run
    holding the summary releases it as failed and sets `error` on the reviewed commit.
  - **Known limit: a lost answer.** When GitHub applies a run's last summary edit but the
    answer is lost, the run finds no hold of its own and sets no status, so the commit can
    stay `pending` although the summary shows the outcome. Posting the run again
    (`review.post`) sets its verdict without a second review; the next review of that commit
    sets its own.
  - **Rate limits.** A rate-limit answer (REST 403 or 429, GraphQL `RATE_LIMITED`, primary
    or secondary) is an error that names the limit and when it resets; nothing is retried.
    A commit status refused for that reason only warns: the summary and review stand, and
    the commit keeps the status it had: none, `pending`, or an earlier run's outcome on the
    same commit, possibly a stale `success`. Take the verdict from the run (its exit status
    and summary), not from a status it could not set. With fewer than 200 GraphQL points left,
    progress edits are skipped (the hold is still refreshed, and the outcome still posted).
  On GitLab — REST API v4 under `/api/v4/projects/:id`: `GET merge_requests/{iid}`,
  `merge_requests/{iid}/diffs`, `merge_requests/{iid}/notes`,
  `merge_requests/{iid}/discussions`; `POST merge_requests/{iid}/notes`,
  `merge_requests/{iid}/discussions`, `merge_requests/{iid}/discussions/{id}/notes`,
  `statuses/{sha}` (`running`, `success`, `failed`); `PUT merge_requests/{iid}/notes/{id}`,
  `merge_requests/{iid}/discussions/{id}` (`resolved: true`);
  `DELETE merge_requests/{iid}/notes/{id}`.

## `bruh review`

**implemented.**

```
bruh review [target] [--post]
bruh review validate <file>        # internal: what reviewers run
```

- `review` is a command word like `web` and `daemon`: when the first positional argument is
  exactly `review`, it is this command; `-p` makes it prompt text
  (`bruh -p review this diff`).
- `target` as above; in GitHub Actions or GitLab CI the event's pull/merge request when
  none is given (`GITHUB_ACTIONS`, `GITHUB_REPOSITORY`, `GITHUB_EVENT_PATH`; `GITLAB_CI`,
  `CI_PROJECT_PATH`, `CI_MERGE_REQUEST_IID`). `--post` posts as
  [Posting](#posting) says; it is refused before any model runs when CI has no token or the
  event is not about a pull/merge request.
- It builds the harness as headless mode does — providers, the agents table, a root agent
  that never takes a turn — and runs the same `execute` natively, as the root, with
  `--provider`/`--model`/`--effort` as every reviewer's and the verifier's model.
- Output: `report.md` on stdout, ending with `bruh-code-review: ACK|NAK <reviewed>`; the run
  directory's path on stderr; in CI the report is also appended to `$GITHUB_STEP_SUMMARY`.
- Exit status: 0 ACK, 4 NAK, 3 the PR moved past the reviewed commit (nothing posted),
  1 error.
- Stderr names the summary (`summary <url>`) and a posted review (`posted <url>`).
- `bruh review validate <file>` prints the validation message for a reviewer's result or
  the verifier's `verification.json` and exits 0 when it is valid, 1 otherwise.

## Tests

An end-to-end test runs `execute` on mock providers whose reviewer agents write their
result files with tool calls and whose verifier writes `verification.json`: ACK and NAK,
an invalid result sent back exactly once, spend counting the agents' tokens, agents
deleted afterwards, and a refused stale digest. A script test calls `review.execute` in
one call and `plan`, a model edit and `execute` in two. A CLI test runs the real binary on
a temporary repository with the mock provider and checks stdout, the exit status and the
run directory. Offline rename regressions cover pure and edited moves, spaces and
Unicode in paths, binaries, ignore rules, repository-lens matching at either endpoint,
line accounting, one-agent-per-lens planning at large sizes, explicit replicas,
coverage and executable rename-aware prompt diffs. Carry-over regressions cover
unchanged, rebased, changed, mode-changed, renamed and new-to-scope files; a previous
lens that left files missing or failed; earlier open findings on unchanged files;
replicas; chained carry-over across three rounds; a failed lens in this round; full
reviews unaffected; the re-review prompt; and the report, `report.md` and PR summary
rendering, including that a thread on a carried file is not resolved. Harness failure
regressions cover agent creation failure, failed turns/provider errors, missing or
invalid output after the one repair request, valid complete output, safe diagnostics,
and outcomes surviving agent deletion and `runVerifier` merging.

Posting is tested against a fake GitHub (`bruh_review::testutil`, feature `testutil`) for
each rule above: one summary after several runs; `pending` then `success`, `failure` or
`error`; a same-commit re-run with nothing new posts no review; a fix resolves its thread
with the reply and only new findings are posted; a thread with a person's reply is never
resolved, replied to or edited; items from before RFC 0023 left alone and only a duplicate
summary deleted; a stale head posts nothing and sets no status; two runs serialize on the
summary; threads matched by marker only. The harness runs `execute` with
`post: true` end to end against the fake, through a `gh` stand-in (`Env.gh`).

Prompt regressions check concise, code-focused reviewer and verifier instructions.
Exact GitHub Markdown regressions cover visible issue/fix, fenced code, links, line
breaks, missing optional evidence and complete phase/error details.

The GitHub client is tested against GitHub's response shapes, offline: the contract
recordings in `crates/review/tests/contract/` (recorded live against a draft PR, then made
anonymous; documented shapes for what cannot be provoked, and older synthetic ones for the
two REST comment requests) are parsed by the client's
deserializers, the fake GitHub must answer each request in the same shape, every GraphQL
document the client sends must have a recording of exactly that string, and every REST path
in the client must be one the fake answers, with a recording. Tests count the calls of a
run, its progress updates, a waiting run and a post, and cover rate limits, a summary
deleted meanwhile and a rejected inline position. `crates/review/contract/record.sh`
re-records by hand; its README says when and how.
