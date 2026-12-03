#!/usr/bin/env python3
"""Summarize and compare `standard` (off), `minimal`, and `script` eval results."""

import json
import statistics
import sys
from pathlib import Path

from run import MODES, TASKS


def load_rows(root: Path, mode: str) -> list[dict]:
    path = root / mode / "results.jsonl"
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]


def summarize_mode(rows: list[dict]) -> dict:
    completed = [r for r in rows if r["exit"] == 0 and not r["timed_out"]]
    return {
        "attempts": len(rows),
        "passes": sum(1 for r in rows if r["ok"]),
        "steps": sum(r["steps"] for r in rows),
        "root_steps": sum(r["root_steps"] for r in rows),
        "child_steps": sum(r["child_steps"] for r in rows),
        "input_tokens": sum(r["input_tokens"] for r in rows),
        "fresh_input_tokens": sum(r["fresh_input_tokens"] for r in rows),
        "output_tokens": sum(r["output_tokens"] for r in rows),
        "reasoning_tokens": sum(r["reasoning_tokens"] for r in rows),
        "direct_calls": sum(r["direct_calls"] for r in rows),
        "nested_calls": sum(r["nested_calls"] for r in rows),
        "failed_direct": sum(r["failed_direct_calls"] for r in rows),
        "failed_nested": sum(r["failed_nested_calls"] for r in rows),
        "median_wall_s": round(statistics.median([r["wall_s"] for r in completed]), 2) if completed else 0.0,
        "total_wall_s": round(sum(r["wall_s"] for r in rows), 2),
        "median_input": round(statistics.median([r["input_tokens"] for r in completed])) if completed else 0,
        "median_steps": statistics.median([r["steps"] for r in completed]) if completed else 0,
    }


def pct_delta(candidate: float, baseline: float) -> str:
    if baseline == 0:
        return "—"
    d = (candidate - baseline) / baseline * 100.0
    return f"{d:+.1f}%"


def render_report(root: Path) -> str:
    by_mode = {m: load_rows(root, m) for m in MODES}
    present = [m for m in MODES if by_mode[m]]
    stats = {m: summarize_mode(by_mode[m]) for m in present}

    lines = ["# Real-World Tool-Surface Evaluation (`standard` vs `minimal` vs `script`)", ""]
    if stats:
        sample = by_mode[present[0]][0]
        prov = sample["provider"]
        lines.append(
            f"Provider/model: `{prov['type']}/{prov['name']}` · `{sample['model']}` · effort `{sample['effort']}`"
        )
        lines.append("")

    header = "| Metric | " + " | ".join(f"`{m}`" for m in present)
    comparisons = []
    if "claude-code-mode" in stats and "script" in stats:
        comparisons.append(("`script` vs `claude-code-mode`", "claude-code-mode"))
    if "claude-code" in stats and "script" in stats:
        comparisons.append(("`script` vs `claude-code`", "claude-code"))
    if "minimal" in stats and "script" in stats:
        comparisons.append(("`script` vs `minimal`", "minimal"))
    if "standard" in stats and "script" in stats:
        comparisons.append(("`script` vs `standard` (off)", "standard"))
    for label, _ in comparisons:
        header += f" | {label}"
    header += " |"
    sep = "|---|" + "|".join("---:" for _ in range(len(present) + len(comparisons))) + "|"
    lines.extend([header, sep])

    metric_rows = [
        ("Passes", lambda s: f"{s['passes']}/{s['attempts']}", None),
        ("Total provider steps", lambda s: f"{s['steps']}", "steps"),
        ("Root / child steps", lambda s: f"{s['root_steps']} / {s['child_steps']}", None),
        ("Total prompt tokens (incl. cached)", lambda s: f"{s['input_tokens']:,}", "input_tokens"),
        ("Median prompt tokens / task", lambda s: f"{s['median_input']:,}", "median_input"),
        ("Fresh + cache-write prompt tokens", lambda s: f"{s['fresh_input_tokens']:,}", "fresh_input_tokens"),
        ("Output tokens", lambda s: f"{s['output_tokens']:,}", "output_tokens"),
        ("Direct / nested tool calls", lambda s: f"{s['direct_calls']} / {s['nested_calls']}", None),
        ("Failed direct / nested calls", lambda s: f"{s['failed_direct']} / {s['failed_nested']}", None),
        ("Median wall time (s)", lambda s: f"{s['median_wall_s']:.2f}s", "median_wall_s"),
        ("Summed attempt wall time (s)", lambda s: f"{s['total_wall_s']:.2f}s", "total_wall_s"),
    ]
    for label, fmt, key in metric_rows:
        row = f"| {label} | " + " | ".join(fmt(stats[m]) for m in present)
        for _, base in comparisons:
            row += f" | {pct_delta(stats['script'][key], stats[base][key]) if key else '—'}"
        row += " |"
        lines.append(row)

    lines.extend(["", "## Per-Task Breakdown", ""])
    t_header = "| Task | " + " | ".join(f"`{m}` pass · med steps · med prompt · med wall" for m in present) + " |"
    t_sep = "|---|" + "|".join("---:" for _ in present) + "|"
    lines.extend([t_header, t_sep])
    for task in TASKS:
        cells = []
        for m in present:
            trows = [r for r in by_mode[m] if r["task"] == task]
            if not trows:
                cells.append("—")
                continue
            passes = sum(1 for r in trows if r["ok"])
            med_steps = statistics.median([r["steps"] for r in trows])
            med_in = round(statistics.median([r["input_tokens"] for r in trows]))
            med_wall = statistics.median([r["wall_s"] for r in trows])
            cells.append(f"{passes}/{len(trows)} · {med_steps:g} · {med_in:,} · {med_wall:.1f}s")
        lines.append(f"| `{task}` | " + " | ".join(cells) + " |")

    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    out_dir = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parent / "results/latest"
    print(render_report(out_dir))
