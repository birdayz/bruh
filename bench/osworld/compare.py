#!/usr/bin/env python3
"""Read one or more run directories and print what they say, side by side.

Separate from run.py because reading results should not need a guest, a
credential, or OSWorld's dependency set — and because a sweep that dies halfway
still has per-task files worth reading. Every number here comes from those
files; nothing is recomputed or inferred.
"""

import argparse
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent


def read(directory):
    """One run, from its per-task files rather than results.json.

    The per-task files are written as each task finishes, so a sweep that was
    interrupted still reports everything it got through — which is the case that
    matters when a benchmark takes two hours.
    """
    path = Path(directory)
    if not path.is_absolute():
        path = HERE / path
    if not path.is_dir():
        sys.exit(f"no such run directory: {path}")
    rows = []
    for f in sorted(path.glob("*.json")):
        if f.name == "results.json":
            continue
        try:
            rows.append(json.loads(f.read_text()))
        except json.JSONDecodeError:
            print(f"  {f.name}: unreadable, skipped", file=sys.stderr)
    return path, rows


def label_of(path, rows):
    """What to call a run: its agent, plus the tool set if it was narrowed."""
    if not rows:
        return path.name
    agent = rows[0].get("agent") or path.name
    only = rows[0].get("only")
    return f"{agent} ({only} only)" if only else agent


def totals(rows):
    """The score over tasks that could actually run.

    A task whose *setup* failed is not a task the agent got wrong. Three of the
    39 in `small` need Google Drive OAuth credentials for somebody's Google
    account; counting those as losses lowers every agent's score by eight points
    and says nothing about any of them. They are reported, separately, as what
    they are.
    """
    live = [r for r in rows if not r.get("dry")]
    unrunnable = [r for r in live if r.get("unrunnable") or r.get("failed")]
    scored = [r for r in live if r not in unrunnable]
    return {
        "n": len(scored),
        "score": sum(r.get("score") or 0 for r in scored),
        "seconds": sum(r.get("seconds") or 0 for r in live),
        "calls": sum(r.get("calls") or 0 for r in live),
        "cost": sum(r.get("cost_usd") or 0 for r in live),
        "timeouts": sum(1 for r in scored if r.get("timed_out")),
        "no_verdict": sum(1 for r in scored if r.get("no_verdict")),
        "unrunnable": len(unrunnable),
        "attempted": len(live),
    }


def tools(rows):
    out = {}
    for r in rows:
        for name, n in (r.get("tools") or {}).items():
            out[name] = out.get(name, 0) + n
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("runs", nargs="+", help="run directories, e.g. runs/small-bruh")
    ap.add_argument("--per-task", action="store_true", help="one line per task as well")
    ap.add_argument("--domains", action="store_true", help="break the score down by domain")
    args = ap.parse_args()

    loaded = [read(d) for d in args.runs]

    print()
    for path, rows in loaded:
        t = totals(rows)
        label = label_of(path, rows)
        if t["n"] == 0:
            print(f"  {label:24} nothing scored yet")
            continue
        share = 100 * t["score"] / t["n"]
        print(
            f"  {label:24} {t['score']:.1f}/{t['n']} ({share:.0f}%)"
            f"   {t['seconds'] / 60:.0f}m of agent time"
            f"   {t['calls']} calls"
            + (f"   ${t['cost']:.2f}" if t["cost"] else "")
            + (f"   {t['timeouts']} timed out" if t["timeouts"] else "")
            + (
                f"   ({t['unrunnable']} of {t['attempted']} could not be set up)"
                if t["unrunnable"]
                else ""
            )
            + (f"   {t['no_verdict']} no verdict" if t["no_verdict"] else "")
        )
        used = tools(rows)
        if used:
            order = sorted(used.items(), key=lambda kv: -kv[1])
            print(f"  {'':24} tools: " + ", ".join(f"{k} x{v}" for k, v in order))
        print(f"  {'':24} {path}")
        print()

    if len(loaded) > 1:
        # The strict head-to-head: only tasks every run actually scored.
        # Denominators drift — a task whose setup failed for one agent and not
        # another is excluded from one column and not the other — and comparing
        # 26/35 against 17/34 quietly compares two different benchmarks.
        common = None
        for _, rows in loaded:
            ok = {
                r["id"]
                for r in rows
                if not r.get("dry") and not (r.get("unrunnable") or r.get("failed"))
            }
            common = ok if common is None else (common & ok)
        if common:
            print(f"  same {len(common)} tasks, scored by every run:")
            for path, rows in loaded:
                here = [r for r in rows if r["id"] in common]
                score = sum(r.get("score") or 0 for r in here)
                calls = sum(r.get("calls") or 0 for r in here)
                secs = sum(r.get("seconds") or 0 for r in here)
                cost = sum(r.get("cost_usd") or 0 for r in here)
                print(
                    f"  {label_of(path, rows):24} {score:.1f}/{len(common)}"
                    f" ({100 * score / len(common):.0f}%)"
                    f"   {secs / 60:.0f}m   {calls} calls"
                    + (f"   ${cost:.2f}" if cost else "")
                )
            print()
            # Where they actually disagree, which is the only interesting part.
            for task_id in sorted(common):
                scores = []
                for _, rows in loaded:
                    r = next(x for x in rows if x["id"] == task_id)
                    scores.append((r.get("score") or 0, r))
                if len({s for s, _ in scores}) > 1:
                    r = scores[0][1]
                    verdicts = "  ".join(
                        f"{'pass' if s >= 1 else 'fail'} {row.get('calls') or 0}c"
                        for s, row in scores
                    )
                    print(f"    {r['domain']:20} {task_id[:8]}  {verdicts}")
            print()

    if args.domains:
        names = sorted({r["domain"] for _, rows in loaded for r in rows})
        width = max((len(n) for n in names), default=6)
        heads = [label_of(path, rows) for path, rows in loaded]
        print(f"  {'domain':{width}}  " + "  ".join(f"{h[:16]:>16}" for h in heads))
        for domain in names:
            cells = []
            for _, rows in loaded:
                here = [
                    r
                    for r in rows
                    if r["domain"] == domain
                    and not r.get("dry")
                    and not (r.get("unrunnable") or r.get("failed"))
                ]
                cells.append(
                    f"{sum(r.get('score') or 0 for r in here):.1f}/{len(here):<3}"
                    if here
                    else "—"
                )
            print(f"  {domain:{width}}  " + "  ".join(f"{c:>16}" for c in cells))
        print()

    if args.per_task:
        # Keyed by task id so the same task lines up across runs.
        ids = []
        for _, rows in loaded:
            for r in rows:
                if r["id"] not in ids:
                    ids.append(r["id"])
        for task_id in ids:
            cells = []
            domain = "?"
            for _, rows in loaded:
                r = next((x for x in rows if x["id"] == task_id), None)
                if r is None:
                    cells.append("—")
                    continue
                domain = r["domain"]
                mark = "pass" if (r.get("score") or 0) >= 1 else "fail"
                cells.append(f"{mark} {r.get('seconds', 0):.0f}s {r.get('calls') or 0}c")
            print(f"  {domain:20} {task_id[:8]}  " + "  ".join(f"{c:>16}" for c in cells))
        print()


if __name__ == "__main__":
    main()
