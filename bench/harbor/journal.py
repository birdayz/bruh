"""bruh's session journal (format v3), read for benchmarks. Standard library only.

One parser for two readers: the Harbor adapter (bruh_agent.py) turns it into a
trial's metadata and ATIF trajectory inside Harbor, and bench/tbench.py re-reads
the journals of finished runs, so a metric added here applies to old runs too.
"""

from __future__ import annotations

import json
import re
import statistics
from collections import Counter, deque
from collections.abc import Iterator
from pathlib import Path
from typing import Any


def _records(path: Path) -> Iterator[dict[str, Any]]:
    """Journal records in order, with batch envelopes opened.

    A killed process leaves half a line behind; that is the normal shape of a
    timed-out trial, not a reason to report nothing at all.
    """

    def expand(record: Any) -> Iterator[dict[str, Any]]:
        if not isinstance(record, dict):
            return
        if record.get("kind") == "batch":
            for inner in record.get("data") or []:
                yield from expand(inner)
        else:
            yield record

    for line in path.read_text(errors="replace").splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            yield from expand(json.loads(line))
        except json.JSONDecodeError:
            continue


# bash's own endings: "(exit 2)", "(exit 2, no output)", "(killed by signal)".
_EXIT = re.compile(r"\((exit -?\d+|killed by signal)(, no output)?\)\W*$")
_TIMEOUT = re.compile(r"\(timed out after \d+ms|\btimed out after \d+ms")
_EXIT_INSIDE = re.compile(r"\((exit -?\d+|killed by signal)(, no output)?\)")
_UNSUPPORTED = re.compile(r"ERR_NO_CRYPTO|is unavailable in scripts|is not supported|not implemented")
# The script runtime's parser reports like " x Expected ..." with a source frame.
_SYNTAX = re.compile(r"^\s*x |SyntaxError|Unexpected token|Expected .* but found")


def error_kind(name: str, output: str) -> str:
    """Why a tool call failed, in buckets that mean the same in both harnesses.

    `timeout`: the harness stopped a command that was still running.
    `exit`: the command ran and exited non-zero, which includes a grep that
    matched nothing at the end of a probe; often not a failure at all.
    `rejected`: the harness refused the call (unknown tool, bad arguments).
    `edit`: an edit the harness could not apply (text not found, ambiguous).
    `other`: everything else. tbench.py buckets Claude Code's results the same way.

    `script` failures add two: `syntax` (the TypeScript did not parse) and
    `unsupported` (an API the script runtime does not provide). A nested call's
    failure that the script let propagate keeps that call's bucket.
    """
    text = (output or "").strip()
    # "timed out after Nms" alone, from binaries that discarded the output, or
    # the output so far ending "(timed out after Nms and was stopped)".
    if text.startswith("timed out after") or _TIMEOUT.search(text):
        return "timeout"
    if text.startswith(("bad arguments", "invalid arguments", "unknown tool")):
        return "rejected"
    if name == "edit" or name.endswith(".edit"):
        return "edit"
    if _EXIT.search(text) or (name == "script" and _EXIT_INSIDE.search(text)):
        return "exit"
    if name == "bash":
        # A nested call's result is a clipped excerpt that may have lost the
        # "(exit N)" line; a bash failure that did not time out exited non-zero.
        return "exit"
    if name == "script":
        if _UNSUPPORTED.search(text):
            return "unsupported"
        if _SYNTAX.search(text):
            return "syntax"
    return "other"


def _millis(duration: Any) -> int:
    """A serde `Duration` ({secs, nanos}) as whole milliseconds."""
    if isinstance(duration, dict):
        return int(duration.get("secs", 0)) * 1000 + int(duration.get("nanos", 0)) // 1_000_000
    return 0


def goal_events(path: Path) -> dict[str, int]:
    """How the goal checker judged a --goal run: checks per verdict."""
    counts: Counter[str] = Counter()
    for record in _records(path):
        data = record.get("data")
        if record.get("kind") == "item" and isinstance(data, dict) and data.get("type") == "plugin" \
                and data.get("plugin") == "goal":
            payload = data.get("payload") or {}
            if payload.get("event") == "checked":
                counts[(payload.get("verdict") or {}).get("status", "?")] += 1
    return dict(counts)


def session_stats(path: Path) -> dict[str, Any]:
    """Totals from one bruh session journal (format v3).

    `input` is a prompt's size including its cached and cache-written parts —
    the same thing Harbor's Claude Code adapter calls prompt tokens — so the
    sums here line up with the other column. `context_final` is a level (the
    last prompt's size), not a sum.
    """
    usage = {"input": 0, "cached_input": 0, "cache_write": 0, "output": 0, "reasoning": 0}
    auxiliary = dict.fromkeys(usage, 0)
    steps = 0
    # Wall time spent waiting on the model (each request's own measurement),
    # in tools (each result's), and how many requests carried a measurement:
    # journals from before timing was recorded have none, which is not zero.
    model_ms = auxiliary_ms = timed_steps = 0
    ttfts: list[int] = []
    tool_ms: Counter[str] = Counter()
    error_kinds: Counter[str] = Counter()
    context_final = context_peak = 0
    calls: Counter[str] = Counter()
    errors: Counter[str] = Counter()
    nested_calls: Counter[str] = Counter()
    nested_errors: Counter[str] = Counter()
    nested_ms: Counter[str] = Counter()
    synthetic = compactions = 0
    # A result is matched to its call by id, and by order only when the id is
    # missing or unknown (a log truncated mid-batch).
    pending: dict[str, str] = {}
    awaiting: deque[str] = deque()

    for record in _records(path):
        kind, data = record.get("kind"), record.get("data")
        if not isinstance(data, (dict, list)):
            continue
        if kind == "usage" and isinstance(data, dict):
            steps += 1
            for key in usage:
                usage[key] += int(data.get(key) or 0)
            if data.get("elapsed_ms") is not None:
                timed_steps += 1
                model_ms += int(data["elapsed_ms"])
            if data.get("ttft_ms") is not None:
                ttfts.append(int(data["ttft_ms"]))
            context_final = int(data.get("input") or 0)
            context_peak = max(context_peak, context_final)
        elif kind == "auxiliary_usage" and isinstance(data, dict):
            for key in auxiliary:
                auxiliary[key] += int(data.get(key) or 0)
            auxiliary_ms += int(data.get("elapsed_ms") or 0)
        elif kind == "compacted":
            compactions += 1
        elif kind == "execution" and isinstance(data, dict):
            for call in data.get("calls") or []:
                name = call.get("name", "?")
                nested_calls[name] += 1
                nested_errors[name] += bool(call.get("is_error"))
                nested_ms[name] += int(call.get("elapsed_ms") or 0)
                if call.get("is_error"):
                    error_kinds[f"script>{error_kind(name, call.get('result', ''))}"] += 1
            omitted = data.get("omitted") or {}
            nested_calls["(omitted)"] += int(omitted.get("calls") or 0)
            nested_errors["(omitted)"] += int(omitted.get("failed") or 0)
        elif kind == "item" and isinstance(data, dict):
            match data.get("type"):
                case "tool_call":
                    name = data.get("name", "?")
                    calls[name] += 1
                    awaiting.append(name)
                    if call_id := data.get("id"):
                        pending[call_id] = name
                case "tool_result":
                    call_id = data.get("id")
                    name = pending.pop(call_id, "") if call_id else ""
                    if not name:
                        name = awaiting.popleft() if awaiting else "?"
                    elif name in awaiting:
                        awaiting.remove(name)
                    if data.get("is_error"):
                        errors[name] += 1
                        error_kinds[error_kind(name, data.get("output", ""))] += 1
                    tool_ms[name] += _millis(data.get("elapsed"))
                    if data.get("synthetic"):
                        synthetic += 1

    for counter in (nested_calls, nested_errors):
        if not counter["(omitted)"]:
            del counter["(omitted)"]
    total_calls, total_errors = sum(calls.values()), sum(errors.values())
    return {
        **usage,
        "auxiliary": {**auxiliary, "elapsed_ms": auxiliary_ms},
        "goal_checks": goal_events(path),
        "steps": steps,
        "timed_steps": timed_steps,
        "model_ms": model_ms if timed_steps else None,
        "ttft_ms_median": statistics.median(ttfts) if ttfts else None,
        # Summed per call: parallel calls overlap, so this can exceed wall time.
        "tool_ms": sum(tool_ms.values()),
        "tool_ms_by_tool": dict(tool_ms),
        "error_kinds": dict(error_kinds),
        "context_final": context_final,
        "context_peak": context_peak,
        "compactions": compactions,
        "tool_calls": dict(calls),
        "tool_errors": {k: v for k, v in errors.items() if v},
        "tool_call_total": total_calls,
        "tool_error_total": total_errors,
        "tool_error_rate": _rate(total_errors, total_calls),
        # Calls made from inside `script`: in script mode this is where the
        # bash, edit and read traffic actually is.
        "nested_calls": dict(nested_calls),
        "nested_errors": {k: v for k, v in nested_errors.items() if v},
        "nested_ms": dict(nested_ms),
        # The single sharpest harness signal: the model asked for an edit and
        # the harness could not apply it. Direct and nested together.
        "edit_failure_rate": _rate(
            errors.get("edit", 0) + nested_errors.get("edit", 0),
            calls.get("edit", 0) + nested_calls.get("edit", 0),
        ),
        # A tool result nobody reported means an interrupted run that the
        # repair path had to close.
        "synthetic_results": synthetic,
    }


# Shell commands that print a file back, for re-reads after an edit.
_SHOW = re.compile(r"\b(cat|sed -n|head|tail|nl)\b")
# Results the harness clipped (script output, bash output).
_CUT = ("[truncated:", "cut …]")
# A clipped script result's spill file, read back by the model.
_SPILL = ("bruh-script-output", "outputs/")
# The file holding an old result that requests carry as a stub.
_STUB = "bruh-result-"


def mechanisms(path: Path) -> dict[str, int]:
    """How the work was done, counted from one journal: the signals a harness
    change moves before pass rate or cost do.

    `edits`, `edit_failures`: edit calls, direct and nested, and those the
    harness could not apply. `rereads`: a script that shows a file the script
    before it edited (a `read` of the path, or `cat`/`sed -n`/`head`/`tail`/`nl`
    naming it in `bash`): the model checking an edit it could have trusted.
    `writes`: whole-file writes. `script_calls`, `script_errors`: `script` calls
    and those that failed. `result_bytes`, `large_results` (over 8 KB),
    `cut_results`: what came back to the model, and how often it was clipped;
    `spill_reads`: reads of a clipped result's spill file. `stubbed_results`: old
    results sent as stubs (`tools.results.stub`), the most any request carried;
    `stub_passes`: requests that stubbed more than the one before (each a prompt
    cache rewrite); `stubbed_bytes`: result bytes kept out of requests, summed
    over requests; `stub_reads`: reads of a stubbed result's file.
    """
    counts = dict.fromkeys(("edits", "edit_failures", "rereads", "writes", "script_calls", "script_errors",
                            "result_bytes", "large_results", "cut_results", "spill_reads",
                            "stubbed_results", "stub_passes", "stubbed_bytes", "stub_reads"), 0)
    last_stubbed = 0
    names: dict[str, str] = {}
    edited_before: set[str] = set()
    for record in _records(path):
        kind, data = record.get("kind"), record.get("data")
        if not isinstance(data, dict):
            continue
        if kind == "usage":
            stubbed = int(data.get("stubbed_results") or 0)
            counts["stubbed_results"] = max(counts["stubbed_results"], stubbed)
            counts["stub_passes"] += stubbed > last_stubbed
            counts["stubbed_bytes"] += int(data.get("stubbed_bytes") or 0)
            last_stubbed = stubbed
        elif kind == "compacted":
            last_stubbed = 0
        elif kind == "item" and data.get("type") == "tool_call":
            names[data.get("id", "")] = data.get("name", "?")
            if data.get("name") == "script":
                counts["script_calls"] += 1
            elif data.get("name") in ("edit", "write"):
                counts["edits" if data["name"] == "edit" else "writes"] += 1
        elif kind == "item" and data.get("type") == "tool_result":
            output = data.get("output")
            output = output if isinstance(output, str) else json.dumps(output)
            counts["result_bytes"] += len(output)
            counts["large_results"] += len(output) > 8000
            counts["cut_results"] += any(mark in output for mark in _CUT)
            name = names.get(data.get("id", ""), "")
            if data.get("is_error"):
                counts["script_errors"] += name == "script"
                counts["edit_failures"] += name == "edit"
        elif kind == "execution":
            edited: set[str] = set()
            shown: set[str] = set()  # each edited file counts once per script
            for call in data.get("calls") or []:
                name = call.get("name")
                try:
                    arguments = json.loads(call.get("arguments") or "{}")
                except (json.JSONDecodeError, TypeError):
                    arguments = {}
                if not isinstance(arguments, dict):
                    arguments = {}
                target = arguments.get("path")
                if name == "edit":
                    counts["edits"] += 1
                    counts["edit_failures"] += bool(call.get("is_error"))
                    if target:
                        edited.add(target)
                elif name == "write":
                    counts["writes"] += 1
                elif name in ("read", "fs.open"):
                    counts["spill_reads"] += any(mark in str(target) for mark in _SPILL)
                    counts["stub_reads"] += _STUB in str(target)
                    if target:
                        shown.add(target)
                elif name == "bash":
                    command = str(arguments.get("command", ""))
                    counts["spill_reads"] += _SPILL[0] in command
                    counts["stub_reads"] += _STUB in command
                    if _SHOW.search(command):
                        counts["rereads"] += sum(1 for p in edited_before if p.rsplit("/", 1)[-1] in command)
            counts["rereads"] += len(shown & edited_before)
            edited_before = edited
    return counts


def trajectory(path: Path, *, model: str, version: str, extra: dict[str, Any]) -> dict[str, Any]:
    """The journal as an ATIF trajectory: Harbor's interchange format.

    Claude Code's adapter writes the same shape, so `harbor view` shows both
    harnesses' runs side by side and `harbor analyze` reads either. One user
    step per human message, one agent step per model round trip (its text,
    reasoning, calls, their results, and the round trip's tokens and timing),
    one system step per compaction. Tool failures carry Claude Code's
    `tool_result_is_error` key, nested `script` calls ride in the result's
    `extra`. bruh's journal has no wall-clock timestamps, so steps have none:
    durations are in `metrics.extra` instead.
    """
    steps: list[dict[str, Any]] = []
    pending: dict[str, Any] | None = None  # the agent step still collecting a response
    by_call: dict[str, dict[str, Any]] = {}  # call id -> the step that made it
    nested: dict[str, list[dict[str, Any]]] = {}
    totals = {"prompt": 0, "completion": 0, "cached": 0, "cache_write": 0, "elapsed_ms": 0}

    def agent_step() -> dict[str, Any]:
        nonlocal pending
        if pending is None:
            pending = {"source": "agent", "model_name": model, "message": "",
                       "llm_call_count": 1, "_reasoning": [], "_text": [], "tool_calls": []}
        return pending

    def close(step: dict[str, Any]) -> None:
        step["message"] = "\n\n".join(t for t in step.pop("_text") if t)
        if reasoning := "\n\n".join(t for t in step.pop("_reasoning") if t):
            step["reasoning_content"] = reasoning
        if not step["tool_calls"]:
            del step["tool_calls"]
        steps.append(step)

    for record in _records(path):
        kind, data = record.get("kind"), record.get("data")
        if kind == "item" and isinstance(data, dict):
            match data.get("type"):
                case "message" if data.get("role") == "user":
                    steps.append({"source": "user", "message": data.get("text", "")})
                case "message":
                    agent_step()["_text"].append(data.get("text", ""))
                case "reasoning":
                    agent_step()["_reasoning"].append(data.get("text", ""))
                case "tool_call":
                    step = agent_step()
                    try:
                        arguments = json.loads(data.get("args") or "{}")
                    except json.JSONDecodeError:
                        arguments = {"raw": data.get("args")}
                    if not isinstance(arguments, dict):
                        arguments = {"value": arguments}
                    step["tool_calls"].append({"tool_call_id": data.get("id", ""),
                                               "function_name": data.get("name", "?"),
                                               "arguments": arguments})
                    by_call[data.get("id", "")] = step
                case "tool_result":
                    call_id = data.get("id", "")
                    owner = by_call.get(call_id)
                    if owner is None:
                        continue
                    result: dict[str, Any] = {"source_call_id": call_id,
                                              "content": data.get("output", "")}
                    result_extra = {"tool_result_is_error": bool(data.get("is_error")),
                                    "elapsed_ms": _millis(data.get("elapsed"))}
                    if call_id in nested:
                        result_extra["nested_calls"] = nested.pop(call_id)
                    result["extra"] = result_extra
                    owner.setdefault("observation", {"results": []})["results"].append(result)
        elif kind == "execution" and isinstance(data, dict):
            nested[data.get("call_id", "")] = [
                {"name": c.get("name"), "is_error": bool(c.get("is_error")),
                 "elapsed_ms": c.get("elapsed_ms")} for c in data.get("calls") or []
            ]
        elif kind == "usage" and isinstance(data, dict):
            step = agent_step()
            prompt, cached = int(data.get("input") or 0), int(data.get("cached_input") or 0)
            completion = int(data.get("output") or 0)
            step["metrics"] = {
                "prompt_tokens": prompt, "completion_tokens": completion, "cached_tokens": cached,
                "extra": {k: data[k] for k in ("cache_write", "reasoning", "elapsed_ms", "ttft_ms")
                          if data.get(k) is not None},
            }
            totals["prompt"] += prompt
            totals["completion"] += completion
            totals["cached"] += cached
            totals["cache_write"] += int(data.get("cache_write") or 0)
            totals["elapsed_ms"] += int(data.get("elapsed_ms") or 0)
            close(step)
            pending = None
        elif kind == "compacted":
            steps.append({"source": "system", "message": "context compacted",
                          "extra": {"items_kept": len(data) if isinstance(data, list) else None}})

    if pending is not None:  # a response the run never finished measuring
        close(pending)
    for i, step in enumerate(steps, start=1):
        step["step_id"] = i
    return {
        "schema_version": "ATIF-v1.7",
        "agent": {"name": "bruh", "version": version, "model_name": model, "extra": extra},
        "steps": steps,
        "final_metrics": {
            "total_prompt_tokens": totals["prompt"],
            "total_completion_tokens": totals["completion"],
            "total_cached_tokens": totals["cached"],
            "total_steps": len(steps),
            "extra": {"total_cache_creation_input_tokens": totals["cache_write"],
                      "total_model_elapsed_ms": totals["elapsed_ms"]},
        },
    }


def _rate(errors: int, total: int) -> float | None:
    return round(errors / total, 4) if total else None
