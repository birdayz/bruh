#!/bin/sh
# Keep running the whole of Terminal-Bench against the current code, sweep
# after sweep, until stopped: build a clean bruh from HEAD, run `full` with
# Claude Code and bruh's arms, start again. Every sweep lands in bench/runs
# and the ledger, labelled with the commit it measured, so
# `uv run bench/tbench.py history --suite full` reads as a trend.
#
#   bench/grind.sh --allow-key-in-guest       # arms: claude-code, bruh, bruh-script
#   GRIND_ARMS=claude-code,bruh bench/grind.sh --allow-key-in-guest
#   GRIND_CONCURRENCY=3 bench/grind.sh --allow-key-in-guest
#
# Arguments go to every `tbench.py run`; --allow-key-in-guest is required
# because trials pass the API key into task containers (see bench/README.md).
set -u
cd "$(dirname "$0")/.."
arms=${GRIND_ARMS:-claude-code,bruh,bruh-script}
concurrency=${GRIND_CONCURRENCY:-3}
while :; do
	# The binary is named after the last commit that changed what it is built
	# from, so a bench-only commit reuses the existing build.
	source=$(git log -1 --format=%H -- . ':!bench')
	commit=$(git rev-parse --short HEAD)
	echo "grind: $(date -Iseconds) sweep of $commit (binary $(printf %s "$source" | cut -c1-8))" >&2
	if [ ! -x "bench/dist/bruh-$(printf %s "$source" | cut -c1-8)" ] &&
		! BRUH_BUILD_REV="$source" BRUH_BUILD_PIN_ONLY=1 ./bench/build.sh >&2; then
		echo "grind: build of $commit failed; retrying in 10 minutes" >&2
		sleep 600
		continue
	fi
	# Pinned for the whole sweep: other builds may replace bench/dist/bruh.
	BRUH_BINARY="$PWD/bench/dist/bruh-$(printf %s "$source" | cut -c1-8)" \
	uv run bench/tbench.py run full --arms "$arms" -n "$concurrency" --allow-stale \
		--label "grind-$commit" --note "grind sweep of $commit" "$@" ||
		{ echo "grind: sweep failed; next one in 10 minutes" >&2; sleep 600; }
done
