"""Unit tests for the appliers, and a check that every case is solvable in every format.

    uv run --no-project --with diff-match-patch python -m unittest test_formats -v

`gold(format, case)` writes the edit a perfect model would send (the smallest
context that is unique, as each format's rules ask); every one of them must apply
to exactly the expected file. That validates the corpus and the appliers together.
"""

import difflib
import json
import unittest

import cases
import formats
from formats import FORMATS, EditError, line_hash

F = "```"


def _keep(text):
    return text.splitlines(keepends=True) if text else []


def _pieces(a, b, joined):
    """Change pieces (i1, i2, j1, j2, c) with the smallest context c that makes the
    old side unique in `joined`, merged into one piece when contexts would overlap."""
    ops = [op for op in difflib.SequenceMatcher(None, a, b, autojunk=False).get_opcodes() if op[0] != "equal"]
    out = []
    for _tag, i1, i2, j1, j2 in ops:
        c = 0
        while True:
            lo, hi = max(0, i1 - c), min(len(a), i2 + c)
            old = "".join(a[lo:hi])
            if old and joined.count(old) == 1:
                break
            if lo == 0 and hi == len(a):
                break
            c += 1
        out.append((i1, i2, j1, j2, c))
    spans = [(max(0, i1 - c), min(len(a), i2 + c)) for i1, i2, _j1, _j2, c in out]
    if any(s2[0] < s1[1] for s1, s2 in zip(spans, spans[1:])):
        i1, j1 = out[0][0], out[0][2]
        i2, j2 = out[-1][1], out[-1][3]
        c = 0
        while True:
            lo, hi = max(0, i1 - c), min(len(a), i2 + c)
            old = "".join(a[lo:hi])
            if (old and joined.count(old) == 1) or (lo == 0 and hi == len(a)):
                break
            c += 1
        out = [(i1, i2, j1, j2, c)]
    return out


def gold(name, case):
    path, a_text, b_text = case["path"], case["original"], case["expected"]
    a, b = _keep(a_text), _keep(b_text)
    if name == "whole":
        return f'<file path="{path}">\n{b_text}</file>\n'
    if name in ("line_range", "hashline"):
        la, lb = formats.split_lines(a_text), formats.split_lines(b_text)
        ops = [op for op in difflib.SequenceMatcher(None, la, lb, autojunk=False).get_opcodes() if op[0] != "equal"]
        out = []
        for _tag, i1, i2, j1, j2 in ops:
            body = lb[j1:j2]
            if name == "line_range":
                head = f"insert {i1}" if i1 == i2 else f"edit {i1 + 1}:{i2}"
                out.append("\n".join([head, *body, "end_edit"]))
            else:
                anchor = lambda k: f"{k}:{line_hash(la[k - 1])}"  # noqa: E731
                if i1 == i2:
                    head = f"insert_after {anchor(i1)}" if i1 else f"insert_before {anchor(1)}"
                    out.append("\n".join([head, *body, "end"]))
                elif not body:
                    out.append(f"delete {anchor(i1 + 1)}..{anchor(i2)}")
                else:
                    out.append("\n".join([f"replace {anchor(i1 + 1)}..{anchor(i2)}", *body, "end"]))
        return "\n".join(out) + "\n"
    pieces = _pieces(a, b, a_text)
    if name == "str_replace":
        edits = []
        for i1, i2, j1, j2, c in pieces:
            lo, hi = max(0, i1 - c), min(len(a), i2 + c)
            edits.append({"old": "".join(a[lo:hi]), "new": "".join(a[lo:i1] + b[j1:j2] + a[i2:hi])})
        return json.dumps({"edits": edits})
    if name == "search_replace":
        blocks = []
        for i1, i2, j1, j2, c in pieces:
            lo, hi = max(0, i1 - c), min(len(a), i2 + c)
            # aider drops a SEARCH block's trailing blank line: end on a non-blank one.
            while hi < len(a) and hi > i2 and not a[hi - 1].strip():
                hi += 1
            while hi < len(a) and hi == i2 and i2 > i1 and not a[hi - 1].strip():
                hi += 1
            old, new = "".join(a[lo:hi]), "".join(a[lo:i1] + b[j1:j2] + a[i2:hi])
            blocks.append(f"{path}\n{F}\n<<<<<<< SEARCH\n{old}=======\n{new}>>>>>>> REPLACE\n{F}\n")
        return "\n".join(blocks)

    def hunk_lines(i1, i2, j1, j2, c, strip):
        lo, hi = max(0, i1 - c), min(len(a), i2 + c)
        s = (lambda x: x.rstrip("\n")) if strip else (lambda x: x)
        return ([" " + s(x) for x in a[lo:i1]] + ["-" + s(x) for x in a[i1:i2]]
                + ["+" + s(x) for x in b[j1:j2]] + [" " + s(x) for x in a[i2:hi]])

    if name == "udiff":
        out = [f"{F}diff\n--- {path}\n+++ {path}\n"]
        for p in pieces:
            lines = hunk_lines(*p, strip=False)
            lines = [x if x.endswith("\n") else x + "\n" for x in lines]
            out.append("@@ ... @@\n" + "".join(lines))
        return "".join(out) + F + "\n"
    if name == "apply_patch":
        out = ["*** Begin Patch", f"*** Update File: {path}"]
        for p in pieces:
            out.append("@@")
            out += hunk_lines(*p, strip=True)
        out.append("*** End Patch")
        return "\n".join(out) + "\n"
    raise ValueError(name)


class CorpusIsSolvable(unittest.TestCase):
    def test_every_case_in_every_format(self):
        for case in cases.load():
            for name, fmt in FORMATS.items():
                with self.subTest(case=case["id"], format=name):
                    answer = gold(name, case)
                    result = fmt.apply(case["path"], case["original"], answer)
                    self.assertEqual(result, case["expected"], answer[:2000])

    def test_prompts_render(self):
        for case in cases.load()[:3]:
            for fmt in FORMATS.values():
                p = formats.prompt(fmt, case["path"], case["original"], case["instruction"])
                self.assertIn(case["instruction"], p)


SRC = "def f():\n    return 1\n\n\ndef g():\n    return 1\n"


class StrReplace(unittest.TestCase):
    ap = staticmethod(formats.apply_str_replace)

    def test_unique(self):
        out = self.ap("m.py", SRC, json.dumps({"edits": [{"old": "def g():\n    return 1", "new": "def g():\n    return 2"}]}))
        self.assertEqual(out, SRC.replace("def g():\n    return 1", "def g():\n    return 2"))

    def test_ambiguous_names_the_count(self):
        with self.assertRaises(EditError) as e:
            self.ap("m.py", SRC, json.dumps({"old": "return 1", "new": "return 2"}))
        self.assertEqual(e.exception.kind, "ambiguous")
        self.assertIn("matches 2 times", e.exception.message)

    def test_replace_all(self):
        out = self.ap("m.py", SRC, json.dumps({"edits": [{"old": "return 1", "new": "return 2", "replace_all": True}]}))
        self.assertEqual(out.count("return 2"), 2)

    def test_no_match_and_overlap(self):
        with self.assertRaises(EditError) as e:
            self.ap("m.py", SRC, json.dumps({"old": "return 3", "new": "x"}))
        self.assertEqual(e.exception.kind, "no_match")
        with self.assertRaises(EditError) as e:
            self.ap("m.py", SRC, json.dumps({"edits": [{"old": "def f():\n", "new": "a"}, {"old": "f():\n    ret", "new": "b"}]}))
        self.assertEqual(e.exception.kind, "overlap")

    def test_fenced_json_and_bad_json(self):
        out = self.ap("m.py", SRC, F + 'json\n{"old": "def f", "new": "def h"}\n' + F)
        self.assertTrue(out.startswith("def h"))
        with self.assertRaises(EditError) as e:
            self.ap("m.py", SRC, "{not json}")
        self.assertEqual(e.exception.kind, "malformed")


class ApplyPatch(unittest.TestCase):
    ap = staticmethod(formats.apply_v4a)

    def patch(self, *body):
        return "\n".join(["*** Begin Patch", "*** Update File: m.py", *body, "*** End Patch"])

    def test_first_match_after_cursor_wins(self):
        out = self.ap("m.py", SRC, self.patch("@@", "-    return 1", "+    return 2"))
        self.assertEqual(out, SRC.replace("return 1", "return 2", 1))

    def test_change_context_narrows(self):
        out = self.ap("m.py", SRC, self.patch("@@ def g():", "-    return 1", "+    return 2"))
        self.assertEqual(out, "def f():\n    return 1\n\n\ndef g():\n    return 2\n")

    def test_context_lines_keep_original_whitespace(self):
        src = "a  \nb\nc\n"
        out = self.ap("m.py", src, self.patch("@@", " a", "-b", "+B", " c"))
        self.assertEqual(out, "a  \nB\nc\n")

    def test_crlf_is_preserved(self):
        out = self.ap("m.py", "a\r\nb\r\nc\r\n", self.patch("@@", " a", "-b", "+B", "+X", " c"))
        self.assertEqual(out, "a\r\nB\r\nX\r\nc\r\n")

    def test_pure_addition_goes_to_the_end(self):
        out = self.ap("m.py", "a\nb\n", self.patch("@@ a", "+new"))
        self.assertEqual(out, "a\nb\nnew\n")

    def test_unicode_punctuation_folds_when_matching(self):
        out = self.ap("m.py", "x = \u201chi\u201d\ny\n", self.patch("@@", '-x = "hi"', '+x = "ho"'))
        self.assertEqual(out, 'x = "ho"\ny\n')

    def test_parse_errors(self):
        for bad, frag in [
            ("hello", "first line"),
            ("*** Begin Patch\n*** Update File: m.py\n@@\n-x", "last line"),
            (self.patch("@@ def f():", "@@ def g():", "-    return 1", "+    return 2"), "Unexpected line"),
            (self.patch("@@", "-    return 9", "+    return 2"), "Failed to find expected lines"),
            ("*** Begin Patch\n*** Update File: other.py\n@@\n-a\n+b\n*** End Patch", "other.py"),
        ]:
            with self.subTest(frag=frag), self.assertRaises(EditError) as e:
                self.ap("m.py", SRC, bad)
            self.assertIn(frag, e.exception.message)

    def test_text_around_the_patch_is_ignored(self):
        out = self.ap("m.py", SRC, "Here:\n" + F + "\n" + self.patch("@@ def g():", "-    return 1", "+    return 2") + "\n" + F)
        self.assertTrue(out.endswith("return 2\n"))


class UnifiedDiff(unittest.TestCase):
    ap = staticmethod(formats.apply_udiff)

    def test_basic(self):
        d = F + "diff\n--- m.py\n+++ m.py\n@@ ... @@\n def g():\n-    return 1\n+    return 2\n" + F
        self.assertTrue(self.ap("m.py", SRC, d).endswith("def g():\n    return 2\n"))

    def test_aider_replaces_every_copy_of_a_repeated_hunk(self):
        src = "x = compute_value(1)\nprint(x)\n\nx = compute_value(1)\nprint(x)\n"
        d = "--- m.py\n+++ m.py\n@@ ... @@\n-x = compute_value(1)\n+x = compute_value(2)\n"
        self.assertEqual(self.ap("m.py", src, d).count("compute_value(2)"), 2)

    def test_no_match(self):
        with self.assertRaises(EditError) as e:
            self.ap("m.py", SRC, "--- m.py\n+++ m.py\n@@ ... @@\n-nothing like this line\n+x\n")
        self.assertEqual(e.exception.kind, "no_match")
        self.assertIn("UnifiedDiffNoMatch", e.exception.message)


class SearchReplace(unittest.TestCase):
    ap = staticmethod(formats.apply_search_replace)

    def block(self, old, new, fname="m.py"):
        return f"{fname}\n{F}python\n<<<<<<< SEARCH\n{old}=======\n{new}>>>>>>> REPLACE\n{F}\n"

    def test_first_occurrence(self):
        out = self.ap("m.py", SRC, self.block("    return 1\n", "    return 2\n"))
        self.assertEqual(out, SRC.replace("return 1", "return 2", 1))

    def test_missing_leading_whitespace(self):
        out = self.ap("m.py", "class A:\n    def f(self):\n        return 1\n", self.block("def f(self):\n    return 1\n", "def f(self):\n    return 2\n"))
        self.assertEqual(out, "class A:\n    def f(self):\n        return 2\n")

    def test_missing_filename_is_this_file(self):
        out = self.ap("m.py", SRC, f"<<<<<<< SEARCH\ndef f():\n=======\ndef h():\n>>>>>>> REPLACE\n")
        self.assertTrue(out.startswith("def h():"))

    def test_no_match_message(self):
        with self.assertRaises(EditError) as e:
            self.ap("m.py", SRC, self.block("def z():\n", "def y():\n"))
        self.assertIn("SearchReplaceNoExactMatch", e.exception.message)


class LineRange(unittest.TestCase):
    ap = staticmethod(formats.apply_line_range)

    def test_edits_refer_to_the_original_numbering(self):
        out = self.ap("m.py", "a\nb\nc\nd\n", "insert 0\nTOP\nend_edit\nedit 2:3\nB\nC\nX\nend_edit\nedit 4:4\nend_edit\n")
        self.assertEqual(out, "TOP\na\nB\nC\nX\n")

    def test_errors(self):
        for answer, kind in [("edit 3:9\nx\nend_edit", "out_of_range"), ("edit 1:2\nx\nend_edit\nedit 2:3\ny\nend_edit", "overlap"),
                             ("edit 1:1\nx", "malformed"), ("nothing", "malformed")]:
            with self.subTest(answer=answer), self.assertRaises(EditError) as e:
                self.ap("m.py", "a\nb\nc\n", answer)
            self.assertEqual(e.exception.kind, kind)

    def test_crlf_lines_keep_crlf(self):
        self.assertEqual(self.ap("m.bat", "a\r\nb\r\n", "edit 2:2\nB\nend_edit"), "a\r\nB\r\n")


class Hashline(unittest.TestCase):
    ap = staticmethod(formats.apply_hashline)
    src = "a\nb\nc\n"

    def anchor(self, k):
        return f"{k}:{line_hash(formats.split_lines(self.src)[k - 1])}"

    def test_ops(self):
        out = self.ap("m", self.src, f"replace {self.anchor(2)}\nB\nend\ninsert_after {self.anchor(3)}\nD\nend\ninsert_before {self.anchor(1)}\nZ\nend\n")
        self.assertEqual(out, "Z\na\nB\nc\nD\n")
        self.assertEqual(self.ap("m", self.src, f"delete {self.anchor(1)}..{self.anchor(2)}\n"), "c\n")

    def test_wrong_hash_is_rejected_with_the_real_anchors(self):
        wrong = "00" if line_hash("b") != "00" else "01"
        with self.assertRaises(EditError) as e:
            self.ap("m", self.src, f"replace 2:{wrong}\nB\nend\n")
        self.assertEqual(e.exception.kind, "anchor_mismatch")
        self.assertIn(self.anchor(2) + "|b", e.exception.message)

    def test_view(self):
        self.assertEqual(formats.hashline_view("m", "a\n"), f'<file path="m">\n1:{line_hash("a")}|a\n</file>')


class Whole(unittest.TestCase):
    def test_wrapper_and_fence(self):
        self.assertEqual(formats.apply_whole("m", "x\n", 'ok\n<file path="m">\nnew\n</file>\n'), "new\n")
        self.assertEqual(formats.apply_whole("m", "x\n", F + "\nnew\n" + F), "new\n")


class Grade(unittest.TestCase):
    def test_classes(self):
        self.assertEqual(formats.grade("a\nb\n", "a\nb\n"), "exact")
        self.assertEqual(formats.grade("a \r\nb\r\n", "a\nb\n"), "whitespace")
        self.assertEqual(formats.grade("a\nb\n", "a\nc\n"), "wrong_content")


if __name__ == "__main__":
    unittest.main()
