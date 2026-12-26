#!/usr/bin/env bash
# Run the reproduction of #129 against a throwaway copy of main. Nothing in the
# repository is changed: the test is appended to a test file of a detached
# worktree under $DEST.
#
#   audit/lifecycle/repro/run-main.sh [DEST] [REV]
#
# DEST defaults to a fresh temporary directory, REV to origin/main. REV has to
# contain #122 (4122674e): the test is about what that fix does not reach.
# Needs cargo; a first build of the core tests takes a while. It builds with
# two jobs: set CARGO_BUILD_JOBS to change that.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(git -C "$here" rev-parse --show-toplevel)"
dest="${1:-$(mktemp -d)}"
rev="${2:-origin/main}"
tree="$dest/tree"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$dest/target}"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"

if [ ! -d "$tree" ]; then
  git -C "$repo" worktree add --detach "$tree" "$rev"
  cat "$here/task_reattach_f1b.rs" >> "$tree/crates/core/src/agent/tests/task_reattach.rs"
fi
cd "$tree"

echo "== #129: the commands that background scripts await hold the foreground pool"
cargo test --locked -p bruh-core --lib audit_f1b -- --nocapture --test-threads=1 2>&1 |
  grep -E 'AUDIT|test result|panicked'

echo "worktree left at $tree (remove with: git -C $repo worktree remove --force $tree)"
