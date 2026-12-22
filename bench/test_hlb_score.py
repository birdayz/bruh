"""Offline tests for bench/hlb_score.py: it prices a trial exactly as the board does.

    uv run --offline --no-project --with harbor==0.27.0 python -m unittest bench.test_hlb_score
"""

import unittest

from bench import hlb_score

# Rows of the board's published trials.csv (results/<harness>/DeepSeek-V4.1-Flash_high/<benchmark>/,
# release 0.1.21): its token columns and the cost_usd it computed. Served by DeepInfra or Novita,
# priced the same way.
BOARD_ROWS = [
    ("claude-code", "deep-swe", "httpx-streaming-json-iteration", "deepinfra", 2813815, 2685056, 39224, 0.045251),
    ("claude-code", "deep-swe", "query-persist-restored-query-state", "deepinfra", 11177408, 10907776, 86834, 0.1081),
    ("claude-code", "deep-swe", "dynamodb-toolbox-lazy-recursive-schemas", "novita", 56798554, 52548480, 181067, 0.764436),
    ("codex", "deep-swe", "anko-typed-variable-bindings", "deepinfra", 7554362, 7484288, 58355, 0.058508),
    ("codex", "deep-swe", "scriggo-method-declarations", "deepinfra", 63411045, 62796160, 293046, 0.378425),
    ("opencode", "terminal-bench-2.1", "distribution-search", "deepinfra", 66982, 64256, 15700, 0.009746),
    ("opencode", "terminal-bench-2.1", "torch-pipeline-parallelism", "deepinfra", 2175095, 2125824, 58210, 0.045001),
    ("opencode", "terminal-bench-2.1", "make-mips-interpreter", "novita", 16924397, 16698368, 144704, 0.148156),
]


class BoardPricing(unittest.TestCase):
    def test_one_price_per_model_the_pools_cheapest(self):
        provider, price = hlb_score.board_pricing("deepseek-ai/DeepSeek-V4.1-Flash")
        self.assertEqual(provider, "coreweave")
        self.assertEqual((price["input"], price["cached_input"], price["output"]), (0.13, 0.002, 0.59))
        # Both job model ids reach it: DeepSeek's own and DeepInfra's.
        self.assertEqual({hlb_score.MODELS[m] for m in ("deepseek-flash", "deepseek-ai/DeepSeek-V4.1-Flash")},
                         {"deepseek-ai/DeepSeek-V4.1-Flash"})

    def test_board_rows_recompute_to_their_published_cost(self):
        _, price = hlb_score.board_pricing("deepseek-ai/DeepSeek-V4.1-Flash")
        for harness, _bench, task, served, inp, cached, out, published in BOARD_ROWS:
            with self.subTest(harness=harness, task=task, served=served):
                got = hlb_score.cost({"input": inp, "cache_read": cached, "output": out}, price)
                self.assertEqual(round(got, 6), published)


if __name__ == "__main__":
    unittest.main()
