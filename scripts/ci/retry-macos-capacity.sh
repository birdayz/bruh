#!/bin/sh
# Re-run a CI run's macOS check job when GitHub cancelled it for runner capacity:
# the job never started (no steps) and carries the annotation "The job was not
# acquired by Runner of type hosted even after multiple attempts". Real failures,
# cancellations by a person or by a newer push, and superseded runs are left
# alone. At most MAX_ATTEMPTS attempts in all (default 4: the first and 3 retries),
# each retry a little later than the one before.
#
#   scripts/ci/retry-macos-capacity.sh <owner/repo> <run id>
#
# Called by .github/workflows/retry-macos.yml when a CI run completes. DRY_RUN=1
# prints the decision and neither waits nor re-runs anything. Needs gh (GH_TOKEN)
# and jq. scripts/ci/test-retry-macos-capacity.sh tests the decisions against a
# fake gh.
set -eu

repo=$1
run=$2
max=${MAX_ATTEMPTS:-4}
marker='The job was not acquired by Runner'

run_json=$(gh api "repos/$repo/actions/runs/$run")
field() { printf '%s' "$run_json" | jq -r "$1"; }
attempt=$(field .run_attempt)
status=$(field .status)
workflow=$(field .workflow_id)
branch=$(field .head_branch)
event=$(field .event)

skip() {
	echo "run $run attempt $attempt: $1; not retrying"
	exit 0
}

[ "$status" = completed ] || skip "status is $status"

# The latest attempt's macOS check job, if it was cancelled before any step ran.
job=$(gh api "repos/$repo/actions/runs/$run/attempts/$attempt/jobs?per_page=100" --jq '
	.jobs[] | select((.name | startswith("check (macos")) and .conclusion == "cancelled" and ((.steps // []) | length) == 0) | .id' | head -n 1)
[ -n "$job" ] || skip "no macOS job cancelled before it started"

if ! gh api "repos/$repo/check-runs/$job/annotations" --jq '.[].message' | grep -qF "$marker"; then
	skip "job $job was cancelled, but not for runner capacity"
fi
[ "$attempt" -lt "$max" ] || skip "job $job hit runner capacity again, $max attempts used"

# A newer run of the same branch and event checks macOS itself, and re-running
# this one would join its concurrency group (and on a pull request cancel it).
superseded() {
	latest=$(gh api --method GET "repos/$repo/actions/workflows/$workflow/runs" \
		-f branch="$branch" -f event="$event" -F per_page=1 --jq '.workflow_runs[0].id') || exit 1
	[ -n "$latest" ] || exit 1
	[ "$latest" != "$run" ]
}
! superseded || skip "superseded by run $latest"

delay=$((attempt * 60))
echo "run $run attempt $attempt: job $job never got a macOS runner; re-running it in ${delay}s"
if [ "${DRY_RUN:-}" = 1 ]; then
	echo "dry run: not re-running"
	exit 0
fi
sleep "$delay"
# Again, after the wait: a push during it starts a newer run.
! superseded || skip "superseded by run $latest during the wait"
gh api --method POST "repos/$repo/actions/jobs/$job/rerun" >/dev/null
echo "re-run requested"
