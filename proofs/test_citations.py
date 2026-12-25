#!/usr/bin/env python3
"""Tests of citations.py: what counts as a citation, what `check` refuses, what `drift` reports
and where `move` puts a line.

    python3 proofs/test_citations.py
"""

import contextlib
import io
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import citations  # noqa: E402

A = "crates/x/src/a.rs"


class Repository(unittest.TestCase):
    """A repository of three commits, each changing `a.rs`, a file of 20 lines.

    second: two lines inserted after line 5, lines 10 and 11 deleted, line 15 replaced.
    third:  that line replaced again, and the last line too.
    """

    @classmethod
    def setUpClass(cls):
        cls.directory = tempfile.TemporaryDirectory()
        cls.root = Path(cls.directory.name)
        cls.saved = (citations.REPO, citations.HERE, citations.PIN_FILE)
        citations.REPO = cls.root
        citations.HERE = cls.root / "proofs"
        citations.PIN_FILE = cls.root / "proofs" / "cited-at"
        cls.git("init", "-q")
        old = [f"line {number}" for number in range(1, 21)]
        for name in (A, "crates/x/src/lib.rs", "crates/y/src/lib.rs"):
            cls.write(name, old)
        cls.first = cls.commit("first")
        new = old[:5] + ["new", "new"] + old[5:9] + old[11:14] + ["changed"] + old[15:]
        cls.write(A, new)
        cls.second = cls.commit("second")
        cls.write(A, new[:14] + ["changed again"] + new[15:19] + ["the end"])
        cls.third = cls.commit("third")

    @classmethod
    def tearDownClass(cls):
        citations.REPO, citations.HERE, citations.PIN_FILE = cls.saved
        cls.directory.cleanup()

    def setUp(self):
        """Every test starts from no model and the first commit cited."""
        models = self.root / "proofs" / "Bruh"
        if models.exists():
            for path in sorted(models.rglob("*"), reverse=True):
                path.unlink() if path.is_file() else path.rmdir()
        models.mkdir(parents=True, exist_ok=True)
        citations.PIN_FILE.write_text(self.first + "\n")
        self.git("checkout", "-q", "--detach", self.third)
        # Not the report a CI runner would ask for, and not the user's git settings.
        environment = mock.patch.dict(os.environ)
        environment.start()
        self.addCleanup(environment.stop)
        for name in list(os.environ):
            if name.startswith(("GITHUB_", "GIT_CONFIG")):
                del os.environ[name]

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
        cls.git("add", "-A", "crates")
        cls.git("commit", "-q", "-m", message)
        return cls.git("rev-parse", "HEAD")

    def model(self, text, name="Model"):
        path = self.root / "proofs" / "Bruh" / f"{name}.lean"
        path.write_text(text)
        return path

    def cited(self, text):
        return list(citations.citations(text, citations.Tree(self.first)))

    def output(self, function, *args):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            function(*args)
        return out.getvalue()


class Grammar(Repository):
    def test_lines_and_ranges_after_one_path(self):
        (cited,) = self.cited("see crates/x/src/a.rs:10-12, 4 and more")
        self.assertEqual(cited.name, A)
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

    def test_a_range_outside_a_citation_is_bare(self):
        def bare(text):
            return [lines for _, lines in citations.bare_ranges(text, self.cited(text))]

        text = (
            "`put` (73-82), `poll` 98-116, (`f`, 12-14; then), a.rs:10-12 and 15-16,\n"
            "`a.rs:3-4`, `17-18`, (a.rs:1-2 `put`, 19-20 `hold`)"
        )
        self.assertEqual(
            bare(text), ["73-82", "98-116", "12-14", "15-16", "17-18", "19-20"]
        )
        # Below line 10; after a quoted path; after a file of a kind that is not checked.
        self.assertEqual(
            bare("(`f`, 7-11), `crates/x/src/a.rs`:3-4, ci.yml:147-155, lines:5-6"),
            ["7-11", "3-4", "147-155", "5-6"],
        )
        self.assertEqual(bare("(a.rs:13-14, 16,\n  2-3), at most (16) calls, 64-bit, x-12-13"), [])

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
            "/-- Models a.rs:3. -/ def sameLine := 1",
            "def afterSameLine := 2",
            "/-- No citation. -/ def sameLineUncited := 3",
        ])
        found = [line for _, line in citations.uncited_definitions(text)]
        self.assertEqual(found, [
            "structure Entry where", "private def orphan := 1", "def afterSameLine := 2",
            "def sameLineUncited := 3",
        ])


class Check(Repository):
    GOOD = "/-- Models a.rs:3-4. -/\ndef A := 1\n"

    def refused(self):
        """What `check` reports when it fails."""
        err = io.StringIO()
        with self.assertRaises(SystemExit) as raised, contextlib.redirect_stderr(err):
            citations.check()
        self.assertIn("problems", str(raised.exception))
        return err.getvalue()

    def test_a_clean_tree_passes(self):
        self.model("import Bruh.Model\n", "Check")
        self.model(self.GOOD)
        self.assertIn(
            "1 definitions cite their code or are proof-side; 1 citations name lines of",
            self.output(citations.check),
        )

    def test_each_rule_refuses(self):
        self.model("import Bruh.Model\n", "Check")
        self.model(
            self.GOOD
            + "def uncited := 1\n"
            + "-- a.rs:25, a.rs:9-3, a.rs:0, missing.rs:1, lib.rs:2, and 12-14\n"
        )
        self.model(self.GOOD, "Alone")
        report = self.refused()
        for expected in (
            "Model.lean:3: no citation (file.rs:LINE) and not marked Proof-side: def uncited",
            f"Model.lean:4: a.rs:25: {A} has 20 lines at the cited commit",
            f"Model.lean:4: a.rs:9-3: {A} has 20 lines",
            f"Model.lean:4: a.rs:0: {A} has 20 lines",
            "Model.lean:4: missing.rs:1: no such file at the cited commit",
            "Model.lean:4: lib.rs:2: 2 files are called lib.rs",
            "Model.lean:4: 12-14: a line range without a file this check reads",
            "Bruh.Alone is not imported by Bruh.Check",
        ):
            self.assertIn(expected, report)
        self.assertEqual(len(report.splitlines()), 8)

    def test_without_check_lean_no_module_is_covered(self):
        self.model(self.GOOD)
        self.assertIn("Bruh.Model is not imported by Bruh.Check", self.refused())

    def test_names_lists_declarations_and_not_modules(self):
        self.model(self.GOOD)
        self.model("import Bruh.Model\n", "Check")
        (self.root / "docs" / "specs").mkdir(parents=True, exist_ok=True)
        (self.root / "docs" / "specs" / "spec.md").write_text(
            "[`Bruh.Model.exactly_once`](x) and `Bruh.Model`, `Bruh.Model.Inner.thm'`, "
            "`Bruh.<Area>`"
        )
        (self.root / "proofs" / "README.md").write_text("`Bruh.Model.in_readme`, `Bruh.Check`")
        (self.root / "AGENTS.md").write_text("`Bruh.Model.in_agents`")
        self.assertEqual(self.output(citations.names).splitlines(), [
            "import Bruh.Check", "import Bruh.Model", "",
            "-- An unknown name here is a theorem that the specs or the README still cite.",
            "def cited : List Lean.Name := [",
            "  ``Bruh.Model.Inner.thm',", "  ``Bruh.Model.exactly_once,",
            "  ``Bruh.Model.in_agents,", "  ``Bruh.Model.in_readme,", "]",
        ])


class Moves(Repository):
    def changes(self, to=None):
        return citations.Changes(self.first, to or self.second)

    def touched(self, text):
        (cited,) = self.cited(text)
        return bool(self.changes().touching(cited))

    def test_which_ranges_changed(self):
        self.assertFalse(self.touched("a.rs:1-5"))  # the insertion is below it
        self.assertTrue(self.touched("a.rs:5-6"))  # ... and inside this one
        self.assertFalse(self.touched("a.rs:6-9"))
        self.assertTrue(self.touched("a.rs:9-10"))
        self.assertFalse(self.touched("a.rs:12-14"))
        self.assertTrue(self.touched("a.rs:15"))
        self.assertFalse(self.touched("a.rs:16-20"))
        self.assertFalse(self.touched("x/src/lib.rs:1-20"))

    def test_the_users_git_settings_do_not_change_the_diff(self):
        merged = {
            "GIT_EXTERNAL_DIFF": "echo", "GIT_CONFIG_COUNT": "1",
            "GIT_CONFIG_KEY_0": "diff.interHunkContext", "GIT_CONFIG_VALUE_0": "3",
        }
        with mock.patch.dict(os.environ, merged):
            self.assertTrue(self.touched("a.rs:15"))
            self.assertFalse(self.touched("a.rs:12-14"))
            self.assertEqual(self.changes().moved(20, A), 20)

    def test_where_an_unchanged_line_goes(self):
        changes = self.changes()
        moved = [changes.moved(line, A) for line in (5, 6, 9, 12, 14, 16, 20)]
        self.assertEqual(moved, [5, 8, 11, 12, 14, 16, 20])

    def test_move_rewrites_the_numbers_and_names_what_changed(self):
        model = self.model("(a.rs:1-5) (a.rs:6-9,\n  12) (a.rs:15) (a.rs:16-20) (x/src/lib.rs:7)\n")
        report = self.output(citations.move, self.second).splitlines()
        self.assertEqual(
            model.read_text(),
            "(a.rs:1-5) (a.rs:8-11,\n  12) (a.rs:15) (a.rs:16-20) (x/src/lib.rs:7)\n",
        )
        self.assertEqual(citations.PIN_FILE.read_text().strip(), self.second)
        self.assertEqual(len(report), 2)
        self.assertIn("Model.lean:2: a.rs:15: the cited lines changed", report[0])
        self.assertIn("1 to read again", report[1])

    def test_move_writes_nothing_when_a_citation_names_no_file(self):
        text = "(a.rs:6-9) (missing.rs:3)\n"
        model = self.model(text)
        with self.assertRaises(SystemExit):
            citations.move(self.second)
        self.assertEqual(model.read_text(), text)
        self.assertEqual(citations.PIN_FILE.read_text().strip(), self.first)

    def test_move_keeps_a_changed_range_inside_the_file_and_names_a_file_that_is_gone(self):
        self.git("checkout", "-q", "-b", "shorter", self.first)
        self.write(A, [f"line {number}" for number in range(1, 9)])
        self.git("rm", "-q", "crates/y/src/lib.rs")
        shorter = self.commit("shorter")
        model = self.model("(a.rs:15-20) (a.rs:2) (crates/y/src/lib.rs:3)\n")
        report = self.output(citations.move, shorter)
        self.assertEqual(model.read_text(), "(a.rs:8-8) (a.rs:2) (crates/y/src/lib.rs:3)\n")
        self.assertIn("a.rs:15-20: the cited lines changed", report)
        self.assertIn("crates/y/src/lib.rs:3: crates/y/src/lib.rs is gone", report)
        self.assertIn("2 to read again", report)


class Drift(Repository):
    MODEL = "(a.rs:1-5) (a.rs:9-10) (a.rs:15)\n(a.rs:20)\n"

    def test_drift_lists_every_citation_whose_lines_changed(self):
        self.model(self.MODEL)
        report = self.output(citations.drift, self.third, None).splitlines()
        self.assertEqual(len(report), 4)
        self.assertIn(f"Model.lean:1: a.rs:9-10: {A} changed in the cited lines", report[0])
        self.assertIn("Model.lean:1: a.rs:15:", report[1])
        self.assertIn("Model.lean:2: a.rs:20:", report[2])
        self.assertIn("3 of 4 cite lines that changed", report[3])

    def test_since_keeps_what_the_base_left_alone_and_what_was_changed_again(self):
        self.model(self.MODEL)
        report = self.output(citations.drift, self.third, self.second).splitlines()
        # 9-10 is as the second commit left it; 15 changed in both; 20 only in the third.
        self.assertEqual(len(report), 3)
        self.assertIn("a.rs:15:", report[0])
        self.assertIn("a.rs:20:", report[1])
        self.assertIn(f"3 of 4 cite lines that changed", report[2])
        self.assertIn(f"; 2 of them after {self.second}", report[2])

    def test_a_file_that_is_gone_is_reported(self):
        self.git("checkout", "-q", "-b", "removed", self.first)
        self.git("rm", "-q", A)
        removed = self.commit("removed")
        self.model("(a.rs:3)\n")
        self.assertIn(f"a.rs:3: {A} is gone", self.output(citations.drift, removed, None))

    def test_on_github_the_report_is_annotations_and_a_summary(self):
        self.model(self.MODEL)
        summary = self.root / "summary.md"
        environment = {"GITHUB_ACTIONS": "true", "GITHUB_STEP_SUMMARY": str(summary)}
        with mock.patch.dict(os.environ, environment):
            report = self.output(citations.drift, self.third, self.second)
        self.assertIn(
            "::notice file=proofs/Bruh/Model.lean,line=2,title=Cited code changed::a.rs:20:",
            report,
        )
        table = summary.read_text()
        self.assertIn("| `proofs/Bruh/Model.lean:1` | a.rs:15: ", table)
        self.assertIn("2 of them after", table)

    def test_the_command_line(self):
        self.model(self.MODEL)
        for args, expected in (
            (["drift"], "3 of 4"),
            (["drift", self.second], "2 of 4"),
            (["drift", "--since", self.second], "; 2 of them after"),
            (["drift", self.third, "--since", self.second], "; 2 of them after"),
            (["drift", "--since", self.second, self.third], "; 2 of them after"),
        ):
            self.assertIn(expected, self.output(citations.main, list(args)), args)
        for args in ([], ["drift", "--since"], ["drift", "a", "b"], ["move"], ["check", "x"]):
            with self.assertRaises(SystemExit) as raised:
                citations.main(list(args))
            self.assertIn("proofs/citations.py check", str(raised.exception), args)


if __name__ == "__main__":
    unittest.main()
