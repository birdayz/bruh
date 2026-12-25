#!/usr/bin/env bash
# The gate for proofs/: every module builds without a warning, no declaration rests on a
# `sorry` or on an axiom other than Lean's standard three (Bruh/Check.lean), and every model
# definition cites code that exists at the commit in cited-at (citations.py).
#
# Needs elan (https://lean-lang.org/install/); it fetches the toolchain in lean-toolchain.
set -euo pipefail
cd "$(dirname "$0")"

lake build --wfail
python3 citations.py check
