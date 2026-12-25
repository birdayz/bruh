#!/usr/bin/env python3
"""Tests of citations.py: what counts as a citation, and where a move puts one.

    python3 proofs/test_citations.py
"""

import contextlib
import io
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import citations  # noqa: E402


class Repository(unittest.TestCase):
    """A repository of two commits. The second one changes `a.rs`:

    two lines inserted after line 5, lines 10 and 11 deleted, line 15 replaced.
    """

    @classmethod
    def setUpClass(cls):
        cls.directory = tempfile.TemporaryDirectory()
        cls.root = Path(cls.directory.name)
        cls.saved = (citations.REPO, citations.HERE, citations.PIN_FILE)
        citations.REPO = cls.root
        citations.HERE = cls.root / "proofs"
        citations.PIN_FILE = cls.root / "proofs" / "cited-at"
        (cls.root / "proofs" / "Bruh").mkdir(parents=True)
        cls.git("init", "-q")
        old = [f"line {number}" for number in range(1, 21)]
        for name in ("crates/x/src/a.rs", "crates/x/src/lib.rs", "crates/y/src/lib.rs"):
            cls.write(name, old)
        cls.first = cls.commit("first")
        new = old[:5] + ["new", "new"] + old[5:9] + old[11:14] + ["changed"] + old[15:]
        cls.write("crates/x/src/a.rs", new)
        cls.second = cls.commit("second")

    @classmethod
    def tearDownClass(cls):
        citations.REPO, citations.HERE, citations.PIN_FILE = cls.saved
        cls.directory.cleanup()

    @classmethod
    def git(cls, *args):
        identity = ["-c", "user.name=test", "-c", "user.email=test@example.com"]
        done = subprocess.run(
            ["git", "-C", str(cls.root), *identity, *args],
            check=True, capture_output=True, text=True,
        )
        return done.stdout.strip()

    @classmethod
    def write(cls, name, lines):
        path = cls.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("\n".join(lines) + "\n")

    @classmethod
    def commit(cls, message):
        cls.git("add", "-A")
        cls.git("commit", "-q", "-m", message)
        return cls.git("rev-parse", "HEAD")

    def cited(self, text):
        return list(citations.citations(text, citations.Tree(self.first)))


class Grammar(Repository):
    def test_lines_and_ranges_after_one_path(self):
        (cited,) = self.cited("see crates/x/src/a.rs:10-12, 4 and more")
        self.assertEqual(cited.name, "crates/x/src/a.rs")
        self.assertEqual(cited.spans, [(10, 12), (4, 4)])

    def test_a_list_continues_on_the_next_line(self):
        (cited,) = self.cited("(a.rs:13-14, 16,\n    2-3) and")
        self.assertEqual(cited.spans, [(13, 14), (16, 16), (2, 3)])
        self.assertEqual(cited.line, 1)

    def test_a_file_name_that_starts_with_digits_is_not_a_line(self):
        first, second = self.cited("a.rs:12, 0035-durable.md:7")
        self.assertEqual(first.spans, [(12, 12)])
        self.assertEqual(second.error, "no such file at the cited commit")

    def test_crates_may_be_left_out(self):
        (cited,) = self.cited("x/src/lib.rs:5")
        self.assertEqual(cited.name, "crates/x/src/lib.rs")

    def test_a_shared_file_name_needs_the_full_path_first(self):
        (alone,) = self.cited("lib.rs:5")
        self.assertIn("2 files are called lib.rs", alone.error)
        (after,) = self.cited("Models `crates/y/src/lib.rs`.\nThen lib.rs:5.")
        self.assertEqual((after.name, after.line), ("crates/y/src/lib.rs", 2))

    def test_the_last_full_path_wins(self):
        cited = self.cited("crates/y/src/lib.rs:1, then crates/x/src/lib.rs:2, then lib.rs:3")
        self.assertEqual(cited[2].name, "crates/x/src/lib.rs")

    def test_bare_ranges(self):
        def bare(text):
            return [found.group(0).strip() for found in citations.BARE.finditer(text)]

        self.assertEqual(bare("`put` (73-82) and `poll` 98-116"), ["(73-82)", "98-116"])
        self.assertEqual(bare("(a.rs:73-82), at most (16) calls, `n` 3 times"), [])

    def test_a_definition_needs_its_own_doc_comment(self):
        text = "\n".join([
            "/-- Models `Entry` (inbox.rs:24-29). -/",
            "inductive Kind where",
            "/-- Proof-side: the invariant. -/",
            "@[simp]",
            "def Inv : Prop := True",
            "/-- The entry, no citation. -/",
            "structure Entry where",
            "/-- Models a.rs:3. -/",
            "theorem between : True := trivial",
            "private def orphan := 1",
            "/-- Split over",
            "    two lines (a.rs:3). -/",
            "abbrev Two := Nat",
        ])
        found = [line for _, line in citations.uncited_definitions(text)]
        self.assertEqual(found, ["structure Entry where", "private def orphan := 1"])


class Moves(Repository):
    def changes(self):
        return citations.Changes(self.first, self.second)

    def touched(self, text):
        (cited,) = self.cited(text)
        return self.changes().touched(cited)

    def test_which_ranges_changed(self):
        self.assertFalse(self.touched("a.rs:1-5"))  # the insertion is below it
        self.assertTrue(self.touched("a.rs:5-6"))  # ... and inside this one
        self.assertFalse(self.touched("a.rs:6-9"))
        self.assertTrue(self.touched("a.rs:9-10"))
        self.assertFalse(self.touched("a.rs:12-14"))
        self.assertTrue(self.touched("a.rs:15"))
        self.assertFalse(self.touched("a.rs:16-20"))
        self.assertFalse(self.touched("x/src/lib.rs:1-20"))

    def test_where_an_unchanged_line_goes(self):
        changes = self.changes()
        moved = [changes.moved(line, "crates/x/src/a.rs") for line in (5, 6, 9, 12, 14, 16, 20)]
        self.assertEqual(moved, [5, 8, 11, 12, 14, 16, 20])

    def test_move_rewrites_the_numbers_and_names_what_changed(self):
        model = self.root / "proofs" / "Bruh" / "Model.lean"
        model.write_text("(a.rs:1-5) (a.rs:6-9,\n  12) (a.rs:15) (a.rs:16-20) (x/src/lib.rs:7)\n")
        citations.PIN_FILE.write_text(self.first + "\n")
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            citations.move(self.second)
        self.assertEqual(
            model.read_text(),
            "(a.rs:1-5) (a.rs:8-11,\n  12) (a.rs:15) (a.rs:16-20) (x/src/lib.rs:7)\n",
        )
        self.assertEqual(citations.PIN_FILE.read_text().strip(), self.second)
        report = out.getvalue().splitlines()
        self.assertEqual(len(report), 2)
        self.assertIn("Model.lean:2: a.rs:15: the cited lines changed", report[0])
        self.assertIn("1 to read again", report[1])

    def test_move_writes_nothing_when_a_citation_names_no_file(self):
        model = self.root / "proofs" / "Bruh" / "Model.lean"
        text = "(a.rs:6-9) (missing.rs:3)\n"
        model.write_text(text)
        citations.PIN_FILE.write_text(self.first + "\n")
        with self.assertRaises(SystemExit):
            citations.move(self.second)
        self.assertEqual(model.read_text(), text)
        self.assertEqual(citations.PIN_FILE.read_text().strip(), self.first)


if __name__ == "__main__":
    unittest.main()
