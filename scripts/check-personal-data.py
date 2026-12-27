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

# A home path starts a word, or follows an escaped newline, return or tab (JSON
# and source strings), a "./" or a file URL's host.
HOME = re.compile(
    r"(?:(?<![\w.])|(?<=\\[nrt])|(?<=file://localhost)|(?<=(?<![\w.])\.))"
    r"(?:/home|/Users)/([A-Za-z0-9_][A-Za-z0-9._-]*)"
)
# A home directory as one path component, as tools name per-project directories.
DASHED = re.compile(r"(?<![\w-])-(?:home|Users)-([A-Za-z0-9_]+)(?![A-Za-z0-9_])")
MARKERS = [
    # Any ts.net name, generated or chosen, unless it says it is an example.
    (re.compile(r"(?i)(?<![\w-])(?<![\w-]\.)(?![\w.-]*example)[\w-]+(?:\.[\w-]+)*\.ts\.net\b"), "tailnet name"),
    # A generated tailnet name on its own: "tail" and four to six hex digits.
    (re.compile(r"(?i)\btail(?=[a-f]*\d)[0-9a-f]{4,6}\b"), "tailnet name"),
    # Tailscale addresses (100.64.0.0/10) other than the documentation examples
    # 100.64.0.x and Tailscale's own 100.100.100.100.
    (re.compile(r"(?<![\d.])100\.(?!64\.0\.|100\.100\.100(?!\d))(?:6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.\d{1,3}\.\d{1,3}(?![\d.])"),
     "Tailscale address"),
    # A session's scratch directory is named by a hash.
    (re.compile(r"\.bruh/scratch/[0-9a-f]{16,}|\bscratch/[0-9a-f]{64}(?![0-9a-f])"),
     "scratch directory"),
]


def problems(line):
    """What in one line names a person or their machine."""
    users = [m.group(1).rstrip(".") for p in (HOME, DASHED) for m in p.finditer(line)]
    found = [f"home path of {u!r}" for u in users if u not in PLACEHOLDER_USERS]
    return found + [what for pattern, what in MARKERS if pattern.search(line)]


def tracked():
    out = subprocess.run(["git", "ls-files", "-z"], check=True, capture_output=True).stdout
    return [p for p in out.decode().split("\0") if p and not p.startswith(SKIPPED)]


def lines_of(path):
    """A tracked file's lines; none for a binary file: one with a NUL byte that
    is not UTF-8 text."""
    try:
        with open(path, "rb") as f:
            data = f.read()
    except (FileNotFoundError, IsADirectoryError):
        return []
    try:
        return data.decode("utf-8").splitlines()
    except UnicodeDecodeError:
        if b"\0" in data:
            return []
        return data.decode("utf-8", errors="replace").splitlines()


def main():
    found = 0
    for path in tracked():
        for n, line in enumerate(lines_of(path), 1):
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
