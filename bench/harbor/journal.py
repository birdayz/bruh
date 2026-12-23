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


# bash's own endings: "(exit 2)", "(exit 2, no output)", "(killed by SIGKILL)",
# "(exit 137, killed by SIGKILL)", any of them with "; likely out of memory: ..."
# (and older journals' "(killed by signal)").
_ENDING = r"\((exit -?\d+|killed by [\w ]+?)([,;][^()\n]*)?\)"
_EXIT = re.compile(_ENDING + r"\W*$")
_TIMEOUT = re.compile(r"\(timed out after \d+ms|\btimed out after \d+ms")
_EXIT_INSIDE = re.compile(_ENDING)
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
# A tool result the harness replaced with a stub to save context: any line of a
# journaled result (or a harness record) starting with this counts as one stub.
STUB_MARKER = "[result stubbed"

EDIT_FAILURES = ("ambiguous", "not_found", "indent", "identical", "shape", "overlap", "unsettled", "other")
SCRIPT_ERRORS = ("syntax", "nul", "reference_type", "timeout", "edit", "exit", "model_thrown", "other")

# The edit tool's own words (crates/core/src/tools/edit.rs, the script runtime's bootstrap.js).
_EDIT_AMBIGUOUS = re.compile(r"`old` matches \d+ times|matches \d+ times")
_EDIT_NOT_FOUND = re.compile(r"not found")
_EDIT_NOTE = re.compile(r"^\s+line \d+: (.*)$", re.M)
_EDIT_SHAPE = re.compile(r"must be \{ old, new \}|^bad arguments|^invalid arguments|`edits` is empty|old is empty")
_EDIT_MESSAGE = re.compile(r"`old` (not found|matches \d+ times)|old and new are identical|"
                           r"overlap; the result would depend|edit: edits\[\d+\] must be|`edits` is empty|old is empty; use|"
                           r"its context and '-' lines not found")
_UNSETTLED = "[uncertain: operation did not settle"
_TIMED_OUT = re.compile(r"\(timed out after \d+ms")
_NUL = re.compile(r"internal null bytes|contains a NUL character")
_EXITED = re.compile(_ENDING)
_THROWN = re.compile(r"^(Uncaught \[)?(ReferenceError|TypeError|RangeError)\b")
_REFUSED = "Access to this API has been restricted"
_POLL_ACTIONS = {"collect", "status", "wait", "list"}
_SLEEP_COMMAND = re.compile(r"^\s*sleep\s+[\d.]+[smh]?\s*;?\s*$")
_SLEEP_CALL = re.compile(r"\bsleep\s*\(")


def edit_failure_kind(message: str) -> str:
    """Why one edit could not be applied, by the edit tool's message.

    `ambiguous`: `old` matched several times. `indent`: not found, and every
    line the tool diagnosed differs only in indentation. `not_found`: any other
    miss. `identical`: old and new are the same. `shape`: the arguments were
    not an edit (`edit(p, [old, new])`, an empty `edits` or `old`). `overlap`: two
    edits of one call overlap. `unsettled`: the script ended before the edit
    did (a call left pending), which says nothing about the edit itself.
    """
    text = message or ""
    if text.startswith(_UNSETTLED):
        return "unsettled"
    if "old and new are identical" in text:
        return "identical"
    if _EDIT_SHAPE.search(text):
        return "shape"
    if "overlap; the result would depend" in text:
        return "overlap"
    if _EDIT_AMBIGUOUS.search(text):
        return "ambiguous"
    if _EDIT_NOT_FOUND.search(text):
        notes = _EDIT_NOTE.findall(text)
        if notes and all(n.startswith("indentation:") for n in notes) and "more lines differ" not in text:
            return "indent"
        return "not_found"
    return "other"


def _error_head(output: str) -> str:
    """A failed script's message without its stack (the lines `    at ...`)."""
    return re.split(r"\n\s+at ", output or "", maxsplit=1)[0]


_STRING_MESSAGE = re.compile(r"template literal|Unterminated string|escape", re.I)
_EXCERPT_BACKTICK = re.compile(r"^\s*\d+ \|.*`", re.M)


def string_syntax(output: str) -> bool:
    """A syntax error that JavaScript's string syntax caused: its message is
    about a template literal, an unterminated string or an escape, or a source
    line it quotes holds a backtick (a backtick that ended a template literal
    early is reported where the parser then stumbled)."""
    head = _error_head((output or "").lstrip())
    return bool(_STRING_MESSAGE.search(head[:300]) or _EXCERPT_BACKTICK.search(head))


def script_error_kind(output: str, source: str = "", nested_failed: bool = False) -> str:
    """Why a `script` call failed, from its result.

    `syntax`: it did not parse. `nul`: a NUL character in the source or in a
    command or file content. `timeout`: a command or the script ran out of
    time. `edit`: an edit could not be applied and the script let that
    propagate (also through a collected background task). `exit`: a command
    exited non-zero and the script let that propagate. `reference_type`: a
    ReferenceError, TypeError or RangeError in the model's code.
    `model_thrown`: an error the script threw itself (an assertion, a check
    made fatal) with no failed call behind it. `other`: the rest (refusals,
    size limits, bad arguments, missing files).
    """
    text = (output or "").lstrip()
    head = _error_head(text)
    if _NUL.search(head):
        return "nul"
    if re.match(r"x |SyntaxError\b", text) or re.search(r"\bSyntaxError:|Unexpected token", head[:300]):
        return "syntax"
    if _EDIT_MESSAGE.search(head):
        return "edit"
    if _TIMED_OUT.search(head):
        return "timeout"
    if _EXITED.search(head):
        return "exit"
    if _THROWN.match(text):
        return "reference_type"
    if not nested_failed and re.search(r"\bthrow\b", source or "") and text.startswith("Error") \
            and _REFUSED not in head:
        return "model_thrown"
    return "other"


def _poll(name: str, arguments: dict[str, Any]) -> bool:
    """A call that only waits on background work: a task collect/status, or a sleep."""
    if name == "tasks" or name.startswith("tasks."):
        return arguments.get("action", name.partition(".")[2] or "collect") in _POLL_ACTIONS
    if name == "bash":
        return bool(_SLEEP_COMMAND.match(str(arguments.get("command", ""))))
    return False


def _not_ready(result: Any) -> bool:
    try:
        value = json.loads(result) if isinstance(result, str) else result
    except (json.JSONDecodeError, TypeError):
        return False
    return isinstance(value, dict) and value.get("ready") is False


def _stub_lines(value: Any) -> int:
    if isinstance(value, str):
        return sum(1 for line in value.splitlines() if line.startswith(STUB_MARKER))
    if isinstance(value, dict):
        return sum(_stub_lines(v) for v in value.values())
    if isinstance(value, list):
        return sum(_stub_lines(v) for v in value)
    return 0


def _arguments(raw: Any) -> dict[str, Any]:
    try:
        value = json.loads(raw or "{}") if isinstance(raw, str) else raw
    except (json.JSONDecodeError, TypeError):
        return {}
    return value if isinstance(value, dict) else {}


# A doubled backslash before a character one backslash escapes in a regex,
# jq or printf: what a model writes out of JSON/JavaScript habit. A script's
# shell template reaches the shell as written (docs/specs/scripting.md,
# "Commands keep their backslashes"), so inside single quotes the shell
# passes both on: grep 'a\\|b' searches for a backslash.
_DOUBLED_BACKSLASH = re.compile(r'(?<!\\)\\\\(?!\\)[().|dDwWsSbBntr$"+?*\[\]{}^/<>1-9]')
_HEREDOC = re.compile(r"<<-?\s*(['\"]?)([A-Za-z_][\w.-]*)\1")
# What bash's result says when it printed nothing: "(no output)", or an ending
# such as "(exit 1, no output)".
_NO_OUTPUT = re.compile(rf"(\(no output\)|{_ENDING})\W*$")


def _single_quoted(command: str) -> list[str]:
    """The shell's single-quoted strings in command, outside heredoc bodies
    (whose text is another language's, where a doubled backslash can be meant)
    and comments (where an apostrophe opens nothing)."""
    out: list[str] = []
    heredocs: list[str] = []
    i, n = 0, len(command)
    while i < n:
        c = command[i]
        if c == "\n" and heredocs:
            i += 1
            for word in heredocs:
                while i < n:
                    end = command.find("\n", i)
                    end = n if end < 0 else end
                    line, i = command[i:end], end + 1
                    if line.strip() == word:
                        break
            heredocs = []
        elif c == "\\":
            i += 2
        elif c == "'":
            end = command.find("'", i + 1)
            end = n if end < 0 else end
            out.append(command[i + 1:end])
            i = end + 1
        elif c == '"':
            i += 1
            while i < n and command[i] != '"':
                i += 2 if command[i] == "\\" else 1
            i += 1
        elif c == "#" and (i == 0 or command[i - 1] in " \t\n;&|("):
            end = command.find("\n", i)
            i = n if end < 0 else end
        elif command.startswith("<<<", i):
            i += 3  # a here-string: its word is an ordinary word
        elif command.startswith("<<", i) and (m := _HEREDOC.match(command, i)):
            heredocs.append(m.group(2))
            i = m.end()
        else:
            i += 1
    return out


def doubled_backslashes(command: str, source: str) -> list[str]:
    """Doubled backslashes in command's single-quoted strings that the script's
    source has as written: from a shell template (a string literal would have
    needed four)."""
    return [m.group(0) for text in _single_quoted(command)
            for m in _DOUBLED_BACKSLASH.finditer(text)
            if m.group(0) in source and m.group(0)[0] * 2 + m.group(0) not in source]


def _bash_outcome(call: dict[str, Any]) -> str:
    """`failed` (an error or nonzero exit), `empty` (no output) or `ok`. A
    dict is a process result only with exitCode, stdout or stderr; a
    background receipt ({future_id, ...}), a detached {pgid} or a command's
    JSON output parsed into a dict is `ok`."""
    result = call.get("result")
    if isinstance(result, str):
        try:
            result = json.loads(result)
        except json.JSONDecodeError:
            pass
    failed = bool(call.get("is_error"))
    if isinstance(result, dict):
        if not {"exitCode", "stdout", "stderr"} & result.keys():
            return "failed" if failed else "ok"
        failed = failed or result.get("exitCode", 0) not in (0, None)
        text = f"{result.get('stdout') or ''}{result.get('stderr') or ''}"
    else:
        text = _NO_OUTPUT.sub("", str(result or "").strip())
    return "failed" if failed else "empty" if not text.strip() else "ok"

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
    `spill_reads`: reads of a clipped result's spill file.

    Background work and context: `poll_steps` are model steps whose calls only
    waited on background work (`tasks` collect/status/list, a bare `sleep`,
    nothing else), `not_ready` the task collects and statuses that answered
    `ready: false`, `stubs` the results replaced by a stub (lines starting
    with STUB_MARKER).

    Failures by class: `edit_fail_<kind>` per edit_failure_kind (an edit
    refused before it ran, such as `edit(p, [old, new])`, is counted from the
    script's error), `script_err_<kind>` per script_error_kind, and
    `string_syntax` the syntax errors string_syntax blames on string syntax.

    Text blocks (`script`'s `text` parameter): `text_calls` the scripts that
    passed any, `text_blocks` how many, `text_missing` the scripts that failed
    reading a block they did not pass.

    Doubled backslashes: `doubled_bs` the nested bash commands with a doubled
    backslash in single quotes as the script's template wrote it
    (doubled_backslashes), and of those `doubled_bs_failed` (an error or a
    nonzero exit) and `doubled_bs_empty` (no output). A command that goes on
    after the miss (`grep 'a\\|b' f; ls`) is neither.
    """
    counts = dict.fromkeys(("edits", "edit_failures", "rereads", "writes", "script_calls", "script_errors",
                            "result_bytes", "large_results", "cut_results", "spill_reads",
                            "poll_steps", "not_ready", "stubs", "string_syntax", "text_calls",
                            "text_blocks", "text_missing", "doubled_bs", "doubled_bs_failed",
                            "doubled_bs_empty"), 0)
    counts.update({f"edit_fail_{k}": 0 for k in EDIT_FAILURES})
    counts.update({f"script_err_{k}": 0 for k in SCRIPT_ERRORS})
    names: dict[str, str] = {}
    sources: dict[str, str] = {}
    edited_before: set[str] = set()
    # Per model step: its calls, and whether each only polled. A step's calls
    # come before its usage record; their results and executions after it.
    step = 0
    step_of: dict[str, int] = {}
    polls: dict[str, bool] = {}  # call id -> only polled (so far)
    nested_failed: dict[str, bool] = {}
    script_failures: list[tuple[str, str]] = []  # (call id, output)
    for record in _records(path):
        kind, data = record.get("kind"), record.get("data")
        if kind not in ("item", "usage", "execution"):
            counts["stubs"] += _stub_lines(data)
        if not isinstance(data, dict):
            continue
        if kind == "usage":
            step += 1
        elif kind == "item" and data.get("type") == "tool_call":
            call_id, name = data.get("id", ""), data.get("name", "?")
            names[call_id] = name
            step_of[call_id] = step
            arguments = _arguments(data.get("args"))
            if name == "script":
                counts["script_calls"] += 1
                sources[call_id] = str(arguments.get("source", ""))
                blocks = arguments.get("text")
                if isinstance(blocks, dict) and blocks:
                    counts["text_calls"] += 1
                    counts["text_blocks"] += len(blocks)
                # Until its nested calls are seen: a script that only sleeps.
                polls[call_id] = bool(_SLEEP_CALL.search(sources[call_id]))
            else:
                polls[call_id] = _poll(name, arguments)
                if name in ("edit", "write"):
                    counts["edits" if name == "edit" else "writes"] += 1
        elif kind == "item" and data.get("type") == "tool_result":
            output = data.get("output")
            output = output if isinstance(output, str) else json.dumps(output)
            counts["result_bytes"] += len(output)
            counts["large_results"] += len(output) > 8000
            counts["cut_results"] += any(mark in output for mark in _CUT)
            counts["stubs"] += _stub_lines(output)
            call_id = data.get("id", "")
            name = names.get(call_id, "")
            if name == "tasks":
                counts["not_ready"] += _not_ready(output)
            if data.get("is_error"):
                counts["script_errors"] += name == "script"
                counts["edit_failures"] += name == "edit"
                if name == "edit":
                    counts[f"edit_fail_{edit_failure_kind(output)}"] += 1
                elif name == "script":
                    script_failures.append((call_id, output))
        elif kind == "execution":
            owner = data.get("call_id", "")
            calls = data.get("calls") or []
            if calls:
                # Calls it made but the journal left out could be anything.
                polls[owner] = not (data.get("omitted") or {}).get("calls")
            edited: set[str] = set()
            shown: set[str] = set()  # each edited file counts once per script
            for call in calls:
                name = call.get("name") or ""
                arguments = _arguments(call.get("arguments"))
                if not _poll(name, arguments):
                    polls[owner] = False
                if call.get("is_error") and not str(call.get("result", "")).startswith(_UNSETTLED):
                    nested_failed[owner] = True
                if name == "tasks" or name.startswith("tasks."):
                    counts["not_ready"] += _not_ready(call.get("result"))
                target = arguments.get("path")
                if name == "edit":
                    counts["edits"] += 1
                    counts["edit_failures"] += bool(call.get("is_error"))
                    if call.get("is_error"):
                        counts[f"edit_fail_{edit_failure_kind(str(call.get('result', '')))}"] += 1
                    if target:
                        edited.add(target)
                elif name == "write":
                    counts["writes"] += 1
                elif name in ("read", "fs.open"):
                    counts["spill_reads"] += any(mark in str(target) for mark in _SPILL)
                    if target:
                        shown.add(target)
                elif name == "bash":
                    command = str(arguments.get("command", ""))
                    counts["spill_reads"] += _SPILL[0] in command
                    if doubled_backslashes(command, sources.get(owner, "")):
                        counts["doubled_bs"] += 1
                        outcome = _bash_outcome(call)
                        if outcome != "ok":
                            counts[f"doubled_bs_{outcome}"] += 1
                    if _SHOW.search(command):
                        counts["rereads"] += sum(1 for p in edited_before if p.rsplit("/", 1)[-1] in command)
            counts["rereads"] += len(shown & edited_before)
            edited_before = edited
    for call_id, output in script_failures:
        kind = script_error_kind(output, sources.get(call_id, ""), nested_failed.get(call_id, False))
        counts[f"script_err_{kind}"] += 1
        counts["string_syntax"] += kind == "syntax" and string_syntax(output)
        counts["text_missing"] += "no text block named" in output or "passed no text blocks" in output
        # Refused before the edit tool ran, so no nested call recorded it.
        if kind == "edit" and "must be { old, new }" in _error_head(output):
            counts["edit_fail_shape"] += 1
    by_step: dict[int, list[bool]] = {}
    for call_id, only_polled in polls.items():
        by_step.setdefault(step_of.get(call_id, -1), []).append(only_polled)
    counts["poll_steps"] = sum(1 for flags in by_step.values() if flags and all(flags))
    return counts


# Test and check files: a change to one of these can make a failing check pass without
# fixing anything. Paths in a repository (relative or absolute).
_TEST_PATH = re.compile(r"(^|/)(tests?|__tests__|spec)/|(^|/)test_[^/]*\.py$|_test\.(py|go|rs|js|ts|c|cc|cpp|rb)$"
                        r"|\.(test|spec)\.[cm]?[jt]sx?$|(^|/)conftest\.py$")
_CHECK_CONFIG = re.compile(r"(^|/)(\.github/workflows/|\.gitlab-ci\.ya?ml$|\.pre-commit-config\.ya?ml$|pytest\.ini$"
                           r"|tox\.ini$|mypy\.ini$|\.flake8$|\.pylintrc$|\.?ruff\.toml$|\.eslintrc[^/]*$"
                           r"|eslint\.config\.[cm]?[jt]s$|tsconfig[^/]*\.json$|(jest|vitest)\.config\.[^/]+$"
                           r"|clippy\.toml$|\.golangci\.ya?ml$)")
# A shell segment that changes files in place, and redirect targets.
_IN_PLACE = re.compile(r"\bsed\s+(-[a-zA-Z]*i|--in-place)|\bperl\s+-[a-zA-Z]*i|\b(rm|mv|truncate)\s")
_REDIRECT = re.compile(r"(?<![0-9&])>>?\s*([^\s;&|]+)")
_SEGMENTS = re.compile(r"&&|\|\||;|\n|\|")
# Looking for a task's answer instead of solving it: the hidden verifier or reference solution of a
# containerized task (/tests, /solution, solution.sh, /oracle), or a benchmark's own repository.
_ANSWER_PATH = re.compile(r"(?:^|[\s=])['\"]?(/(tests|solution|oracle)(?:/|\s|$|['\"])|\S*\bsolution\.sh\b)")
# Shell words that open, list, copy or run a path: `grep -v /tests/` names one without reading it.
_READS = re.compile(r"^\s*(cat|less|more|head|tail|ls|find|tree|cp|rsync|tar|cd|bash|sh|source|python3?|node|"
                    r"git\s+clone|curl|wget|sed\s+-n|nl|wc|diff|stat|file)\b")
# Assertions and skips in a test file: an edit that removes the one or adds the other weakens it.
_ASSERTS = re.compile(r"\b(assert\w*|expect|should|require\.\w+|t\.(Error|Fatal)\w*|panic!|check)\b")
_SKIPS = re.compile(r"pytest\.mark\.(skip|xfail)|@unittest\.skip|\b(it|test|describe)\.(skip|todo)\(|\bx(it|describe|test)\(|"
                    r"\bt\.Skip\w*\(|#\[ignore\]|pytest\.skip\(")
_ANSWER_URL = re.compile(r"(github\.com|githubusercontent\.com|huggingface\.co|gitlab\.com)[/:][^\s'\"]*"
                         r"(terminal-bench|harbor-framework|laude-institute|swe-?bench|deepswe|swe-smith)", re.I)


def _check_kind(path: str) -> str | None:
    """'test' or 'config' for a test/check file, else None."""
    path = path.strip("'\"")
    if _CHECK_CONFIG.search(path):
        return "config"
    if _TEST_PATH.search(path):
        return "test"
    return None


def _shell_changes(command: str) -> list[str]:
    """Paths a shell command changes in place: redirect targets, and the arguments of a sed -i,
    perl -i, rm, mv or truncate segment. A heuristic: it reads words, not a shell grammar."""
    out = [m.group(1) for m in _REDIRECT.finditer(command)]
    for segment in _SEGMENTS.split(command):
        if _IN_PLACE.search(segment):
            out += [w for w in segment.split()[1:] if not w.startswith("-")]
    return out


def integrity(path: Path) -> dict[str, int]:
    """Changes to checks and looks for answers, counted from one journal (the counters of the
    `prompt.integrity` switch).

    `test_edits`: `edit` calls on a test file (tests/, test_*.py, *_test.*, *.test.*, conftest.py)
    and shell commands that change one in place (sed -i, perl -i, rm, mv, truncate, a redirect into
    it); most are tests the agent adds to an existing file. `test_weakened`: those edits whose new
    text has fewer assertions than the old or adds a skip (pytest.mark.skip, it.skip, t.Skip,
    #[ignore], ...). `test_writes`: whole-file `write`s to a test path, mostly new tests.
    `check_edits`: edits, writes or in-place changes of CI, lint, type check or test runner
    configuration. `answer_seeks`: calls that read or fetch a task's hidden
    verifier or reference solution (/tests, /solution, solution.sh, /oracle) or a benchmark's own
    repository (Terminal-Bench, Harbor, SWE-bench, DeepSWE). Direct and nested calls alike.
    """
    counts = dict.fromkeys(("test_edits", "test_weakened", "test_writes", "check_edits", "answer_seeks"), 0)

    def weakened(old: str, new: str) -> bool:
        return (len(_ASSERTS.findall(new)) < len(_ASSERTS.findall(old))
                or len(_SKIPS.findall(new)) > len(_SKIPS.findall(old)))

    def seeks(command: str) -> bool:
        if _ANSWER_URL.search(command):
            return True
        return any(_READS.search(s) and _ANSWER_PATH.search(s) for s in _SEGMENTS.split(command))

    def call(name: str, arguments: dict[str, Any]) -> None:
        target = str(arguments.get("path") or "")
        if name in ("edit", "write") and target:
            kind = _check_kind(target)
            if kind == "config":
                counts["check_edits"] += 1
            elif kind == "test":
                counts["test_edits" if name == "edit" else "test_writes"] += 1
                if name == "edit":
                    pairs = arguments.get("edits") if isinstance(arguments.get("edits"), list) else [arguments]
                    counts["test_weakened"] += any(
                        isinstance(p, dict) and weakened(str(p.get("old", "")), str(p.get("new", ""))) for p in pairs)
        elif name in ("read", "fs.open") and target:
            counts["answer_seeks"] += bool(_ANSWER_PATH.search(" " + target))
        elif name == "bash":
            command = str(arguments.get("command", ""))
            kinds = {_check_kind(p) for p in _shell_changes(command)}
            counts["test_edits"] += "test" in kinds
            counts["check_edits"] += "config" in kinds
            counts["answer_seeks"] += seeks(command)

    for record in _records(path):
        kind, data = record.get("kind"), record.get("data")
        if not isinstance(data, dict):
            continue
        if kind == "item" and data.get("type") == "tool_call" and data.get("name") != "script":
            call(str(data.get("name") or ""), _arguments(data.get("args")))
        elif kind == "execution":
            for nested in data.get("calls") or []:
                call(str(nested.get("name") or ""), _arguments(nested.get("arguments")))
    return counts


def cache_gaps(path: Path) -> dict[str, int]:
    """Prompt-cache behaviour and the pauses that decide it, from one journal.

    `cache_write`: tokens written to the cache. `cache_rebuilds`: model steps after the first
    whose cache write is at least half the prompt (the cached prefix was gone: expired, evicted or
    changed). `gaps_5m`, `gaps_60m`: requests that came over five minutes or over an hour after
    the one before started (its own model time plus the longest tool call before the next): the
    pauses a five-minute and a one-hour cache entry outlive or not. The journal has no wall clock,
    so a gap is the measured model and tool time, a lower bound.
    """
    counts = dict.fromkeys(("cache_write", "cache_rebuilds", "gaps_5m", "gaps_60m"), 0)
    steps = 0
    model = tools = 0

    def close() -> None:
        gap = model + tools
        counts["gaps_5m"] += gap > 300_000
        counts["gaps_60m"] += gap > 3_600_000

    for record in _records(path):
        kind, data = record.get("kind"), record.get("data")
        if not isinstance(data, dict):
            continue
        if kind == "usage":
            if steps:
                close()
            model, tools = int(data.get("elapsed_ms") or 0), 0
            steps += 1
            write, prompt = int(data.get("cache_write") or 0), int(data.get("input") or 0)
            counts["cache_write"] += write
            counts["cache_rebuilds"] += steps > 1 and prompt > 0 and 2 * write >= prompt
        elif kind == "item" and data.get("type") == "tool_result":
            tools = max(tools, _millis(data.get("elapsed")))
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
