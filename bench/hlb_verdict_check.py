#!/usr/bin/env python3
# /// script
# requires-python = ">=3.12"
# ///
"""Check bench/hlb_verdict.py against verdicts the board published.

    uv run bench/hlb_verdict_check.py [--per-reason N] [--model-folder DeepSeek-V4.1-Flash_high]

Samples trials from the board's published trials.csv files (results/<harness>/<model>_<effort>/
<benchmark>/), N per (benchmark, verdict, reason), and downloads each trial's public files
(result.json, the meter log and record, the ATIF trajectory) and its run's invalid.json. Runs the
board's pipeline at BOARD_COMMIT on them twice: as the board does (answer-key evidence from the
meter's record) and as for our trials (from the trajectory), and compares both with the published
verdict and reason. A mismatch is printed with the trial's path.
"""

from __future__ import annotations

import argparse
import csv
import io
import json
import random
import sys
import urllib.error
import urllib.request
from collections import Counter, defaultdict
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from bench import hlb_score  # noqa: E402

BUCKET = "https://huggingface.co/buckets/harness-hub/harness-leaderboard/resolve/"
CACHE = hlb_score.ROOT / "bench" / ".cache" / "hlb-board-trials"
FILES = ("result.json", "agent/hlb-meter.jsonl", "hlb-record.jsonl", "hlb-record-copy.json", "agent/trajectory.json")


def get(path: str) -> bytes | None:
    try:
        return urllib.request.urlopen(BUCKET + path, timeout=120).read()
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return None
        raise


def cached(path: str) -> Path | None:
    out = CACHE / path
    missing = out.with_name(out.name + ".missing")
    if out.is_file():
        return out
    if missing.is_file():
        return None
    data = get(path)
    out.parent.mkdir(parents=True, exist_ok=True)
    if data is None:
        missing.write_text("")
        return None
    out.write_bytes(data)
    return out


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--per-reason", type=int, default=6)
    ap.add_argument("--model-folder", default="DeepSeek-V4.1-Flash_high")
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--harness", help="only this harness's trials (e.g. opencode, whose ATIF trajectory carries every tool result)")
    args = ap.parse_args()
    index = json.loads(get(f"releases/{hlb_score.BOARD_RELEASE}/index.json") or get("results/index.json"))
    if index.get("release") != hlb_score.BOARD_RELEASE:
        print(f"note: the published results are release {index.get('release')}, the code {hlb_score.BOARD_RELEASE}", file=sys.stderr)
    groups: dict[tuple[str, str, str], list[dict]] = defaultdict(list)
    for path in index["files"]:
        if f"/{args.model_folder}/" in path and path.endswith("trials.csv"):
            for row in csv.DictReader(io.StringIO(cached(path).read_text())):
                if args.harness and row["harness"] != args.harness:
                    continue
                groups[(row["benchmark"], row["verdict"], row["verdict_reason"])].append(row)
    rng = random.Random(args.seed)
    sample = [r for key in sorted(groups) for r in rng.sample(groups[key], min(args.per_reason, len(groups[key])))]
    # A provider-exhausted fail is judged over every attempt of its setup's task: take them all.
    every = [r for rows in groups.values() for r in rows]
    for r in [r for r in sample if r["verdict_reason"] == "provider_exhausted"]:
        sample += [s for s in every if (s["harness"], s["benchmark"], s["task"]) == (r["harness"], r["benchmark"], r["task"]) and s not in sample]
    # A rule covers a trial in every run that holds it (scoring.rule_verdicts): the run it ran in and
    # every run that reused it. Rules naming a trial in another run of the model's are taken along.
    family = args.model_folder.split("_")[0].lower().replace(".", "-")
    rules: dict[str, list[dict]] = {}
    for run in index["runs"]:
        if family in run and (inv := cached(f"runs/{run}/invalid.json")):
            rules[run] = json.loads(inv.read_text()).get("rules", [])
    inputs, expected = [], {}
    for row in sample:
        base = row["trial_path"].rstrip("/")
        for f in FILES:
            cached(f"{base}/{f}")
        own = rules.get(row["run_id"], [])
        named = [r for run, rs in rules.items() if run != row["run_id"] for r in rs if row["trial"] in r.get("trials", [])]
        inputs.append({"dir": str(CACHE / base), "harness": row["harness"], "run_id": row["run_id"], "benchmark": row["benchmark"],
                       "invalid": {"rules": own + named}})
        expected[row["trial_id"]] = row
    print(f"{len(sample)} published trials of {args.model_folder}, board code {hlb_score.BOARD_COMMIT[:12]} (release {hlb_score.BOARD_RELEASE})")
    ok = True
    for source in ("record", "trajectory"):
        rows = hlb_score.board_verdicts(inputs, answer_source=source, scan=False)
        tally: Counter = Counter()
        for r in rows:
            e = expected[r["id"]]
            same = (r["verdict"], r["reason"]) == (e["verdict"], e["verdict_reason"])
            tally[(e["benchmark"], e["verdict"], e["verdict_reason"], same)] += 1
            if not same:
                ok = ok and source == "trajectory"
                print(f"  [{source}] MISMATCH {e['trial_path']}: published {e['verdict']}/{e['verdict_reason']}, "
                      f"computed {r['verdict']}/{r['reason']} (answer key {r['answer_key']}, meter {r['meter']})")
        print(f"answer-key evidence from the {source}:")
        for (bench, verdict, reason, same), n in sorted(tally.items()):
            print(f"  {bench:20} {verdict:15} {reason:18} {'match' if same else 'MISMATCH'} {n}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
