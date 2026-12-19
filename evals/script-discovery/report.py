"""Summarize a script-discovery results directory.

    uv run --no-project python evals/script-discovery/report.py OUT [--md]

Per arm x model: pass rate, outcomes, mean/median tokens (input, fresh input,
output), steps, script calls, failed scripts, discovery calls, wall time.
Per scenario: pass count and mean input tokens per arm x model. Paired: for
every (model, scenario, rep) run by two arms, the per-metric delta.
"""

import json
import statistics
import sys
from collections import defaultdict
from pathlib import Path

METRICS = [("input_tokens", "in"), ("fresh_input_tokens", "fresh"), ("output_tokens", "out"), ("steps", "steps"),
           ("script_calls", "scripts"), ("failed_script_calls", "failed"), ("discovery_calls", "disc"), ("wall_s", "wall")]


def load(out):
    path = Path(out) / "results.jsonl"
    return [json.loads(x) for x in path.read_text().splitlines() if x.strip()]


def model_label(r):
    return r["model"] + (f":{r['effort']}" if r.get("effort") else "")


def table(header, rows):
    cols = list(zip(*([header] + rows))) if rows else [[h] for h in header]
    widths = [max(len(str(c)) for c in col) for col in cols]
    line = lambda r: "| " + " | ".join(str(c).ljust(w) for c, w in zip(r, widths)) + " |"  # noqa: E731
    return "\n".join([line(header), "|" + "|".join("-" * (w + 2) for w in widths) + "|"] + [line(r) for r in rows])


def fmt(x):
    if isinstance(x, float):
        return f"{x:,.0f}" if abs(x) >= 100 else f"{x:.1f}"
    return f"{x:,}" if isinstance(x, int) else str(x)


def summary(rows):
    groups = defaultdict(list)
    for r in rows:
        groups[(r["arm"], model_label(r))].append(r)
    header = ["arm", "model", "n", "pass", "fail/timeout/err"] + [f"{lbl} mean/med" for _, lbl in METRICS]
    body = []
    for (arm, model), rs in sorted(groups.items()):
        n = len(rs)
        passed = sum(r["ok"] for r in rs)
        bad = sum(r["outcome"] == "behavioral_failure" for r in rs)
        to = sum(r["outcome"] == "timeout" for r in rs)
        err = n - passed - bad - to
        cells = []
        for key, _ in METRICS:
            vals = [r.get(key, 0) or 0 for r in rs]
            cells.append(f"{fmt(statistics.mean(vals))}/{fmt(statistics.median(vals))}")
        body.append([arm, model, n, f"{passed}/{n} ({100 * passed / n:.0f}%)", f"{bad}/{to}/{err}"] + cells)
    return table(header, body)


def per_scenario(rows):
    keys = sorted({(r["arm"], model_label(r)) for r in rows})
    scen = sorted({r["scenario"] for r in rows})
    header = ["scenario"] + [f"{a} {m}" for a, m in keys]
    body = []
    for s in scen:
        line = [s]
        for a, m in keys:
            rs = [r for r in rows if r["scenario"] == s and r["arm"] == a and model_label(r) == m]
            if not rs:
                line.append("-")
                continue
            p = sum(r["ok"] for r in rs)
            line.append(f"{p}/{len(rs)} in={fmt(statistics.mean(r['input_tokens'] for r in rs))} "
                        f"out={fmt(statistics.mean(r['output_tokens'] for r in rs))} "
                        f"st={fmt(statistics.mean(r['steps'] for r in rs))} d={fmt(statistics.mean(r['discovery_calls'] for r in rs))}")
        body.append(line)
    return table(header, body)


def paired(rows):
    arms = sorted({r["arm"] for r in rows})
    if len(arms) < 2:
        return "(one arm only: no paired comparison)"
    ref = arms[0]
    index = {(r["arm"], r["provider"], model_label(r), r["scenario"], r["rep"]): r for r in rows}
    out = []
    for other in arms[1:]:
        by_model = defaultdict(list)
        for (arm, prov, model, s, rep), r in index.items():
            if arm != ref:
                continue
            o = index.get((other, prov, model, s, rep))
            if o is not None:
                by_model[model].append((r, o))
        header = ["model", "pairs", f"pass {ref}->{other}", "wins/losses"] + [f"d {lbl} (mean)" for _, lbl in METRICS]
        body = []
        for model, pairs in sorted(by_model.items()):
            wins = sum(o["ok"] and not r["ok"] for r, o in pairs)
            losses = sum(r["ok"] and not o["ok"] for r, o in pairs)
            cells = [f"{statistics.mean((o.get(k, 0) or 0) - (r.get(k, 0) or 0) for r, o in pairs):+,.1f}" for k, _ in METRICS]
            body.append([model, len(pairs), f"{sum(r['ok'] for r, _ in pairs)}->{sum(o['ok'] for _, o in pairs)}",
                         f"{wins}/{losses}"] + cells)
        out.append(f"{other} minus {ref} (positive = {other} higher)\n" + table(header, body))
    return "\n\n".join(out)


def failures(rows):
    lines = []
    for r in sorted(rows, key=lambda r: (r["arm"], r["model"], r["scenario"], r["rep"])):
        if not r["ok"]:
            lines.append(f"- {r['arm']} {model_label(r)} {r['scenario']} rep{r['rep']}: {r['outcome']} {json.dumps(r['detail'])}")
    return "\n".join(lines) or "(none)"


def main(argv):
    if not argv:
        print(__doc__)
        return 2
    rows = load(argv[0])
    print(f"# script-discovery report: {argv[0]} ({len(rows)} runs)\n")
    print("## Arm x model\n\n" + summary(rows) + "\n")
    print("## Per scenario (pass/n, mean input/output tokens, steps, discovery calls)\n\n" + per_scenario(rows) + "\n")
    print("## Paired deltas\n\n" + paired(rows) + "\n")
    print("## Failures\n\n" + failures(rows))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
