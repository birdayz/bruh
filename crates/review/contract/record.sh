#!/usr/bin/env bash
# Records GitHub's real responses to the requests bruh-review's GitHub client makes, into
# crates/review/tests/contract/. Run by hand, with network and a logged-in `gh`; never run
# by `cargo test`, which reads the recordings offline (src/tests/contract.rs).
#
#   crates/review/contract/record.sh owner/name pr
#
# The PR must be your own draft, with added lines and one thread whose line has changed
# since (for an outdated thread): the client's mutations are recorded by making them. It posts an issue comment, edits and deletes it, posts a review with one
# thread, replies in it and resolves it, deletes the thread's comments, and sets a commit
# status on the head under the throwaway context bruh/review-contract-probe, which nothing
# requires. The review itself cannot be deleted; its body says it is a probe.
# The GraphQL documents are the client's own strings (examples/dump-queries.rs), so a
# changed query must be re-recorded: the contract tests compare them. BRUH_QUERIES names a
# directory holding them instead, one file per name, where there is no Rust toolchain.
# What cannot be provoked (rate limits) is written from GitHub's documentation.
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

doc() {
    if [ -n "${BRUH_QUERIES:-}" ]; then
        cat "$BRUH_QUERIES/$1"
    else
        cargo run -q -p bruh-review --example dump-queries -- "$1"
    fi
}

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

# gql FIXTURE DOCUMENT VARIABLES_JSON [TRIM_JQ] [QUERY]
gql() {
    local query=${5:-$(doc "$2")}
    jq -n --arg q "$query" --argjson v "$3" '{query: $q, variables: $v}' >"$tmp/request"
    call graphql --input "$tmp/request"
    local request
    request=$(jq -n --arg d "$2" --arg q "$query" --argjson v "$3" \
        '{method: "POST", path: "/graphql", document: $d, query: $q, variables: $v}')
    fixture "$out/graphql/$1.json" "$live" "$request" "${4:-.}"
}

call "repos/$repo/pulls/$pr/files?per_page=100"
fixture "$out/rest/get_files.json" "$live" '{"method":"GET","path":"/repos/{repo}/pulls/{pr}/files?per_page=100"}' \
    'map(select(.patch)) | sort_by(.patch | length) | .[:2]'
# The first added line of the first patch: where the probe review comments.
path=$(jq -r 'map(select(.patch))[0].filename' "$tmp/body")
line=$(jq -r 'map(select(.patch))[0].patch' "$tmp/body" | awk '
    /^@@/ { split($3, a, ","); n = substr(a[1], 2) + 0; next }
    /^\+/ { print n; exit }
    /^-/ { next }
    { n++ }')

# One per page, for the Link header GitHub paginates with.
call "repos/$repo/pulls/$pr/files?per_page=1"
fixture "$out/rest/get_files_paged.json" "$live (per_page=1, for the Link header)" \
    '{"method":"GET","path":"/repos/{repo}/pulls/{pr}/files?per_page=1"}' '.[:1]'

call "repos/$repo/pulls/$pr"
head=$(jq -r .head.sha "$tmp/body")
node=$(jq -r .node_id "$tmp/body")
jq -n '{state: "success", context: "bruh/review-contract-probe", description: "contract fixture"}' >"$tmp/status"
call -X POST "repos/$repo/statuses/$head" --input "$tmp/status"
fixture "$out/rest/post_status.json" "$live (the PR head, context bruh/review-contract-probe)" \
    '{"method":"POST","path":"/repos/{repo}/statuses/{sha}"}' '.creator |= {login, id, type}'

vars=$(jq -n --arg o "$owner" --arg n "$name" --argjson p "$pr" \
    '{owner: $o, name: $n, pr: $p, comments: true, commentsAfter: null, reviews: true,
      reviewsAfter: null, threads: true, threadsAfter: null}')

gql add_comment_mutation add_comment_mutation \
    "$(jq -n --arg s "$node" --arg b $'contract probe comment\n\n<!-- bruh-code-review summary -->' '{subject: $s, body: $b}')"
comment=$(jq -r .data.addComment.commentEdge.node.id "$tmp/body")
by_id=$(jq -n --arg id "$comment" '{id: $id}')
edit=$(jq -n --arg id "$comment" --arg b $'contract probe comment, edited\n\n<!-- bruh-code-review summary -->' '{id: $id, body: $b}')
gql update_comment_mutation update_comment_mutation "$edit"
gql comment_query comment_query "$by_id"

review_body=$'contract probe review\n\n<!-- bruh-code-review sha='"$head"$' report=0000000000000000 -->'
thread_body=$'**<sub><sub>![LOW](x)</sub></sub> contract probe**\n\n<!-- bruh-finding rule=correctness/logic path='"$path"" line=$line -->"
review=$(jq -n --arg id "$node" --arg c "$head" --arg path "$path" --argjson line "$line" \
    --arg body "$review_body" --arg thread "$thread_body" \
    '{input: {pullRequestId: $id, commitOID: $c, event: "COMMENT", body: $body,
      threads: [{path: $path, line: $line, side: "RIGHT", body: $thread}]}}')
gql add_review_rejected add_review_mutation "$(jq '.input.threads[0].line = 999999' <<<"$review")"
gql add_review_mutation add_review_mutation "$review"

gql read_query read_query "$vars"
thread=$(jq -r '[.data.repository.pullRequest.reviewThreads.nodes[] | select(.isResolved | not)][-1].id' "$tmp/body")
gql finish_thread_mutation finish_thread_mutation \
    "$(jq -n --arg id "$thread" --arg b $'contract probe reply\n\n<!-- bruh-code-review fixed -->' '{id: $id, body: $b, reply: true}')"
gql read_query_resolved read_query "$vars"
# The empty pages after the last cursors (null endCursor).
end() { jq -r ".data.repository.pullRequest.$1.pageInfo.endCursor" "$tmp/body"; }
gql read_query_last read_query "$(jq --arg c "$(end comments)" --arg r "$(end reviews)" --arg t "$(end reviewThreads)" \
    '. + {commentsAfter: $c, reviewsAfter: $r, threadsAfter: $t}' <<<"$vars")"
thread_comments=$(gh api graphql -f query='query($id: ID!) { node(id: $id) { ... on PullRequestReviewThread { comments(first: 50) { nodes { id } } } } }' \
    -f id="$thread" --jq '.data.node.comments.nodes[].id')

gql delete_comment_mutation delete_comment_mutation "$by_id"
gql update_comment_deleted update_comment_mutation "$edit"
gql comment_query_deleted comment_query "$by_id"
for id in $thread_comments; do
    gh api graphql -f query='mutation($id: ID!) { deletePullRequestReviewComment(input: {id: $id}) { clientMutationId } }' \
        -f id="$id" >/dev/null
done

# Errors: a field GitHub does not have (no data at all), and a PR that does not exist
# (partial data, pullRequest null).
gql error_undefined_field read_query "$vars" '.' "$(doc read_query | sed 's/isOutdated/isOutdated bogusField/')"
gql error_not_found read_query "$(jq '.pr = 999999999' <<<"$vars")"
