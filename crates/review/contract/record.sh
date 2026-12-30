#!/usr/bin/env bash
# Records GitHub's real responses to the reads bruh-review's GitHub client makes, and to the
# commit status, into crates/review/tests/contract/. Run by hand, with network and a logged-in
# `gh`; never run by `cargo test`, which reads the recordings offline (src/tests/contract.rs).
#
#   crates/review/contract/record.sh owner/name pr
#
# It only reads, except for one commit status on the PR's head under the throwaway context
# bruh/review-contract-probe, which nothing requires. The recordings of the client's writes
# are made by hand: tests/contract/README.md.
# The GraphQL documents are the client's own strings (examples/dump-queries.rs), so a
# changed query must be re-recorded: the contract tests compare them. BRUH_QUERIES names a
# directory holding them instead, one file per name, where there is no Rust toolchain.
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

# One per page, for the Link header GitHub paginates with.
call "repos/$repo/pulls/$pr/files?per_page=1"
fixture "$out/rest/get_files_paged.json" "$live (per_page=1, for the Link header)" \
    '{"method":"GET","path":"/repos/{repo}/pulls/{pr}/files?per_page=1"}' '.[:1]'

vars=$(jq -n --arg o "$owner" --arg n "$name" --argjson p "$pr" \
    '{owner: $o, name: $n, pr: $p, comments: true, commentsAfter: null, reviews: true,
      reviewsAfter: null, threads: true, threadsAfter: null}')

# A few representative items of each list: see the README for what the PR needs.
trim='def summary: .body | endswith("<!-- bruh-code-review summary -->");
def bruh: .body | contains("<!-- bruh-code-review sha=");
def finding: .comments.nodes[0].body | contains("<!-- bruh-finding ");
.data.repository.pullRequest |= (
    .comments.nodes |= [first(.[] | select(summary)), first(.[] | select(summary | not))]
    | .reviews.nodes |= [first(.[] | select(bruh)), first(.[] | select(bruh | not))]
    | .reviewThreads.nodes |= [first(.[] | select(finding and ((.isResolved or .isOutdated) | not))),
        first(.[] | select(.isOutdated and (finding | not)))])'
gql read_query read_query "$vars" "$trim"
comment=$(jq -r '[.data.repository.pullRequest.comments.nodes[]
    | select(.body | endswith("<!-- bruh-code-review summary -->"))][0].id // empty' "$tmp/body")
[ -n "$comment" ] || { echo "no bruh summary comment on $repo#$pr" >&2; exit 1; }
# The empty pages after the last cursors (null endCursor).
end() { jq -r ".data.repository.pullRequest.$1.pageInfo.endCursor" "$tmp/body"; }
after=$(jq --arg c "$(end comments)" --arg r "$(end reviews)" --arg t "$(end reviewThreads)" \
    '. + {commentsAfter: $c, reviewsAfter: $r, threadsAfter: $t}' <<<"$vars")
gql read_query_last read_query "$after"
gql comment_query comment_query "$(jq -n --arg id "$comment" '{id: $id}')"

# Errors: a field GitHub does not have (no data at all), and a PR that does not exist
# (partial data, pullRequest null).
gql error_undefined_field read_query "$vars" '.' "$(doc read_query | sed 's/isOutdated/isOutdated bogusField/')"
gql error_not_found read_query "$(jq '.pr = 999999999' <<<"$vars")"

# The one write: a commit status under a context that nothing requires.
call "repos/$repo/pulls/$pr"
head=$(jq -r .head.sha "$tmp/body")
jq -n '{state: "success", context: "bruh/review-contract-probe", description: "contract fixture"}' >"$tmp/status"
call -X POST "repos/$repo/statuses/$head" --input "$tmp/status"
fixture "$out/rest/post_status.json" "$live (the PR head, context bruh/review-contract-probe)" \
    '{"method":"POST","path":"/repos/{repo}/statuses/{sha}"}' '.creator |= {login, id, type}'
