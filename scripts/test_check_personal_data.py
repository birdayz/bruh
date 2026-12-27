#!/usr/bin/env python3
"""Positive and negative samples for scripts/check-personal-data.py."""

import importlib.util
import tempfile
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "check", Path(__file__).resolve().parent / "check-personal-data.py"
)
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)


class Markers(unittest.TestCase):
    def test_flagged(self):
        for line in [
            # Split so that the check over the tree does not flag this file.
            "cd /home/" + "carol/project",
            "open /Users/" + "Carol/notes",
            "http://box." + "tail" + "1a2b" + ".ts.net:7777",
            "--listen 100.101" + ".5.6:7777",
            "100.127" + ".255.1",
            "~/.bruh/scratch/" + "0123456789abcdef" * 2,
            '{"out": "a\\n' + '/home/' + 'jdoe/x"}',
            "file://localhost" + "/home/" + "jdoe/x",
            "." + "/home/" + "jdoe/x",
            "projects/" + "-home-" + "jdoe-src/a",
            "box.Tail" + "1A2B" + ".TS.net",
            "*.my-net" + ".ts.net",
            "projects/" + "-home-" + "jdoe/memory",
            "projects/" + "-Users-" + "jdoe-src",
            '{"out": "a\\t' + '/home/' + 'jdoe/x"}',
            "join tail" + "1234",
            "http://box." + "my-net" + ".ts.net",
            "join " + "tail1a" + "2b3c",
            "100.100" + ".7.8",
            "/tmp/x/scratch/" + "0123456789abcdef" * 4,
        ]:
            self.assertTrue(check.problems(line), line)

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
            "api.example-tailnet.ts.net",
            "projects/-home-me-src/a",
            "the tailed log; tail -n 5",
            "workstation.<your-tailnet>.ts.net",
            "$ROOT/home/page and docs.example.com/home/page",
        ]:
            self.assertEqual(check.problems(line), [], line)

    def test_only_binary_files_are_skipped(self):
        with tempfile.TemporaryDirectory() as directory:
            text = Path(directory, "latin1")
            text.write_bytes(b"caf\xe9\nsecond\n")
            self.assertEqual(check.lines_of(text)[1], "second")
            binary = Path(directory, "binary")
            binary.write_bytes(b"a\0b\xff")
            self.assertEqual(check.lines_of(binary), [])
            nul = Path(directory, "nul")
            nul.write_bytes(b"a\0b")
            self.assertEqual(check.lines_of(nul), ["a\0b"])


if __name__ == "__main__":
    unittest.main()
