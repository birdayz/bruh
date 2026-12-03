"""Classify failed top-level calls in script mode; diagnostic, not grading."""
import json
import re
import sys
from collections import Counter
from pathlib import Path


def failures(session):
    out = []

    def visit(r):
        if r.get("kind") == "batch":
            for x in r["data"]:
                visit(x)
        elif r.get("kind") == "item" and r["data"]["type"] == "tool_result" and r["data"].get("is_error"):
            out.append(r["data"]["output"])

    for line in session.read_text().splitlines():
        r = json.loads(line)
        if "kind" in r:
            visit(r)
    return out


def classify(text):
    try:
        value = json.loads(text)
        err = value.get("error") or text if isinstance(value, dict) else text
    except (ValueError, TypeError):
        err = text
    if not isinstance(err, str):
        err = json.dumps(err)
    rules = [
        ("top-level return", r"'return' statement"),
        ("missing import", r"is not defined"),
        ("wrong argument names", r"invalid host input|required property|additional propert"),
        ("tool error (expected)", r"customer \d+ (?:not found|is archived)"),
        ("not a direct tool", r"not a direct tool"),
        ("host concurrency limit", r"host calls outstanding"),
        ("non-JSON result", r"finite, acyclic JSON"),
        ("value shape assumption", r"cannot read propert|undefined|not a function|not iterable"),
        ("syntax/type error", r"TS\(|SyntaxError|TypeError"),
    ]
    example = (err.strip().splitlines() or [""])[0][:140]
    for name, pattern in rules:
        if re.search(pattern, err, re.I):
            return name, example
    return "other", example


def main():
    root = Path(sys.argv[1])
    counts = Counter()
    examples = {}
    for run in sorted((root / "runs").iterdir()):
        if "-script-" not in run.name or not (run / "session.jsonl").exists():
            continue
        for f in failures(run / "session.jsonl"):
            kind, ex = classify(f)
            counts[(run.name.split("-script-")[0], kind)] += 1
            examples.setdefault(kind, ex)
    for (model, kind), n in sorted(counts.items()):
        print(f"{model:<20} {kind:<26} {n}")
    print()
    for k, ex in examples.items():
        print(f"{k}: {ex}")


if __name__ == "__main__":
    main()
