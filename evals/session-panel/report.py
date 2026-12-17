"""Summarize results.jsonl from run.py, per variant and task."""
import json
import sys
from collections import defaultdict
from pathlib import Path

rows = [json.loads(l) for l in Path(sys.argv[1], "results.jsonl").read_text().splitlines() if l.strip()]
by = defaultdict(list)
for r in rows:
    by[(r["variant"], r["task"])].append(r)
variants = sorted({r["variant"] for r in rows})
tasks = list(dict.fromkeys(r["task"] for r in rows))
print("| task | " + " | ".join(variants) + " |")
print("|---|" + "---|" * len(variants))
for t in sorted(tasks):
    cells = []
    for v in variants:
        rs = by[(v, t)]
        ok = sum(r["ok"] for r in rs)
        used = sum(r["checks"].get("used_panel", False) for r in rs)
        cells.append(f"{ok}/{len(rs)} ok, {used}/{len(rs)} used panel")
    print(f"| {t} | " + " | ".join(cells) + " |")
print()
for v in variants:
    rs = [r for r in rows if r["variant"] == v]
    lay = [r["layout"] for r in rs if r["layout"]["sections"]]
    print(f"{v}: ok {sum(r['ok'] for r in rs)}/{len(rs)}, used panel {sum(r['checks'].get('used_panel', False) for r in rs)}/{len(rs)}, "
          f"panel errors {sum(r['panel_errors'] for r in rs)}, publishes {sum(r['publishes'] for r in rs)}, widgets {sum(r.get('widgets_published', 0) for r in rs)}, decoy loaded {sum(r['decoy_loaded'] for r in rs)}, "
          f"max title {max((l['max_title'] for l in lay), default=0)}, max note {max((l['max_note'] for l in lay), default=0)}, "
          f"max table cols {max((l['max_table_cols'] for l in lay), default=0)}, long lines {sum(l['long_lines'] for l in lay)}, "
          f"blocks {sorted({b for l in lay for b in l['blocks']})}, median wall {sorted(r['wall_s'] for r in rs)[len(rs)//2]}s")
