"""Small local-ESM UX probes. Stdlib only; invoke with uv run --no-project python."""

import argparse
import hashlib
import json
import os
import re
import signal
import subprocess
import sys
import time
from pathlib import Path

from scenarios import EXPECTED, FIXTURES, PROMPTS, TASKS, mock_program

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
sys.path.insert(0, str(REPO))
from bench.provider import (  # noqa: E402
    add_provider_options, credential_env, parse_provider, provider_config, provider_selector,
    provider_settings, write_config,
)

TOOLS = "script,read,write,tasks"
AGENT_AWAITS = ",agents.spawn,agents.ask,agents.send,agents.list,agents.models,agents.stop,agents.delete"
USAGE = ("input", "cached_input", "cache_write", "output", "reasoning")


def sha(data):
    return hashlib.sha256(data).hexdigest()


def file_sha(path):
    result = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            result.update(chunk)
    return result.hexdigest()


def save_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def parse_json(value, default=None):
    try:
        return json.loads(value)
    except (TypeError, ValueError):
        return default


def regular_text(path):
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"not a regular file: {path}")
    return path.read_text()


def json_artifact(path):
    try:
        return json.loads(regular_text(path))
    except (OSError, ValueError):
        return None


def exact(left, right):
    return json.dumps(left, sort_keys=True) == json.dumps(right, sort_keys=True)


def journal(path):
    """Parse append records, counting only the latest execution snapshot per call."""
    result = {"journal": str(path), "steps": 0, "usage": dict.fromkeys(USAGE, 0),
              "auxiliary_steps": 0, "auxiliary_usage": dict.fromkeys(USAGE, 0),
              "calls": [], "answer": "", "diagnostics": []}
    direct, traces, notifications = {}, {}, {}
    trace_revision = 0

    def visit(record):
        nonlocal trace_revision
        kind, data = record.get("kind"), record.get("data", {})
        if kind == "batch":
            for child in data:
                visit(child)
        elif kind in ("usage", "auxiliary_usage"):
            prefix = "auxiliary_" if kind == "auxiliary_usage" else ""
            result[prefix + "steps"] += 1
            for field in USAGE:
                result[prefix + "usage"][field] += data.get(field, 0)
        elif kind == "execution":
            trace_revision += 1
            traces[data.get("call_id", f"legacy-{len(traces)}")] = (trace_revision, data)
        elif kind == "item":
            if data.get("type") == "tool_call":
                args = data.get("args", {})
                call = {"id": data["id"], "name": data["name"], "nested": False,
                        "arguments": args if isinstance(args, dict) else parse_json(args, {})}
                result["calls"].append(call)
                direct[call["id"]] = call
            elif data.get("type") == "tool_result" and data.get("id") in direct:
                direct[data["id"]].update(is_error=bool(data.get("is_error")), output=data.get("output", ""))
            elif data.get("type") == "message" and data.get("role") == "assistant":
                result["answer"] = data.get("text", "")
            elif data.get("type") == "message" and data.get("origin") == "runtime":
                notifications.update(re.findall(r"- Task (\S+) \(`script`\) (\w+)\.", data.get("text", "")))

    try:
        for index, line in enumerate(regular_text(path).splitlines(), 1):
            try:
                visit(json.loads(line))
            except (ValueError, TypeError, KeyError) as error:
                result["diagnostics"].append(f"line {index}: {error}")
    except (OSError, ValueError) as error:
        result["diagnostics"].append(str(error))
    owners = {}
    for call in direct.values():
        receipt = parse_json(call.get("output"), {})
        if call["name"] == "script" and isinstance(receipt, dict) and receipt.get("future_id"):
            owners[receipt["future_id"]] = call
            state = notifications.get(receipt["future_id"])
            if state:
                call.update(task_state=state, execution_is_error=state in ("failed", "cancelled"))
    for call in direct.values():
        owner = owners.get(call["arguments"].get("id")) if call["name"] == "tasks" else None
        if owner is None or call["arguments"].get("action") != "collect":
            continue
        output = call.get("output", "")
        receipt = parse_json(output, {})
        if "is_error" in call and not (isinstance(receipt, dict) and receipt.get("future_id")):
            owner.update(execution_is_error=call["is_error"],
                         execution_output=output.split("\n\nTask duration:")[0])
        # Collection re-emits the owned script's trace, not a second execution.
        copied = traces.pop(call["id"], None)
        if copied is not None and (owner["id"] not in traces or copied[0] > traces[owner["id"]][0]):
            traces[owner["id"]] = copied
    result["omitted_calls"] = result["omitted_errors"] = 0
    for _, trace in traces.values():
        result["omitted_calls"] += trace.get("omitted", {}).get("calls", 0)
        result["omitted_errors"] += trace.get("omitted", {}).get("failed", 0)
        for call in trace.get("calls", []):
            args = call.get("arguments", {})
            result["calls"].append({"id": trace.get("call_id"), "name": call["name"], "nested": True,
                                    "arguments": args if isinstance(args, dict) else parse_json(args, {}),
                                    "is_error": bool(call.get("is_error")), "output": call.get("result", "")})
    return result


def metrics(journals):
    calls = [call for item in journals for call in item["calls"]]
    scripts = [call for call in calls if call["name"] == "script"]
    return {"steps": sum(item["steps"] for item in journals),
            "root_steps": journals[0]["steps"], "child_steps": sum(item["steps"] for item in journals[1:]),
            "child_journals": len(journals) - 1,
            "usage": {field: sum(item["usage"][field] for item in journals) for field in USAGE},
            "per_journal_usage": [{key: item[key] for key in ("journal", "steps", "usage", "auxiliary_steps", "auxiliary_usage")}
                                  for item in journals],
            "script_calls": len(scripts),
            "script_errors": sum(call.get("execution_is_error", call.get("is_error", False)) for call in scripts),
            "direct_calls": sum(not call["nested"] for call in calls),
            "nested_calls": sum(call["nested"] for call in calls) + sum(item["omitted_calls"] for item in journals),
            "errors": [{"name": call["name"], "id": call["id"], "nested": call["nested"],
                        "output": str(call.get("execution_output", call.get("output", "")))[-2000:]}
                       for call in calls if call.get("execution_is_error", call.get("is_error"))],
            "omitted_errors": sum(item["omitted_errors"] for item in journals),
            "journal_diagnostics": [f"{item['journal']}: {error}" for item in journals for error in item["diagnostics"]]}


def scripts_in(item):
    return [call for call in item["calls"] if call["name"] == "script" and not call["nested"]]


def code_only(source):
    # Preserve quoted strings, remove comments. This is evidence recognition, not a JS parser.
    return re.sub(r'''("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`)|//[^\n]*|/\*[\s\S]*?\*/''',
                  lambda match: match[1] or " ", source)


def imports(source, path):
    code = code_only(source)
    return bool(re.search(r"\b(?:from\s*|import\s*\(\s*)['\"](?:[^'\"]*/)?" + re.escape(path) + r"['\"]", code))


def uses_export(source, path, name):
    """Common static named/namespace imports, and dynamic import namespace/destructuring."""
    code = code_only(source)
    target = r"['\"](?:[^'\"]*/)?" + re.escape(path) + r"['\"]"
    for match in re.finditer(r"\bimport\s+([^;]+?)\s+from\s*" + target, code):
        clause = match[1]
        binding = re.search(r"\b" + re.escape(name) + r"(?:\s+as\s+(\w+))?\b", clause)
        if binding:
            alias = binding[1] or name
            if re.search(r"\b" + re.escape(alias) + r"\b", code[match.end():]):
                return True
        namespace = re.search(r"\*\s+as\s+(\w+)", clause)
        if namespace and re.search(r"\b" + namespace[1] + r"\s*\.\s*" + name + r"\b", code[match.end():]):
            return True
    return imports(code, path) and bool(re.search(r"(?:\.|\b)" + name + r"\s*(?:\(|\.|\[)", code))


def read_evidence(item, filename):
    return any(not call.get("is_error") and
               call["name"].removeprefix("tools.") in ("read", "fs.readFile", "fs.open") and
               Path(call["arguments"].get("path", "")).name == filename for call in item["calls"])


def work_hashes(work):
    """Never follow symlinks, particularly unexpected output paths."""
    result = {}
    for directory, dirs, files in os.walk(work, followlinks=False):
        for name in dirs + files:
            path = Path(directory) / name
            rel = str(path.relative_to(work))
            if path.is_symlink():
                result[rel] = "symlink"
            elif path.is_file():
                result[rel] = file_sha(path)
    return result


def grade(task, root, parent, children, identity):
    work = root / "work"
    actual = work_hashes(work)
    checks = {"inputs_preserved": all(actual.get(name) == sha(content.encode()) for name, content in FIXTURES[task].items()),
              "no_extra_work_files": set(actual) <= set(FIXTURES[task]) | set(EXPECTED[task]) |
                  ({"score.ts"} if task == "refresh" else set()),
              "artifacts_exact": all(exact(json_artifact(work / name), expected) for name, expected in EXPECTED[task].items()),
              "journal_complete": parent["steps"] > 0 and not any(item["diagnostics"] for item in [parent, *children])}
    scripts = scripts_in(parent)
    successful = [call for call in scripts if call.get("execution_is_error", call.get("is_error")) is False]
    sources = [call["arguments"].get("source", "") for call in successful]
    if task == "reuse":
        checks["helper_imported_and_used"] = any(uses_export(source, "helpers/receipt.ts", "makeReceipt") for source in sources)
        checks["json_module_imported"] = any(imports(source, "input.json") for source in sources)
        checks["nested_helper_loaded"] = read_evidence(parent, "total.ts")
    elif task == "refresh":
        stages = []
        for name in ("before.json", "after.json"):
            stages.append([index for index, call in enumerate(scripts) if call.get("is_error") is False and
                           uses_export(call["arguments"].get("source", ""), "score.ts", "score") and
                           exact(parse_json(call.get("execution_output", call.get("output"))), EXPECTED[task][name])])
        checks["distinct_ordered_reimports"] = bool(stages[0] and stages[1] and min(stages[0]) < max(stages[1]))
        checks["same_unqualified_module_path"] = all("score.ts?" not in source and "score.ts#" not in source for source in sources)
        try:
            helper = regular_text(work / "score.ts")
        except (ValueError, OSError):
            helper = ""
        checks["typed_helper_kept"] = bool(re.search(r"\bexport\s+(?:async\s+)?function\s+score\s*\([^)]*:\s*number", helper))
    else:
        specs = json_artifact(root / "agents/session/agents.json") or []
        specs = [spec for spec in specs if spec.get("parent") == "root"]
        checks["two_real_children"] = len(specs) == len(children) == 2 and all(child["steps"] > 0 for child in children)
        checks["same_model_effort"] = len(specs) == 2 and all(
            (spec.get("provider"), spec.get("model"), spec.get("effort")) == identity for spec in specs)
        # Removed create spellings remain readable in historical journals, not the live catalog.
        created = {call["arguments"].get("name") for call in parent["calls"] if
                   (call["name"].removeprefix("tools.") in ("agents.create", "agents.spawn") or
                    (call["name"].removeprefix("tools.") == "agents" and call["arguments"].get("action") == "create")) and
                   not call.get("is_error")}
        checks["actual_creation_calls"] = created == {"north", "south"}
        checks["imported_task_and_options_used"] = any(uses_export(source, "checks.ts", "tasks") and
                                                         uses_export(source, "checks.ts", "options") for source in sources)
        checks["awaited_agent_replies"] = any(re.search(r"\bawait\b", code_only(source)) and
            re.search(r"\bagents\.(?:spawn|ask|create)\s*\(", code_only(source)) for source in sources)
        answers = []
        for child in children:
            for name, total in (("north", 50), ("south", 73)):
                if read_evidence(child, name + ".txt") and exact(parse_json(child["answer"]), {name: total}):
                    answers.append(name)
        checks["independent_child_results"] = sorted(answers) == ["north", "south"]
        checks["root_did_not_read_checks"] = not any(read_evidence(parent, name + ".txt") for name in ("north", "south"))
    return checks


def environment(home, temporary, credentials=None):
    # Do not expose unrelated API credentials or BRUH_* overrides to child code.
    keep = ("PATH", "LANG", "LC_ALL", "TZ", "TERM")
    env = {key: os.environ[key] for key in keep if key in os.environ}
    env.update(credentials or {})
    env.update(HOME=str(home), USERPROFILE=str(home), TMPDIR=str(temporary),
               XDG_CONFIG_HOME=str(home / ".config"), XDG_CACHE_HOME=str(home / ".cache"),
               XDG_DATA_HOME=str(home / ".local/share"), XDG_STATE_HOME=str(home / ".local/state"))
    return env


def signal_group(process, sig):
    try:
        os.killpg(process.pid, sig)
    except ProcessLookupError:
        pass


def run_process(command, work, env, timeout):
    process = subprocess.Popen(command, cwd=work, env=env, stdin=subprocess.DEVNULL,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, start_new_session=True)
    timed_out = interrupted = False
    try:
        stdout, stderr = process.communicate(timeout=timeout)
    except (subprocess.TimeoutExpired, KeyboardInterrupt) as error:
        timed_out = isinstance(error, subprocess.TimeoutExpired)
        interrupted = not timed_out
        signal_group(process, signal.SIGTERM)
        try:
            stdout, stderr = process.communicate(timeout=5)
        except (subprocess.TimeoutExpired, KeyboardInterrupt):
            signal_group(process, signal.SIGKILL)
            stdout, stderr = process.communicate()
        # Also reach same-group descendants which outlived a graceful parent exit.
        signal_group(process, signal.SIGKILL)
    return process.returncode, timed_out, interrupted, stdout, stderr


def selection(args):
    return ((args.provider, args.model, args.effort) if args.live else
            ({"type": "mock", "name": "default"}, "local-modules-mock", "low"))


def run_one(args, task, binary_sha):
    root = args.out / task
    root.mkdir()
    home, work, temporary = root / "home", root / "work", root / "tmp"
    (home / ".bruh").mkdir(parents=True)
    work.mkdir()
    temporary.mkdir()
    identity = selection(args)
    config = {"version": 1, "retry": {"max_retries": 0}, "mcp": {}, "computers": {}}
    if args.live:
        config.update(provider_config(args.provider, args.settings))
    write_config(home / ".bruh/config.yaml", config)
    env = environment(home, temporary, args.credentials)
    if not args.live:
        save_json(root / "provider.json", mock_program(task))
        env["BRUH_MOCK_SCRIPT"] = str(root / "provider.json")
    for name, content in FIXTURES[task].items():
        path = work / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)
    (root / "prompt.txt").write_text(PROMPTS[task] + "\n")
    selector = provider_selector(identity[0])
    command = [str(args.binary), "--provider", selector, "--model", identity[1], "--effort", identity[2],
               "--plain", "--storage", "jsonl", "--session", str(root / "session.jsonl"),
               "--no-context-files", "--no-browser", "--no-desktop", "--no-skills", "--only",
               TOOLS + (AGENT_AWAITS if task == "delegate" else ""), "-p", PROMPTS[task]]
    save_json(root / "command.json", command)
    exit_code, timed_out, interrupted, stdout, stderr = None, False, False, "", ""
    started = time.monotonic()
    try:
        if file_sha(args.binary) != binary_sha:
            raise ValueError("binary changed after manifest; refusing admission")
        exit_code, timed_out, interrupted, stdout, stderr = run_process(command, work, env, args.timeout)
    except (OSError, ValueError) as error:
        stderr = f"harness launch error: {error}"
    wall_s = round(time.monotonic() - started, 3)
    (root / "stdout.txt").write_text(stdout)
    (root / "stderr.txt").write_text(stderr)
    parent = journal(root / "session.jsonl")
    children = [journal(path) for path in sorted((root / "agents").glob("**/*.jsonl"))]
    sources = [{"journal": item["journal"], **call} for item in [parent, *children] for call in scripts_in(item)]
    save_json(root / "sources.json", sources)
    try:
        checks = grade(task, root, parent, children, identity)
        artifacts = work_hashes(work)
    except (OSError, ValueError, TypeError) as error:
        checks, artifacts = {"grading_error": str(error)}, {}
    checks["process_success"] = exit_code == 0 and not timed_out and not interrupted
    row = {"task": task, "mode": "live" if args.live else "mock", "provider": identity[0], "model": identity[1],
           "effort": identity[2], "ok": all(value is True for value in checks.values()), "checks": checks,
           "exit": exit_code, "timed_out": timed_out, "interrupted": interrupted, "wall_s": wall_s,
           "prompt_sha256": sha((PROMPTS[task] + "\n").encode()), "artifacts_sha256": artifacts,
           "sources": str(root / "sources.json"), "sources_sha256": file_sha(root / "sources.json"),
           "stderr_excerpt": stderr[-1200:] if exit_code != 0 else "", **metrics([parent, *children])}
    save_json(root / "result.json", row)
    return row


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=REPO / "target/debug/bruh")
    parser.add_argument("--out", type=Path, required=True, help="NEW directory; no resume or hidden retries")
    parser.add_argument("--live", action="store_true", help="opt in to paid inference; default is offline mock")
    parser.add_argument("--provider", type=parse_provider, default="openai-compat/default", help="live provider as TYPE/NAME")
    add_provider_options(parser, "--api-key-env")
    parser.add_argument("--model", default="gpt-6.1-terra")
    parser.add_argument("--effort", default="low")
    parser.add_argument("--timeout", type=float, default=180)
    parser.add_argument("--tasks", default=",".join(TASKS))
    args = parser.parse_args(argv)
    selected = args.tasks.split(",")
    if len(set(selected)) != len(selected) or not selected or set(selected) - set(TASKS) or args.timeout <= 0:
        parser.error("choose unique known tasks and a positive timeout")
    args.binary, args.out = args.binary.resolve(), args.out.resolve()
    if not args.binary.is_file() or not os.access(args.binary, os.X_OK):
        parser.error(f"binary is not executable: {args.binary}")
    args.credentials, args.settings = {}, None
    if args.live:
        try:
            args.settings = provider_settings(args.provider_settings)
            default_env = ("OPENAI_API_KEY",) if args.provider["type"] == "openai-compat" else ()
            if not default_env and args.provider_env is None and args.settings is None:
                raise ValueError(f"{provider_selector(args.provider)}: opt in with --provider-env or --provider-settings")
            args.credentials = credential_env(os.environ.get, default_env, args.provider_env)
        except ValueError as error:
            parser.error(str(error))
    elif args.provider_env is not None or args.provider_settings is not None:
        parser.error("--provider-env and --provider-settings require --live")
    binary_sha = file_sha(args.binary)
    try:
        args.out.mkdir(parents=True, exist_ok=False)
    except FileExistsError:
        parser.error("output directory already exists; use a new path, including after failed attempts")
    manifest = {"version": 1, "mode": "live" if args.live else "mock", "binary": str(args.binary),
                "binary_sha256": binary_sha, "provider": selection(args)[0],
                "model": args.model if args.live else "local-modules-mock", "effort": args.effort if args.live else "low",
                "provider_env": sorted(args.credentials),
                "provider_settings_sha256": sha(json.dumps(args.settings, sort_keys=True).encode()) if args.settings is not None else None,
                "timeout_s": args.timeout, "tasks": selected, "automatic_retries": 0,
                "only_tools": {task: TOOLS + (AGENT_AWAITS if task == "delegate" else "") for task in selected},
                "harness_sha256": {path.name: file_sha(path) for path in sorted(HERE.glob("*.py"))},
                "prompt_sha256": {task: sha((PROMPTS[task] + "\n").encode()) for task in selected},
                "fixture_sha256": {task: {name: sha(content.encode()) for name, content in FIXTURES[task].items()} for task in selected}}
    save_json(args.out / "manifest.json", manifest)
    rows = []
    with (args.out / "results.jsonl").open("x") as sink:
        for task in selected:
            row = run_one(args, task, binary_sha)
            rows.append(row)
            sink.write(json.dumps(row) + "\n")
            sink.flush()
            failed = [key for key, value in row["checks"].items() if value is not True]
            print(f"{'PASS' if row['ok'] else 'FAIL'} {task}: wall={row['wall_s']}s steps={row['steps']} "
                  f"scripts={row['script_calls']} script_errors={row['script_errors']} failed={','.join(failed) or '-'}", flush=True)
            if row["interrupted"]:
                return 130
    return 0 if all(row["ok"] for row in rows) else 1


if __name__ == "__main__":
    sys.exit(main())
