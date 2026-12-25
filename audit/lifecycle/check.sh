#!/usr/bin/env bash
# Build the lifecycle proofs and show what they rest on.
#
#   audit/lifecycle/check.sh
#
# Fails if the build fails, if any `sorry` is left, or if a headline theorem
# depends on an axiom other than Lean's standard three.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
export PATH="$HOME/.elan/bin:$PATH"
cd "$repo/proofs"

lake build 2>&1 | grep -v '^trace' | tail -5

if grep -rn --include='*.lean' -w 'sorry' Bruh/Lifecycle Bruh/Lifecycle.lean; then
  echo "FAIL: sorry found" >&2
  exit 1
fi

out="$(lake env lean "$here/Axioms.lean" 2>&1)"
echo "$out" | sort | uniq -c | sort -rn | head -20
if echo "$out" | grep -q 'sorryAx'; then
  echo "FAIL: a theorem depends on sorryAx" >&2
  exit 1
fi
if echo "$out" | grep -E "depends on axioms" | grep -v -E '^\S+ depends on axioms: \[(propext|Classical\.choice|Quot\.sound)(, (propext|Classical\.choice|Quot\.sound))*\]$' | grep -q .; then
  echo "FAIL: unexpected axiom" >&2
  echo "$out" | grep -E "depends on axioms" | grep -v -E '\[(propext|Classical\.choice|Quot\.sound)(, (propext|Classical\.choice|Quot\.sound))*\]$' >&2
  exit 1
fi
theorems="$(echo "$out" | grep -c -E "depends on axioms|does not depend on any axioms")"
echo "OK: $theorems headline theorems, no sorry, standard axioms only"
