#!/usr/bin/env python3
"""Fail when a tracked file carries personal data from a developer's machine.

Flags absolute home paths (/home/<user>/, /Users/<user>/) whose user is not a
placeholder, Tailscale tailnet names and addresses, and session scratch
directories. Docs, bench scripts and tests use $HOME, ~, Path.home() or one of
the placeholder users below instead. Vendored upstream trees and license
texts are skipped.

Run from the repository root: python3 scripts/check-personal-data.py
"""

import re
import subprocess
import sys

# Users that name nobody: fixtures and examples may put these under /home or /Users.
PLACEHOLDER_USERS = {
    "a", "b", "x", "u", "me", "you", "user", "foo", "bad", "test", "test1",
    "demo", "alice", "alice-other", "alex", "ada", "bob", "operator",
    "agent", "sandbox", "builder", "bruh",
}

# Upstream code and license texts, copied verbatim.
SKIPPED = (
    "LICENSE",
    "THIRD_PARTY_NOTICES.md",
    "crates/script/node/",
    "crates/web/ui/dist/",
    "crates/web/ui/licenses/",
    "crates/web/ui/public/licenses/",
)

HOME = re.compile(r"(?<![\w.])(?:/home|/Users)/([A-Za-z0-9_][A-Za-z0-9._-]*)")
MARKERS = [
    # Tailscale's generated tailnet names: tail followed by hex digits, .ts.net.
    (re.compile(r"\btail[0-9a-f]{4,}\.ts\.net\b"), "tailnet name"),
    # Tailscale addresses (100.64.0.0/10) other than the documentation examples
    # 100.64.0.x and 100.100.x.x (which includes Tailscale's own 100.100.100.100).
    (re.compile(r"(?<![\d.])100\.(?!64\.0\.|100\.)(?:6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.\d{1,3}\.\d{1,3}(?![\d.])"),
     "Tailscale address"),
    # A session's scratch directory is named by a hash.
    (re.compile(r"\.bruh/scratch/[0-9a-f]{16,}"), "scratch directory"),
]


def problems(line):
    """What in one line names a person or their machine."""
    users = (m.group(1).rstrip(".") for m in HOME.finditer(line))
    found = [f"home path of {u!r}" for u in users if u not in PLACEHOLDER_USERS]
    return found + [what for pattern, what in MARKERS if pattern.search(line)]


def tracked():
    out = subprocess.run(["git", "ls-files", "-z"], check=True, capture_output=True).stdout
    return [p for p in out.decode().split("\0") if p and not p.startswith(SKIPPED)]


def main():
    found = 0
    for path in tracked():
        try:
            with open(path, encoding="utf-8") as f:
                lines = f.read().splitlines()
        except (UnicodeDecodeError, FileNotFoundError, IsADirectoryError):
            continue
        for n, line in enumerate(lines, 1):
            for what in problems(line):
                print(f"{path}:{n}: {what}: {line.strip()[:160]}")
                found += 1
    if found:
        print(
            f"\n{found} personal marker(s). Use $HOME, ~, Path.home() or a placeholder user "
            f"({', '.join(sorted(PLACEHOLDER_USERS))}); see scripts/check-personal-data.py.",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
