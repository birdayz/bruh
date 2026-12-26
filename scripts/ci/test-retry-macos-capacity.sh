#!/bin/sh
# Tests retry-macos-capacity.sh's decisions without GitHub: a fake gh on PATH
# serves recorded API answers, and the script runs with DRY_RUN=1 except where
# a test checks the re-run itself.
#
#   scripts/ci/test-retry-macos-capacity.sh
#
# Needs jq. Run by CI's scripts job.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin"

# The fake gh: `gh api [--method M] <path> [-f k=v | -F k=v]... [--jq filter]`.
# It answers from $FIXTURES/<name>.json, chosen by the path, applies --jq with
# the real jq, and logs every POST to $FIXTURES/posts.
cat > "$tmp/bin/gh" <<'EOF'
#!/bin/sh
set -eu
shift # api
method=GET path= filter=
while [ $# -gt 0 ]; do
	case $1 in
	--method) method=$2; shift 2 ;;
	--jq) filter=$2; shift 2 ;;
	-f | -F) shift 2 ;;
	*) path=$1; shift ;;
	esac
done
if [ "$method" = POST ]; then
	echo "$path" >> "$FIXTURES/posts"
	exit 0
fi
case $path in
*/attempts/*/jobs*) name=jobs ;;
*/check-runs/*/annotations) name=annotations ;;
*/workflows/*/runs) name=latest ;;
*/actions/runs/*) name=run ;;
*) echo "fake gh: unexpected path $path" >&2; exit 1 ;;
esac
if [ "$name" = latest ] && [ -s "$FIXTURES/latest.after.json" ] && [ -e "$FIXTURES/asked-latest" ]; then
	name=latest.after
fi
[ "$name" != latest ] || touch "$FIXTURES/asked-latest"
if [ -n "$filter" ]; then jq -r "$filter" "$FIXTURES/$name.json"; else cat "$FIXTURES/$name.json"; fi
EOF
# The wait is not part of what is tested.
printf '#!/bin/sh\n' > "$tmp/bin/sleep"
chmod +x "$tmp/bin/gh" "$tmp/bin/sleep"

failed=0
# case <name> <attempt> <steps> <annotation> <latest run> <expected output> [env...]
case_() {
	name=$1 attempt=$2 steps=$3 annotation=$4 latest=$5 want=$6
	shift 6
	FIXTURES="$tmp/$name"
	mkdir -p "$FIXTURES"
	printf '{"run_attempt":%s,"status":"completed","workflow_id":7,"head_branch":"main","event":"push"}' "$attempt" > "$FIXTURES/run.json"
	printf '{"jobs":[{"id":10,"name":"static","conclusion":"cancelled","steps":[]},{"id":11,"name":"check (ubuntu-24.04)","conclusion":"success","steps":[{}]},{"id":12,"name":"check (macos-15)","conclusion":"cancelled","steps":%s}]}' "$steps" > "$FIXTURES/jobs.json"
	printf '[{"message":"%s"}]' "$annotation" > "$FIXTURES/annotations.json"
	printf '{"workflow_runs":[{"id":%s}]}' "$latest" > "$FIXTURES/latest.json"
	got=$(env PATH="$tmp/bin:$PATH" FIXTURES="$FIXTURES" "$@" "$here/retry-macos-capacity.sh" o/r 100 2>&1 || echo "exit $?")
	if printf '%s' "$got" | grep -qF "$want"; then
		echo "ok   $name"
	else
		echo "FAIL $name: want '$want', got:"
		printf '%s\n' "$got" | sed 's/^/    /'
		failed=1
	fi
}

capacity='The job was not acquired by Runner of type hosted even after multiple attempts'
case_ capacity 1 '[]' "$capacity" 100 'job 12 never got a macOS runner; re-running it in 60s' DRY_RUN=1
case_ later-attempt-waits-longer 3 '[]' "$capacity" 100 're-running it in 180s' DRY_RUN=1
case_ attempts-used 4 '[]' "$capacity" 100 '4 attempts used; not retrying' DRY_RUN=1
case_ real-failure 1 '[{}]' "$capacity" 100 'no macOS job cancelled before it started' DRY_RUN=1
case_ cancelled-otherwise 1 '[]' 'The operation was canceled.' 100 'not for runner capacity' DRY_RUN=1
case_ superseded 1 '[]' "$capacity" 101 'superseded by run 101; not retrying' DRY_RUN=1
# No answer about newer runs (here unreadable JSON) fails the job, not "superseded".
case_ no-answer 1 '[]' "$capacity" '' 'exit 1' DRY_RUN=1

# Not a dry run: the job is re-run, and only that job.
case_ reruns 1 '[]' "$capacity" 100 're-run requested'
[ "$(cat "$tmp/reruns/posts")" = repos/o/r/actions/jobs/12/rerun ] || { echo "FAIL reruns: posted $(cat "$tmp/reruns/posts")"; failed=1; }

# A push during the wait supersedes the run: nothing is re-run.
mkdir -p "$tmp/superseded-during-wait"
printf '{"workflow_runs":[{"id":102}]}' > "$tmp/superseded-during-wait/latest.after.json"
case_ superseded-during-wait 1 '[]' "$capacity" 100 'superseded by run 102 during the wait'
[ ! -e "$tmp/superseded-during-wait/posts" ] || { echo "FAIL superseded-during-wait: re-ran a superseded run"; failed=1; }

exit "$failed"
