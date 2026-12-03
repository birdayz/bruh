# RFC 0023 — Tidy pull requests: one summary, a commit status, threads as the finding list

**Status:** implemented (2026-10-23); accepted on a pilot pull request (seven posted runs: one summary,
a green `bruh/review` status, 21 threads resolved as fixed, nothing hidden). Spec:
[review](../specs/review.md#posting). Replaces how [RFC 0021](0021-code-review.md) ("Posting
to GitHub", "Earlier reviews") and [RFC 0022](0022-review-in-the-harness.md) put a review on a
pull request. What is reviewed, the verdict and `report.json` are unchanged.

## Problem

Every posted run adds two items to the PR, a status comment and a review, and hides the
previous ones as outdated. A PR reviewed seven times, or three times on one commit,
collects a stub per earlier item, and the open findings are spread over several
reviews. None of the review bots compared (CodeRabbit, Claude Code Action, Copilot, Greptile,
Graphite, Qodo, Sourcery, Ellipsis, Cursor Bugbot) hides its own output. The tidy ones keep one
summary edited in place, post a review only for new findings, resolve their own threads once
fixed, and put the gate on the commit.

## Decision

Per pull request bruh keeps:

1. **One summary comment**, an issue comment found by the marker
   `<!-- bruh-code-review summary -->` and edited by every run, never posted twice.
   - While a run works: the run's checklist (plan, review, verify, verdict) and spend so far,
     as the status comment showed.
   - When it ends: the verdict and the reviewed commit; the blocking reasons; every open bruh
     finding with a link to its thread (findings not on a changed line are listed in full,
     since they have no thread); spend; and the history, one line per run (time, commit,
     verdict, new / fixed / still-open counts).
   - A duplicate summary (two runs racing to create it) is deleted, keeping the oldest.
2. **A commit status `bruh/review`** on the reviewed head (`POST /statuses/{sha}`): `pending`
   while a run works, then `success` for ACK, `failure` for NAK, `error` when the run fails;
   the description says the verdict and blocking count, the target URL is the summary. It works
   with a user token that can push and with Actions' `GITHUB_TOKEN` (`statuses: write`), and a
   repository can require it. It is the gate; a new push has no status until reviewed, so an
   ACK never carries over. A check run, which needs a GitHub App, is a later option.
3. **Open review threads are the live finding list.** Before planning, a posting run lists the
   unresolved threads earlier bruh reviews started and gives their findings to the reviewers
   as earlier findings to re-check, as `previous` does (RFC 0021, step 6), so every posted run
   is a re-review against what is open. After the verdict:
   - **Fixed** — re-checked and not reported again by this run: the thread is resolved, with a
     reply `Fixed in <short sha>.`
   - **Still open** — this run reports it again (same rule, same file, within ten lines): the
     thread stays open and the finding is not posted again.
   - **Not a defect** — reported again, but the verifier refuted it: the thread is resolved with
     a reply `Not a defect: the verifier refuted it on <short sha>.`
   - **A person replied** in the thread: bruh leaves it alone, whatever the run found; a
     conversation is not bruh's to close.
4. **A review only for new inline findings**, event `COMMENT`, body one line:
   `bruh code review: N new findings on <short sha> — see the summary <link>.` A run with no
   new inline finding posts no review: re-running on an unchanged commit edits the summary and
   the status and adds nothing.
5. **No hiding.** bruh minimizes nothing; review bodies are one line from the start, so there
   is nothing to supersede.

Each inline comment carries a hidden `<!-- bruh-finding rule=<rule> path=<path> line=<line> -->`
marker, so threads are matched without parsing the comment text.

## Interfaces

- `bruh review [target] [--post]` and `review.execute(…, {post: true})`: as before; posting now
  means the summary, the status and, when there are new findings, a review. Exit status and
  return values are unchanged; the result also carries the summary URL.
- `review.post(result)`: posts a finished run the same way.
- PRs reviewed before this RFC are not migrated: their old items stay as they are. New PRs get
  the new shape.
- `--keep-previous` and the minimizing pass are removed.

## Safety

- Only items with bruh's markers are edited, deleted or resolved; nothing a person wrote is.
- The stale-head refusal stays: a run whose head is no longer the PR's posts nothing (exit 3).
- Concurrent runs on one PR serialize on the summary: a run that finds the summary held by
  another run's live checklist (newer than the run's wall limit) waits for it to finish, then
  re-reads the threads before posting.
- Every GitHub call bruh makes has a recorded fixture and a contract test (the existing
  `crates/review/tests/contract/`), including the new ones: commit status, thread reply, issue
  comment delete.

## Acceptance

- On a new PR after several posted runs: one bruh issue comment, a `bruh/review` status on the
  head, no hidden bruh items, each open finding in exactly one open thread.
- A second run on the same commit with no new finding adds no review and no comment.
- A run after a fix resolves that finding's thread with `Fixed in <sha>.` and posts only new
  findings.
- A thread with a person's reply is never resolved or edited.
- Tests: the fake GitHub covers each case; contract fixtures cover each new call.
