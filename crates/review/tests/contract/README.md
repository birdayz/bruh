# GitHub contract fixtures

GitHub's responses, in the shape it answers with, to the requests bruh-review's GitHub
client (`src/github.rs`, `src/pr.rs`) makes. The contract tests (`src/tests/contract.rs`)
read them offline: the client's deserializers must parse them, the fake GitHub
(`src/testutil.rs`) must answer in the same shape, and every GraphQL document the client
sends must have a recording of exactly that string.

`crates/review/contract/record.sh` recorded them against a draft PR of bruh's own, and every
value that identifies a repository, user or commit was then replaced with a fake one
(`octo-org/example#42`, user `example-user`, made-up ids, SHAs, cursors, paths and patches).
Ids, SHAs and line numbers agree across files.

Each file is `{recorded, source, request, status, headers?, response}`.

| Fixture | Request | Source |
|---|---|---|
| `graphql/read_query.json` | the pull request: comments, reviews, threads | live: the probe comment and review, an open bruh thread and an outdated one (`line` null) |
| `graphql/read_query_resolved.json` | the same after the reply and resolve | live |
| `graphql/read_query_last.json` | the same after the last cursors | live: empty pages, `endCursor: null` |
| `graphql/comment_query.json` | one issue comment by node id | live |
| `graphql/comment_query_deleted.json` | the same once deleted | live: `NOT_FOUND` |
| `graphql/add_comment_mutation.json` | `addComment` | live |
| `graphql/update_comment_mutation.json` | `updateIssueComment` | live |
| `graphql/update_comment_deleted.json` | the same on a deleted comment | live: `NOT_FOUND` |
| `graphql/delete_comment_mutation.json` | `deleteIssueComment` | live |
| `graphql/add_review_mutation.json` | `addPullRequestReview` with a thread | live |
| `graphql/add_review_rejected.json` | the same with a line outside the diff | live: `UNPROCESSABLE` |
| `graphql/finish_thread_mutation.json` | the reply and `resolveReviewThread` | live |
| `graphql/error_undefined_field.json` | the read with a field GitHub lacks | live: `errors` and no `data` |
| `graphql/error_not_found.json` | the read for a PR that does not exist | live: `errors` with partial `data` |
| `graphql/error_rate_limited.json` | any request | **documented**, not provoked: `RATE_LIMITED` |
| `rest/get_files.json` | `GET …/pulls/{pr}/files`, only without the commits locally | live |
| `rest/get_files_paged.json` | same, `per_page=1` | live, for the `Link` header |
| `rest/post_status.json` | `POST …/statuses/{sha}` | live: the PR's head, under the throwaway context `bruh/review-contract-probe`, which nothing requires |
| `rest/post_status_documented.json` | same | GitHub's documented example (`status`): a status with a `target_url`, as bruh sets it |
| `rest/post_status_rate_limited.json` | same | live: 403 while the account's REST quota was used up |

## Re-recording

With network and a logged-in `gh`, from the repository root:

```
crates/review/contract/record.sh owner/name pr
```

The target must be your own draft PR with added lines; for the outdated thread it needs one
whose line has changed since. The script posts and deletes probe comments, leaves one
submitted probe review behind (GitHub cannot delete it) and takes the GraphQL documents from
the client itself (`cargo run -p bruh-review --example dump-queries`, or the directory
`BRUH_QUERIES` names), so after changing a query, re-record: the contract tests fail while a
recorded query differs from the client's. Replace identifying values in the output with
fakes before committing it, and keep `post_status_documented.json`,
`post_status_rate_limited.json` and `graphql/error_rate_limited.json`, which the script does
not write. `cargo test` never runs it.
