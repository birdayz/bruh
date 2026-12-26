#!/usr/bin/env python3
"""Compare two arms over the tasks both ran, pooled across runs: the hill
climb's decision table (.bruh/skills/hillclimb/SKILL.md).

    uv run --no-project bench/compare_arms.py hcx-main hcx-v4b \
        'bench/runs/*-hcx-r3' 'bench/runs/*-hcx-r3b'

Runs are directories or globs (quoted or not). Every trial of either arm in any
of them is pooled by task: a task's pass is the mean over its attempts, its
tokens and mechanism counts the mean per attempt. Only tasks both arms ran are
compared, so arms are measured on the same work.

Printed: per arm, pass (summed task means), tokens per trial and the mechanism
counters of bench/harbor/journal.py (`mechanisms`) summed over tasks, with a
second table of the detailed ones (poll-only steps, not-ready collects, stubbed
results, edit failures and script errors by class); then the
variant against the base: the pass difference in points with a 95% bootstrap
interval over tasks and an exact sign test on the tasks that moved, and token
ratios (variant/base, ratio of sums) with 95% task-bootstrap intervals.

Cost is in cost units (input-token equivalents at Anthropic's relative prices), with a cache write
weighted 2 for an arm whose inline config sets a provider's cache_ttl: 1h and 1.25 otherwise
(--write-weight overrides per arm). The detail table adds the prompt-cache counters
(journal.cache_gaps: rebuilt caches, tool phases over five minutes and over an hour) and the
integrity counters (journal.integrity: test and check files changed, answer seeks).

Scored trials are those the verifier judged, plus safety refusals (the model's
own failure). Everything else (RuntimeError, CancelledError, rate limits, a
daemon restart's NonZeroAgentExitCodeError, ...) is listed as excluded, never
counted; `--score` adds exception types that should count as failures. Trials
under a run's `infra-excluded/` are skipped. Standard library only.
"""

from __future__ import annotations

import argparse
import glob
import json
import math
import random
import sys
from collections import Counter, defaultdict
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))
from bench.harbor.journal import (  # noqa: E402
    EDIT_FAILURES, SCRIPT_ERRORS, cache_gaps, integrity, mechanisms, session_stats)

# Exceptions that are the agent's own failure even without a verdict.
SCORED_EXCEPTIONS = {"AgentSafetyRefusalError"}
TOKENS = ("steps", "input", "uncached", "output", "reasoning", "cache_write", "cost")
# Cost units: input-token equivalents at Anthropic's relative prices (bench/README.md): fresh input
# 1, cache read 0.1, output 5, a cache write 1.25 (five-minute entry) or 2 (one-hour entry).
WRITE_WEIGHT = {"5m": 1.25, "1h": 2.0}
MECHANISMS = ("edits", "edit_failures", "rereads", "writes", "script_errors", "cut_results",
              "spill_reads", "large_results")
RATIOS = ("steps", "input", "uncached", "output", "reasoning", "cache_write", "cost", "result_bytes")
# Printed as a second table, one row per counter: background polling, stubbed
# results, and edit failures and script errors by class.
DETAIL = ("script_calls", "poll_steps", "not_ready", "stubs", *(f"edit_fail_{k}" for k in EDIT_FAILURES),
          *(f"script_err_{k}" for k in SCRIPT_ERRORS), "string_syntax", "text_calls", "text_blocks", "text_missing",
          "doubled_bs", "doubled_bs_failed", "doubled_bs_empty", "cache_rebuilds", "gaps_5m", "gaps_60m", "test_edits",
          "test_weakened", "test_writes", "check_edits", "answer_seeks")


def run_dirs(patterns: list[str]) -> list[Path]:
    dirs: list[Path] = []
    for pattern in patterns:
        matches = sorted(glob.glob(pattern)) or ([pattern] if Path(pattern).is_dir() else [])
        if not matches:
            sys.exit(f"compare_arms: no run matches {pattern}")
        dirs += [Path(m) for m in matches if Path(m) not in dirs]
    return dirs


def cache_ttl(result: dict[str, Any]) -> str:
    """The prompt-cache lifetime a trial's bruh config asked for: '1h' when any provider instance
    in its inline config sets cache_ttl: 1h, else Anthropic's default '5m'."""
    config = (((result.get("config") or {}).get("agent") or {}).get("kwargs") or {}).get("config")
    providers = config.get("providers") if isinstance(config, dict) else None
    for instances in (providers or {}).values():
        for settings in (instances or {}).values() if isinstance(instances, dict) else ():
            if isinstance(settings, dict) and settings.get("cache_ttl") == "1h":
                return "1h"
    return "5m"


def trial(trial_dir: Path, write_weight: float = WRITE_WEIGHT["5m"]) -> dict[str, float]:
    """One trial's numbers: tokens from session_stats, mechanisms from the journal."""
    journal = trial_dir / "agent" / "bruh" / "session.jsonl"
    out: dict[str, float] = dict.fromkeys(TOKENS, 0)
    if journal.is_file():
        stats = session_stats(journal)
        fresh = stats["input"] - stats["cached_input"] - stats["cache_write"]
        out.update(steps=stats["steps"], input=stats["input"], output=stats["output"],
                   reasoning=stats["reasoning"], uncached=stats["input"] - stats["cached_input"],
                   cost=fresh + 0.1 * stats["cached_input"] + write_weight * stats["cache_write"]
                   + 5 * stats["output"])
        out.update(mechanisms(journal))
        out.update(integrity(journal))
        out.update(cache_gaps(journal))
        # The column and the cost weigh the same written tokens (cache_gaps counts them too).
        out["cache_write"] = stats["cache_write"]
    for key in (*MECHANISMS, *DETAIL, "result_bytes"):
        out.setdefault(key, 0)
    return out


def load(dirs: list[Path], arms: tuple[str, ...], score: set[str],
         weights: dict[str, float] | None = None) -> tuple[dict, Counter]:
    """task -> arm -> [trial], and the trials left out by arm and exception."""
    per: dict[str, dict[str, list[dict[str, float]]]] = defaultdict(lambda: defaultdict(list))
    excluded: Counter[tuple[str, str]] = Counter()
    for run in dirs:
        for result in sorted(run.glob("*/*/result.json")):
            if result.parent.parent.name == "infra-excluded":
                continue
            try:
                r = json.loads(result.read_text())
            except (OSError, ValueError):
                continue
            arm = ((r.get("config") or {}).get("agent") or {}).get("env", {}).get("BENCH_ARM")
            if arm not in arms or "task_name" not in r:
                continue
            exception = (r.get("exception_info") or {}).get("exception_type")
            if r.get("verifier_result") is None and exception not in SCORED_EXCEPTIONS | score:
                excluded[(arm, exception or "no verdict")] += 1
                continue
            rewards = (r.get("verifier_result") or {}).get("rewards") or {}
            weight = (weights or {}).get(arm, WRITE_WEIGHT[cache_ttl(r)])
            t = trial(result.parent, weight)
            t["ok"] = float(float(rewards.get("reward") or 0) >= 0.999)
            per[r["task_name"].split("/")[-1]][arm].append(t)
    return per, excluded


def sign_test(wins: int, losses: int) -> float:
    """Exact two-sided sign test."""
    n = wins + losses
    if not n:
        return 1.0
    return min(1.0, 2 * sum(math.comb(n, i) for i in range(min(wins, losses) + 1)) / 2 ** n)


def percentile(sorted_xs: list[float], q: float) -> float:
    return sorted_xs[min(len(sorted_xs) - 1, int(q * len(sorted_xs)))]


def compare(per: dict, base: str, variant: str, *, seed: int = 2, samples: int = 4000) -> dict[str, Any]:
    tasks = sorted(k for k in per if per[k].get(base) and per[k].get(variant))
    keys = ("ok", *TOKENS, *MECHANISMS, *DETAIL, "result_bytes")
    means = {k: {a: {key: sum(t.get(key, 0) for t in per[k][a]) / len(per[k][a]) for key in keys}
                 for a in (base, variant)} for k in tasks}
    rng = random.Random(seed)

    def total(arm: str, key: str, ks: list[str] = tasks) -> float:
        return sum(means[k][arm][key] for k in ks)

    arms = {}
    for a in (base, variant):
        n = len(tasks) or 1
        arms[a] = {"attempts": sum(len(per[k][a]) for k in tasks), "pass": total(a, "ok"),
                   **{key: total(a, key) / n for key in (*TOKENS, "result_bytes")},
                   **{key: total(a, key) for key in (*MECHANISMS, *DETAIL)}}
    diffs = [means[k][variant]["ok"] - means[k][base]["ok"] for k in tasks]
    boot = sorted(sum(rng.choice(diffs) for _ in diffs) / len(diffs) for _ in range(samples)) if diffs else [0.0]
    ratios = {}
    for key in RATIOS:
        if not total(base, key):
            continue
        rs = []
        for _ in range(samples):
            ks = [rng.choice(tasks) for _ in tasks]
            if x := total(base, key, ks):
                rs.append(total(variant, key, ks) / x)
        rs.sort()
        ratios[key] = (total(variant, key) / total(base, key), percentile(rs, 0.025), percentile(rs, 0.975))
    wins = [k for k, d in zip(tasks, diffs) if d > 0]
    losses = [k for k, d in zip(tasks, diffs) if d < 0]
    return {
        "base": base, "variant": variant, "tasks": len(tasks), "arms": arms,
        "pass_diff": (sum(diffs) / len(diffs) if diffs else 0.0, percentile(boot, 0.025), percentile(boot, 0.975)),
        "better": {k: (means[k][base]["ok"], means[k][variant]["ok"]) for k in wins},
        "worse": {k: (means[k][base]["ok"], means[k][variant]["ok"]) for k in losses},
        "sign_p": sign_test(len(wins), len(losses)),
        "ratios": ratios,
    }


def render(c: dict[str, Any], excluded: Counter) -> str:
    n = c["tasks"]
    lines = [f"{n} tasks both arms ran; tokens per trial, mechanisms summed over tasks (mean of attempts)", ""]
    head = ["arm", "trials", "pass", "steps", "input", "uncached", "output", "reasoning", "written", "cost",
            "result KB", *MECHANISMS]
    rows = [head]
    for arm, s in c["arms"].items():
        rows.append([arm, str(s["attempts"]), f"{s['pass']:.1f}/{n} ({100 * s['pass'] / max(n, 1):.1f}%)",
                     f"{s['steps']:.1f}", f"{s['input'] / 1e3:.0f}k", f"{s['uncached'] / 1e3:.1f}k",
                     f"{s['output'] / 1e3:.1f}k", f"{s['reasoning'] / 1e3:.1f}k", f"{s['cache_write'] / 1e3:.1f}k",
                     f"{s['cost'] / 1e3:.0f}k", f"{s['result_bytes'] / 1e3:.1f}",
                     *(f"{s[k]:.1f}" for k in MECHANISMS)])
    widths = [max(len(r[i]) for r in rows) for i in range(len(head))]
    lines += ["  ".join(v.rjust(w) if i else v.ljust(w) for i, (v, w) in enumerate(zip(r, widths))) for r in rows]
    detail = [["counter", *c["arms"]]]
    detail += [[key, *(f"{s[key]:.1f}" for s in c["arms"].values())] for key in DETAIL]
    widths = [max(len(r[i]) for r in detail) for i in range(len(detail[0]))]
    lines += ["", *("  ".join(v.rjust(w) if i else v.ljust(w) for i, (v, w) in enumerate(zip(r, widths)))
                    for r in detail)]
    d, lo, hi = c["pass_diff"]
    lines += ["", f"{c['variant']} vs {c['base']}:",
              f"  pass {100 * d:+.1f} pts [95% CI {100 * lo:+.1f}, {100 * hi:+.1f}]; "
              f"better on {len(c['better'])}, worse on {len(c['worse'])} tasks (sign test p={c['sign_p']:.2f})"]
    lines.append("  " + "  ".join(f"{k} {r:.2f}x [{a:.2f}, {b:.2f}]" for k, (r, a, b) in c["ratios"].items()))
    for label in ("better", "worse"):
        if c[label]:
            lines.append(f"  {label}: " + ", ".join(f"{k} {a:.2f}->{b:.2f}" for k, (a, b) in c[label].items()))
    if excluded:
        lines.append("excluded (not scored): " + ", ".join(f"{a} {e} x{v}" for (a, e), v in sorted(excluded.items())))
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("base", help="the current best's arm name")
    p.add_argument("variant", help="the arm compared against it")
    p.add_argument("runs", nargs="+", help="run directories or globs, pooled")
    p.add_argument("--score", default="", help="comma-separated exception types to count as failures")
    p.add_argument("--seed", type=int, default=2)
    p.add_argument("--write-weight", action="append", default=[], metavar="ARM=W",
                   help="cost weight of a cache-written token for an arm (default: 2 when its config sets "
                        "cache_ttl: 1h, else 1.25)")
    p.add_argument("--json", action="store_true", help="print the comparison as JSON")
    args = p.parse_args(argv)
    weights = {a: float(w) for a, _, w in (s.partition("=") for s in args.write_weight)}
    per, excluded = load(run_dirs(args.runs), (args.base, args.variant),
                         {s for s in args.score.split(",") if s}, weights)
    c = compare(per, args.base, args.variant, seed=args.seed)
    if not c["tasks"]:
        sys.exit(f"compare_arms: no task has trials of both {args.base} and {args.variant}")
    print(json.dumps({**c, "excluded": {f"{a}:{e}": v for (a, e), v in excluded.items()}}, indent=1)
          if args.json else render(c, excluded))
    return 0


if __name__ == "__main__":
    sys.exit(main())
