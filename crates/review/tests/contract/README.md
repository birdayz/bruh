# GitHub contract fixtures

GitHub's responses, in the shape it answers with, to the requests bruh-review's GitHub
client (`src/github.rs`, `src/pr.rs`) makes. The contract tests (`src/tests/contract.rs`)
read them offline: the client's deserializers must parse them, the fake GitHub
(`src/testutil.rs`) must answer in the same shape, and every GraphQL document the client
sends must have a recording of exactly that string.

They were recorded against a draft PR of bruh's own, and every value that identifies a
repository, user or commit was then replaced with a fake one (`octo-org/example#42`, user
`example-user`, made-up ids, SHAs, cursors, paths and patches). Ids, SHAs and line numbers
agree across files. `crates/review/contract/record.sh` re-records the reads. The writes were made by
hand, once; each such file says so in its `source`.

Each file is `{recorded, source, request, status, headers?, response}`.

| Fixture | Request | Source |
|---|---|---|
| `graphql/read_query.json` | the pull request: comments, reviews, threads | live: the probe comment and review, an open bruh thread and an outdated one (`line` null) |
| `graphql/read_query_resolved.json` | the same after the reply and resolve | by hand, once |
| `graphql/read_query_last.json` | the same after the last cursors | live: empty pages, `endCursor: null` |
| `graphql/comment_query.json` | one issue comment by node id | live |
| `graphql/comment_query_deleted.json` | the same once deleted | by hand, once: `NOT_FOUND` |
| `graphql/add_comment_mutation.json` | `addComment` | by hand, once |
| `graphql/update_comment_mutation.json` | `updateIssueComment` | by hand, once |
| `graphql/update_comment_deleted.json` | the same on a deleted comment | by hand, once: `NOT_FOUND` |
| `graphql/delete_comment_mutation.json` | `deleteIssueComment` | by hand, once |
| `graphql/add_review_mutation.json` | `addPullRequestReview` with a thread | by hand, once |
| `graphql/add_review_rejected.json` | the same with a line outside the diff | by hand, once: `UNPROCESSABLE` |
| `graphql/finish_thread_mutation.json` | the reply and `resolveReviewThread` | by hand, once |
| `graphql/error_undefined_field.json` | the read with a field GitHub lacks | live: `errors` and no `data` |
| `graphql/error_not_found.json` | the read for a PR that does not exist | live: `errors` with partial `data` |
| `graphql/error_rate_limited.json` | any request | **documented**, not provoked: `RATE_LIMITED` |
| `rest/get_issue_comments.json` | `GET …/issues/{pr}/comments`, only to release a failed or stale run's summary when GraphQL does not answer | synthetic, from before; a re-record replaces it |
| `rest/patch_issue_comment.json` | `PATCH …/issues/comments/{id}`, same | synthetic, from before: an already hidden comment edited to its identical body |
| `rest/get_files.json` | `GET …/pulls/{pr}/files`, for the lines of new findings | live |
| `rest/get_files_paged.json` | same, `per_page=1` | live, for the `Link` header |
| `rest/post_status.json` | `POST …/statuses/{sha}` | by hand, once: the PR's head, under the throwaway context `bruh/review-contract-probe`, which nothing requires |
| `rest/post_status_documented.json` | same | GitHub's documented example (`status`): a status with a `target_url`, as bruh sets it |
| `rest/post_status_rate_limited.json` | same | live: 403 while the account's REST quota was used up |

## Re-recording

With network and a logged-in `gh`, from the repository root:

```
crates/review/contract/record.sh owner/name pr
```

The script only reads: it sends no GraphQL document but a query, and `cargo test` runs it
against a stand-in `gh` and fails on anything else. It takes the GraphQL documents
from the client itself (`cargo run -p bruh-review --example dump-queries`, or the directory
`BRUH_QUERIES` names). The PR needs bruh's summary comment and a bruh review, an open bruh
thread on current code, and an outdated thread without a finding marker. Replace identifying
values in the output with fakes before committing it. `cargo test` runs only a temporary copy of the script, against
stand-ins: it never records from GitHub.

It does not write `graphql/read_query_resolved.json`, `comment_query_deleted.json`, any
`*_mutation.json` or `*_rejected.json`, `update_comment_deleted.json`,
`rest/post_status.json`, `rest/patch_issue_comment.json`, `rest/post_status_documented.json`,
`rest/post_status_rate_limited.json` or
`graphql/error_rate_limited.json`. The contract tests fail while a recording's query differs
from the client's: after changing a mutation, record it by hand on a draft PR of your own;
after changing the read, also copy the new query into `read_query_resolved.json` (record it
again if the answer's shape changed) and `error_rate_limited.json`.
