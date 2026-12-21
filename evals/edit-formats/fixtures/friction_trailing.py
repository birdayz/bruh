"""Replay the script code models actually wrote, and grade how the runtime answers.

    uv run --no-project --offline python run.py --bruh ../../target/debug/bruh --out /tmp/friction

Each case in cases.py is a script a model wrote in a real session (sanitized),
together with what a good runtime does with it: either it just works
(`works`), or it fails with an error that tells the model how to fix it
(`hint`: every listed fragment appears in the error). The code runs through
bruh's mock provider in a fresh working copy: no model, no network.
"""

import argparse
import concurrent.futures as futures
import json
import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from cases import CASES  # noqa: E402
from heldout import HELDOUT  # noqa: E402

TIMEOUT = 120
CONFIG = '{"version": 1, "tools": {"mode": "script"}}\n'


def journal(session):
    calls, results, traces = [], {}, {}

    def visit(rec):
        kind = rec.get("kind")
        if kind == "batch":
            for r in rec["data"]:
                visit(r)
        elif kind == "execution":
            traces[rec["data"].get("call_id")] = rec["data"]
        elif kind == "item":
            item = rec["data"]
            if item.get("type") == "tool_call":
                calls.append(item)
            elif item.get("type") == "tool_result":
                results[item["id"]] = item

    if session.exists():
        for line in session.read_text().splitlines():
            try:
                visit(json.loads(line))
            except (ValueError, KeyError, TypeError):
                continue
    out = []
    for c in calls:
        r = results.get(c["id"], {})
        out.append({"name": c["name"], "output": r.get("output"), "is_error": r.get("is_error"),
                    "trace": traces.get(c["id"])})
    return out


def run_case(bruh, case):
    with tempfile.TemporaryDirectory(prefix=f"friction-{case['id']}-") as tmp:
        tmp = Path(tmp)
        work, home = tmp / "work", tmp / "home"
        work.mkdir()
        (home / ".bruh").mkdir(parents=True)
        config = json.loads(CONFIG)
        merge(config, case.get("config", {}))
        (home / ".bruh/config.yaml").write_text(json.dumps(config) + "\n")
        for rel, content in case.get("files", {}).items():
            p = work / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(content.encode() if isinstance(content, str) else content)
        session = tmp / "session.jsonl"
        fixture = tmp / "provider.json"
        # Several sources run as consecutive script calls in one session; the
        # last is graded (ids an earlier script found must still work).
        sources = case.get("steps") or [case["source"]]
        steps = [{"calls": [{"id": f"script-{i + 1}", "name": "script",
                             "args": json.dumps({"source": src, **case.get("args", {})})}]}
                 for i, src in enumerate(sources)]
        fixture.write_text(json.dumps({"steps": [*steps, {"text": "done"}]}))
        env = {**os.environ, "HOME": str(home), "BRUH_MOCK_SCRIPT": str(fixture), "TZ": "UTC"}
        env.pop("BRUH_FIREFOX_PROFILE", None)
        cmd = [bruh, "--plain", "--no-context-files", "--no-browser", "--no-desktop", "--no-skills",
               "--no-secrets", "--session", str(session), "--provider", "mock/default", "-p", "replay"]
        started = time.monotonic()
        try:
            proc = subprocess.run(cmd, cwd=work, env=env, stdin=subprocess.DEVNULL, capture_output=True,
                                  text=True, timeout=case.get("timeout", TIMEOUT))
            exit_code, stderr = proc.returncode, proc.stderr
        except subprocess.TimeoutExpired:
            exit_code, stderr = None, "timeout"
        wall = round(time.monotonic() - started, 2)
        scripts = [c for c in journal(session) if c["name"] == "script"]
        script = scripts[-1] if len(scripts) == len(sources) else None
        files = {}
        for rel in case.get("check_files", []):
            p = work / rel
            files[rel] = p.read_text(errors="replace") if p.exists() else None
    return grade(case, script, files, exit_code, stderr, wall)


def merge(base, extra): 
    for k, v in extra.items():    
        if isinstance(v, dict) and isinstance(base.get(k), dict):
            merge(base[k], v)
        else: 
            base[k] = v


def grade(case, script, files, exit_code, stderr, wall): 
    row = {"id": case["id"], "category": case["category"], "wall_s": wall}   
    if script is None or script["output"] is None:
        return {**row, "verdict": "harness", "detail": (stderr or "")[-1500:], "exit": exit_code}
    out, is_err = script["output"], bool(script["is_error"])
    row.update({"is_error": is_err, "output": out[-2500:]})
    exp = case["expect"]
    ok = True 
    reasons = []
    if "works" in exp:
        if is_err:
            ok = False
            reasons.append("errored")
        for frag in exp["works"]:
            if not matches(frag, out):
                ok = False
                reasons.append(f"missing {frag!r}")
        for frag in exp.get("absent", []):
            if matches(frag, out):
                ok = False
                reasons.append(f"unexpected {frag!r}")
        for rel, frags in exp.get("files", {}).items():
            text = files.get(rel)
            for frag in frags:
                if text is None or not matches(frag, text):
                    ok = False
                    reasons.append(f"{rel} missing {frag!r}")
    if "hint" in exp:
        if not is_err and not exp.get("hint_in_output"):
            ok = False
            reasons.append("expected a failure with a hint")
        for frag in exp["hint"]:
            if not matches(frag, out):
                ok = False
                reasons.append(f"hint lacks {frag!r}")
    return {**row, "verdict": "pass" if ok else "fail", "reasons": reasons}


def matches(frag, text):
    if frag.startswith("re:"):  
        return re.search(frag[3:], text) is not None
    return frag in text	


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bruh", default=os.environ.get("BRUH", str(HERE.parent.parent / "target/debug/bruh")))
    ap.add_argument("--cases", help="comma-separated case ids or categories")
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--out")
    ap.add_argument("-v", "--verbose", action="store_true")
    args = ap.parse_args()
    chosen = CASES + HELDOUT
    if args.cases:
        want = set(args.cases.split(","))
        chosen = [c for c in CASES + HELDOUT if c["id"] in want or c["category"] in want]
    bruh = str(Path(args.bruh).resolve())
    rows = []
    with futures.ThreadPoolExecutor(args.workers) as pool:
        jobs = {pool.submit(run_case, bruh, c): c for c in chosen}
        for f in futures.as_completed(jobs):
            c = jobs[f]
            try:
                rows.append(f.result())
            except Exception as e:  # infrastructure, not a grade
                rows.append({"id": c["id"], "category": c["category"], "verdict": "harness", "detail": repr(e)})
    rows.sort(key=lambda r: (r["category"], r["id"]))
    by_cat = {}
    for r in rows:
        d = by_cat.setdefault(r["category"], [0, 0])
        d[1] += 1
        d[0] += r["verdict"] == "pass"
        mark = "PASS" if r["verdict"] == "pass" else r["verdict"].upper()
        print(f"{mark:<8} {r['category']:<12} {r['id']:<34} {'; '.join(r.get('reasons', []))[:150]}")
        if args.verbose and r["verdict"] != "pass":
            print("    " + (r.get("output") or r.get("detail") or "").replace("\n", "\n    ")[:1200])
    print()
    for cat, (p, n) in sorted(by_cat.items()):
        print(f"  {cat:<12} {p}/{n}")
    passed = sum(r["verdict"] == "pass" for r in rows)
    print(f"{passed}/{len(rows)} pass")
    if args.out:
        Path(args.out).mkdir(parents=True, exist_ok=True)
        with open(Path(args.out) / "results.jsonl", "w") as sink:
            for r in rows:
                sink.write(json.dumps(r) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
