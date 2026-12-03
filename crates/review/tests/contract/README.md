# GitHub contract fixtures

GitHub's responses, in the shape it answers with, to every request bruh-review's GitHub
client (`src/github.rs`, `src/status.rs`) makes. The contract tests (`src/tests/contract.rs`) read them offline:
the client's deserializers must parse them, the fake GitHub (`src/testutil.rs`) must answer
in the same shape, and every GraphQL document the client sends must have a recording of
exactly that string.

The fixtures are synthetic: `crates/review/contract/record.sh` produced the shape, and every
value that identifies a repository, user or commit was replaced with a fake one
(`octo-org/example#42`, user `example-user`, made-up ids and SHAs, a small Go patch and
review text written for it). Ids, SHAs and line numbers agree across files. They model a PR
that bruh reviewed before RFC 0023: bruh reviews with full bodies, their inline comments,
hidden bruh status comments and a resolved outdated thread and an open one.

Each file is `{recorded, source, request, status, headers?, response}`. Lists are trimmed
to a few representative items; when recording, bodies longer than 600 characters keep their
first 300 and last 240 (an inline comment's rule and bruh's markers survive).

| Fixture | Request | Source |
|---|---|---|
| `rest/get_pull.json` | `GET /repos/{repo}/pulls/{pr}` (head sha) | live; trimmed to a few fields |
| `rest/get_files.json` | `GET …/pulls/{pr}/files` | live; the two smallest patches |
| `rest/get_reviews.json` | `GET …/pulls/{pr}/reviews` | live |
| `rest/get_reviews_paged.json` | same, `per_page=1` | live, for the `Link` header |
| `rest/get_issue_comments.json` | `GET …/issues/{pr}/comments` | live |
| `rest/patch_issue_comment.json` | `PATCH …/issues/comments/{id}` | live: an already hidden bruh status comment edited to its identical body (only `updated_at` changes) |
| `rest/post_status.json` | `POST …/statuses/{sha}` | live: the PR's head, under the throwaway context `bruh/review-contract-probe` (state `success`, description "contract fixture", no target URL), which nothing requires |
| `rest/post_status_documented.json` | same | GitHub's documented example (`status`): a status with a `target_url`, as bruh sets it |
| `rest/post_issue_comment.json` | `POST …/issues/{pr}/comments` | GitHub's documented example (`issue-comment`): creating a comment cannot be recorded without posting one |
| `rest/post_review.json` | `POST …/pulls/{pr}/reviews` | GitHub's documented example (`pull-request-review`): bruh must not post reviews to record. Its 422 rejection has no documented example; the client reads only its status |
| `rest/post_reply.json` | `POST …/pulls/{pr}/comments/{id}/replies` | GitHub's documented example (`pull-request-review-comment`, operation `pulls/create-reply-for-review-comment`): a reply cannot be recorded without posting one |
| `rest/delete_issue_comment.json` | `DELETE …/issues/comments/{id}` | documented: operation `issues/delete-comment` answers 204 with no body; nothing is deleted to record it |
| `graphql/threads_query.json` | the threads query, first page | live |
| `graphql/threads_query_last.json` | the same after the last cursor | live: an empty page, `endCursor: null` |
| `graphql/resolve_mutation.json` | `resolveReviewThread` | live, on an already resolved thread |
| `graphql/error_undefined_field.json` | the threads query with a field GitHub lacks | live: `errors` and no `data` |
| `graphql/error_not_found.json` | the threads query for a PR that does not exist | live: `errors` with partial `data` (`pullRequest: null`) |

The PR has no bruh thread with a reply, so no fixture has `totalCount > 1`; the type is the
same and the reply rule is covered by the fake. Its threads predate finding markers, so the
recordings also check that bruh leaves such threads alone.

## Re-recording

With network and a logged-in `gh`, from the repository root:

```
crates/review/contract/record.sh owner/name pr
```

The target PR needs bruh reviews with inline comments, a hidden bruh status comment and a
resolved review thread. Replace identifying values in the output with fakes before
committing it. The script takes the GraphQL documents from the client itself
(`cargo run -p bruh-review --example dump-queries`), so after changing a query, re-record:
the contract tests fail while a recorded query differs from the client's. It only reads,
except the writes its header lists: the identical-body PATCH and a resolve of a resolved
thread change nothing a reader sees;
the probe status shows in the head commit's checks under its own context
`bruh/review-contract-probe`, which nothing requires. `cargo test` never runs it.
