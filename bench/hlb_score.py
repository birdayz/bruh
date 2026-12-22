#!/usr/bin/env python3
# /// script
# requires-python = ">=3.12"
# ///
"""Score bench/tbench.py runs the way the Hugging Face Harness Leaderboard does,
and place bruh among the board's published harnesses for the same model.

    uv run bench/hlb_score.py RUN_DIR [RUN_DIR ...] [--board index.json] [--arm ARM]

The board (harness-hub/harness-leaderboard, results/index.json): per benchmark,
the resolve rate over every scored trial (three attempts per task); the score is
the mean over Terminal-Bench 2.1 and DeepSWE; Overall, its default view, is
70% score and 30% cost, each relative to the best harness of that model and
effort: 0.7 * 100 * score / best + 0.3 * 100 * cheapest / cost per trial.
Cost is metered tokens at the board's price for the model, so a run here is
priced like a cell there, whichever provider served it. The board has one price
per model (hlb/config.py board_pricing): the cheapest list price among the
providers its pool admits, judged on a typical trial (PRICE_MIX). For
DeepSeek-V4.1-Flash that is CoreWeave's, not DeepInfra's. Infrastructure failures are not scored, as there.

A run with fewer tasks or attempts than the board's is still placed, but says
so: a subset is an estimate, not a cell. `--arm` scores another arm of the
same runs (default `bruh`; a run with exactly one arm scores that one), such as
an hlb-di-* run's calibration arm, `opencode-deepinfra`, against the board's
own OpenCode cells.
"""

from __future__ import annotations

import argparse
import json
import sys
import urllib.request
from collections import defaultdict
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from bench.tbench import load_trials  # noqa: E402

BOARD = "https://huggingface.co/buckets/harness-hub/harness-leaderboard/resolve/results/index.json"
# The board's pricing rule (hlb/config.py board_pricing, cheapest_price, trial_cost_at): every trial of
# a model is priced at one list price, whichever provider served it: that of the provider, among the
# ones its pool admits and prices (pool_providers), that makes a trial of this mix cheapest.
PRICE_MIX = {"input": 10_600_000, "cached_share": 0.99, "output": 156_000}
# USD per million tokens, the priced providers of each model's pool (hlb/data/models.json `pricing`,
# for the providers `equivalence` admits; zach-h100, also admitted, has no price).
POOL_PRICES = {
    "deepseek-ai/DeepSeek-V4.1-Flash": {
        "deepinfra": {"input": 0.2, "cached_input": 0.006, "output": 0.6},
        "novita": {"input": 0.3, "cached_input": 0.006, "output": 1.2},
        "coreweave": {"input": 0.13, "cached_input": 0.002, "output": 0.59},
    },
}
# The job's model without the vendor -> the board's model id: DeepSeek's own id, or DeepInfra's (hlb-di-*).
MODELS = {"deepseek-flash": "deepseek-ai/DeepSeek-V4.1-Flash",
          "deepseek-ai/DeepSeek-V4.1-Flash": "deepseek-ai/DeepSeek-V4.1-Flash"}
BENCHMARKS = {"hlb-tb21": "terminal-bench-2.1", "hlb-deepswe": "deep-swe"}
FULL = {"terminal-bench-2.1": 87, "deep-swe": 108}


def trial_cost_at(price: dict[str, float], mix: dict[str, float] = PRICE_MIX) -> float:
    cached = mix["input"] * mix["cached_share"]
    return ((mix["input"] - cached) * price["input"] + cached * price["cached_input"] + mix["output"] * price["output"]) / 1e6


def board_pricing(model: str) -> tuple[str, dict]:
    """The provider and price the board costs every trial of `model` at."""
    prices = POOL_PRICES[model]
    provider = min(prices, key=lambda p: trial_cost_at(prices[p]))
    return provider, {"model": model, "provider": provider, **prices[provider]}


def cost(tokens: dict[str, int], price: dict[str, float]) -> float:
    """As the board's scoring.cost_usd: input counts the whole prompt, cached input at its own rate."""
    cached = min(tokens.get("cache_read", 0), tokens.get("input", 0))
    fresh = tokens.get("input", 0) - cached
    return (fresh * price["input"] + cached * price["cached_input"] + tokens.get("output", 0) * price["output"]) / 1e6


def pick_arm(trials: list, wanted: str | None, run: Path) -> str:
    """The arm to score: the one asked for, else `bruh`, else a run's only arm."""
    arms = sorted({t.arm for t in trials})
    arm = wanted or ("bruh" if "bruh" in arms or len(arms) != 1 else arms[0])
    if arm not in arms:
        sys.exit(f"{run}: no trials of arm {arm!r}; it has {', '.join(arms) or 'none'} (--arm)")
    return arm


def ours(runs: list[Path], wanted: str | None = None) -> tuple[dict, str, str, str]:
    by_bench: dict[str, list] = defaultdict(list)
    model = effort = arm = None
    for run in runs:
        manifest = json.loads((run / "manifest.json").read_text())
        bench = BENCHMARKS.get(manifest["dataset"]["key"])
        if bench is None:
            sys.exit(f"{run}: dataset {manifest['dataset']['key']} is not one of the board's")
        model, effort = manifest["model"].split("/", 1)[1], manifest["effort"]
        trials = load_trials(run)
        arm = pick_arm(trials, wanted, run)
        by_bench[bench] += [t for t in trials if t.arm == arm]
    price = board_pricing(MODELS[model])[1]
    cells = {}
    for bench, trials in by_bench.items():
        scored = [t for t in trials if t.valid]
        tasks = {t.task for t in scored}
        costs = [cost(t.tokens, price) for t in scored if t.tokens]
        cells[bench] = {
            "rate": sum(t.solved for t in scored) / len(scored) if scored else None,
            "n_scored": len(scored), "n_infra": len(trials) - len(scored), "n_tasks": len(tasks),
            "cost_per_trial": sum(costs) / len(costs) if costs else None,
            "complete": len(tasks) >= FULL[bench],
        }
    return cells, price["model"], effort, arm


def price_note(model: str) -> str:
    provider, p = board_pricing(model)
    return f"{provider}'s list price, {p['input']} / {p['cached_input']} / {p['output']} USD per 1M input / cached / output"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("runs", nargs="+", type=Path)
    ap.add_argument("--board", help="a saved results/index.json (default: download the live one)")
    ap.add_argument("--arm", help="the arm to score (default: bruh, or a run's only arm)")
    args = ap.parse_args()
    cells, model, effort, label = ours(args.runs, args.arm)
    board = json.loads(Path(args.board).read_text() if args.board else urllib.request.urlopen(BOARD, timeout=60).read())
    benches = sorted(cells)
    for b in benches:
        c = cells[b]
        print("%-20s %5.1f%%  %d scored, %d infra, %d tasks, USD %.3f/trial%s" % (
            b, (c["rate"] or 0) * 100, c["n_scored"], c["n_infra"], c["n_tasks"], c["cost_per_trial"] or 0,
            "" if c["complete"] else "  (subset)"))
    if len(benches) == 2:
        rows = {s["harness"]: {"macro": s["macro"], "cost_per_trial": s["cost_per_trial"]}
                for s in board["setups"] if s["model"] == model and s["effort"] == effort}
    else:
        # One benchmark: compared with the board's cells of that benchmark only.
        bench = benches[0]
        rows = {s["harness"]: {"macro": s["rate"], "cost_per_trial": s["cost_per_trial"]}
                for s in board["cells"] if s["model"] == model and s["effort"] == effort and s["benchmark"] == bench}
        print(f"\nOne benchmark only: ranked against the board's {bench} cells.")
    rates = [c["rate"] for c in cells.values() if c["rate"] is not None]
    costs = [c["cost_per_trial"] for c in cells.values() if c["cost_per_trial"] is not None]
    # The board's own row for this harness stays beside ours, under its name.
    rows[f"{label} (here)"] = {"macro": sum(rates) / len(rates), "cost_per_trial": sum(costs) / len(costs)}
    best = max(r["macro"] for r in rows.values())
    cheap = min(r["cost_per_trial"] for r in rows.values())
    for r in rows.values():
        r["overall"] = 0.7 * 100 * r["macro"] / best + 0.3 * 100 * cheap / r["cost_per_trial"]
    complete = len(benches) == 2 and all(c["complete"] for c in cells.values())
    print(f"\nPriced as the board prices {model}: {price_note(model)}")
    print(f"\n{model} at {effort}, board release {board['release']} plus {label} "
          f"({'complete' if complete else 'ESTIMATE from a subset'}):")
    print("%3s %-26s %7s %7s %8s" % ("#", "harness", "overall", "score", "USD/trial"))
    for i, (h, r) in enumerate(sorted(rows.items(), key=lambda kv: -kv[1]["overall"]), 1):
        print("%3d %-26s %7.1f %6.1f%% %8.3f%s" % (i, h, r["overall"], r["macro"] * 100, r["cost_per_trial"],
                                                 "  <-" if h.endswith(" (here)") else ""))
    return 0


if __name__ == "__main__":
    sys.exit(main())
