"""Run the edit-format micro-benchmark: one model, one-shot prompts through bruh.

    uv run --no-project --with diff-match-patch python run.py \
        --model codex/default:gpt-6.2-sol:medium --out results/gpt-6.2-sol --workers 16

Each (case, format) is one fresh bruh session: the prompt shows the file the way
the format expects and asks for only the edit. The answer is applied by the
format's reference applier and graded byte for byte. When the applier rejects the
answer, its error goes back once in the same session (--resume) and the second
answer is graded too: that is what an agent loop would see.

Results land in OUT/<format>/<case>.json (existing ones are skipped, so a run can
be resumed), sessions in OUT/sessions/. report.py summarizes one or more OUTs.
"""

import argparse
import concurrent.futures as futures
import json
import os
import random
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import cases as corpus  # noqa: E402
import formats  # noqa: E402

TIMEOUT = 900
RATE_LIMIT_MARKERS = ("429", "403 forbidden", "rate limit", "rate_limit", "too many requests", "overloaded", "529", "usage limit")

ISOLATED_CONFIG = """version: 1
tools:
  mode: standard
providers:
  codex:
    default:
      client: upstream
      transport: auto
"""


def make_home(path: Path) -> Path:
    """A HOME with the user's provider credentials but no MCP servers or other
    startup work: every run would otherwise start the user's whole MCP fleet."""
    real = Path.home()
    (path / ".bruh").mkdir(parents=True, exist_ok=True)
    for name in (".codex", ".claude", ".claude.json", ".config", ".local", ".cache", ".gitconfig"):
        link, src = path / name, real / name
        if src.exists() and not link.exists() and not link.is_symlink():
            link.symlink_to(src)
    for name in ("claude-code-sdk", "models", "cache"):
        link, src = path / ".bruh" / name, real / ".bruh" / name
        if src.exists() and not link.exists() and not link.is_symlink():
            link.symlink_to(src)
    cfg = path / ".bruh" / "config.yaml"
    if not cfg.exists():
        cfg.write_text(ISOLATED_CONFIG)
    return path


def read_journal(session: Path):
    """Per turn: the assistant's text, usage summed over its model requests, tool calls."""
    turns = []

    def visit(rec):
        kind = rec.get("kind")
        if kind == "batch":
            for r in rec["data"]:
                visit(r)
        elif kind == "item":
            item = rec["data"]
            if item.get("type") == "message" and item.get("role") == "user":
                turns.append({"text": [], "usage": {}, "tool_calls": 0, "requests": 0})
            elif turns and item.get("type") == "message" and item.get("role") == "assistant":
                turns[-1]["text"].append(item.get("text") or "")
            elif turns and item.get("type") == "tool_call":
                turns[-1]["tool_calls"] += 1
        elif kind == "usage" and turns:
            turns[-1]["requests"] += 1
            for k, v in rec["data"].items():
                if isinstance(v, (int, float)):
                    turns[-1]["usage"][k] = turns[-1]["usage"].get(k, 0) + v

    if session.exists():
        for line in session.read_text().splitlines():
            try:
                visit(json.loads(line))
            except (ValueError, KeyError, TypeError):
                continue
    for t in turns:
        t["text"] = "\n".join(x for x in t["text"] if x)
    return turns


class Runner:
    def __init__(self, args):
        self.args = args
        parts = args.model.split(":")
        self.provider, self.model = parts[0], parts[1]
        self.effort = parts[2] if len(parts) > 2 else None
        self.out = Path(args.out).resolve()  # bruh runs in a temp cwd
        self.sessions = self.out / "sessions"
        self.sessions.mkdir(parents=True, exist_ok=True)
        self.env = {**os.environ}
        self.env.pop("BRUH_FIREFOX_PROFILE", None)
        if args.home:
            self.env["HOME"] = str(make_home(Path(args.home).resolve()))
        self.session_of = {}  # thread -> the session file its current job ended up in
        self.pause_until = 0.0
        self.lock = threading.Lock()

    def bruh(self, prompt: str, session: Path, resume: bool):
        cmd = [self.args.bruh, "--provider", self.provider, "--model", self.model]
        if self.effort:
            cmd += ["--effort", self.effort]
        cmd += ["-p", "--plain", "--no-context-files", "--no-browser", "--no-desktop", "--no-phone",
                "--no-skills", "--no-secrets", "--only", "read", "--storage", "jsonl", "--prompt-stdin"]
        cmd += ["--resume", str(session)] if resume else ["--session", str(session)]
        with tempfile.TemporaryDirectory(prefix="edit-formats-") as cwd:
            started = time.monotonic()
            try:
                p = subprocess.run(["nice", "-n", "10", *cmd], input=prompt, text=True, capture_output=True,
                                   cwd=cwd, env=self.env, timeout=TIMEOUT)
                code, err = p.returncode, p.stderr + p.stdout[-2000:]
            except subprocess.TimeoutExpired:
                code, err = None, "timeout"
        return code, err, round(time.monotonic() - started, 1)

    def turn(self, prompt: str, session: Path, resume: bool, index: int):
        """One model turn, retried on infrastructure failures with backoff."""
        last, limited = None, False
        for attempt in range(6 if not resume else 4):
            wait = self.pause_until - time.time()
            if wait > 0:
                time.sleep(wait)
            if not resume and attempt:
                # A fresh file: bruh ties a session path to its scratchpad owner.
                session.unlink(missing_ok=True)
                session = session.with_name(f"{session.name.split('.')[0]}.{attempt}.jsonl")
                self.session_of[threading.get_ident()] = session
            code, err, wall = self.bruh(prompt, session, resume)
            turns = read_journal(session)
            if len(turns) > index and turns[index]["text"].strip():
                return {**turns[index], "wall_s": wall}
            last = {"exit": code, "stderr": err[-1500:]}
            limited = any(m in err.lower() for m in RATE_LIMIT_MARKERS)
            delay = (30 if limited else 5) * (2 ** attempt) * (0.75 + random.random() / 2)
            if limited:
                with self.lock:
                    self.pause_until = max(self.pause_until, time.time() + delay)
            print(f"  retry {session.name} turn {index} ({'rate limit' if limited else code}) in {delay:.0f}s: "
                  + err.strip().splitlines()[-1][:200] if err.strip() else "", file=sys.stderr, flush=True)
            time.sleep(delay)
            if resume:
                # A failed resume may have left a half turn; drop back to a clean copy.
                backup = session.with_suffix(".turn1.jsonl")
                if backup.exists():
                    session.write_text(backup.read_text())
        if limited:
            raise RuntimeError(f"no answer after retries: {last}")
        # The model keeps producing no usable turn (e.g. Anthropic stops for tool_use
        # without a tool block when the model writes a tool call as text): score it.
        return {"text": "", "usage": {}, "tool_calls": 0, "requests": 0, "wall_s": 0, "no_answer": last}

    def attempt(self, fmt, case, answer):
        if not answer.strip():
            return {"outcome": "no_answer"}, formats.EditError("malformed", "Your reply was empty or could not be read.")
        try:
            result = fmt.apply(case["path"], case["original"], answer)
        except formats.EditError as e:
            return {"outcome": e.kind, "error": e.message[:4000]}, e
        except Exception as e:  # an applier crash is a malformed answer, but keep the trace
            return {"outcome": "malformed", "error": f"applier crashed: {e!r}"}, formats.EditError("malformed", str(e))
        g = formats.grade(case["expected"], result)
        row = {"outcome": g}
        if g != "exact":
            row["result_tail"] = result[-200:]
            row["diff"] = diff_excerpt(case["expected"], result)
        return row, None

    def run_one(self, fmt, case):
        dest = self.out / fmt.name / f"{case['id']}.json"
        if dest.exists():
            return json.loads(dest.read_text())
        session = self.sessions / f"{fmt.name}__{case['id']}.jsonl"
        prompt = formats.prompt(fmt, case["path"], case["original"], case["instruction"])
        for old in self.sessions.glob(f"{fmt.name}__{case['id']}.*jsonl"):
            if old.is_file():
                old.unlink()
        self.session_of[threading.get_ident()] = session
        t1 = self.turn(prompt, session, False, 0)
        session = self.session_of[threading.get_ident()]
        a1, err = self.attempt(fmt, case, t1["text"])
        row = {
            "case": case["id"], "format": fmt.name, "category": case["category"], "file": case["file"],
            "model": self.args.model, "prompt_chars": len(prompt), "view_chars": len(fmt.view(case["path"], case["original"])),
            "first": {**a1, "answer": t1["text"], "usage": t1["usage"], "tool_calls": t1["tool_calls"],
                      "requests": t1["requests"], "wall_s": t1["wall_s"]},
            "retry": None,
        }
        if err is not None and not self.args.no_retry:
            session.with_suffix(".turn1.jsonl").write_text(session.read_text())
            t2 = self.turn(formats.retry_prompt(err), session, True, 1)
            a2, _ = self.attempt(fmt, case, t2["text"])
            row["retry"] = {**a2, "answer": t2["text"], "usage": t2["usage"], "tool_calls": t2["tool_calls"],
                            "requests": t2["requests"], "wall_s": t2["wall_s"]}
            session.with_suffix(".turn1.jsonl").unlink(missing_ok=True)
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_text(json.dumps(row, indent=1, ensure_ascii=False))
        return row


def diff_excerpt(expected, result, limit=1500):
    import difflib

    d = difflib.unified_diff(expected.splitlines(keepends=True), result.splitlines(keepends=True),
                             "expected", "result", n=1)
    return "".join(d)[:limit]


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--model", required=True, help="provider:model[:effort], e.g. codex/default:gpt-6.2-sol:medium")
    ap.add_argument("--out", required=True)
    ap.add_argument("--bruh", default=os.environ.get("BRUH", str(Path.home() / "bin/bruh")))
    ap.add_argument("--home", help="run bruh with this isolated HOME (created: credentials linked, no MCP servers)")
    ap.add_argument("--formats", help="comma-separated format names (default: all)")
    ap.add_argument("--cases", help="comma-separated case ids or categories (default: all)")
    ap.add_argument("--workers", type=int, default=8)
    ap.add_argument("--no-retry", action="store_true", help="skip the error-feedback round")
    ap.add_argument("--print-prompt", metavar="FORMAT:CASE", help="print one prompt and exit")
    args = ap.parse_args()

    all_cases = corpus.load()
    if args.print_prompt:
        f, c = args.print_prompt.split(":")
        case = next(x for x in all_cases if x["id"] == c)
        print(formats.prompt(formats.FORMATS[f], case["path"], case["original"], case["instruction"]))
        return 0
    chosen_f = [formats.FORMATS[n] for n in args.formats.split(",")] if args.formats else list(formats.FORMATS.values())
    chosen_c = all_cases
    if args.cases:
        want = set(args.cases.split(","))
        chosen_c = [c for c in all_cases if c["id"] in want or c["category"] in want]
    runner = Runner(args)
    jobs = [(f, c) for c in chosen_c for f in chosen_f]
    random.Random(0).shuffle(jobs)  # spread long files and formats over the run
    done = 0
    with futures.ThreadPoolExecutor(args.workers) as pool:
        pending = {pool.submit(runner.run_one, f, c): (f, c) for f, c in jobs}
        for fut in futures.as_completed(pending):
            f, c = pending[fut]
            done += 1
            try:
                row = fut.result()
                r = row["retry"]
                print(f"[{done}/{len(jobs)}] {f.name:<15} {c['id']:<24} {row['first']['outcome']:<14}"
                      + (f" -> {r['outcome']}" if r else ""), flush=True)
            except Exception as e:
                print(f"[{done}/{len(jobs)}] {f.name:<15} {c['id']:<24} HARNESS {e!r}"[:400], flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
