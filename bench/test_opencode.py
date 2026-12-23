"""Offline tests for bench/harbor/opencode.py, the OpenCode calibration arm.

    uv run --offline --no-project --with harbor==0.27.0 python -m unittest bench.test_opencode
"""

import json
import tempfile
import unittest
from pathlib import Path

from harbor.models.agent.context import AgentContext

from bench.harbor.opencode import BoardOpenCode

MODEL = "deepseek-ai/DeepSeek-V4.1-Flash"


def agent(logs: Path, **kwargs) -> BoardOpenCode:
    options = {"version": "2.2.6", "reasoning_effort": "high", "route_url": "https://api.deepinfra.com/v1/openai",
               "key_env": "DEEPSEEK_API_KEY", "context_window": 1048576, "max_output_tokens": 393216,
               "input_modalities": ["text", "image"], **kwargs}
    return BoardOpenCode(logs_dir=logs, model_name=f"deepseek/{MODEL}", **options)


class BoardConfig(unittest.TestCase):
    def test_the_boards_provider_definition_and_model_entry(self):
        a = agent(Path(tempfile.mkdtemp()))
        self.assertEqual(a._execution_model_name(), f"huggingface/{MODEL}")
        self.assertEqual(a._native_config(), {
            # hlb/wiring.py _opencode and OPENCODE_PROVIDER at the board's release, the base URL ours.
            "providers": {"huggingface": {
                "name": "Hugging Face", "package": "@opencode/ai/providers/openai-compatible", "env": ["HLB_OPENCODE_API_KEY"],
                "settings": {"baseURL": "https://api.deepinfra.com/v1/openai"},
                "models": {MODEL: {"settings": {"reasoningEffort": "high"},
                                   "limit": {"context": 1048576, "output": 393216},
                                   "capabilities": {"input": ["text", "image"]}}}}},
            "permissions": [{"action": "experimental_image_generate", "resource": "*", "effect": "deny"}],
            "websearch": False,
        })

    def test_no_effort_is_refused(self):
        with self.assertRaisesRegex(ValueError, "effort"):
            agent(Path(tempfile.mkdtemp()), reasoning_effort=None)._native_config()


class TokenRecount(unittest.TestCase):
    """OpenCode splits a call's completion into output and reasoning; the API's completion_tokens is their sum,
    and its prompt_tokens is input plus cache read (checked against DeepInfra's usage, 2026-12-22)."""

    def test_reasoning_counts_as_output_and_cache_reads_as_input(self):
        logs = Path(tempfile.mkdtemp())
        steps = [({"input": 7842, "output": 61, "reasoning": 12, "cache": {"read": 256, "write": 0}}),
                 ({"input": 124, "output": 41, "reasoning": 0, "cache": {"read": 8064, "write": 0}})]
        events = []
        for i, tokens in enumerate(steps):
            events += [{"type": "step_start", "timestamp": i, "sessionID": "s", "part": {"type": "step-start"}},
                       {"type": "text", "timestamp": i, "sessionID": "s", "part": {"type": "text", "text": "ok"}},
                       {"type": "step_finish", "timestamp": i, "sessionID": "s",
                        "part": {"type": "step-finish", "reason": "stop", "tokens": tokens, "cost": 0}}]
        (logs / BoardOpenCode._OUTPUT_FILENAME).write_text("".join(json.dumps(e) + "\n" for e in events))
        context = AgentContext()
        agent(logs).populate_context_post_run(context)
        self.assertEqual(context.n_input_tokens, 7842 + 256 + 124 + 8064)
        self.assertEqual(context.n_cache_tokens, 256 + 8064)
        self.assertEqual(context.n_output_tokens, 61 + 12 + 41)
        self.assertEqual((context.metadata["reasoning"], context.metadata["steps"]), (12, 2))


if __name__ == "__main__":
    unittest.main()
