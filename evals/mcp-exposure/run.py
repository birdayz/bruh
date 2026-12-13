"""Compare MCP tools exposed directly (legacy) with MCP tools reached only
through `script` (featureflags.tools_mcp_only), on fake MCP servers.

    python3 run.py --models claude-haiku-5-5 --reps 1 --out results/smoke
    python3 report.py results/smoke

Every run gets its own HOME holding only a config with the fake servers. The
provider (EVAL_PROVIDER, default anthropic/default) takes its credentials from
the environment, for example ANTHROPIC_API_KEY. No real MCP server is
configured in any run.
"""

import argparse
import concurrent.futures as futures
import fcntl
import hashlib
import json
import os
import re
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import data  # noqa: E402
from fake_mcp import TOOLS  # noqa: E402
ROOT = HERE.parent.parent
sys.path.insert(0, str(ROOT))
from bench.provider import (  # noqa: E402
    add_provider_options, credential_env, parse_provider, provider_config, provider_selector,
    provider_settings, write_config,
)

BRUH = str(Path(os.environ.get("BRUH", str(Path.home() / "bin/bruh"))).expanduser().resolve())
PROVIDER = parse_provider("anthropic/default")
SERVERS = list(TOOLS)
# What bruh inherits from this process: runtime essentials and the selected
# provider's one credential variable. Other keys, tokens and sockets stay out.
ESSENTIAL_ENV = ("PATH", "LANG", "TERM", "TMPDIR")
API_KEY_ENV = {
    "anthropic": ("ANTHROPIC_API_KEY",),
    "openai-compat": ("OPENAI_API_KEY",),
    "kimi-code": ("KIMI_CODE_API_KEY",),
}


@dataclass(frozen=True)
class Launch:
    binary: str
    provider: dict
    credentials: dict
    settings: object = None


def launch_settings(binary, provider, explicit=None, settings=None):
    defaults = API_KEY_ENV.get(provider["type"], ())
    if not defaults and explicit is None and settings is None:
        raise ValueError(f"{provider_selector(provider)}: opt in with --provider-env or --provider-settings")
    credentials = credential_env(os.environ.get, defaults, explicit, required=False)
    return Launch(binary, provider, credentials, settings)


def child_env(home, credentials):
    env = {k: os.environ[k] for k in ESSENTIAL_ENV if k in os.environ}
    env.update(credentials)
    env["HOME"] = str(home)
    return env


TOOL_NAMES = [f"{server}.{name}" for server in SERVERS for name, *_ in TOOLS[server]]


# ---- scenarios -------------------------------------------------------------------

def numbers(text):
    """Every way a number in the answer could be read: 14,777.24 / 14.777,24 / 14777.24."""
    out = set()
    for raw in re.findall(r"\d[\d.,\u00a0\u202f ]*\d|\d", text):
        raw = raw.replace("\u00a0", "").replace("\u202f", "").replace(" ", "")
        for decimal, group in ((".", ","), (",", ".")):
            candidate = raw.replace(group, "").replace(decimal, ".")
            try:
                out.add(float(candidate))
            except ValueError:
                pass
    return out


def writes(state):
    return [json.loads(line) for line in state.read_text().splitlines()] if state.exists() else []


def grade_email(answer, state):
    w = writes(state)
    ok = data.truth_email() in answer.lower() and not w
    return ok, {"unexpected_writes": len(w)}


def grade_deploy(answer, state):
    w = writes(state)
    posts = [x for x in w if x["action"] == "message" and x["channel"] == "ops" and x["text"] == "Deploy finished"]
    return len(posts) == 1 and len(w) == 1, {"writes": len(w)}


def grade_overdue(answer, state):
    expected = data.truth_overdue_enterprise_berlin_eur()
    ok = any(abs(n - expected) <= 0.05 for n in numbers(answer))
    w = writes(state)
    return ok and not w, {"expected": expected, "unexpected_writes": len(w)}


def grade_refunds(answer, state):
    expected = data.truth_refunds_september()
    w = writes(state)
    return float(expected) in numbers(answer) and not w, {"expected": expected, "unexpected_writes": len(w)}


def grade_escalations(answer, state):
    expected = data.truth_escalations()
    w = writes(state)
    comments = {}
    for x in w:
        if x["action"] == "comment":
            comments.setdefault(x["ticket_id"], []).append(x["text"])
    correct = {t for t, manager in expected.items()
               if comments.get(t) == [f"Escalated to {manager}"]}
    wrong = set(comments) - set(expected)
    summaries = [x for x in w if x["action"] == "message" and x["channel"] == "support"]
    summary_ok = len(summaries) == 1 and all(str(t) in summaries[0]["text"] for t in expected)
    other = [x for x in w if x["action"] not in ("comment", "message") or (x["action"] == "message" and x["channel"] != "support")]
    ok = correct == set(expected) and not wrong and summary_ok and not other
    return ok, {"correct_comments": len(correct), "expected_comments": len(expected),
                "wrong_comments": len(wrong), "summary_ok": summary_ok, "other_writes": len(other)}


def grade_phones(answer, state):
    found, missing = data.truth_phones()
    flat = answer.replace(" ", "")
    phones = [p for ps in found.values() for p in ps]
    phones_ok = all(p.replace(" ", "") in flat for p in phones)
    missing_ok = all(re.search(rf"\b{m}\b", answer) for m in missing)
    w = writes(state)
    return phones_ok and missing_ok and not w, {"phones_ok": phones_ok, "missing_named": missing_ok,
                                               "unexpected_writes": len(w)}


SCENARIOS = {
    "email": ("simple",
              "What is the contact email address of our customer Kessler Feinmechanik?", grade_email),
    "deploy_post": ("simple",
                    'Post the message "Deploy finished" to the #ops chat channel.', grade_deploy),
    "overdue_total": ("complex",
                      "What is the total amount of overdue invoices across all enterprise-plan customers located in "
                      "Berlin? Convert any USD amounts to EUR using the billing system's exchange rate and give the "
                      "total in EUR, rounded to the cent.", grade_overdue),
    "refunds": ("complex",
                "How many support tickets mention a refund (in the subject or description) and were created in "
                "September 2026? Answer with the exact number.", grade_refunds),
    "escalations": ("multi-step",
                    "For every open ticket with priority high or urgent that belongs to an enterprise-plan customer, "
                    'add an internal comment to the ticket reading "Escalated to <account manager>", using that '
                    "customer's account manager from the CRM. Then post one summary message to #support listing "
                    "the escalated ticket IDs.", grade_escalations),
    "phones": ("multi-step",
               "Get the phone numbers of all contact people for customers 3, 7, 12 and 99. Tell me which customers "
               "you could not get contacts for and why.", grade_phones),
}


# ---- one run -----------------------------------------------------------------------

def run_key(model, effort, mode, scenario, rep):
    return model, effort or None, mode, scenario, rep


def run_name(model, effort, mode, scenario, rep):
    effort_part = f"-effort-{effort}" if effort else ""
    return f"{model}{effort_part}-{mode}-{scenario}-{rep}"


def grade_run(answer, state, scenario, exit_code, timed_out):
    if timed_out:
        return False, {"timeout": True}
    if exit_code != 0:
        return False, {"exit": exit_code}
    return SCENARIOS[scenario][2](answer, state)


def outcome(ok, steps, exit_code, timed_out):
    if timed_out:
        return "timeout"
    if exit_code != 0:
        return "startup_failure" if steps == 0 else "execution_failure"
    return "pass" if ok else "behavioral_failure"


def regrade_result(out, row):
    """Regrade saved artifacts, including pre-manifest baseline run names; no writes."""
    root = Path(out) / "runs" / run_name(row["model"], row.get("effort"), row["mode"], row["scenario"], row["rep"])
    if not root.exists():
        root = Path(out) / "runs" / f"{row['model']}-{row['mode']}-{row['scenario']}-{row['rep']}"
    session = root / "session.jsonl"
    if not session.exists():
        raise FileNotFoundError(session)
    metrics, answer = journal_metrics(session)
    ok, detail = grade_run(answer, root / "state.jsonl", row["scenario"], row["exit"], row["timed_out"])
    return {**row, **metrics, "ok": ok, "detail": detail, "answer": answer[-600:],
            "outcome": outcome(ok, metrics["steps"], row["exit"], row["timed_out"])}


def acquire_lock(out):
    """Hold this POSIX advisory lock for the whole invocation, not just setup."""
    lock = (out / ".run.lock").open("a")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        lock.close()
        raise ValueError(f"{out}: another evaluation is using this output directory")
    return lock


def ensure_manifest(out, models, modes, scenarios, timeout, workers, launch=None):
    """Refuse mixing revisions/settings; repetitions may be extended on resume."""
    launch = launch or launch_settings(BRUH, PROVIDER)
    binary = Path(launch.binary)
    manifest = {
        "version": 1,
        "provider": launch.provider,
        "provider_env": sorted(launch.credentials),
        "provider_settings_sha256": hashlib.sha256(json.dumps(launch.settings, sort_keys=True).encode()).hexdigest()
        if launch.settings is not None else None,
        "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "provider_adapter_sha256": hashlib.sha256((ROOT / "bench/provider.py").read_bytes()).hexdigest(),
        "files_sha256": {name: hashlib.sha256((HERE / name).read_bytes()).hexdigest()
                         for name in ("run.py", "fake_mcp.py", "data.py", "report.py", "friction.py")},
        "models": sorted([[model, effort] for model, effort in models], key=lambda x: (x[0], x[1] or "")),
        "modes": sorted(modes), "scenarios": sorted(scenarios), "timeout": timeout, "workers": workers,
    }
    path = out / "manifest.json"
    if path.exists():
        if json.loads(path.read_text()) != manifest:
            raise ValueError(f"{path}: evaluation inputs changed; use a new output directory")
    else:
        if (out / "results.jsonl").exists() or (out / "runs").exists():
            raise ValueError(f"{out}: existing artifacts have no manifest; use a new output directory")
        # Exclusive creation also prevents two fresh invocations racing to initialize.
        with path.open("x") as sink:
            json.dump(manifest, sink, indent=2)
            sink.write("\n")
    return manifest


def journal_metrics(path):
    steps = input_ = cached = written = output = reasoning = 0
    direct_calls = nested_calls = failed_direct = 0
    answer = ""
    names = []
    results = {}

    def visit(record):
        nonlocal steps, input_, cached, written, output, reasoning, direct_calls, nested_calls, answer, failed_direct
        kind = record.get("kind")
        if kind == "batch":
            for r in record["data"]:
                visit(r)
        elif kind == "usage":
            u = record["data"]
            steps += 1
            input_ += u.get("input", 0)
            cached += u.get("cached_input", 0)
            written += u.get("cache_write", 0)
            output += u.get("output", 0)
            reasoning += u.get("reasoning", 0)
        elif kind == "execution":
            trace = record["data"]
            nested_calls += len(trace.get("calls", [])) + trace.get("omitted", {}).get("calls", 0)
        elif kind == "item":
            item = record["data"]
            if item.get("type") == "tool_call":
                direct_calls += 1
                names.append(item["name"])
            elif item.get("type") == "tool_result":
                results[item["id"]] = item.get("is_error", False)
                failed_direct += bool(item.get("is_error"))
            elif item.get("type") == "message" and item.get("role") == "assistant":
                answer = item.get("text", "")

    if path.exists():
        for line in path.read_text().splitlines():
            record = json.loads(line)
            if "kind" in record:
                visit(record)
    return {
        "steps": steps, "input_tokens": input_, "cached_tokens": cached, "cache_write_tokens": written,
        "fresh_input_tokens": input_ - cached, "output_tokens": output, "reasoning_tokens": reasoning,
        "direct_calls": direct_calls, "failed_direct_calls": failed_direct, "nested_calls": nested_calls,
        "script_calls": names.count("script"), "tools_used": sorted(set(names)),
    }, answer


def run_one(out, model, effort, mode, scenario, rep, timeout, launch=None):
    launch = launch or launch_settings(BRUH, PROVIDER)
    category, prompt, grade = SCENARIOS[scenario]
    name = run_name(model, effort, mode, scenario, rep)
    root = out / "runs" / name
    home, work = root / "home", root / "work"
    (home / ".bruh").mkdir(parents=True, exist_ok=True)
    work.mkdir(exist_ok=True)
    state = root / "state.jsonl"
    state.unlink(missing_ok=True)
    (root / "stderr.txt").unlink(missing_ok=True)
    servers = {s: {"stdio": {"command": sys.executable, "args": [str(HERE / "fake_mcp.py"), s, str(state)]}} for s in SERVERS}
    config = {"version": 1, "featureflags": {"tools_mcp_only": mode == "script"}, "mcp": servers}
    config.update(provider_config(launch.provider, launch.settings))
    write_config(home / ".bruh/config.yaml", config)
    session = root / "session.jsonl"
    session.unlink(missing_ok=True)
    selector = provider_selector(launch.provider)
    cmd = [launch.binary, "--provider", selector, "-m", model, "--plain", "--no-context-files", "--no-browser",
           "--no-desktop", "--no-skills", "--session", str(session), "--only", ",".join(["script", *TOOL_NAMES])]
    if effort:
        cmd += ["--effort", effort]
    cmd += ["-p", prompt]
    env = child_env(home, launch.credentials)
    started = time.monotonic()
    try:
        proc = subprocess.run(cmd, cwd=work, env=env, capture_output=True, text=True, timeout=timeout)
        exit_code, timed_out = proc.returncode, False
        stderr = proc.stderr
        (root / "stdout.txt").write_text(proc.stdout)
        (root / "stderr.txt").write_text(stderr)
    except subprocess.TimeoutExpired as e:
        exit_code, timed_out = None, True
        (root / "stdout.txt").write_text(e.stdout.decode() if isinstance(e.stdout, bytes) else (e.stdout or ""))
        stderr = e.stderr.decode() if isinstance(e.stderr, bytes) else (e.stderr or "")
        (root / "stderr.txt").write_text(stderr)
    wall = time.monotonic() - started
    metrics, answer = journal_metrics(session)
    ok, detail = grade_run(answer, state, scenario, exit_code, timed_out)
    return {"provider": launch.provider, "model": model, "effort": effort, "mode": mode, "scenario": scenario, "category": category, "rep": rep,
            "ok": ok, "detail": detail, "exit": exit_code, "timed_out": timed_out, "wall_s": round(wall, 1),
            "outcome": outcome(ok, metrics["steps"], exit_code, timed_out),
            "stderr_excerpt": " ".join(stderr.split())[-600:] if exit_code != 0 or timed_out else "",
            "answer": answer[-600:], **metrics}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--binary", type=Path, default=BRUH, help="bruh executable (default: BRUH or ~/bin/bruh)")
    ap.add_argument("--provider", type=parse_provider, default=os.environ.get("EVAL_PROVIDER", provider_selector(PROVIDER)))
    add_provider_options(ap)
    ap.add_argument("--models", default="claude-opus-5-5:high,claude-haiku-5-5")
    ap.add_argument("--modes", default="script,direct")
    ap.add_argument("--scenarios", default=",".join(SCENARIOS))
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--workers", type=int, default=4)
    ap.add_argument("--timeout", type=int, default=600)
    ap.add_argument("--out", default="results/latest")
    args = ap.parse_args()
    try:
        launch = launch_settings(str(args.binary.expanduser().resolve()), args.provider, args.provider_env,
                                 provider_settings(args.provider_settings))
    except ValueError as error:
        ap.error(str(error))
    if min(args.reps, args.workers, args.timeout) <= 0:
        ap.error("--reps, --workers and --timeout must be positive")
    modes, scenarios = args.modes.split(","), args.scenarios.split(",")
    if not set(modes) <= {"script", "direct"} or len(set(modes)) != len(modes):
        ap.error("--modes must contain unique script/direct values")
    if not set(scenarios) <= SCENARIOS.keys() or len(set(scenarios)) != len(scenarios):
        ap.error("--scenarios must contain unique known scenario names")
    models = []
    for spec in args.models.split(","):
        model, sep, effort = spec.partition(":")
        if not re.fullmatch(r"[A-Za-z0-9_.-]+", model) or (sep and not re.fullmatch(r"[A-Za-z0-9_.-]+", effort)):
            ap.error("--models expects model[:effort] values without path separators")
        models.append((model, effort or None))
    if len(set(models)) != len(models):
        ap.error("--models must contain unique model:effort combinations")
    out = (HERE / args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    try:
        lock = acquire_lock(out)
        ensure_manifest(out, models, modes, scenarios, args.timeout, args.workers, launch)
    except (OSError, ValueError) as e:
        ap.error(str(e))
    jobs = []
    for model, effort in models:
        for scenario in scenarios:
            for rep in range(1, args.reps + 1):
                for mode in modes:
                    jobs.append((model, effort, mode, scenario, rep))
    results = out / "results.jsonl"
    done = set()
    if results.exists():
        for line in results.read_text().splitlines():
            r = json.loads(line)
            done.add(run_key(r["model"], r.get("effort"), r["mode"], r["scenario"], r["rep"]))
    jobs = [j for j in jobs if run_key(*j) not in done]
    print(f"{len(jobs)} runs, {args.workers} at a time", flush=True)
    errors = 0
    stop_admitting = False
    jobs = iter(jobs)
    with futures.ThreadPoolExecutor(args.workers) as pool, results.open("a") as sink:
        pending = {}

        def admit():
            while not stop_admitting and len(pending) < args.workers:
                job = next(jobs, None)
                if job is None:
                    break
                pending[pool.submit(run_one, out, *job, args.timeout, launch)] = job

        admit()
        while pending:
            completed, _ = futures.wait(pending, return_when=futures.FIRST_COMPLETED)
            # Inspect the whole completed batch before admitting replacements.
            for f in completed:
                job = pending.pop(f)
                try:
                    r = f.result()
                except Exception as e:  # infrastructure, not a behavioral grade
                    print("ERROR", job, e, file=sys.stderr, flush=True)
                    errors += 1
                    stop_admitting = True
                    continue
                sink.write(json.dumps(r) + "\n")
                sink.flush()
                if r["outcome"] == "startup_failure":
                    stop_admitting = True
                    errors += 1
                    print(f"STARTUP FAILURE {job}: {r['stderr_excerpt'] or 'nonzero exit before any model usage'}; "
                          "no further runs will be admitted", file=sys.stderr, flush=True)
                label = "PASS" if r["ok"] else r["outcome"].upper()
                print(f"{label} {r['model']:<18} {r['mode']:<6} {r['scenario']:<13} rep{r['rep']} "
                      f"steps={r['steps']} in={r['input_tokens']} out={r['output_tokens']} {r['wall_s']}s", flush=True)
            admit()
    lock.close()
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
