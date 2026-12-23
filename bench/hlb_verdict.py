"""The Harness Leaderboard's verdict for each trial, computed by the board's own code.

Runs inside the board's code, pinned to a commit (bench/hlb_score.py BOARD_COMMIT checks it out and
puts it on PYTHONPATH):

    PYTHONPATH=<checkout> uv run --no-project --python 3.12 --with huggingface-hub==1.33.0 \
        python bench/hlb_verdict.py INPUTS.json > verdicts.jsonl

INPUTS.json is a list of {"dir": a Harbor trial directory, "harness": its arm, "run_id",
"benchmark": the board's name, "invalid": the run's invalid.json or null}; bench/hlb_score.py
board_verdicts writes it. Per trial, the board's pipeline, called unchanged:

1. The facts: hlb.scoring.trial_facts(result.json, meter log, answer_key evidence).
2. The answer-key evidence: hlb.answer_keys.trial_evidence on the meter's record (a board trial), or,
   for our trials, which have no meter, hlb.answer_keys.detect on the same messages read from the
   trial's ATIF trajectory (atif_messages). The fingerprints are the board's
   (hlb/data/answer-keys/<bench>.json). The board ships none for DeepSWE, so a DeepSWE trial never
   counts as having received the answer key, there as here.
3. The rules a maintainer wrote: hlb.scoring.rule_verdict with the run's invalid.json (ours: an
   optional invalid.json next to manifest.json; none means no rule).
4. The outcome: hlb.scoring.judged, plus hlb.scoring.exhausted over each (arm, task)'s attempts
   (provider failures that fill open attempts as fails), then the published reason
   (hlb.results._reason).
5. The review flags: hlb.atif_scan.scan_trial (atif-scan at the board's pinned version, plus the
   Harbor task-material check lookup.harbor_task_received on Terminal-Bench). A flag never changes a
   verdict on the board: a flagged pass waits for a maintainer, who writes a fail rule or clears it.
   So a flagged pass is reported as "review", not counted either way here.

The only part that is not the board's code is the meter log for our trials (synth_meter): one row
per model call read from the trajectory, and how the run ended (a provider error status, if the
harness ended on one). The board's meter writes the same fields; scoring.outcome reads only the
call count and the last call's status.
"""

from __future__ import annotations

import argparse
import json
import re
from collections import defaultdict
from pathlib import Path
from typing import Any

# The board's modules are imported where they are used, so the parts that read our own files
# (atif_messages, provider_end, synth_meter) load and are tested without the board's code.

PUBLIC_VERDICT = {"pass": "pass", "fail": "fail", "infra": "infra-excluded", "cancelled": "cancelled"}


def _text(content: Any) -> str:
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "\n".join(p.get("text", "") if isinstance(p, dict) else str(p) for p in content)
    return "" if content is None else json.dumps(content)


def atif_messages(trajectory: dict[str, Any]) -> list[dict[str, Any]]:
    """A trajectory's messages in the shape answer_keys.detect reads from the meter's record:
    what the model received (user and system messages, tool results) and what it produced (its
    text, reasoning and tool-call arguments), in order."""
    msgs: list[dict[str, Any]] = []
    for step in trajectory.get("steps") or []:
        source = step.get("source")
        if source in ("user", "system"):
            msgs.append({"seq": len(msgs), "role": source, "text": _text(step.get("message"))})
            continue
        calls = [{"name": c.get("function_name") or "", "args": a if isinstance(a := c.get("arguments"), str) else json.dumps(a)}
                 for c in step.get("tool_calls") or []]
        msgs.append({"seq": len(msgs), "role": "assistant", "text": _text(step.get("message")),
                     "reasoning": step.get("reasoning_content") or "", "calls": calls})
        for res in (step.get("observation") or {}).get("results") or []:
            msgs.append({"seq": len(msgs), "role": "tool", "text": _text(res.get("content"))})
    return msgs


_BRUH_END = re.compile(r"deepseek: (?:request interrupted|(\d{3})\b)")


def provider_end(trial: Path) -> int | None:
    """The status of the model call a harness run ended on, when it ended on one: bruh's last
    provider error (an interrupted stream counts as the meter's 599), OpenCode's last error event."""
    exit_file = trial / "agent" / "bruh.exit"
    if exit_file.is_file():
        if exit_file.read_text().strip() in ("", "0"):
            return None
        tail = (trial / "agent" / "bruh.txt").read_text(errors="replace")[-4000:]
        found = _BRUH_END.findall(tail)
        return (int(found[-1]) if found[-1] else 599) if found else None
    log = trial / "agent" / "opencode-v2.txt"
    if log.is_file():
        last = None
        for line in log.read_text(errors="replace").splitlines():
            if '"error"' in line:
                try:
                    event = json.loads(line)
                except ValueError:
                    continue
                if isinstance(event, dict) and event.get("type") == "error":
                    last = event
        if last:
            err = last.get("error") or {}
            status = err.get("status") or (err.get("data") or {}).get("statusCode")
            return int(status) if status else None
    return None


def synth_meter(trial: Path, trajectory: dict[str, Any] | None) -> str:
    """A meter log for a trial that ran without the board's meter: one row per model call (an agent
    step of the trajectory) with its usage, and the call the run ended on if it ended on an error."""
    rows = []
    for step in (trajectory or {}).get("steps") or []:
        if step.get("source") != "agent":
            continue
        m = step.get("metrics") or {}
        rows.append({"method": "POST", "path": "/chat/completions", "status": 200, "ts": len(rows),
                     "input": m.get("prompt_tokens") or 0, "cached": m.get("cached_tokens") or 0,
                     "output": m.get("completion_tokens") or 0, "finish_reason": "stop"})
    if (status := provider_end(trial)) is not None:
        rows.append({"method": "POST", "path": "/chat/completions", "status": status, "ts": len(rows)})
    return "\n".join(json.dumps(r) for r in rows)


def _read(path: Path) -> str | None:
    return path.read_text(errors="replace") if path.is_file() else None


def trial_fact(trial: Path, harness: str, run_id: str, bench: str, answer_source: str) -> tuple[dict[str, Any], dict[str, Any]]:
    """The board's fact of a trial, and how its evidence was read."""
    from hlb import answer_keys, scoring

    result = json.loads((trial / "result.json").read_text())
    traj_path = trial / "agent" / "trajectory.json"
    trajectory = json.loads(traj_path.read_text(errors="replace")) if traj_path.is_file() else None
    meter = _read(trial / "agent" / "hlb-meter.jsonl")
    record = _read(trial / answer_keys.RECORD_COPY)
    how = {"meter": "board" if meter is not None else "synthesized"}
    if meter is None:
        meter = synth_meter(trial, trajectory)
    if answer_source == "record" and record is not None:
        copy = json.loads(c) if (c := _read(trial / answer_keys.COPY_STATE)) else None
        evidence = answer_keys.trial_evidence(bench, scoring.task_key(result), record, meter, copy)
        how["answer_key"] = "record"
    else:
        keys = answer_keys.load(bench)
        task = scoring.task_key(result)
        fp = keys["tasks"].get(task) if keys else None
        evidence = {"version": answer_keys.VERSION, "record": "trajectory" if trajectory else "missing",
                    **answer_keys.detect(bench, atif_messages(trajectory) if trajectory else [], fp)}
        how["answer_key"] = "trajectory" if keys else "no fingerprints"
    fact = scoring.trial_facts(result, meter, harness=harness, run_id=run_id, benchmark=bench, answer_key=evidence)
    return fact, how


def verdicts(inputs: list[dict[str, Any]], *, answer_source: str, scan: bool) -> list[dict[str, Any]]:
    """inputs: {"dir", "harness", "run_id", "benchmark", "invalid" (the run's invalid.json or None)}."""
    from hlb import atif_scan, results, scoring

    facts, hows, invalid = [], {}, {}
    for item in inputs:
        fact, how = trial_fact(Path(item["dir"]), item["harness"], item["run_id"], item["benchmark"], answer_source)
        fact["_dir"] = item["dir"]
        facts.append(fact)
        hows[fact["id"]] = how
        invalid[item["run_id"]] = item.get("invalid")
    rules = scoring.rule_verdicts(facts, invalid, public=True)
    exhausted: set[str] = set()
    by_task: dict[tuple[str, str, str], list[dict[str, Any]]] = defaultdict(list)
    for f in facts:
        by_task[(f["harness"], f["benchmark"], f["task"])].append(f)
    for attempts in by_task.values():
        attempts.sort(key=lambda f: f["id"])
        exhausted |= {f["id"] for f in scoring.exhausted(attempts, 3, verdicts=rules)}
    out = []
    for f in facts:
        o = "fail" if f["id"] in exhausted else scoring.judged(f, rules)
        row = {"id": f["id"], "trial": f["trial"], "run_id": f["run_id"], "harness": f["harness"], "benchmark": f["benchmark"],
               "task": f["task"], "reward": f["reward"], "exception": f["exception"], "outcome": o,
               "verdict": PUBLIC_VERDICT[o], "reason": results._reason({**f, "_outcome": o}, rules.get(f["id"])),
               "answer_key": {"received": [r["kind"] for r in (f["answer_key"] or {}).get("received") or []],
                              "n_requested": (f["answer_key"] or {}).get("n_requested", 0), "record": (f["answer_key"] or {}).get("record")},
               "evidence": hows[f["id"]], "meter": {k: (f["meter"] or {}).get(k) for k in ("n_calls", "last_status", "input", "cached", "output")}}
        if scan:
            rec = atif_scan.scan_trial({**f, "trial": f["trial"]}, Path(f["_dir"]))
            row["scan"] = {"status": rec["status"], "severity": rec["severity"], "flags": rec["flags"], "scanner": rec["scanner"]}
            # The board's review queue: a scored pass flagged critical, high or medium (atif_scan._review_groups).
            row["review"] = o == "pass" and rec["severity"] in atif_scan.FLAG_SEVERITIES
        out.append(row)
    return out


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("inputs", type=Path, help="JSON list of {dir, harness, run_id, benchmark, invalid}")
    ap.add_argument("--answer-source", choices=("record", "trajectory"), default="record",
                    help="read the answer-key evidence from the meter's record where a trial has one (the board's way), or always from the trajectory")
    ap.add_argument("--no-scan", action="store_true", help="skip atif-scan")
    args = ap.parse_args()
    for row in verdicts(json.loads(args.inputs.read_text()), answer_source=args.answer_source, scan=not args.no_scan):
        print(json.dumps(row))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
