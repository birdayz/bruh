"""Summarise results.jsonl: per model, scenario and mode."""

import json
import statistics
import sys
from collections import defaultdict
from pathlib import Path

rows = [json.loads(line) for line in (Path(sys.argv[1]) / "results.jsonl").read_text().splitlines()]
order = ["email", "deploy_post", "overdue_total", "refunds", "escalations", "phones"]
groups = defaultdict(list)
for r in rows:
    groups[(r["model"], r.get("effort"), r["scenario"], r["mode"])].append(r)


def med(rs, key):
    return statistics.median(r[key] for r in rs)


def fmt_k(n):
    return f"{n / 1000:.0f}k" if n >= 10_000 else f"{n / 1000:.1f}k"


for model, effort in sorted({(r["model"], r.get("effort")) for r in rows}, key=lambda x: (x[0], x[1] or "")):
    label = f"{model}:{effort}" if effort else model
    print(f"\n## {label}\n")
    print("| scenario | mode | pass | steps | prompt tokens | fresh+written | output | wall | calls (direct/nested) |")
    print("|---|---|---|---|---|---|---|---|---|")
    totals = defaultdict(lambda: defaultdict(float))
    for scenario in order:
        for mode in ("direct", "script"):
            rs = groups.get((model, effort, scenario, mode))
            if not rs:
                continue
            passed = sum(r["ok"] for r in rs)
            completed = [r for r in rs if r["exit"] == 0 and not r["timed_out"]]
            prefix = f"| {scenario} ({rs[0]['category']}) | {mode} | {passed}/{len(rs)} |"
            if completed:
                print(f"{prefix} {med(completed, 'steps'):g} | {fmt_k(med(completed, 'input_tokens'))} | "
                      f"{fmt_k(med(completed, 'fresh_input_tokens'))} | {fmt_k(med(completed, 'output_tokens'))} | "
                      f"{med(completed, 'wall_s'):.0f}s | {med(completed, 'direct_calls'):g}/{med(completed, 'nested_calls'):g} |")
            else:
                print(f"{prefix} — | — | — | — | — | — |")
            t = totals[mode]
            t["pass"] += passed
            t["n"] += len(rs)
            t["completed"] += len(completed)
            for key in ("steps", "input_tokens", "fresh_input_tokens", "output_tokens", "wall_s"):
                t[key] += sum(r[key] for r in completed)
    print()
    for mode, t in totals.items():
        n = t["completed"]
        print(f"- **{mode}**: {t['pass']:g}/{t['n']:g} passed · {n:g}/{t['n']:g} completed", end="")
        if n:
            print(f" · mean {t['steps'] / n:.1f} steps · {fmt_k(t['input_tokens'] / n)} prompt · "
                  f"{fmt_k(t['fresh_input_tokens'] / n)} fresh+written · {fmt_k(t['output_tokens'] / n)} output · "
                  f"{t['wall_s'] / n:.0f}s per completed run")
        else:
            print()

failures = [r for r in rows if not r["ok"]]
if failures:
    print("\n## Failures\n")
    for r in failures:
        outcome = r.get("outcome", "failure")
        evidence = r.get("stderr_excerpt") or r["answer"]
        print(f"- {r['model']} {r['mode']} {r['scenario']} rep{r['rep']} ({outcome}): "
              f"{r['detail']} — {evidence[-240:]!r}")
