"""Offline tests for bench/hlb_verdict.py, run inside the board's pinned code:

    PYTHONPATH=bench/.cache/hlb-board/<BOARD_COMMIT> uv run --no-project --python 3.12 \\
        --with huggingface-hub==1.33.0 python -m unittest bench.test_hlb_verdict

(bench/hlb_score.py board_checkout() puts the code there.) Skipped without it.
"""

import json
import tempfile
import unittest
from pathlib import Path

try:
    from hlb import answer_keys, scoring

    from bench import hlb_verdict
except ImportError:  # not inside the board's code
    hlb_verdict = None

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


@unittest.skipIf(hlb_verdict is None, "needs the board's code on PYTHONPATH")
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


@unittest.skipIf(hlb_verdict is None, "needs the board's code on PYTHONPATH")
class SynthesizedMeter(unittest.TestCase):
    def trial(self, files: dict[str, str]) -> Path:
        root = Path(tempfile.mkdtemp())
        for name, text in files.items():
            (root / name).parent.mkdir(parents=True, exist_ok=True)
            (root / name).write_text(text)
        return root

    def test_one_call_per_agent_step_and_a_clean_end(self):
        t = self.trial({"agent/bruh.exit": "0\n", "agent/bruh.txt": ""})
        m = scoring.meter_summary(hlb_verdict.synth_meter(t, trajectory("x")))
        self.assertEqual((m["n_calls"], m["last_status"], m["input"], m["cached"], m["output"]), (2, 200, 220, 50, 15))
        self.assertFalse(scoring.provider_failed(m))

    def test_a_run_that_ended_on_a_provider_error_ends_on_its_status(self):
        t = self.trial({"agent/bruh.exit": "1\n", "agent/bruh.txt": "...\nerror: deepseek: 503 Service Unavailable: busy\n"})
        m = scoring.meter_summary(hlb_verdict.synth_meter(t, trajectory("x")))
        self.assertEqual(m["last_status"], 503)
        self.assertTrue(scoring.provider_failed(m))
        t = self.trial({"agent/bruh.exit": "1\n", "agent/bruh.txt": "deepseek: request interrupted\n"})
        self.assertEqual(scoring.meter_summary(hlb_verdict.synth_meter(t, None))["last_status"], 599)

    def test_opencode_ends_on_its_last_error_event(self):
        event = {"type": "error", "error": {"type": "provider.invalid-request", "message": "Too many images", "status": 400}}
        t = self.trial({"agent/opencode-v2.txt": json.dumps({"type": "step_start"}) + "\n" + json.dumps(event) + "\n"})
        m = scoring.meter_summary(hlb_verdict.synth_meter(t, trajectory("x")))
        self.assertEqual(m["last_status"], 400)
        self.assertFalse(scoring.provider_failed(m))


if __name__ == "__main__":
    unittest.main()
