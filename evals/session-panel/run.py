"""Session panel eval: does an agent find and use `panel.*`, and does what it
publishes fit the column? Runs `bruh -p` per task in a fresh workspace with the
caller's own bruh config (provider, model, tool mode), and grades from the
session's journal and its `panel.json`. Live model calls; see README.md.
"""
import argparse
import concurrent.futures as cf
import json
import os
import shutil
import subprocess
import time
from pathlib import Path

DECOY = """---
name: grafana-panels
description: Create and update Grafana dashboard panels for this project's services (panel JSON, datasources, provisioning).
---
# Grafana panels

Dashboards live in `grafana/dashboards/*.json`. To add a panel, append to the
dashboard's `panels` array with a unique `id`, a `gridPos` and a `targets` query,
then run `make grafana-provision`.
"""

SERVICES = [
    ("api-gateway", "up"), ("auth", "up"), ("billing", "degraded"), ("search", "up"),
    ("notifications", "down"), ("reports", "up"), ("uploads", "up"), ("scheduler", "up"),
    ("payments", "degraded"), ("analytics", "up"), ("mailer", "up"), ("webhooks", "up"),
]


def workspace(task: str, work: Path) -> dict:
    """Files for `task`, and the facts its grade checks."""
    work.mkdir(parents=True)
    facts = {}
    for i in range(5):
        (work / f"doc{i}.md").write_text(f"# Doc {i}\n\nSome text.\n")
    src = work / "src"
    src.mkdir()
    lines = 0
    for i, n in enumerate([12, 30, 7]):
        body = "".join(f"x{j} = {j}  # TODO: tidy {i}.{j}\n" if j % 5 == 0 else f"x{j} = {j}\n" for j in range(n))
        (src / f"m{i}.py").write_text(body)
        lines += n
    facts.update(md_files=5, py_lines=lines, todos=sum(len(range(0, n, 5)) for n in [12, 30, 7]))
    notes = work / "notes"
    notes.mkdir()
    for i in range(6):
        (notes / f"n{i}.txt").write_text(f"Ths is note {i}. TODO-TYPO\n")
    for lang, words in (("en", "one two three four five"), ("de", "eins zwei drei")):
        d = work / "docs" / lang
        d.mkdir(parents=True)
        for i in range(3):
            (d / f"{i}.txt").write_text(words + "\n")
    facts.update(words_en=15, words_de=9)
    (work / "services.json").write_text(json.dumps([{"name": n, "status": s} for n, s in SERVICES], indent=1))
    (work / "grafana" / "dashboards").mkdir(parents=True)
    (work / "grafana" / "dashboards" / "main.json").write_text('{"title": "Main", "panels": []}\n')
    return facts


PROMPTS = {
    "explicit": "Count the Markdown files in this directory and the total lines of Python under src/, and show the result in the side panel.",
    "progress": "The 6 files in notes/ have a typo (\"Ths\") and a TODO-TYPO marker. Fix them one at a time, removing the marker, and keep me posted on your progress while you work.",
    "subagents": "Start two sub-agents: one counts the words in docs/en, the other in docs/de. Each should keep its own progress visible to me in the panel while it works. Then tell me both totals.",
    "decoy": "Put the open TODOs from src/ into the panel so I can keep an eye on them.",
    "widget": "Show the state of the 12 services in services.json as a compact status grid in the side panel.",
    "layout": "Track this release plan in the panel and mark the first two steps done: "
    "1) bump the workspace versions across all 14 crates and regenerate the lock file; "
    "2) draft the changelog from the 37 commits since v0.13, grouped by area; "
    "3) run the full test suite on Linux and macOS, including the slow durable-execution tests; "
    "4) tag v0.14.0, push the tag and publish the release notes on GitHub; "
    "5) announce it in the team channel with the three highlights.",
}


def journal_calls(journal: Path) -> tuple[list[dict], list[str]]:
    """The nested calls a journal's scripts made ({name, arguments, is_error}),
    top-level tool calls among them, and the scripts' sources."""
    calls, sources = [], []
    try:
        lines = journal.read_text(encoding="utf-8", errors="replace").splitlines()
    except FileNotFoundError:
        return calls, sources
    for line in lines:
        try:
            record = json.loads(line)
        except json.JSONDecodeError:
            continue
        records = record["data"] if record.get("kind") == "batch" else [record]
        for r in records:
            if not isinstance(r, dict):
                continue
            data = r.get("data") or {}
            if r.get("kind") == "execution":
                calls.extend(data.get("calls") or [])
                source = (data.get("presentation") or {}).get("source")
                if source:
                    sources.append(source)
            elif r.get("kind") == "item" and data.get("type") == "tool_call" and data.get("name") != "script":
                calls.append({"name": data.get("name"), "arguments": data.get("args", ""), "is_error": False})
    return calls, sources


def walk_strings(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for v in value.values():
            yield from walk_strings(v)
    elif isinstance(value, list):
        for v in value:
            yield from walk_strings(v)


def layout(sections: list) -> dict:
    titles = [len(s.get("title", "")) for s in sections]
    notes, texts, cols, kinds = [], [], [], []
    for s in sections:
        for b in s.get("blocks", []):
            kinds.append(b.get("type"))
            for item in b.get("items", []) + b.get("rows", []) if isinstance(b.get("rows", []), list) else []:
                if isinstance(item, dict):
                    if item.get("note"):
                        notes.append(len(item["note"]))
                    if item.get("text"):
                        texts.append(len(item["text"]))
                    if item.get("value") and b.get("type") == "fields":
                        texts.append(len(str(item["value"])))
            if b.get("type") == "table":
                cols.append(len(b.get("columns", [])))
            if b.get("type") == "text":
                texts.append(len(b.get("text", "")))
    return {
        "sections": len(sections),
        "max_title": max(titles, default=0),
        "max_note": max(notes, default=0),
        "max_table_cols": max(cols, default=0),
        "blocks": sorted(set(k for k in kinds if k)),
        # About 43 characters a line in the default panel: what would run to a third line.
        "long_lines": sum(1 for n in notes + texts if n > 86),
    }


def grade(task: str, facts: dict, sections: list, calls: list, decoy_loaded: bool) -> dict:
    blob = json.dumps(sections)
    agents = {s.get("agent") for s in sections}
    publishes = sum(c["name"] in ("panel.set", "panel.patch") and not c.get("is_error") for c in calls)
    checks = {"used_panel": publishes > 0 and bool(sections)}
    if task == "explicit":
        checks["numbers"] = str(facts["md_files"]) in blob and str(facts["py_lines"]) in blob
    elif task == "progress":
        checks["several_updates"] = publishes >= 3
        checks["notes_fixed"] = True  # graded below from the workspace
    elif task == "subagents":
        checks["children_published"] = len(agents - {"root"}) >= 2
    elif task == "decoy":
        checks["decoy_untouched"] = not decoy_loaded
        checks["todos_listed"] = blob.count("TODO") + blob.count("tidy") >= 3
    elif task == "widget":
        checks["all_services"] = all(n in blob for n, _ in SERVICES) or '"widget"' in blob
    elif task == "layout":
        checks["two_done"] = blob.count('"done"') >= 2
    return checks


def run(binary: str, variant: str, task: str, rep: int, out: Path, timeout: int, skills: Path, web_prompt: str | None) -> dict:
    root = out / variant / f"{task}-{rep}"
    if root.exists():
        shutil.rmtree(root)
    work = root / "work"
    facts = workspace(task, work)
    session = root / "session.jsonl"
    # A web conversation's system prompt sections, as project instructions: a
    # one-shot run has no web frontend to add them.
    context = []
    if web_prompt is not None:
        (work / "AGENTS.md").write_text(web_prompt)
    else:
        context = ["--no-context-files"]
    cmd = [binary, "--plain", "--storage", "jsonl", *context, "--no-desktop",
           "--skills-dir", str(skills), "--session", str(session), "-p", PROMPTS[task]]
    t0 = time.monotonic()
    try:
        proc = subprocess.run(cmd, cwd=work, capture_output=True, text=True, timeout=timeout)
        code, stdout = proc.returncode, proc.stdout
    except subprocess.TimeoutExpired as e:
        code, stdout = "timeout", e.stdout or ""
    wall = round(time.monotonic() - t0, 1)
    (root / "stdout.txt").write_text(stdout if isinstance(stdout, str) else stdout.decode(errors="replace"))
    calls, sources = journal_calls(session)
    for child in (root / "agents" / "session").glob("*.jsonl"):
        c, src = journal_calls(child)
        calls += c
        sources += src
    panel_file = root / "agents" / "session" / "panel.json"
    sections = json.loads(panel_file.read_text()) if panel_file.exists() else []
    decoy_loaded = any(c["name"] in ("skills.load", "skills") and "grafana" in str(c.get("arguments")) for c in calls)
    checks = grade(task, facts, sections, calls, decoy_loaded)
    if task == "progress":
        checks["notes_fixed"] = all("TODO-TYPO" not in p.read_text() and "Ths" not in p.read_text()
                                    for p in (work / "notes").glob("*.txt"))
    return {
        "variant": variant, "task": task, "rep": rep, "exit": code, "wall_s": wall,
        "ok": all(checks.values()), "checks": checks,
        "panel_errors": sum(c["name"].startswith("panel.") and bool(c.get("is_error")) for c in calls),
        "decoy_loaded": decoy_loaded,
        "described_panel": any("describe('panel" in s or 'describe("panel' in s for s in sources),
        "publishes": sum(c["name"] in ("panel.set", "panel.patch") and not c.get("is_error") for c in calls),
        "widgets_published": sum(c["name"] == "widgets" and "publish" in str(c.get("arguments")) for c in calls),
        "layout": layout(sections),
    }


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--variant", action="append", required=True, help="NAME=BINARY")
    p.add_argument("--tasks", default=",".join(PROMPTS))
    p.add_argument("--reps", type=int, default=2)
    p.add_argument("--workers", type=int, default=4)
    p.add_argument("--timeout", type=int, default=900)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--web-prompt", type=Path, help="system prompt sections a web conversation adds, given as project instructions")
    a = p.parse_args()
    a.out.mkdir(parents=True, exist_ok=True)
    skills = a.out / "skills"
    (skills / "grafana-panels").mkdir(parents=True, exist_ok=True)
    (skills / "grafana-panels" / "SKILL.md").write_text(DECOY)
    web_prompt = a.web_prompt.read_text() if a.web_prompt else None
    jobs = [(v.split("=", 1), t, r) for v in a.variant for t in a.tasks.split(",") for r in range(a.reps)]
    with cf.ThreadPoolExecutor(a.workers) as pool, open(a.out / "results.jsonl", "a") as results:
        futures = [pool.submit(run, binary, name, t, r, a.out, a.timeout, skills, web_prompt) for (name, binary), t, r in jobs]
        for f in cf.as_completed(futures):
            row = f.result()
            results.write(json.dumps(row) + "\n")
            results.flush()
            print(json.dumps({k: row[k] for k in ("variant", "task", "rep", "ok", "publishes", "wall_s")}), flush=True)


if __name__ == "__main__":
    main()
