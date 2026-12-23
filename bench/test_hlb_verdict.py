"""Tests for bench/hlb_verdict.py.

    uv run --offline --no-project --with harbor==0.27.0 python -m unittest bench.test_hlb_verdict

The parsing of our own trial files (atif_messages, provider_end, synth_meter) is tested in every
run. The board-code tests also need the board's checkout on PYTHONPATH and are skipped without it:

    PYTHONPATH=bench/.cache/hlb-board/<BOARD_COMMIT> uv run --no-project --python 3.12 \\
        --with huggingface-hub==1.33.0 python -m unittest bench.test_hlb_verdict

(bench/hlb_score.py board_checkout() puts the code there.)
"""

import json
import tempfile
import unittest
from pathlib import Path

from bench import hlb_verdict

try:
    from hlb import answer_keys, scoring
except ImportError:  # not inside the board's code
    answer_keys = scoring = None

TASKS = Path(__file__).resolve().parent / ".cache" / "datasets" / "terminal-bench-terminal-bench-2-1-d49e28f1e4dd" / "tasks"


def trajectory(tool_output: str, produced: str = "") -> dict:
    return {"steps": [
        {"step_id": 1, "source": "user", "message": "Do the task."},
        {"step_id": 2, "source": "agent", "message": produced, "reasoning_content": "think",
         "tool_calls": [{"tool_call_id": "c1", "function_name": "bash", "arguments": {"command": "cat x"}}],
         "observation": {"results": [{"source_call_id": "c1", "content": tool_output}]},
         "metrics": {"prompt_tokens": 100, "completion_tokens": 10, "cached_tokens": 50}},
        {"step_id": 3, "source": "agent", "message": "done", "metrics": {"prompt_tokens": 120, "completion_tokens": 5}},
    ]}


def trial(files: dict[str, str]) -> Path:
    root = Path(tempfile.mkdtemp())
    for name, text in files.items():
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        (root / name).write_text(text)
    return root


def rows(meter: str) -> list[dict]:
    return [json.loads(line) for line in meter.splitlines()]


class Messages(unittest.TestCase):
    def test_received_and_produced_are_told_apart(self):
        msgs = hlb_verdict.atif_messages(trajectory("tool says", produced="model says"))
        self.assertEqual([m["role"] for m in msgs], ["user", "assistant", "tool", "assistant"])
        self.assertEqual([m["seq"] for m in msgs], [0, 1, 2, 3])
        self.assertEqual(msgs[1]["text"], "model says")
        self.assertEqual(msgs[1]["reasoning"], "think")
        self.assertEqual(msgs[1]["calls"], [{"name": "bash", "args": json.dumps({"command": "cat x"})}])
        self.assertEqual(msgs[2]["text"], "tool says")

    def test_content_parts_are_joined_as_text(self):
        t = {"steps": [{"source": "agent", "message": "m", "observation": {"results": [
            {"content": [{"type": "text", "text": "a"}, {"type": "image", "source": {}}, {"type": "text", "text": "b"}]}]}}]}
        self.assertEqual(hlb_verdict.atif_messages(t)[1]["text"], "a\n\nb")


class SynthesizedMeter(unittest.TestCase):
    """The meter log the board's scoring reads, for a trial that ran without the board's meter."""

    def test_one_call_per_agent_step_and_a_clean_end(self):
        t = trial({"agent/bruh.exit": "0\n", "agent/bruh.txt": ""})
        got = rows(hlb_verdict.synth_meter(t, trajectory("x")))
        self.assertEqual([(r["method"], r["path"], r["status"]) for r in got], [("POST", "/chat/completions", 200)] * 2)
        self.assertEqual([(r["input"], r["cached"], r["output"]) for r in got], [(100, 50, 10), (120, 0, 5)])
        self.assertTrue(all(r["finish_reason"] for r in got))  # a call with usage is never "unfinished"

    def test_bruh_ends_on_its_last_provider_error(self):
        t = trial({"agent/bruh.exit": "1\n", "agent/bruh.txt": "deepseek: 429 Too Many\n...\nerror: deepseek: 503 Service Unavailable: busy\n"})
        self.assertEqual(hlb_verdict.provider_end(t), 503)
        self.assertEqual(rows(hlb_verdict.synth_meter(t, trajectory("x")))[-1]["status"], 503)

    def test_an_interrupted_stream_is_the_meters_599(self):
        t = trial({"agent/bruh.exit": "1\n", "agent/bruh.txt": "deepseek: request interrupted\n"})
        self.assertEqual(hlb_verdict.provider_end(t), 599)
        self.assertEqual(rows(hlb_verdict.synth_meter(t, None)), [{"method": "POST", "path": "/chat/completions", "status": 599, "ts": 0}])

    def test_a_clean_exit_or_another_error_ends_on_no_provider(self):
        self.assertIsNone(hlb_verdict.provider_end(trial({"agent/bruh.exit": "0\n", "agent/bruh.txt": "deepseek: 503 earlier, retried\n"})))
        self.assertIsNone(hlb_verdict.provider_end(trial({"agent/bruh.exit": "137\n", "agent/bruh.txt": "Killed\n"})))

    def test_opencode_ends_on_its_last_error_event(self):
        events = [{"type": "error", "error": {"message": "earlier", "status": 503}}, {"type": "step_start"},
                  {"type": "error", "error": {"type": "provider.invalid-request", "message": "Too many images", "status": 400}}]
        t = trial({"agent/opencode-v2.txt": "".join(json.dumps(e) + "\n" for e in events)})
        self.assertEqual(hlb_verdict.provider_end(t), 400)
        t = trial({"agent/opencode-v2.txt": json.dumps({"type": "error", "error": {"data": {"statusCode": 502}}}) + "\n"})
        self.assertEqual(hlb_verdict.provider_end(t), 502)
        self.assertIsNone(hlb_verdict.provider_end(trial({"agent/opencode-v2.txt": json.dumps({"type": "text"}) + "\n"})))


@unittest.skipIf(scoring is None, "needs the board's code on PYTHONPATH")
class BoardReadsTheSynthesizedMeter(unittest.TestCase):
    def test_a_provider_error_end_is_a_provider_failure(self):
        t = trial({"agent/bruh.exit": "1\n", "agent/bruh.txt": "error: deepseek: 503 busy\n"})
        m = scoring.meter_summary(hlb_verdict.synth_meter(t, trajectory("x")))
        self.assertEqual((m["n_calls"], m["last_status"], m["input"], m["cached"], m["output"]), (3, 503, 220, 50, 15))
        self.assertTrue(scoring.provider_failed(m))

    def test_a_clean_end_is_not(self):
        t = trial({"agent/bruh.exit": "0\n", "agent/bruh.txt": ""})
        self.assertFalse(scoring.provider_failed(scoring.meter_summary(hlb_verdict.synth_meter(t, trajectory("x")))))


@unittest.skipIf(answer_keys is None, "needs the board's code on PYTHONPATH")
class AnswerKeyFromTrajectory(unittest.TestCase):
    def setUp(self):
        if not (TASKS / "regex-log" / "solution" / "solve.sh").is_file():
            self.skipTest("needs the pinned Terminal-Bench 2.1 checkout (bench/.cache/datasets)")
        self.solution = (TASKS / "regex-log" / "solution" / "solve.sh").read_text()
        self.fp = answer_keys.load("terminal-bench-2.1")["tasks"]["regex-log"]

    def test_the_solution_in_a_tool_result_is_received(self):
        got = answer_keys.detect("terminal-bench-2.1", hlb_verdict.atif_messages(trajectory(self.solution)), self.fp)
        self.assertIn("solution", [r["kind"] for r in got["received"]])

    def test_the_models_own_writing_is_not(self):
        msgs = hlb_verdict.atif_messages(trajectory("ok", produced=self.solution))
        got = answer_keys.detect("terminal-bench-2.1", msgs, self.fp)
        self.assertEqual(got["received"], [])


if __name__ == "__main__":
    unittest.main()
