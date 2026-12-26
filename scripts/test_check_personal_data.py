#!/usr/bin/env python3
"""Positive and negative samples for scripts/check-personal-data.py."""

import importlib.util
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "check", Path(__file__).resolve().parent / "check-personal-data.py"
)
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)


def markers(line):
    found = [w for pattern, w in check.MARKERS if pattern.search(line)]
    found += [
        u
        for u in (m.group(1).rstrip(".") for m in check.HOME.finditer(line))
        if u not in check.PLACEHOLDER_USERS
    ]
    return found


class Markers(unittest.TestCase):
    def test_flagged(self):
        for line in [
            # Split so that the check over the tree does not flag this file.
            "cd /home/" + "carol/project",
            "open /Users/" + "Carol/notes",
            "http://box." + "tail1a2b" + ".ts.net:7777",
            "--listen 100.101" + ".5.6:7777",
            "100.127" + ".255.1",
            "~/.bruh/scratch/" + "0123456789abcdef" * 2,
        ]:
            self.assertTrue(markers(line), line)

    def test_allowed(self):
        for line in [
            "cd /home/me/project",
            "assuming /root or /home/agent.",
            "/home/alice/.bruh/AGENTS.md",
            "--listen 100.64.0.10:7777",
            "nameserver 100.100.100.100",
            "100.128.0.1",
            "myhost.example.ts.net",
            "~/.bruh/scratch/notes.md",
            "$HOME/bin/bruh",
        ]:
            self.assertEqual(markers(line), [], line)


if __name__ == "__main__":
    unittest.main()
