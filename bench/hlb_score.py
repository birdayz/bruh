#!/usr/bin/env python3
# /// script
# requires-python = ">=3.12"
# ///
"""Score bench/tbench.py runs the way the Hugging Face Harness Leaderboard does,
and place bruh among the board's published harnesses for the same model.

    uv run bench/hlb_score.py RUN_DIR [RUN_DIR ...] [--board index.json] [--arm ARM]

The board (harness-hub/harness-leaderboard, results/index.json): per benchmark,
the mean over tasks of each task's pass share (at most three scored attempts,
see below); the score is
the mean over Terminal-Bench 2.1 and DeepSWE; Overall, its default view, is
70% score and 30% cost, each relative to the best harness of that model and
effort: 0.7 * 100 * score / best + 0.3 * 100 * cheapest / cost per trial.
Cost is metered tokens at the board's price for the model, so a run here is
priced like a cell there, whichever provider served it. The board has one price
per model (hlb/config.py board_pricing): the cheapest list price among the
providers its pool admits, judged on a typical trial (PRICE_MIX). For
DeepSeek-V4.1-Flash that is CoreWeave's, not DeepInfra's. Infrastructure failures are not scored, as there.

Verdicts are the board's (bench/hlb_verdict.py, the board's code at BOARD_COMMIT): pass, fail
(reward, answer key received, an invalid.json rule, provider exhausted) or infra (excluded), and
atif-scan's review flags; a flagged pass is shown apart and the rate given both ways. A cell's rate
is the board's: per task the share of passed scored attempts (at most three), the mean over tasks.

A run with fewer tasks or attempts than the board's is still placed, but says
so: a subset is an estimate, not a cell. `--arm` scores another arm of the
same runs (default `bruh`; a run with exactly one arm scores that one), such as
an hlb-di-* run's calibration arm, `opencode-deepinfra`, against the board's
own OpenCode cells.
"""

from __future__ import annotations

import argparse
import fcntl
import json
import os
import shutil
import subprocess
import sys
import tempfile
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from collections import Counter, defaultdict
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from bench.tbench import load_trials  # noqa: E402

BOARD = "https://huggingface.co/buckets/harness-hub/harness-leaderboard/resolve/results/index.json"
# The board's code, whose verdict pipeline judges every trial (bench/hlb_verdict.py): the Space at
# the commit of its release v0.1.21. Bump both together, on purpose.
BOARD_REPO = "https://huggingface.co/spaces/harness-hub/harness-leaderboard"
BOARD_COMMIT = "bbcf178bf14cb53e5df831d46a869b758195ff68"
BOARD_RELEASE = "0.1.21"
BOARD_PYTHON = ("uv", "run", "--quiet", "--no-project", "--python", "3.12", "--with", "huggingface-hub==1.33.0", "python")
ROOT = Path(__file__).resolve().parent.parent
BOARD_CODE = ROOT / "bench" / ".cache" / "hlb-board" / BOARD_COMMIT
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
    "thinkingmachines/Inkling-2-Mini": {
        "hf-endpoint": {"input": 0.021277, "cached_input": 0.004255, "output": 0.070924},
    },
}
# The job's model without the vendor -> the board's model id: DeepSeek's own id, or DeepInfra's (hlb-di-*).
MODELS = {"deepseek-flash": "deepseek-ai/DeepSeek-V4.1-Flash",
          "deepseek-ai/DeepSeek-V4.1-Flash": "deepseek-ai/DeepSeek-V4.1-Flash",
          "thinkingmachines/Inkling-2-Mini": "thinkingmachines/Inkling-2-Mini"}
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


def board_checkout() -> Path:
    """The board's code at BOARD_COMMIT, checked out once into the cache. One process or thread at a
    time checks it out, into a fresh directory renamed into place when complete, so concurrent first
    runs wait for each other and an interrupted one leaves no partial checkout behind."""
    if not (BOARD_CODE / "hlb" / "scoring.py").is_file():
        BOARD_CODE.parent.mkdir(parents=True, exist_ok=True)
        with open(BOARD_CODE.parent / ".lock", "w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            if not (BOARD_CODE / "hlb" / "scoring.py").is_file():
                work = Path(tempfile.mkdtemp(dir=BOARD_CODE.parent, prefix=".checkout-"))
                try:
                    for cmd in (["init", "-q"], ["fetch", "-q", "--depth", "1", BOARD_REPO, BOARD_COMMIT], ["checkout", "-q", "FETCH_HEAD"]):
                        subprocess.run(["git", "-C", str(work), *cmd], check=True)
                    shutil.rmtree(BOARD_CODE, ignore_errors=True)  # a partial checkout of an earlier version of this function
                    work.rename(BOARD_CODE)
                finally:
                    shutil.rmtree(work, ignore_errors=True)
    head = subprocess.run(["git", "-C", str(BOARD_CODE), "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
    if head != BOARD_COMMIT:
        sys.exit(f"hlb_score: {BOARD_CODE} is at {head}, not {BOARD_COMMIT}")
    return BOARD_CODE


def board_verdicts(inputs: list[dict], *, answer_source: str = "record", scan: bool = True, jobs: int = 8) -> list[dict]:
    """The board's verdict of each trial ({dir, harness, run_id, benchmark, invalid}), from its own
    pipeline at BOARD_COMMIT (bench/hlb_verdict.py). Trials of one task stay in one process (a
    provider-exhausted fail is judged over the task's attempts); tasks run in `jobs` processes."""
    groups: dict[str, list[dict]] = defaultdict(list)
    for item in inputs:
        groups[Path(item["dir"]).name.split("__")[0]].append(item)
    chunks: list[list[dict]] = [[] for _ in range(max(1, min(jobs, len(groups))))]
    for i, key in enumerate(sorted(groups)):
        chunks[i % len(chunks)] += groups[key]
    code = board_checkout()  # once, before the processes start
    with ThreadPoolExecutor(len(chunks)) as pool:
        return [row for rows in pool.map(lambda c: _board_verdicts(code, c, answer_source, scan), chunks) for row in rows]


def _board_verdicts(code: Path, inputs: list[dict], answer_source: str, scan: bool) -> list[dict]:
    with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as f:
        json.dump(inputs, f)
    try:
        env = {**os.environ, "PYTHONPATH": str(code)}
        args = [*BOARD_PYTHON, str(ROOT / "bench" / "hlb_verdict.py"), f.name, "--answer-source", answer_source]
        done = subprocess.run(args + ([] if scan else ["--no-scan"]), capture_output=True, text=True, env=env, cwd=code)
    finally:
        os.unlink(f.name)
    if done.returncode:
        sys.exit(f"hlb_score: the board's verdict pipeline failed:\n{done.stderr[-3000:]}")
    return [json.loads(line) for line in done.stdout.splitlines() if line.strip()]


def run_verdicts(run: Path, arm: str, bench: str, ids: set[str], *, scan: bool = True) -> dict[str, dict]:
    """Board verdicts of the trials of a run with these ids (one arm's, as load_trials assigns
    arms), by trial id; cached in the run directory per board commit and arm (a new commit, or
    trials added by a resume, recompute)."""
    trials = [p.parent for p in sorted(run.glob("*/*/result.json")) if json.loads(p.read_text()).get("id") in ids]
    cache = run / f"hlb-verdicts-{arm}-{BOARD_COMMIT[:12]}{'' if scan else '-noscan'}.jsonl"
    if cache.is_file():
        rows = [json.loads(line) for line in cache.read_text().splitlines()]
        if len(rows) == len(trials):
            return {r["id"]: r for r in rows}
    invalid = json.loads((run / "invalid.json").read_text()) if (run / "invalid.json").is_file() else None
    rows = board_verdicts([{"dir": str(t.resolve()), "harness": arm, "run_id": run.name, "benchmark": bench, "invalid": invalid}
                           for t in trials], scan=scan)
    cache.write_text("".join(json.dumps(r) + "\n" for r in rows))
    return {r["id"]: r for r in rows}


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


def task_rate(rows: list[dict], review_as: str) -> tuple[float | None, int]:
    """The board's cell rate (scoring.cell): per task, the share of passed scored attempts (at most
    three, the earliest first: scoring._cap_attempts); the mean over tasks. A flagged pass waiting
    for review counts as review_as ("pass" or "fail")."""
    by_task: dict[str, list[str]] = defaultdict(list)
    for r in rows:
        o = r["outcome"] if not r.get("review") else review_as
        if o in ("pass", "fail") and len(by_task[r["task"]]) < 3:
            by_task[r["task"]].append(o)
    if not by_task:
        return None, 0
    return sum(v.count("pass") / len(v) for v in by_task.values()) / len(by_task), len(by_task)


def ours(runs: list[Path], wanted: str | None = None, *, scan: bool = True) -> tuple[dict, str, str, str, list[dict]]:
    """Our cells, judged by the board's verdict pipeline (board_verdicts), and every trial's verdict."""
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
        verdicts = run_verdicts(run, arm, bench, {t.trial_id for t in trials if t.arm == arm}, scan=scan)
        tokens = {t.trial_id: t.tokens for t in trials if t.arm == arm}
        by_bench[bench] += [{**v, "tokens": tokens.get(v["id"]) or {}} for v in verdicts.values()]
    price = board_pricing(MODELS[model])[1]
    cells = {}
    for bench, rows in by_bench.items():
        rows.sort(key=lambda r: (r["task"], r["run_id"], r["trial"]))
        rate, n_tasks = task_rate(rows, "pass")
        worst, _ = task_rate(rows, "fail")
        scored = [r for r in rows if r["outcome"] in ("pass", "fail")]
        costs = [cost(r["tokens"], price) for r in scored if r["tokens"]]
        cells[bench] = {
            "rate": rate, "rate_reviews_fail": worst,
            "n_scored": len(scored), "n_infra": sum(r["outcome"] == "infra" for r in rows), "n_tasks": n_tasks,
            "n_review": sum(bool(r.get("review")) for r in rows),
            "reasons": dict(sorted(Counter(f"{r['verdict']}/{r['reason']}" for r in rows).items())),
            "cost_per_trial": sum(costs) / len(costs) if costs else None,
            "complete": n_tasks >= FULL[bench],
        }
    return cells, price["model"], effort, arm, [r for rows in by_bench.values() for r in rows]


def price_note(model: str) -> str:
    provider, p = board_pricing(model)
    return f"{provider}'s list price, {p['input']} / {p['cached_input']} / {p['output']} USD per 1M input / cached / output"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("runs", nargs="+", type=Path)
    ap.add_argument("--board", help="a saved results/index.json (default: download the live one)")
    ap.add_argument("--arm", help="the arm to score (default: bruh, or a run's only arm)")
    ap.add_argument("--no-scan", action="store_true", help="skip atif-scan (no review flags)")
    ap.add_argument("--trials", action="store_true", help="print every trial's verdict, not only those the reward did not decide")
    args = ap.parse_args()
    cells, model, effort, label, verdicts = ours(args.runs, args.arm, scan=not args.no_scan)
    print(f"Verdicts by the board's pipeline at {BOARD_COMMIT[:12]} (release {BOARD_RELEASE}), bench/hlb_verdict.py:")
    for r in verdicts:
        if args.trials or r["reason"] != "reward" or r.get("review"):
            flags = ", ".join(f"{c}:{s}" for c, s in (r.get("scan") or {}).get("flags") or [])
            print("  %-18s %-42s %-15s %-14s%s%s" % (r["benchmark"], r["trial"], r["verdict"], r["reason"],
                  "  REVIEW (flagged pass)" if r.get("review") else "", f"  [{flags}]" if flags else ""))
    print()
    board = json.loads(Path(args.board).read_text() if args.board else urllib.request.urlopen(BOARD, timeout=60).read())
    benches = sorted(cells)
    for b in benches:
        c = cells[b]
        print("%-20s %5.1f%%  %d scored, %d infra, %d tasks, USD %.3f/trial%s" % (
            b, (c["rate"] or 0) * 100, c["n_scored"], c["n_infra"], c["n_tasks"], c["cost_per_trial"] or 0,
            "" if c["complete"] else "  (subset)"))
        print("%-20s %s" % ("", ", ".join(f"{k} {v}" for k, v in c["reasons"].items())))
        if c["n_review"]:
            print("%-20s %d flagged pass(es) wait for review: counted as passes, as the board shows them until a "
                  "maintainer rules; %.1f%% if all were fails" % ("", c["n_review"], c["rate_reviews_fail"] * 100))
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
