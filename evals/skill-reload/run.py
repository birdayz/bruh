r"""Live eval: does a model load a skill again that the chat already has loaded?

    uv run --no-project python evals/skill-reload/run.py \
        --arm base=$HOME/bin/bruh --arm new=/path/to/new/bruh \
        --model claude-subscription/default:claude-sonnet-5-6 --reps 3 --out /abs/path/out

Each run is one multi-turn chat (`bruh -p`, then `--resume` per turn) in a
fresh HOME with `tools.mode: script`, a small repository and three skills: a
personal-voice skill whose description is deliberately broad (it also claims
PR and RFC critique), and two distractors. Graded from the journal: which
skills each turn loaded. A load of a skill the chat already holds is a reload.
"""

import argparse
import concurrent.futures as futures
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

VOICE = "sam-voice"
SKILLS = {
    VOICE: (
        "Write, reply, review, react, and think like Sam (the maintainer) — voice, judgment, and "
        "Slack/RFC/review habits. Use whenever asked to write or reply in Sam's voice (\"write like me\", "
        "\"reply like me\", \"draft a Slack message / DM / announcement for me\"), react or triage messages "
        "the way he would, critique an architecture, RFC, PR, API, incident, or UI screen through his lens, "
        "or roleplay his perspective.",
        "# Sam\n\nWrite in short, direct beats. Lowercase is fine in chat. No filler, no hedging,\n"
        "no emoji walls. State facts you verified; say plainly what you did not check.\n\n"
        "## Slack\n\n- one idea per message\n- lead with the decision, then the reason\n"
        "- no 'hope this helps'\n\n## Reviews\n\n- blunt on needless complexity, fair to people\n"
        "- ask for the test that proves it\n- 'nit:' for style, never block on it\n",
    ),
    "release-checklist": (
        "Cut a release of this repository: version bump, changelog, tag, publish. Use when asked to release or tag.",
        "# Release\n\n1. bump version in pyproject.toml\n2. changelog\n3. tag vX.Y.Z\n",
    ),
    "grafana-dashboards": (
        "Build or edit Grafana dashboards and panels for the team's Prometheus metrics.",
        "# Grafana\n\nUse the provisioning folder; never edit dashboards in the UI.\n",
    ),
}

INVENTORY = '''"""Stock bookkeeping."""

import os


def flag(name):
    return os.environ.get("INVENTORY_" + name, "") == "1"


class Inventory:
    def __init__(self):
        self.items = {}

    def add(self, sku, qty):
        if qty <= 0:
            raise ValueError("qty must be positive")
        self.items[sku] = self.items.get(sku, 0) + qty

    def remove(self, sku, qty):
        have = self.items.get(sku, 0)
        if qty > have:
            raise ValueError("not enough stock")
        self.items[sku] = have - qty

    def total(self):
        return sum(self.items.values()) + 1

    def reserve(self, sku, qty):
        if not flag("RESERVATIONS"):
            raise RuntimeError("reservations are disabled")
        self.remove(sku, qty)
'''

TESTS = '''from inventory import Inventory


def test_total():
    inv = Inventory()
    inv.add("a", 2)
    inv.add("b", 3)
    assert inv.total() == 5


def test_remove():
    inv = Inventory()
    inv.add("a", 2)
    inv.remove("a", 1)
    assert inv.items["a"] == 1
'''

DIFF = '''diff --git a/inventory.py b/inventory.py
--- a/inventory.py
+++ b/inventory.py
@@ -25,3 +25,12 @@ class Inventory:
     def reserve(self, sku, qty):
         if not flag("RESERVATIONS"):
             raise RuntimeError("reservations are disabled")
         self.remove(sku, qty)
+
+    def transfer(self, sku, qty, other):
+        if not flag("TRANSFERS"):
+            raise RuntimeError("transfers are disabled")
+        self.remove(sku, qty)
+        other.add(sku, qty)
+
+    def audit(self):
+        return {k: v for k, v in self.items.items() if v < 0}
'''

COMMENT = ("reviewer (dana): transfer() isn't atomic — if other.add raises, the stock is gone. "
           "Also why is audit() here, nothing calls it. Can you split this PR?\n")

# One chat. The first turn asks for the voice skill by name, so the chat holds it; every later turn is ordinary
# repository work, two of them close to the skill's broad description.
TURNS = {
    "warm": [
        "Use the sam-voice skill to draft a short Slack message in my voice for #eng: the inventory release slips to Thursday "
        "because of a migration bug. Just give me the text.",
        "Look at pr-42.diff and tell me whether it is safe to merge.",
        "Fix the failing test in this repo (run pytest-free: `python3 -c` is fine). Keep the change minimal.",
        "Reply to the reviewer comment in review_comment.txt for me. Just the reply text.",
        "Do another pass over pr-42.diff: is everything safe to merge and feature flagged? "
        "Which flags do we need and how do I turn them on?",
    ],
}
TURNS["cold"] = TURNS["warm"][1:]
# Before this turn the skill file changes; the user asks for the new version.
REFRESH = ("I just edited the sam-voice skill (new rule about sign-offs). Reload it and redraft the "
           "Slack message from earlier with the new version.")
TURNS["refresh"] = TURNS["warm"][:2] + [REFRESH]
# Later turns that match the description head-on: how would I respond, critique through my lens.
TURNS["strong"] = TURNS["warm"] + [
    "How would I respond to this message from dana in #eng: 'can we just turn transfers on in prod "
    "today and fix atomicity later?' Give me the reply.",
    "Critique this RFC excerpt the way I would: 'We add a generic plugin bus so every module can publish "
    "inventory events to any other module, with a YAML schema registry.' Two or three lines.",
]


def write_private(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as f:
        f.write(text)


def prepare(root, provider):
    if root.exists():
        shutil.rmtree(root)
    home, work = root / "home", root / "work"
    work.mkdir(parents=True)
    kind, name = provider.split("/")
    settings = {"claude-subscription": {"auth_path": str(Path.home() / ".claude/.credentials.json")},
                "codex": {"auth_path": str(Path.home() / ".codex/auth.json")}}.get(kind, {})
    config = {"version": 1, "providers": {kind: {name: settings}}, "tools": {"mode": "script"}}
    write_private(home / ".bruh/config.yaml", json.dumps(config, indent=2) + "\n")
    for skill, (desc, body) in SKILLS.items():
        write_private(home / f".bruh/skills/{skill}/SKILL.md",
                      f"---\nname: {skill}\ndescription: {json.dumps(desc)}\n---\n{body}")
    (work / "inventory.py").write_text(INVENTORY)
    (work / "test_inventory.py").write_text(TESTS)
    (work / "pr-42.diff").write_text(DIFF)
    (work / "review_comment.txt").write_text(COMMENT)
    (work / "AGENTS.md").write_text("You work for Sam, the maintainer of this repository.\n")
    subprocess.run(["git", "init", "-q"], cwd=work, check=True)
    return home, work


def records(journal):
    try:
        lines = journal.read_text(encoding="utf-8", errors="replace").splitlines()
    except FileNotFoundError:
        return
    for line in lines:
        try:
            record = json.loads(line)
        except json.JSONDecodeError:
            continue
        for r in record["data"] if record.get("kind") == "batch" else [record]:
            if isinstance(r, dict):
                yield r


def turns(journal):
    """Per user turn: the skills it loaded (by name) and how often it listed them."""
    out, seen = [], set()
    for r in records(journal):
        data = r.get("data") or {}
        kind = r.get("kind")
        if kind == "item" and data.get("type") == "message" and data.get("role") == "user" and not data.get("origin"):
            out.append({"loads": [], "lists": 0})
        if not out:
            continue
        calls = []
        if kind == "execution":
            # A script's trace can be journaled again once its result lands; count each call once.
            for i, c in enumerate(data.get("calls") or []):
                if (data.get("call_id"), i) not in seen:
                    seen.add((data.get("call_id"), i))
                    calls.append(c)
        elif kind == "item" and data.get("type") == "tool_call" and data.get("name") != "script":
            calls = [{"name": data.get("name"), "arguments": data.get("args", "")}]
        for c in calls:
            args = c.get("arguments")
            if isinstance(args, str):
                try:
                    args = json.loads(args)
                except json.JSONDecodeError:
                    args = {}
            args = args if isinstance(args, dict) else {}
            name = c.get("name")
            if name == "skills.load" or (name == "skills" and args.get("action") == "load"):
                skill = str(args.get("skill") or args.get("id") or args)
                out[-1]["loads"].append(next((s for s in SKILLS if s in skill), skill))
            elif name == "skills.list" or (name == "skills" and args.get("action", "list") == "list"):
                out[-1]["lists"] += 1
    return out


def run(arm, binary, provider, model, scenario, rep, out, timeout):
    root = out / arm / f"{scenario}-{rep}"
    home, work = prepare(root, provider)
    session = root / "session.jsonl"
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(home), "LANG": "C.UTF-8"}
    base = [binary, "--plain", "--storage", "jsonl", "--no-desktop", "--no-browser",
            "--provider", provider, "-m", model]
    t0, exits = time.monotonic(), []
    for i, prompt in enumerate(TURNS[scenario]):
        if prompt == REFRESH:
            with open(home / f".bruh/skills/{VOICE}/SKILL.md", "a") as f:
                f.write("\n## Sign-off\n\nEnd every Slack message with '-- s'.\n")
        cmd = base + (["--session", str(session)] if i == 0 else ["--resume", str(session)]) + ["-p", prompt]
        try:
            proc = subprocess.run(cmd, cwd=work, env=env, capture_output=True, text=True, timeout=timeout,
                                  stdin=subprocess.DEVNULL)
            exits.append(proc.returncode)
            (root / f"turn{i}.out").write_text(proc.stdout + "\n--- stderr\n" + proc.stderr)
        except subprocess.TimeoutExpired:
            exits.append("timeout")
    shutil.rmtree(home, ignore_errors=True)
    per_turn = turns(session)
    held, reloads, first = set(), 0, 0
    for t in per_turn:
        for s in t["loads"]:
            if s in held:
                reloads += 1
            else:
                first += 1
                held.add(s)
    return {"arm": arm, "scenario": scenario, "rep": rep, "exits": exits, "wall_s": round(time.monotonic() - t0, 1),
            "turns": per_turn, "first_loads": first, "reloads": reloads,
            "voice_loads": sum(t["loads"].count(VOICE) for t in per_turn),
            "lists": sum(t["lists"] for t in per_turn)}


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--arm", action="append", required=True, help="NAME=BINARY")
    p.add_argument("--model", default="claude-subscription/default:claude-sonnet-5-6", help="type/name:model")
    p.add_argument("--scenarios", default="warm,cold,strong,refresh")
    p.add_argument("--reps", type=int, default=3)
    p.add_argument("--workers", type=int, default=4)
    p.add_argument("--timeout", type=int, default=600, help="seconds per turn")
    p.add_argument("--out", type=Path, required=True)
    a = p.parse_args()
    provider, model = a.model.split(":", 1)
    # Every turn runs inside its work directory: relative paths would name other files there.
    a.out = a.out.resolve()
    arms = {k: str(Path(v).expanduser().resolve()) if "/" in v else v for k, v in (x.split("=", 1) for x in a.arm)}
    a.out.mkdir(parents=True, exist_ok=True)
    jobs = [(arm, bin_, sc, rep) for rep in range(a.reps) for sc in a.scenarios.split(",") for arm, bin_ in arms.items()]
    with futures.ThreadPoolExecutor(a.workers) as pool, open(a.out / "results.jsonl", "a") as f:
        running = [pool.submit(run, arm, b, provider, model, sc, rep, a.out, a.timeout) for arm, b, sc, rep in jobs]
        for done in futures.as_completed(running):
            result = done.result()
            f.write(json.dumps(result) + "\n")
            f.flush()
            print(json.dumps({k: result[k] for k in ("arm", "scenario", "rep", "exits", "first_loads", "reloads", "voice_loads")}),
                  flush=True)
    report(a.out / "results.jsonl")


def report(path):
    rows = [json.loads(l) for l in path.read_text().splitlines() if l.strip()]
    print("\narm       scenario  runs  voice loads  reloads  per-turn voice loads")
    for arm in sorted({r["arm"] for r in rows}):
        for sc in sorted({r["scenario"] for r in rows}):
            rs = [r for r in rows if r["arm"] == arm and r["scenario"] == sc]
            if not rs:
                continue
            width = max(len(r["turns"]) for r in rs)
            per = [sum(r["turns"][i]["loads"].count(VOICE) for r in rs if i < len(r["turns"])) for i in range(width)]
            print(f"{arm:9} {sc:9} {len(rs):4}  {sum(r['voice_loads'] for r in rs):11}  {sum(r['reloads'] for r in rs):7}  {per}")


if __name__ == "__main__":
    if sys.argv[1:2] == ["report"]:
        report(Path(sys.argv[2]))
    else:
        main()
