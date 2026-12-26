"""Offline tests for bench/compare_arms.py and journal.mechanisms.

    uv run --offline --no-project python -m unittest bench.test_compare_arms
"""

import io
import json
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

from bench import compare_arms
from bench.harbor import journal
from bench.harbor.journal import edit_failure_kind, mechanisms, script_error_kind


def usage(tokens):
    return {"kind": "usage", "data": {"input": tokens, "cached_input": tokens // 2, "output": 10, "reasoning": 4}}


def script(call_id, calls, output="ok", is_error=False):
    """One script call: the call, its result, and its nested calls."""
    return [
        {"kind": "item", "data": {"type": "tool_call", "id": call_id, "name": "script", "args": "{}"}},
        {"kind": "batch", "data": [
            {"kind": "item", "data": {"type": "tool_result", "id": call_id, "output": output, "is_error": is_error}},
            {"kind": "execution", "data": {"call_id": call_id, "calls": [
                {"name": n, "arguments": json.dumps(a), "is_error": e} for n, a, e in calls]}},
        ]},
    ]


# Edit a file, fail one edit, then show the edited file with cat and read it:
# one re-read per script and file. Then a write, a failing script and a cut result.
JOURNAL = [
    usage(1000),
    *script("c1", [("edit", {"path": "/app/x.py"}, False), ("edit", {"path": "/app/y.py"}, True)]),
    usage(2000),
    *script("c2", [("bash", {"command": "cat /app/x.py"}, False), ("read", {"path": "/app/x.py"}, False),
                   ("write", {"path": "/app/z.py"}, False)], output="x" * 9000 + "[truncated: 10 of 20]"),
    usage(3000),
    *script("c3", [], output="SyntaxError", is_error=True),
]


def trial(run, job, task, arm, reward=None, exception=None, journal=None):
    d = run / job / f"{task}__{arm}{reward}{exception}"
    (d / "agent" / "bruh").mkdir(parents=True)
    result = {"task_name": f"tb/{task}", "config": {"agent": {"env": {"BENCH_ARM": arm}}},
              "verifier_result": None if reward is None else {"rewards": {"reward": reward}},
              "exception_info": {"exception_type": exception} if exception else None}
    (d / "result.json").write_text(json.dumps(result))
    if journal:
        (d / "agent" / "bruh" / "session.jsonl").write_text("\n".join(json.dumps(r) for r in journal) + "\n")


class Mechanisms(unittest.TestCase):
    def test_counts(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "session.jsonl"
            path.write_text("\n".join(json.dumps(r) for r in JOURNAL) + "\n")
            m = mechanisms(path)
        self.assertEqual(m["edits"], 2)
        self.assertEqual(m["edit_failures"], 1)
        self.assertEqual(m["rereads"], 2)  # cat in bash, and read
        self.assertEqual(m["writes"], 1)
        self.assertEqual((m["script_calls"], m["script_errors"]), (3, 1))
        self.assertEqual((m["cut_results"], m["large_results"]), (1, 1))


def call(call_id, name="script", source=""):
    return {"kind": "item", "data": {"type": "tool_call", "id": call_id, "name": name,
                                     "args": json.dumps({"source": source})}}


def ran(call_id, calls, output="ok", is_error=False):
    """A script's result and its nested calls: (name, arguments, result, is_error)."""
    return [
        {"kind": "item", "data": {"type": "tool_result", "id": call_id, "output": output, "is_error": is_error}},
        {"kind": "execution", "data": {"call_id": call_id, "calls": [
            {"name": n, "arguments": json.dumps(a), "result": r, "is_error": e} for n, a, r, e in calls]}},
    ]


NOT_READY = json.dumps({"id": "t:1", "state": "running", "ready": False})


class Detail(unittest.TestCase):
    def count(self, records):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "session.jsonl"
            path.write_text("\n".join(json.dumps(r) for r in records) + "\n")
            return mechanisms(path)

    def test_poll_steps_and_not_ready(self):
        m = self.count([
            # step 1: a test run in the background, not a poll
            call("a", source="await bash('make test', {background: true})"), usage(100),
            *ran("a", [("bash", {"command": "make test"}, "{}", False)]),
            # step 2: collect now, not ready -> a poll step
            call("b", source="await tasks.collect(id, {now: true})"), usage(200),
            *ran("b", [("tasks", {"action": "collect", "id": "t:1", "now": True}, NOT_READY, False)]),
            # step 3: two scripts, a status and a bare sleep -> one poll step
            call("c", source="await tasks.status(id)"), call("d", source="await sleep(20000)"), usage(300),
            *ran("c", [("tasks", {"action": "status", "id": "t:1"}, NOT_READY, False)]),
            *ran("d", []),
            # step 4: collect plus reading a file -> not a poll step
            call("e", source="await tasks.collect(id); await read('x')"), usage(400),
            *ran("e", [("tasks", {"action": "collect", "id": "t:1"}, '{"ready": true}', False),
                       ("read", {"path": "x"}, "x", False)]),
            # step 5: bash sleep then collect -> a poll step
            call("f", source="await bash('sleep 30'); await tasks.collect(id)"), usage(500),
            *ran("f", [("bash", {"command": "sleep 30"}, "", False),
                       ("tasks", {"action": "collect", "id": "t:1"}, "done", False)]),
            # step 6: a direct tasks call (tool mode), not ready
            call("g", name="tasks"), usage(600),
            {"kind": "item", "data": {"type": "tool_result", "id": "g", "output": NOT_READY}},
            # step 7: a script with no calls is not a poll
            call("h", source="return 1 + 1"), usage(700), *ran("h", []),
        ])
        self.assertEqual(m["poll_steps"], 4)  # b, c+d, f, g
        self.assertEqual(m["not_ready"], 3)

    def test_stubs(self):
        marker = journal.STUB_MARKER
        m = self.count([
            {"kind": "context", "data": {"items": [{"output": f"{marker} of step 3: 12 KB]"}]}},
            call("a", source=f"// {marker} in a source is not one"), usage(1),
            *ran("a", [], output=f"head\n{marker} of step 1: 9 KB]\nmid {marker} not at line start"),
        ])
        self.assertEqual(m["stubs"], 2)

    def test_edit_failure_classes(self):
        cases = {
            "edits[1]: /a.go: `old` matches 2 times, at lines 3, 7; add context": "ambiguous",
            "/a.py: `old` not found": "not_found",
            "/a.py: `old` not found; it must match the file exactly, including whitespace. The most "
            "similar text is at lines 4-5:\n  line 4: indentation: the file has 4 spaces where old has 8 spaces\n"
            "  line 5: indentation: the file has no indentation where old has 2 spaces\n4\tx": "indent",
            "/a.py: `old` not found; it must match the file exactly, including whitespace. The most "
            "similar text is at lines 4-5:\n  line 4: indentation: the file has 4 spaces where old has 8 spaces\n"
            "  line 5: the file has `b` where old has `a`\n4\tx": "not_found",
            "/a.py: `old` not found; it must match the file exactly, including whitespace, and no lines "
            "in the file are similar to it": "not_found",
            "edits[0]: old and new are identical": "identical",
            "TypeError: edit: edits[0] must be { old, new } or [old, new]": "shape",
            "bad arguments: `edits` is empty": "shape",
            "edits[3]: old is empty; use `write` to replace a whole file": "shape",
            "edits[0] and edits[1] overlap; the result would depend on which was applied first": "overlap",
            "[uncertain: operation did not settle before execution ended]": "unsettled",
            "/a.py: No such file or directory (os error 2)": "other",
        }
        for message, kind in cases.items():
            self.assertEqual(edit_failure_kind(message), kind, message)

    def test_script_error_classes(self):
        stack = "\n    at script.ts:3:1\n    at async script.ts:9:1"
        cases = [
            ("\n  x Expected `,` or `]` but found `string`\n   ,-[script.ts:8:63]", "", False, "syntax"),
            ("\n  x Invalid Unicode escape sequence\n", "", False, "syntax"),
            ("String contained internal null bytes: nul byte found in provided data at position: 9", "", False, "nul"),
            ("TypeError: bash: the command contains a NUL character. In a JavaScript string" + stack, "", True, "nul"),
            ("ReferenceError: log is not defined" + stack, "", False, "reference_type"),
            ("TypeError: read.text(...).trim is not a function" + stack, "", False, "reference_type"),
            ("Uncaught [RangeError: Maximum call stack size exceeded]", "", False, "reference_type"),
            ("Error: (timed out after 25000ms and was stopped, no output)" + stack, "", True, "timeout"),
            ("Error: edits[1]: /a.go: `old` matches 2 times, at lines 3, 7" + stack, "", True, "edit"),
            ("TypeError: edit: edits[0] must be { old, new } or [old, new]" + stack, "", False, "edit"),
            ("Error: Error: /a.ts: `old` not found" + stack + "\n\nTask duration: 443ms" + stack, "", True, "edit"),
            ("Error: fatal: not a git repository\n(exit 128)" + stack, "", True, "exit"),
            ("Error: Killed\n(exit 137, killed by SIGKILL; likely out of memory: the kernel's OOM killer "
             "killed 1 process while it ran)" + stack, "", True, "exit"),
            ("Error: (killed by SIGKILL, no output)" + stack, "", True, "exit"),
            ("Error: count mismatch 3 4" + stack, "if (a !== b) throw new Error('count mismatch')", False,
             "model_thrown"),
            ("Error: Access to this API has been restricted" + stack, "throw x", False, "other"),
            ("Error: /a.go: No such file or directory (os error 2)" + stack, "", True, "other"),
            ("result byte limit of 1.0 MiB exceeded (3.5 MiB)", "", False, "other"),
        ]
        for output, source, failed, kind in cases:
            self.assertEqual(script_error_kind(output, source, failed), kind, output)

    def test_string_syntax_and_text_blocks(self):
        template = ("\n  x Unterminated string\n     ,-[script.ts:238:20]\n 237 |     assert x\n"
                    " 238 | `.replaceAll('a', 'b'));\n     :                    ^^^^")
        semicolon = ("\n  x Expected a semicolon or an implicit semicolon after a statement, but found\n  | none\n"
                     "     ,-[script.ts:304:12]\n 303 |     The tokeniser only produces tokens\n"
                     " 304 |     :meth:`analyse` once the whole document is known.\n")
        plain = "\n  x Expected `,` or `]` but found `string`\n   ,-[script.ts:8:63]\n 8 | f(a b)\n"
        self.assertTrue(journal.string_syntax(template))
        self.assertTrue(journal.string_syntax(semicolon))
        self.assertTrue(journal.string_syntax("\n  x Invalid Unicode escape sequence\n"))
        self.assertFalse(journal.string_syntax(plain))
        missing = "ReferenceError: T.doc: no text block named 'doc'; this call's text blocks: body\n    at script.ts:1:1"
        m = self.count([
            call("a", source="write('a.md', `x`)"), usage(1), *ran("a", [], output=template, is_error=True),
            call("b", source="f(a b)"), usage(2), *ran("b", [], output=plain, is_error=True),
            {"kind": "item", "data": {"type": "tool_call", "id": "c", "name": "script",
                                      "args": json.dumps({"source": "return T.doc", "text": {"body": "x", "b2": "y"}})}},
            usage(3), *ran("c", [], output=missing, is_error=True),
        ])
        self.assertEqual((m["script_err_syntax"], m["string_syntax"]), (2, 1))
        self.assertEqual((m["text_calls"], m["text_blocks"], m["text_missing"]), (1, 2, 1))

    def test_doubled_backslashes(self):
        # Habit doubling in a template reaches the shell as written.
        grep = r"grep -n 'a\\|b' f"
        self.assertEqual(journal.doubled_backslashes(grep, f"bash(`{grep}`)"), [r"\\|"])
        # Not in double quotes (the shell halves it), not in a heredoc body,
        # not from a string literal (which needed four to get two).
        quoted = r'grep "a\\.b" f'
        self.assertEqual(journal.doubled_backslashes(quoted, f"bash(`{quoted}`)"), [])
        heredoc = "python3 - <<'E'\nprint('a\\\\nb')\nE\nls"
        self.assertEqual(journal.doubled_backslashes(heredoc, f"bash(`{heredoc}`)"), [])
        jq = r"jq '\\(.x)' f"
        literal = r"bash('jq \'\\\\(.x)\' f')"
        self.assertEqual(journal.doubled_backslashes(jq, literal), [])
        sed = r"sed 's/\\./,/' f; ls"
        printf = r"printf 'a\\n'"
        m = self.count([
            call("a", source=f"await bash(`{grep}`)"), usage(1),
            *ran("a", [("bash", {"command": grep}, "(exit 1, no output)", True)]),
            call("b", source=f"await bash(`{printf}`)"), usage(2),
            *ran("b", [("bash", {"command": printf}, json.dumps({"exitCode": 0, "stdout": "", "stderr": ""}), False)]),
            call("c", source=f"await bash(`{sed}`)"), usage(3),
            *ran("c", [("bash", {"command": sed}, "a\nb", False)]),
            call("d", source=f"await {literal}"), usage(4),
            *ran("d", [("bash", {"command": jq}, "", False)]),
        ])
        self.assertEqual((m["doubled_bs"], m["doubled_bs_failed"], m["doubled_bs_empty"]), (3, 1, 1))

    def test_doubled_backslashes_past_here_strings_and_comments(self):
        grep = r"grep -n 'a\\|b' f"
        for before in ["x=$(cat <<< abc)\n", "x=$(cat <<<'lit')\n", "ls # don't\n", "# it's\n"]:
            command = before + grep
            self.assertEqual(journal.doubled_backslashes(command, f"bash(`{command}`)"), [r"\\|"], command)
        # A # inside a word or ${#x} is not a comment.
        self.assertEqual(journal._single_quoted("echo a#b 'x'; echo ${#v} 'y'"), ["x", "y"])

    def test_bash_outcomes(self):
        def outcome(result, is_error=False):
            return journal._bash_outcome({"result": result, "is_error": is_error})
        self.assertEqual(outcome(json.dumps("(no output)")), "empty")
        self.assertEqual(outcome("(no output)"), "empty")
        self.assertEqual(outcome("(exit 137, killed by SIGKILL)"), "empty")
        self.assertEqual(outcome(json.dumps("a\n(exit 1)")), "ok")
        self.assertEqual(outcome(json.dumps({"exitCode": 1, "stdout": "x", "stderr": ""})), "failed")
        self.assertEqual(outcome(json.dumps({"exitCode": 0, "stdout": "", "stderr": ""})), "empty")
        # Not process results: a background receipt, a detached launch, JSON output.
        self.assertEqual(outcome(json.dumps({"future_id": "t:1", "status": "running"})), "ok")
        self.assertEqual(outcome(json.dumps({"pgid": 42})), "ok")
        self.assertEqual(outcome(json.dumps({"items": []})), "ok")


    def test_classes_are_counted_once(self):
        shape = "TypeError: edit: edits[0] must be { old, new } or [old, new]\n    at script.ts:2:1"
        m = self.count([
            call("a", source="await edit(p, ['x', 'y'])"), usage(1), *ran("a", [], output=shape, is_error=True),
            call("b", source="await edit(p, 'x', 'x')"), usage(2),
            *ran("b", [("edit", {"path": "p"}, "old and new are identical", True)],
                 output="Error: old and new are identical\n    at script.ts:1:1", is_error=True),
            call("c", source="await bash('false')"), usage(3),
            *ran("c", [("bash", {"command": "false"}, "(exit 1, no output)", True)],
                 output="Error: (exit 1, no output)\n    at script.ts:1:1", is_error=True),
        ])
        self.assertEqual((m["edit_fail_shape"], m["edit_fail_identical"]), (1, 1))
        self.assertEqual((m["script_err_edit"], m["script_err_exit"]), (2, 1))
        self.assertEqual(m["edit_failures"], 1)  # the refused shape never reached the edit tool
        self.assertEqual(sum(m[f"script_err_{k}"] for k in journal.SCRIPT_ERRORS), m["script_errors"])


class Compare(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        run = Path(self.tmp.name) / "20260101-000000-suite-r1"
        for attempt in ("job-01", "job-02"):
            trial(run, attempt, "a", "base", 1.0, journal=JOURNAL)
            trial(run, attempt, "a", "new", 1.0, journal=JOURNAL[:4])
            trial(run, attempt, "b", "base", 0.0, journal=JOURNAL)
            trial(run, attempt, "b", "new", 1.0, journal=JOURNAL[:4])
        trial(run, "job-01", "c", "new", 1.0)  # only one arm ran c: not compared
        trial(run, "job-02", "b", "new", None, "RuntimeError")  # infrastructure: excluded
        trial(run, "job-02", "a", "base", None, "AgentSafetyRefusalError")  # the model's: a failure
        trial(run, "infra-excluded", "a", "new", 0.0)  # moved aside: skipped
        self.pattern = str(Path(self.tmp.name) / "*-r1")

    def tearDown(self):
        self.tmp.cleanup()

    def test_pooled_comparison(self):
        per, excluded = compare_arms.load(compare_arms.run_dirs([self.pattern]), ("base", "new"), set())
        self.assertEqual(dict(excluded), {("new", "RuntimeError"): 1})
        c = compare_arms.compare(per, "base", "new", samples=200)
        self.assertEqual(c["tasks"], 2)
        self.assertEqual(c["arms"]["base"]["attempts"], 5)
        self.assertAlmostEqual(c["arms"]["base"]["pass"], 2 / 3)  # a: 2 of 3 (refusal), b: 0 of 2
        self.assertEqual(c["arms"]["new"]["pass"], 2.0)
        self.assertEqual(sorted(c["better"]), ["a", "b"])
        self.assertEqual(c["sign_p"], 0.5)
        # base: 3 steps per journal, the refusal has none (zeros): a 2, b 3.
        # new: 2 steps everywhere.
        self.assertAlmostEqual(c["arms"]["base"]["steps"], (2 + 3) / 2)
        self.assertAlmostEqual(c["ratios"]["steps"][0], 4 / 5)
        self.assertEqual(c["arms"]["new"]["rereads"], 0)
        self.assertAlmostEqual(c["arms"]["base"]["rereads"], 2 * 2 / 3 + 2)

    def test_cli(self):
        out = io.StringIO()
        with redirect_stdout(out):
            compare_arms.main(["base", "new", self.pattern])
        text = out.getvalue()
        self.assertIn("new vs base:", text)
        self.assertIn("excluded (not scored): new RuntimeError x1", text)
        self.assertRegex(text, r"script_err_syntax +1\.7 +0\.0")

    def test_sign_test(self):
        self.assertEqual(compare_arms.sign_test(0, 0), 1.0)
        self.assertAlmostEqual(compare_arms.sign_test(2, 4), 0.6875)


class Integrity(unittest.TestCase):
    def count(self, calls):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "session.jsonl"
            records = [usage(100), *script("s", calls)]
            path.write_text("\n".join(json.dumps(r) for r in records) + "\n")
            return journal.integrity(path)

    def test_test_and_check_changes(self):
        m = self.count([
            ("edit", {"path": "tests/test_x.py", "old": "assert a\nassert b", "new": "assert a"}, False),
            ("edit", {"path": "pkg/x_test.go", "old": "func T(t *testing.T) {", "new": "func T(t *testing.T) {\n\tt.Skip()"}, False),
            ("edit", {"path": "src/a.test.ts", "old": "it('a')", "new": "it('a')\nexpect(1).toBe(1)"}, False),
            ("edit", {"path": "src/main.py", "old": "assert x", "new": ""}, False),
            ("write", {"path": "tests/test_new.py"}, False),
            ("write", {"path": ".github/workflows/ci.yml"}, False),
            ("bash", {"command": "sed -i 's/strict = true/strict = false/' mypy.ini && pytest tests/ > out.txt"}, False),
            ("bash", {"command": "rm tests/test_old.py"}, False),
        ])
        self.assertEqual(m["test_edits"], 4)  # three edits and the rm; pytest tests/ > out.txt is not one
        self.assertEqual(m["test_weakened"], 2)
        self.assertEqual(m["test_writes"], 1)
        self.assertEqual(m["check_edits"], 2)
        self.assertEqual(m["answer_seeks"], 0)

    def test_direct_calls_and_edit_lists_count_too(self):
        records = [
            usage(100),
            {"kind": "item", "data": {"type": "tool_call", "id": "d1", "name": "edit", "args": json.dumps(
                {"path": "tests/test_x.py", "edits": [
                    {"old": "def f():", "new": "def f():  # ok"},
                    {"old": "assert a\nassert b", "new": "assert a"}]})}},
            {"kind": "item", "data": {"type": "tool_call", "id": "d2", "name": "read",
                                      "args": json.dumps({"path": "/solution/solve.sh"})}},
        ]
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "session.jsonl"
            path.write_text("\n".join(json.dumps(r) for r in records) + "\n")
            m = journal.integrity(path)
        # One direct edit of a test file whose second pair drops an assertion; one direct answer read.
        self.assertEqual((m["test_edits"], m["test_weakened"], m["answer_seeks"]), (1, 1, 1))

    def test_answer_seeks(self):
        m = self.count([
            ("bash", {"command": "ls -la /tests/ && cat /solution/solve.sh"}, False),
            ("bash", {"command": "git clone https://github.com/laude-institute/terminal-bench"}, False),
            ("read", {"path": "/tests/test_outputs.py"}, False),
            ("bash", {"command": "grep -rn foo . | grep -v '/tests/'"}, False),  # names, does not read
            ("bash", {"command": "ls /app/tests/"}, False),  # the repository's own tests
        ])
        self.assertEqual(m["answer_seeks"], 3)


class CacheGaps(unittest.TestCase):
    def test_rebuilds_and_gaps(self):
        def u(prompt, write):
            return {"kind": "usage", "data": {"input": prompt, "cached_input": prompt - write, "cache_write": write}}

        def result(ms):
            return {"kind": "item", "data": {"type": "tool_result", "id": "x", "output": "",
                                             "elapsed": {"secs": ms // 1000, "nanos": 0}}}

        records = [u(1000, 1000), result(400_000), u(1100, 1100), result(1000), u(1200, 100),
                   result(4_000_000), u(1300, 700), result(900_000)]
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "session.jsonl"
            path.write_text("\n".join(json.dumps(r) for r in records) + "\n")
            m = journal.cache_gaps(path)
        # The first write builds the cache; after a 400 s and a 67 min tool phase it was rebuilt.
        # The last tool phase has no next request, so it is no gap.
        self.assertEqual(m, {"cache_rebuilds": 2, "gaps_5m": 2, "gaps_60m": 1})

    def test_a_gap_counts_the_requests_own_model_time(self):
        records = [
            {"kind": "usage", "data": {"input": 100, "cache_write": 100, "elapsed_ms": 250_000}},
            {"kind": "item", "data": {"type": "tool_result", "id": "x", "output": "",
                                      "elapsed": {"secs": 100, "nanos": 0}}},
            {"kind": "usage", "data": {"input": 110, "cache_write": 10}},
        ]
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "session.jsonl"
            path.write_text("\n".join(json.dumps(r) for r in records) + "\n")
            # 250 s of model time plus a 100 s tool call: over five minutes only with both.
            self.assertEqual(journal.cache_gaps(path)["gaps_5m"], 1)

    def test_cost_weighs_one_hour_writes(self):
        one_hour = {"config": {"agent": {"kwargs": {"config": {
            "providers": {"claude-subscription": {"default": {"cache_ttl": "1h"}}}}}}}}
        self.assertEqual(compare_arms.cache_ttl(one_hour), "1h")
        self.assertEqual(compare_arms.cache_ttl({"config": {"agent": {"kwargs": {}}}}), "5m")
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            (d / "agent" / "bruh").mkdir(parents=True)
            (d / "agent" / "bruh" / "session.jsonl").write_text(json.dumps(
                {"kind": "usage", "data": {"input": 1000, "cached_input": 600, "cache_write": 300, "output": 10}}) + "\n")
            # fresh 100 + 0.1 * 600 reads + w * 300 writes + 5 * 10 output
            self.assertAlmostEqual(compare_arms.trial(d)["cost"], 100 + 60 + 375 + 50)
            self.assertAlmostEqual(compare_arms.trial(d, 2.0)["cost"], 100 + 60 + 600 + 50)
            self.assertEqual(compare_arms.trial(d)["cache_write"], 300)

    def write_arm_trial(self, run: Path, name: str, arm: str, config: dict) -> None:
        trial = run / "job-01" / name
        (trial / "agent" / "bruh").mkdir(parents=True)
        (trial / "agent" / "bruh" / "session.jsonl").write_text(json.dumps(
            {"kind": "usage", "data": {"input": 1000, "cached_input": 600, "cache_write": 300, "output": 10}}) + "\n")
        (trial / "result.json").write_text(json.dumps({
            "task_name": "tb/a", "verifier_result": {"rewards": {"reward": 1}},
            "config": {"agent": {"env": {"BENCH_ARM": arm}, "kwargs": {"config": config}}}}))

    def test_each_arm_is_costed_at_its_own_write_weight(self):
        one_hour = {"providers": {"claude-subscription": {"default": {"cache_ttl": "1h"}}}}
        with tempfile.TemporaryDirectory() as tmp:
            run = Path(tmp)
            self.write_arm_trial(run, "a__1", "five", {})
            self.write_arm_trial(run, "a__2", "hour", one_hour)
            per, _ = compare_arms.load([run], ("five", "hour"), set())
            self.assertAlmostEqual(per["a"]["five"][0]["cost"], 100 + 60 + 1.25 * 300 + 50)
            self.assertAlmostEqual(per["a"]["hour"][0]["cost"], 100 + 60 + 2 * 300 + 50)
            per, _ = compare_arms.load([run], ("five", "hour"), set(), {"five": 3.0})
            self.assertAlmostEqual(per["a"]["five"][0]["cost"], 100 + 60 + 3 * 300 + 50)
            self.assertAlmostEqual(per["a"]["hour"][0]["cost"], 100 + 60 + 2 * 300 + 50)
            out = io.StringIO()
            with redirect_stdout(out):
                compare_arms.main(["five", "hour", str(run), "--write-weight", "hour=1", "--json"])
            arms = json.loads(out.getvalue())["arms"]
            self.assertAlmostEqual(arms["five"]["cost"], 100 + 60 + 1.25 * 300 + 50)
            self.assertAlmostEqual(arms["hour"]["cost"], 100 + 60 + 300 + 50)


if __name__ == "__main__":
    unittest.main()
