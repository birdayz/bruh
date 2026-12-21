"""Summarize edit-format runs as Markdown.

    python3 report.py results/gpt-6.2-sol results/claude-sonnet-5-5 ... > RESULTS.md

Per model and format: first-answer success (exact, and loose = equal modulo
trailing whitespace / line endings) with Wilson 95% intervals, success after one
error-feedback round, the share of rejected answers that the retry fixed, output
tokens per edit, and the failure classes of first answers. Then exact success by
case category, and the input overhead of the annotated views.
"""

import json
import math
import sys
from collections import Counter, defaultdict
from pathlib import Path

ORDER = ["str_replace", "apply_patch", "udiff", "search_replace", "line_range", "hashline", "whole"]
OK = ("exact", "whitespace")


def wilson(k, n, z=1.96):
    if n == 0:
        return (0.0, 0.0)
    p = k / n
    d = 1 + z * z / n
    c = (p + z * z / (2 * n)) / d
    h = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n)) / d
    return (max(0.0, c - h), min(1.0, c + h))


def pct(k, n):
    return f"{100 * k / n:.0f}%" if n else "-"


def ci(k, n):
    lo, hi = wilson(k, n)
    return f"{100 * k / n:.0f}% ({100 * lo:.0f}–{100 * hi:.0f})" if n else "-"


def final(row):
    return row["retry"] if row["retry"] else row["first"]


def load(dirs):
    rows = []
    for d in dirs:
        for f in sorted(Path(d).glob("*/*.json")):
            if f.parent.name == "sessions":
                continue
            r = json.loads(f.read_text())
            r["run"] = Path(d).name
            rows.append(r)
    return rows


def mean(xs):
    xs = list(xs)
    return sum(xs) / len(xs) if xs else 0


def main(dirs):
    rows = load(dirs)
    by_run = defaultdict(list)
    for r in rows:
        by_run[r["run"]].append(r)
    out = []
    p = out.append
    for run, rs in by_run.items():
        model = rs[0]["model"]
        p(f"## {run} ({model})\n")
        p("| format | n | exact, 1st answer (95% CI) | loose, 1st | exact after 1 retry | loose after retry | "
          "retry fixed | out tok/edit (median) | answer chars | tool calls |")
        p("|---|---|---|---|---|---|---|---|---|---|")
        fails = {}
        for fmt in ORDER:
            fr = [r for r in rs if r["format"] == fmt]
            if not fr:
                continue
            n = len(fr)
            e1 = sum(r["first"]["outcome"] == "exact" for r in fr)
            l1 = sum(r["first"]["outcome"] in OK for r in fr)
            e2 = sum(final(r)["outcome"] == "exact" for r in fr)
            l2 = sum(final(r)["outcome"] in OK for r in fr)
            retried = [r for r in fr if r["retry"]]
            fixed = sum(r["retry"]["outcome"] in OK for r in retried)
            toks = sorted(r["first"]["usage"].get("output", 0) for r in fr)
            med = toks[len(toks) // 2] if toks else 0
            chars = mean(len(r["first"]["answer"]) for r in fr)
            tools = sum(r["first"]["tool_calls"] for r in fr)
            p(f"| {fmt} | {n} | {ci(e1, n)} | {pct(l1, n)} | {pct(e2, n)} | {pct(l2, n)} | "
              f"{fixed}/{len(retried)} | {mean(toks):.0f} ({med}) | {chars:.0f} | {tools} |")
            fails[fmt] = Counter(r["first"]["outcome"] for r in fr if r["first"]["outcome"] != "exact")
        p("")
        p("First-answer failure classes (whitespace = right edit, wrong trailing whitespace or line endings):\n")
        p("| format | " + " | ".join(["no_match", "ambiguous", "anchor_mismatch", "out_of_range", "overlap",
                                       "malformed", "no_answer", "wrong_content", "whitespace"]) + " |")
        p("|---|" + "---|" * 9)
        for fmt, c in fails.items():
            p(f"| {fmt} | " + " | ".join(str(c.get(k, 0)) for k in
                                         ["no_match", "ambiguous", "anchor_mismatch", "out_of_range", "overlap",
                                          "malformed", "no_answer", "wrong_content", "whitespace"]) + " |")
        p("")
        cats = sorted({r["category"] for r in rs})
        fmts = [f for f in ORDER if any(r["format"] == f for r in rs)]
        p("Exact on the first answer, by case category (passed/total):\n")
        p("| category | " + " | ".join(fmts) + " |")
        p("|---|" + "---|" * len(fmts))
        for cat in cats:
            cells = []
            for fmt in fmts:
                cr = [r for r in rs if r["format"] == fmt and r["category"] == cat]
                cells.append(f"{sum(r['first']['outcome'] == 'exact' for r in cr)}/{len(cr)}")
            p(f"| {cat} | " + " | ".join(cells) + " |")
        p("")
        base = {r["case"]: r for r in rs if r["format"] == "str_replace"}
        p("Input size relative to the raw view (same case, str_replace prompt = 1.00):\n")
        p("| format | view chars | input tokens (provider-reported) |")
        p("|---|---|---|")
        for fmt in fmts:
            fr = [r for r in rs if r["format"] == fmt and r["case"] in base]
            vc = mean(r["view_chars"] / base[r["case"]]["view_chars"] for r in fr)
            it = [r["first"]["usage"].get("input", 0) / max(1, base[r["case"]]["first"]["usage"].get("input", 0))
                  for r in fr if base[r["case"]]["first"]["usage"].get("input")]
            p(f"| {fmt} | {vc:.2f} | {mean(it):.2f} |")
        p("")
        bad = [(r["format"], r["case"], r["first"]["outcome"]) for r in rs if r["first"]["outcome"] not in OK]
        p(f"<details><summary>{len(bad)} failed first answers</summary>\n")
        for fmt, case, o in sorted(bad):
            p(f"- {fmt} / {case}: {o}")
        p("\n</details>\n")
    print("\n".join(out))


if __name__ == "__main__":
    main(sys.argv[1:])
