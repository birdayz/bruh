#!/usr/bin/env bash
# Run the audit-lifecycle reproductions against a throwaway copy of the tree.
# Nothing in the repository is changed: the tests are appended to (or added
# beside) test files of a detached worktree under $DEST.
#
#   audit/lifecycle/repro/run.sh [DEST] [REV]
#
# DEST defaults to a fresh temporary directory, REV to the commit the audit
# was made against (05f323f7). Needs cargo; the first build takes minutes.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(git -C "$here" rev-parse --show-toplevel)"
dest="${1:-$(mktemp -d)}"
rev="${2:-05f323f7}"
tree="$dest/tree"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$dest/target}"

if [ ! -d "$tree" ]; then
  git -C "$repo" worktree add --detach "$tree" "$rev"
  cat "$here/scheduling_tests_f1.rs" >> "$tree/crates/core/src/scheduling_tests.rs"
  cat "$here/task_reattach_g1_g2_g3_n2.rs" >> "$tree/crates/core/src/agent/tests/task_reattach.rs"
  cat "$here/agents_lifecycle_d1.rs" >> "$tree/crates/agents/src/tests/lifecycle.rs"
  cp "$here/audit_w1.rs" "$tree/crates/cli/tests/audit_w1.rs"
fi
cd "$tree"

echo "== F1: handed-off foreground work starves later foreground calls"
cargo test --locked -p bruh-core --lib audit_f1 -- --nocapture 2>&1 | grep -E 'AUDIT|test result'

echo "== G1, G2, G3: task facts in the journal"
cargo test --locked -p bruh-core --lib audit_g -- --nocapture --test-threads=1 2>&1 | grep -E 'AUDIT|test result'

echo "== N2: a process started inside Tool::run is not in the agent's scope"
cargo test --locked -p bruh-core --lib audit_n2 -- --nocapture --test-threads=1 2>&1 | grep -E 'AUDIT|test result'

echo "== D1: a deleted agent takes another model step and writes a file"
cargo test --locked -p bruh-agents --lib audit_d1 -- --nocapture --test-threads=1 2>&1 | grep -E 'AUDIT|test result'

echo "== W1: a daemon with many busy conversations is ended by its watchdog (about 75 s)"
cargo test --locked -p bruh-cli --test audit_w1 -- --nocapture 2>&1 | grep -E 'AUDIT|test result'

echo "worktree left at $tree (remove with: git -C $repo worktree remove --force $tree)"
