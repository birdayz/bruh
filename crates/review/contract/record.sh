#!/usr/bin/env bash
# Records GitHub's real responses to every request bruh-review's GitHub client makes, into
# crates/review/tests/contract/. Run by hand, with network and a logged-in `gh`; never run
# by `cargo test`, which reads the recordings offline (src/tests/contract.rs).
#
#   crates/review/contract/record.sh owner/name pr
#
# The target PR needs bruh reviews, inline comments, hidden and visible items, and resolved,
# open and outdated threads. Everything here only reads,
# except these writes, which change nothing in the PR's conversation:
#   - PATCH of an already hidden bruh status comment with its identical body;
#   - POST of a commit status on the PR's head under the throwaway context
#     bruh/review-contract-probe (state success, description "contract fixture"), which
#     shows in the commit's checks and which no branch protection requires;
#   - resolveReviewThread on a thread that is already resolved.
# The GraphQL documents are the client's own strings (examples/dump-queries.rs), so a
# changed query must be re-recorded: the contract tests compare them.
# What cannot be recorded without posting or deleting (a review, an issue comment, a thread
# reply, deleting an issue comment) is GitHub's documented example from
# github/rest-api-description.
set -euo pipefail

if [ $# -ne 2 ]; then
    echo "usage: $0 owner/name pr" >&2
    exit 2
fi
repo=$1
pr=$2
owner=${repo%/*}
name=${repo#*/}
here=$(cd "$(dirname "$0")" && pwd)
out="$here/../tests/contract"
mkdir -p "$out/rest" "$out/graphql"
today=$(date -u +%Y-%m-%d)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

doc() { cargo run -q -p bruh-review --example dump-queries -- "$1"; }

# gh api -i, split into status, Link header and body. Fails only when gh produced nothing.
call() {
    gh api -i "$@" >"$tmp/raw" 2>"$tmp/err" || true
    [ -s "$tmp/raw" ] || { cat "$tmp/err" >&2; exit 1; }
    awk 'BEGIN{h=1} h && /^\r?$/ {h=0; next} h {print > "'"$tmp/headers"'"; next} {print}' "$tmp/raw" >"$tmp/body"
    status=$(head -1 "$tmp/headers" | awk '{print $2}')
    link=$(grep -i '^link:' "$tmp/headers" | sed 's/^[Ll]ink: *//' | tr -d '\r' || true)
}

# Long bodies keep their start (an inline comment's rule) and end (bruh's markers).
clipdef='def clip: walk(if type == "object" and (.body | type) == "string" and (.body | length) > 600
    then .body |= .[:300] + " … " + .[-240:] else . end);'

# fixture FILE SOURCE REQUEST_JSON TRIM_JQ: writes the last call's response, trimmed.
fixture() {
    jq --arg recorded "$today" --arg source "$2" --argjson request "$3" \
        --argjson status "$status" --arg link "$link" \
        "$clipdef {recorded: \$recorded, source: \$source, request: \$request, status: \$status}
         + (if \$link == \"\" then {} else {headers: {link: \$link}} end)
         + {response: (($4) | clip)}" "$tmp/body" >"$1"
    echo "recorded $1"
}

live="live: gh api against $repo#$pr"

# REST, read-only.
call "repos/$repo/pulls/$pr"
fixture "$out/rest/get_pull.json" "$live" '{"method":"GET","path":"/repos/{repo}/pulls/{pr}"}' \
    '{id, node_id, number, state, html_url, head: (.head | {label, ref, sha}), base: (.base | {label, ref, sha})}'

call "repos/$repo/pulls/$pr/files?per_page=100"
fixture "$out/rest/get_files.json" "$live" '{"method":"GET","path":"/repos/{repo}/pulls/{pr}/files?per_page=100"}' \
    'sort_by(.patch | length) | .[:2]'

call "repos/$repo/pulls/$pr/reviews?per_page=100"
fixture "$out/rest/get_reviews.json" "$live" '{"method":"GET","path":"/repos/{repo}/pulls/{pr}/reviews?per_page=100"}' \
    '.[:2]'

# One per page, for the Link header GitHub paginates with.
call "repos/$repo/pulls/$pr/reviews?per_page=1"
fixture "$out/rest/get_reviews_paged.json" "$live (per_page=1, for the Link header)" \
    '{"method":"GET","path":"/repos/{repo}/pulls/{pr}/reviews?per_page=1"}' '.[:1]'

call "repos/$repo/issues/$pr/comments?per_page=100"
fixture "$out/rest/get_issue_comments.json" "$live" '{"method":"GET","path":"/repos/{repo}/issues/{pr}/comments?per_page=100"}' \
    '.[:2]'

# The oldest hidden bruh status comment, edited to its own body: nothing visible changes.
marker='<!-- bruh-code-review-status run='
cid=$(gh api graphql -f query='query($owner: String!, $name: String!, $pr: Int!) { repository(owner: $owner, name: $name) {
    pullRequest(number: $pr) { comments(first: 100) { nodes { id body isMinimized } } } } }' \
    -f owner="$owner" -f name="$name" -F pr="$pr" |
    jq -r --arg m "$marker" '[.data.repository.pullRequest.comments.nodes[] | select(.isMinimized and (.body | contains($m)))][0].id // empty')
[ -n "$cid" ] || { echo "no hidden bruh status comment on $repo#$pr to edit" >&2; exit 1; }
gh api graphql -f query='query($id: ID!) { node(id: $id) { ... on IssueComment { databaseId body } } }' -f id="$cid" >"$tmp/node"
dbid=$(jq -r .data.node.databaseId "$tmp/node")
jq '{body: .data.node.body}' "$tmp/node" >"$tmp/patch"
call -X PATCH "repos/$repo/issues/comments/$dbid" --input "$tmp/patch"
fixture "$out/rest/patch_issue_comment.json" "$live (an already hidden bruh status comment, edited to its identical body)" \
    '{"method":"PATCH","path":"/repos/{repo}/issues/comments/{id}"}' '.'

# A commit status under a throwaway context that nothing requires.
head=$(gh api "repos/$repo/pulls/$pr" --jq .head.sha)
jq -n '{state: "success", context: "bruh/review-contract-probe", description: "contract fixture"}' >"$tmp/status"
call -X POST "repos/$repo/statuses/$head" --input "$tmp/status"
fixture "$out/rest/post_status.json" "$live (the PR head, context bruh/review-contract-probe)" \
    '{"method":"POST","path":"/repos/{repo}/statuses/{sha}"}' '.creator |= {login, id, type}'

# Documented examples for what cannot be recorded without posting or deleting.
curl -fsSL -o "$tmp/api.json" \
    https://raw.githubusercontent.com/github/rest-api-description/main/descriptions/api.github.com/api.github.com.json
documented() { # FILE EXAMPLE REQUEST STATUS
    jq --arg recorded "$today" --arg ex "$2" --argjson request "$3" --argjson status "$4" \
        '{recorded: $recorded,
          source: ("documented example: github/rest-api-description api.github.com.json components/examples/" + $ex),
          request: $request, status: $status, response: .components.examples[$ex].value}' \
        "$tmp/api.json" >"$1"
    echo "recorded $1"
}
documented "$out/rest/post_review.json" pull-request-review '{"method":"POST","path":"/repos/{repo}/pulls/{pr}/reviews"}' 200
documented "$out/rest/post_issue_comment.json" issue-comment '{"method":"POST","path":"/repos/{repo}/issues/{pr}/comments"}' 201
# The probe sets no target_url; bruh's statuses link the summary, as GitHub's example does.
documented "$out/rest/post_status_documented.json" status '{"method":"POST","path":"/repos/{repo}/statuses/{sha}"}' 201
documented "$out/rest/post_reply.json" pull-request-review-comment '{"method":"POST","path":"/repos/{repo}/pulls/{pr}/comments/{id}/replies"}' 201
# 204 No Content: GitHub documents no body (operation issues/delete-comment).
jq -n --arg recorded "$today" '{recorded: $recorded,
    source: "documented: github/rest-api-description operation issues/delete-comment, 204 with no body",
    request: {method: "DELETE", path: "/repos/{repo}/issues/comments/{id}"}, status: 204, response: null}' \
    >"$out/rest/delete_issue_comment.json"
echo "recorded $out/rest/delete_issue_comment.json"

# GraphQL: each query's first page, trimmed, and the empty page after it (null endCursor).
gql() { # FILE DOCUMENT VARIABLES_JSON TRIM_JQ [QUERY]
    local query=${5:-$(doc "$2")}
    local args=(-f query="$query")
    while IFS=$'\t' read -r k v t; do
        if [ "$t" = string ]; then args+=(-f "$k=$v"); else args+=(-F "$k=$v"); fi
    done < <(jq -r 'to_entries[] | [.key, (.value | tostring), (.value | type)] | @tsv' <<<"$3")
    call graphql "${args[@]}"
    local request
    request=$(jq -n --arg d "$2" --arg q "$query" --argjson v "$3" \
        '{method: "POST", path: "/graphql", document: $d, query: $q, variables: $v}')
    fixture "$1" "$live" "$request" "$4"
}
vars=$(jq -n --arg o "$owner" --arg n "$name" --argjson p "$pr" '{owner: $o, name: $n, pr: $p}')
conn='.data.repository.pullRequest'
end() { jq -r "$conn.$1.pageInfo.endCursor" "$tmp/body"; }

# Threads: resolved, outdated (line null), open on current code, and one with a reply if any.
gql "$out/graphql/threads_query.json" threads_query "$vars" \
    "$conn.reviewThreads.nodes |= [first(.[] | select(.isResolved)),
        first(.[] | select(.isOutdated and (.isResolved | not))),
        first(.[] | select((.isOutdated or .isResolved) | not)),
        first(.[] | select(.comments.totalCount > 1))]"
gql "$out/graphql/threads_query_last.json" threads_query "$(jq --arg a "$(end reviewThreads)" '. + {after: $a}' <<<"$vars")" '.'

# Errors: a field GitHub does not have (no data at all), and a PR that does not exist
# (partial data, pullRequest null).
gql "$out/graphql/error_undefined_field.json" threads_query "$vars" '.' \
    "$(doc threads_query | sed 's/isOutdated/isOutdated bogusField/')"
gql "$out/graphql/error_not_found.json" threads_query "$(jq '.pr = 999999999' <<<"$vars")" '.'

# A mutation on an item already in its end state: nothing visible changes.
gql "$tmp/threads_all.json" threads_query "$vars" '.'
resolved=$(jq -r "[.response$conn.reviewThreads.nodes[] | select(.isResolved)][0].id // empty" "$tmp/threads_all.json")
[ -n "$resolved" ] || { echo "no resolved thread on $repo#$pr" >&2; exit 1; }
gql "$out/graphql/resolve_mutation.json" resolve_mutation "$(jq -n --arg id "$resolved" '{id: $id}')" '.'
