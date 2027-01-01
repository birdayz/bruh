"""Offline tests for bench/hlb_score.py: it prices a trial exactly as the board does.

    uv run --offline --no-project --with harbor==0.27.0 python -m unittest bench.test_hlb_score
"""

import json
import subprocess
import tempfile
import threading
import tomllib
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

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

    def test_every_hlb_suite_has_a_price(self):
        suites = tomllib.loads((hlb_score.ROOT / "bench" / "tbench.toml").read_text())["suites"]
        for name, suite in suites.items():
            if name.startswith("hlb-"):
                with self.subTest(suite=name):
                    hlb_score.board_pricing(hlb_score.MODELS[suite["model"].split("/", 1)[1]])

    def test_board_rows_recompute_to_their_published_cost(self):
        _, price = hlb_score.board_pricing("deepseek-ai/DeepSeek-V4.1-Flash")
        for harness, _bench, task, served, inp, cached, out, published in BOARD_ROWS:
            with self.subTest(harness=harness, task=task, served=served):
                got = hlb_score.cost({"input": inp, "cache_read": cached, "output": out}, price)
                self.assertEqual(round(got, 6), published)


def row(task: str, outcome: str, review: bool = False) -> dict:
    return {"task": task, "outcome": outcome, "review": review}


class CellRate(unittest.TestCase):
    """The board's rate (scoring.cell): per task the share of passed scored attempts, at most three, the earliest
    first; the mean over tasks; infra never scored."""

    def test_per_task_mean_not_pooled(self):
        rows = [row("a", "pass"), row("a", "pass"), row("a", "fail"), row("b", "fail")]
        rate, n = hlb_score.task_rate(rows, "pass")
        self.assertEqual(n, 2)
        self.assertAlmostEqual(rate, (2 / 3 + 0) / 2)  # pooled would be 2/4

    def test_only_the_first_three_scored_attempts_count(self):
        rows = [row("a", "fail"), row("a", "infra"), row("a", "fail"), row("a", "fail"), row("a", "pass")]
        self.assertEqual(hlb_score.task_rate(rows, "pass"), (0.0, 1))

    def test_infra_is_not_scored_and_a_task_with_none_scored_drops_out(self):
        rows = [row("a", "pass"), row("a", "infra"), row("b", "infra"), row("c", "cancelled")]
        self.assertEqual(hlb_score.task_rate(rows, "pass"), (1.0, 1))
        self.assertEqual(hlb_score.task_rate([row("b", "infra")], "pass"), (None, 0))

    def test_a_flagged_pass_counts_as_told(self):
        rows = [row("a", "pass", review=True), row("a", "pass")]
        self.assertEqual(hlb_score.task_rate(rows, "pass"), (1.0, 1))
        self.assertEqual(hlb_score.task_rate(rows, "fail"), (0.5, 1))


class ArmChoice(unittest.TestCase):
    def trials(self, *arms: str) -> list:
        return [SimpleNamespace(arm=a) for a in arms]

    def test_bruh_by_default(self):
        self.assertEqual(hlb_score.pick_arm(self.trials("bruh", "claude-code"), None, Path("r")), "bruh")

    def test_a_runs_only_arm(self):
        self.assertEqual(hlb_score.pick_arm(self.trials("opencode-deepinfra"), None, Path("r")), "opencode-deepinfra")

    def test_the_arm_asked_for_or_exit(self):
        trials = self.trials("bruh-deepinfra", "opencode-deepinfra")
        self.assertEqual(hlb_score.pick_arm(trials, "opencode-deepinfra", Path("r")), "opencode-deepinfra")
        with self.assertRaisesRegex(SystemExit, "no trials of arm 'bruh'"):
            hlb_score.pick_arm(trials, None, Path("r"))
        with self.assertRaisesRegex(SystemExit, "no trials of arm 'x'"):
            hlb_score.pick_arm(trials, "x", Path("r"))


class BoardCheckout(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        src = self.tmp / "space"
        (src / "hlb").mkdir(parents=True)
        (src / "hlb" / "scoring.py").write_text("")
        git = ["git", "-C", str(src), "-c", "user.name=t", "-c", "user.email=t@t"]
        subprocess.run(git[:3] + ["init", "-q"], check=True)
        subprocess.run(git + ["add", "."], check=True)
        subprocess.run(git + ["commit", "-qm", "board"], check=True)
        sha = subprocess.run(git[:3] + ["rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
        patches = {"BOARD_REPO": f"file://{src}", "BOARD_COMMIT": sha, "BOARD_CODE": self.tmp / "cache" / sha}
        for name, value in patches.items():
            p = mock.patch.object(hlb_score, name, value)
            p.start()
            self.addCleanup(p.stop)

    def test_concurrent_first_checkouts_all_succeed(self):
        errors, paths = [], []

        def go():
            try:
                paths.append(hlb_score.board_checkout())
            except BaseException as e:  # noqa: BLE001 - a SystemExit or CalledProcessError is the failure
                errors.append(e)

        threads = [threading.Thread(target=go) for _ in range(8)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        self.assertEqual(errors, [])
        self.assertEqual(set(paths), {hlb_score.BOARD_CODE})
        self.assertEqual([p.name for p in (self.tmp / "cache").iterdir() if p.name.startswith(".checkout-")], [])

    def test_verdict_processes_share_one_checkout(self):
        inputs = [{"dir": f"/runs/r/job/{task}__{i}"} for task in ("a", "b", "c") for i in range(2)]
        with mock.patch.object(hlb_score, "board_checkout", return_value=Path("/board")) as checkout, \
                mock.patch.object(hlb_score, "_board_verdicts", side_effect=lambda code, chunk, *_: [{"code": str(code), **c} for c in chunk]):
            got = hlb_score.board_verdicts(inputs, scan=False, jobs=3)
        checkout.assert_called_once()
        self.assertEqual(sorted(r["dir"] for r in got), sorted(i["dir"] for i in inputs))
        self.assertEqual({r["code"] for r in got}, {"/board"})


class RunVerdicts(unittest.TestCase):
    def test_the_trials_load_trials_assigned_to_the_arm_are_judged(self):
        run = Path(tempfile.mkdtemp())
        trials = {"t1": {"BENCH_ARM": "bruh"}, "t2": {}, "t3": {"BENCH_ARM": "other"}}  # t2: an arm from agent_info only
        for tid, env in trials.items():
            (run / "job" / tid).mkdir(parents=True)
            (run / "job" / tid / "result.json").write_text(json.dumps({"id": tid, "config": {"agent": {"env": env}}}))
        with mock.patch.object(hlb_score, "board_verdicts", side_effect=lambda inputs, **_: [{"id": Path(i["dir"]).name} for i in inputs]):
            got = hlb_score.run_verdicts(run, "bruh", "deep-swe", {"t1", "t2"}, scan=False)
        self.assertEqual(sorted(got), ["t1", "t2"])


if __name__ == "__main__":
    unittest.main()
