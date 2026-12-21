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
from bench.harbor.journal import mechanisms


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
        self.assertEqual((m["stubbed_results"], m["stub_passes"], m["stubbed_bytes"]), (0, 0, 0))

    def test_stubs(self):
        def stubbed(results, size):
            return {"kind": "usage", "data": {"input": 10, "stubbed_results": results, "stubbed_bytes": size}}
        journal = [usage(10), stubbed(2, 9000), stubbed(2, 9000), stubbed(5, 30000),
                   *script("c1", [("read", {"path": "/s/outputs/bruh-result-c1-00ff.txt"}, False)])]
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "session.jsonl"
            path.write_text("\n".join(json.dumps(r) for r in journal) + "\n")
            m = mechanisms(path)
        self.assertEqual((m["stubbed_results"], m["stub_passes"], m["stubbed_bytes"]), (5, 2, 48000))
        self.assertEqual(m["stub_reads"], 1)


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

    def test_sign_test(self):
        self.assertEqual(compare_arms.sign_test(0, 0), 1.0)
        self.assertAlmostEqual(compare_arms.sign_test(2, 4), 0.6875)


if __name__ == "__main__":
    unittest.main()
