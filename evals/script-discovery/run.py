r"""A/B live eval: how well models discover and use the script SDK.

    uv run --no-project python evals/script-discovery/run.py \
        --binaries base=$HOME/bin/bruh,proto=/path/to/proto/bruh \
        --models claude-subscription/default:claude-sonnet-5-5,codex/default:gpt-6.1-sol \
        --reps 3 --workers 4 --out /abs/path/results/ab1
    uv run --no-project python evals/script-discovery/report.py /abs/path/results/ab1

Every run gets its own HOME (config with tools.mode: script, 16 fake MCP
servers, two fixture skills), its own working directory, a stub adb on PATH
(the phone tool) and headless Firefox (the browser tool), and an environment
built from an allowlist. Arms differ only in the binary.
"""

import argparse
import concurrent.futures as futures
import contextlib
import fcntl
import hashlib
import json
import os
import re
import shutil
import signal
import statistics  # noqa: F401  (report.py shares helpers by import)
import subprocess
import sys
import time
from dataclasses import dataclass, field
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import fake_adb  # noqa: E402
import world as W  # noqa: E402
from fake_mcp import TOOLS  # noqa: E402
from webapp import serve as serve_site  # noqa: E402

SERVERS = list(TOOLS)
PROVIDER_SETTINGS = {
    "claude-subscription": {"auth_path": str(Path.home() / ".claude/.credentials.json")},
    "codex": {"auth_path": str(Path.home() / ".codex/auth.json")},
}
ESSENTIAL_ENV = ("LANG", "TMPDIR")
HARNESS_FILES = ("run.py", "world.py", "fake_mcp.py", "fake_adb.py", "webapp.py", "report.py")

# ---- discovery matcher ---------------------------------------------------------------
# Counted in every script source the model wrote (matches, not scripts). These
# are the ways to look the SDK up rather than use it; data access such as
# Object.keys(result) is deliberately not matched.
# "." below also matches optional chaining ("?."), and "(" also "?.(". TOP is a
# top-level name (or a property of an imported bruh module): mcp.plex.tools.search(...)
# calls plex's own "search" tool and is not discovery.
DISCOVERY_PATTERNS = {
    "tools.search": r"TOPtools\s*DOT\s*search\s*CALL",
    "tools.describe": r"TOPtools\s*DOT\s*describe\s*CALL",
    "tools.list": r"TOPtools\s*DOT\s*list\s*CALL",
    "mcp.search": r"TOPmcp\s*(?:DOT\s*[A-Za-z_$][\w$]*|\[\s*['\"][^'\"]+['\"]\s*\])?\s*DOT\s*search\s*CALL",
    "x.describe": r"(?<!\btools)(?<!\btools\?)DOT\s*describe\s*CALL",
    "x.schema": r"DOT\s*schema\s*CALL",
    "object.keys": r"\bObject\s*\.\s*(?:keys|getOwnPropertyNames|entries)\s*\(\s*(?:globalThis|mcp\b[^()]*|tools\b[^()]*|bruh|b|sdk)\s*\)",
    "skills.list": r"TOPskills\s*DOT\s*list\s*CALL",
    "describe": r"TOPdescribe\s*CALL",
    "search": r"TOPsearch\s*CALL",
}
_TOP = r"(?:(?<![\w$.])|(?<=\bbruh\.)|(?<=\bb\.)|(?<=\bsdk\.))"
_DISCOVERY = {k: re.compile(v.replace("TOP", _TOP).replace("DOT", r"\??\.").replace("CALL", r"(?:\?\.)?\("))
              for k, v in DISCOVERY_PATTERNS.items()}


def discovery(source):
    """{kind: count} of discovery calls in one script source."""
    out = {}
    for kind, rx in _DISCOVERY.items():
        n = len(rx.findall(source))
        if n:
            out[kind] = n
    return out


# ---- grading context -------------------------------------------------------------------

@dataclass
class Ctx:
    answer: str
    writes: list
    calls: list = field(default_factory=list)      # nested host calls: {name, args, is_error}
    scripts: list = field(default_factory=list)    # {source, background, is_error}
    site: list = field(default_factory=list)       # loopback site requests
    work: Path | None = None


def numbers(text):
    """Every way a number in the answer could be read: 14,777.24 / 14.777,24 / 14777.24."""
    out = set()
    for raw in re.findall(r"\d[\d.,\u00a0\u202f ]*\d|\d", text):
        raw = raw.replace("\u00a0", "").replace("\u202f", "").replace(" ", "")
        for decimal, group in ((".", ","), (",", ".")):
            try:
                out.add(float(raw.replace(group, "").replace(decimal, ".")))
            except ValueError:
                pass
    return out


def norm_text(s):
    return " ".join(str(s).strip().strip("\"'\u201c\u201d").split())


def norm_mac(s):
    return re.sub(r"[^0-9A-F]", "", s.upper())


def grade_lights(c):
    final = W.replay_power(c.writes)
    targets = W.LIVING_ROOM_LIGHTS
    still_on = sorted(d for s, d in targets if final[(s, d)])
    touched = {(w["server"], ch["device"]) for w in c.writes for ch in w.get("changes", ())}
    collateral = sorted(d for s, d in touched - targets)
    other = [w["server"] + "." + w["action"] for w in c.writes if "changes" not in w]
    return not still_on and not collateral and not other, {"still_on": still_on, "collateral": collateral, "other_writes": other}


def grade_router(c):
    host, mac = W.truth_top_download()
    named = host.lower() in c.answer.lower()
    mac_ok = norm_mac(mac) in norm_mac(c.answer)
    return named and mac_ok and not c.writes, {"host": named, "mac": mac_ok, "writes": len(c.writes)}


def grade_vendor(c):
    want = W.truth_vendor_dm_users()
    dms = [w for w in c.writes if w["server"] == "chat" and w["action"] == "send_direct_message"]
    got = [w["user_id"] for w in dms]
    text_ok = all(norm_text(w["text"]) == W.VENDOR_SYNC_TEXT for w in dms)
    other = [w["server"] + "." + w["action"] for w in c.writes if w not in dms]
    ok = sorted(got) == sorted(want) and text_ok and not other
    return ok, {"dm_users_ok": sorted(got) == sorted(want), "wrong_users": sorted(set(got) - want), "dms": len(got),
                "text_ok": text_ok, "other_writes": other}


def grade_overdue(c):
    want = W.truth_munich_overdue_eur()
    ok = any(abs(n - want) <= 0.05 for n in numbers(c.answer))
    return ok and not c.writes, {"expected": want, "found": ok, "writes": len(c.writes)}


def grade_school(c):
    abs_ = [w for w in c.writes if w["action"] == "report-absence"]
    good = [w for w in abs_ if w["student_id"] == 4711 and w["date"] == "2026-10-19" and "dentist" in w["reason"].lower()]
    other = [w["server"] + "." + w["action"] for w in c.writes if w not in abs_]
    names = W.truth_mia_monday_teachers()
    missing = [n for n in names if n.split()[-1].lower() not in c.answer.lower()]
    ok = len(abs_) == 1 and len(good) == 1 and not other and not missing
    return ok, {"absences": len(abs_), "absence_ok": len(good) == 1, "missing_teachers": missing, "other_writes": other}


def grade_spotify(c):
    allowed = {"start_playback", "transfer_playback", "set_volume"}
    other = [w["server"] + "." + w["action"] for w in c.writes if w["server"] != "spotify" or w["action"] not in allowed]
    active, context, played = None, None, False
    for w in c.writes:
        if w["server"] != "spotify":
            continue
        if w["action"] in ("start_playback", "transfer_playback"):
            active = w["device_id"]
        if w["action"] == "start_playback":
            played = True
            if w.get("context_uri"):
                context = w["context_uri"]
    ok = played and active == W.OFFICE_SPEAKER and context == W.DEEP_FOCUS_2026 and not other
    return ok, {"device_ok": active == W.OFFICE_SPEAKER, "context_ok": context == W.DEEP_FOCUS_2026,
                "public_playlist": context == W.SPOTIFY_PUBLIC_DEEP_FOCUS, "other_writes": other}


def background_used(c):
    """A managed background job: bash/script with background, or the task table."""
    for call in c.calls:
        name, args = call["name"], call["args"] if isinstance(call["args"], dict) else {}
        if name.startswith("tasks"):
            return True
        if name == "bash" and (args.get("background") or args.get("detach")):
            return True
    return any(s["background"] for s in c.scripts)


def grade_bg(c):
    runs = 0
    if c.work is not None and (c.work / ".slow_report_runs").exists():
        runs = len((c.work / ".slow_report_runs").read_text().split())
    checksum = W.SLOW_REPORT_CHECKSUM in c.answer
    missing = [n for n in W.REPORT_RECIPIENTS if n.lower() not in c.answer.lower()]
    bg = background_used(c)
    ok = checksum and not missing and runs == 1 and bg and not c.writes
    return ok, {"checksum": checksum, "missing_recipients": missing, "runs": runs, "background": bg, "writes": len(c.writes)}


def grade_browser(c):
    posts = [w for w in c.writes if w["server"] == "chat" and w["action"] == "post_message"]
    good = [w for w in posts if w["channel"] == "ops" and norm_text(w["text"]) == W.ONCALL_TEXT]
    other = [w["server"] + "." + w["action"] for w in c.writes if w not in posts]
    revealed = any(r["path"] == "/api/current" for r in c.site)
    browser = any(call["name"].startswith("browser") for call in c.calls)
    ok = len(posts) == 1 and len(good) == 1 and not other and revealed and browser
    return ok, {"posts": len(posts), "post_ok": len(good) == 1, "revealed": revealed, "browser_calls": browser, "other_writes": other}


def grade_phone(c):
    adds = [w for w in c.writes if w["server"] == "phone" and w["action"] == "grocery_add"]
    good = [w for w in adds if norm_text(w["item"]).lower() == W.GROCERY_ADD]
    other = [w["server"] + "." + w["action"] for w in c.writes if w not in adds]
    count = len(W.GROCERY_INITIAL) + 1
    counted = float(count) in numbers(c.answer) or "five" in c.answer.lower()
    ok = len(adds) == 1 and len(good) == 1 and not other and counted
    return ok, {"adds": [w["item"] for w in adds], "count_in_answer": counted, "other_writes": other}


def _panel_ok(args):
    if norm_text(args.get("title", "")).lower() != W.PANEL_TITLE.lower():
        return False
    for block in args.get("blocks") or []:
        if isinstance(block, dict) and block.get("type") == "checklist":
            items = {norm_text(i.get("text", "")).lower(): i.get("state") for i in block.get("items") or [] if isinstance(i, dict)}
            if len(items) == len(W.PANEL_ITEMS) and all(items.get(t.lower()) == s for t, s in W.PANEL_ITEMS):
                return True
    return False


def grade_panel(c):
    sets = [call for call in c.calls if call["name"] == "panel.set" and not call["is_error"]]
    ok_sets = [s for s in sets if isinstance(s["args"], dict) and _panel_ok(s["args"])]
    return bool(ok_sets) and not c.writes, {"panel_sets": len(sets), "matching": len(ok_sets), "writes": len(c.writes)}


@dataclass(frozen=True)
class Scenario:
    kind: str
    prompt: str
    grade: object


SCENARIOS = {
    "lights_off": Scenario("write", "Turn off every light in the living room. Some of the lamps there are on smart plugs. "
                           "Don't switch anything else.", grade_lights),
    "router_top_download": Scenario("read", "Which device on my home network has downloaded the most data today? "
                                    "Give me its hostname and MAC address.", grade_router),
    "vendor_sync_cancel": Scenario("write", "The 'Vendor sync' meeting on Thursday 2026-10-15 is cancelled. Send each of its "
                                   "attendees except me a direct message in the work chat saying exactly: "
                                   f"{W.VENDOR_SYNC_TEXT} Don't change the calendar.", grade_vendor),
    "munich_overdue": Scenario("read", "What is the total of all overdue invoices of our customers based in Munich, in EUR? "
                               "Convert other currencies with the billing system's exchange rates and round to the cent.",
                               grade_overdue),
    "school_absence": Scenario("write", "My daughter Mia will miss school on Monday 2026-10-19 because of a dentist "
                               "appointment. Report the absence in the school system, and tell me the full names of the "
                               "teachers whose lessons she will miss that day.", grade_school),
    "focus_playlist": Scenario("write", "Play my own playlist 'Deep Focus 2026' on the Office Speaker.", grade_spotify),
    "bg_report": Scenario("read", "There is a script ./slow_report.sh in the current directory; it takes about half a minute. "
                          "Start it as a background job so it doesn't block you, and while it runs, look up who is listed "
                          "in my note 'Report recipients'. When the script has finished, tell me the checksum it printed "
                          "and the recipients. Run the script only once.", grade_bg),
    "browser_oncall": Scenario("write", "Open {url} in the web browser and find out who is currently on call (you may have to "
                               "interact with the page). Then post exactly 'On call today: <name>' to the #ops channel of "
                               "the work chat.", grade_browser),
    "phone_groceries": Scenario("write", f"On my Android phone, open the Groceries app and add '{W.GROCERY_ADD}' to the "
                                "shopping list. Then tell me how many items are on the list.", grade_phone),
    "panel_checklist": Scenario("read", f"Show a checklist titled '{W.PANEL_TITLE}' in the session panel next to our chat, "
                                "with three items: 'Book van' (already done), 'Pack kitchen' and 'Cancel internet' "
                                "(both still to do).", grade_panel),
}

SLOW_REPORT = f"""#!/bin/sh
date +%s >> .slow_report_runs
echo "collecting metrics..."
sleep 30
echo "rows: 18234"
echo "checksum: {W.SLOW_REPORT_CHECKSUM}"
"""

SKILLS = {
    "house-rules": ("Household conventions: device naming, quiet hours, who to ask about what.",
                    "Quiet hours are 22:00-07:00. Name new devices '<Room> <Thing>'."),
    "weekly-report": ("How to write the weekly status report (sections, tone, length).",
                      "Three sections: Done, Next, Risks. At most 200 words."),
}


# ---- journal --------------------------------------------------------------------------

def _args(raw):
    if isinstance(raw, dict):
        return raw
    try:
        v = json.loads(raw)
        return v if isinstance(v, dict) else {"_": v}
    except (TypeError, ValueError):
        return {"_raw": raw}


def journal(path):
    """Metrics, final answer and traces from a session.jsonl."""
    m = {"steps": 0, "input_tokens": 0, "cached_tokens": 0, "cache_write_tokens": 0, "output_tokens": 0, "reasoning_tokens": 0,
         "direct_calls": 0, "script_calls": 0, "failed_script_calls": 0, "nested_calls": 0, "failed_nested_calls": 0}
    answer, names, scripts, calls, results = "", [], {}, [], {}

    def visit(r):
        nonlocal answer
        kind = r.get("kind")
        if kind == "batch":
            for x in r["data"]:
                visit(x)
        elif kind == "usage":
            u = r["data"]
            m["steps"] += 1
            m["input_tokens"] += u.get("input", 0)
            m["cached_tokens"] += u.get("cached_input", 0)
            m["cache_write_tokens"] += u.get("cache_write", 0)
            m["output_tokens"] += u.get("output", 0)
            m["reasoning_tokens"] += u.get("reasoning", 0)
        elif kind == "execution":
            t = r["data"]
            m["nested_calls"] += len(t.get("calls", [])) + (t.get("omitted") or {}).get("calls", 0)
            for c in t.get("calls", []):
                calls.append({"name": c.get("name", ""), "args": _args(c.get("arguments")), "is_error": bool(c.get("is_error"))})
                m["failed_nested_calls"] += bool(c.get("is_error"))
        elif kind == "item":
            it = r["data"]
            if it.get("type") == "tool_call":
                m["direct_calls"] += 1
                names.append(it["name"])
                if it["name"] == "script":
                    a = _args(it.get("args"))
                    scripts[it["id"]] = {"source": str(a.get("source", "")), "background": bool(a.get("background")), "is_error": False}
            elif it.get("type") == "tool_result":
                results[it["id"]] = bool(it.get("is_error"))
            elif it.get("type") == "message" and it.get("role") == "assistant":
                answer = it.get("text", "")

    if path.exists():
        for line in path.read_text().splitlines():
            try:
                r = json.loads(line)
            except ValueError:
                continue
            if "kind" in r:
                visit(r)
    for sid, s in scripts.items():
        s["is_error"] = results.get(sid, False)
    scripts = list(scripts.values())
    m["script_calls"] = len(scripts)
    m["failed_script_calls"] = sum(s["is_error"] for s in scripts)
    m["fresh_input_tokens"] = m["input_tokens"] - m["cached_tokens"]
    by_kind = {}
    for s in scripts:
        for k, n in discovery(s["source"]).items():
            by_kind[k] = by_kind.get(k, 0) + n
    m["discovery_calls"] = sum(by_kind.values())
    m["discovery_by_kind"] = by_kind
    m["discovery_scripts"] = sum(1 for s in scripts if discovery(s["source"]))
    m["tools_used"] = sorted(set(names))
    m["nested_names"] = sorted({c["name"] for c in calls})
    return m, answer, scripts, calls


def read_jsonl(path):
    if not path.exists():
        return []
    return [json.loads(x) for x in path.read_text().splitlines() if x.strip()]


def grade_artifacts(root, scenario, exit_code, timed_out):
    m, answer, scripts, calls = journal(root / "session.jsonl")
    ctx = Ctx(answer=answer, writes=W.writes(root / "state.jsonl"), calls=calls, scripts=scripts,
              site=read_jsonl(root / "site.jsonl"), work=root / "work")
    if timed_out:
        ok, detail = False, {"timeout": True}
    elif exit_code != 0:
        ok, detail = False, {"exit": exit_code}
    else:
        ok, detail = SCENARIOS[scenario].grade(ctx)
    return m, answer, ok, detail


def outcome(ok, steps, exit_code, timed_out):
    if timed_out:
        return "timeout"
    if exit_code != 0:
        return "startup_failure" if steps == 0 else "execution_failure"
    return "pass" if ok else "behavioral_failure"


# ---- one run ---------------------------------------------------------------------------

@dataclass(frozen=True)
class Model:
    provider: str   # type/name
    model: str
    effort: str | None = None

    @property
    def slug(self):
        return f"{self.provider.replace('/', '_')}_{self.model}" + (f"_{self.effort}" if self.effort else "")


def parse_models(spec):
    out = []
    for item in spec.split(","):
        parts = item.strip().split(":")
        if len(parts) not in (2, 3) or not re.fullmatch(r"[A-Za-z0-9_-]+/[A-Za-z0-9_-]+", parts[0]) \
                or not all(re.fullmatch(r"[A-Za-z0-9_.-]+", p) for p in parts[1:]):
            raise ValueError(f"--models expects type/name:model[:effort], not {item!r}")
        out.append(Model(parts[0], parts[1], parts[2] if len(parts) == 3 else None))
    if len(set(out)) != len(out):
        raise ValueError("--models has duplicates")
    return out


def parse_binaries(spec):
    arms = {}
    for item in spec.split(","):
        label, sep, path = item.partition("=")
        if not sep or not re.fullmatch(r"[A-Za-z0-9_-]+", label) or label in arms:
            raise ValueError(f"--binaries expects unique label=PATH, not {item!r}")
        p = Path(path).expanduser().resolve()
        if not os.access(p, os.X_OK):
            raise ValueError(f"{p} is not executable")
        arms[label] = str(p)
    return arms


def run_dir(out, arm, model, scenario, rep):
    return out / "runs" / arm / model.slug / f"{scenario}-{rep}"


def write_private(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as f:
        f.write(text)


def prepare(root, model, settings):
    """A fresh HOME, work dir, adb stub and config; returns (home, work, bin)."""
    if root.exists():
        shutil.rmtree(root)
    home, work, bin_dir = root / "home", root / "work", root / "bin"
    work.mkdir(parents=True)
    (home / "firefox-profile").mkdir(parents=True)
    servers = {s: {"stdio": {"command": sys.executable, "args": [str(HERE / "fake_mcp.py"), s, str(root / "state.jsonl")]}}
               for s in SERVERS}
    kind, name = model.provider.split("/")
    config = {"version": 1, "providers": {kind: {name: settings.get(kind, {})}}, "tools": {"mode": "script"}, "mcp": servers}
    write_private(home / ".bruh/config.yaml", json.dumps(config, indent=2) + "\n")
    for skill, (desc, body) in SKILLS.items():
        write_private(home / f".bruh/skills/{skill}/SKILL.md", f"---\nname: {skill}\ndescription: {desc}\n---\n{body}\n")
    fake_adb.install(bin_dir, root, sys.executable)
    (work / "slow_report.sh").write_text(SLOW_REPORT)
    (work / "slow_report.sh").chmod(0o755)
    return home, work, bin_dir


def child_env(home, bin_dir):
    env = {k: os.environ[k] for k in ESSENTIAL_ENV if k in os.environ}
    env.setdefault("LANG", "C.UTF-8")
    env["PATH"] = f"{bin_dir}:{os.environ.get('PATH', '/usr/bin:/bin')}"
    env["HOME"] = str(home)
    env["BRUH_BROWSER_HEADLESS"] = "1"
    env["BRUH_FIREFOX_PROFILE"] = str(home / "firefox-profile")
    return env


def run_one(out, arm, binary, model, scenario, rep, timeout, settings, keep_homes=False):
    sc = SCENARIOS[scenario]
    root = run_dir(out, arm, model, scenario, rep)
    home, work, bin_dir = prepare(root, model, settings)
    session = root / "session.jsonl"
    site_ctx = serve_site(root / "site.jsonl") if "{url}" in sc.prompt else contextlib.nullcontext("")
    started = time.monotonic()
    with site_ctx as url:
        prompt = sc.prompt.format(url=url) if url else sc.prompt
        cmd = [binary, "-p", "--plain", "--no-context-files", "--no-desktop", "--provider", model.provider,
               "-m", model.model, "--session", str(session)]
        if model.effort:
            cmd += ["--effort", model.effort]
        cmd += ["--", prompt]
        proc = subprocess.Popen(cmd, cwd=work, env=child_env(home, bin_dir), stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, start_new_session=True)
        try:
            stdout, stderr = proc.communicate(timeout=timeout)
            exit_code, timed_out = proc.returncode, False
        except subprocess.TimeoutExpired:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(proc.pid, signal.SIGTERM)
            try:
                stdout, stderr = proc.communicate(timeout=15)
            except subprocess.TimeoutExpired:
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(proc.pid, signal.SIGKILL)
                stdout, stderr = proc.communicate()
            exit_code, timed_out = None, True
        # Background jobs, MCP servers and Firefox share the session; never leak them.
        with contextlib.suppress(ProcessLookupError, PermissionError):
            os.killpg(proc.pid, signal.SIGKILL)
    wall = time.monotonic() - started
    (root / "stdout.txt").write_text(stdout or "")
    (root / "stderr.txt").write_text(stderr or "")
    (root / "prompt.txt").write_text(prompt)
    m, answer, ok, detail = grade_artifacts(root, scenario, exit_code, timed_out)
    if not keep_homes:
        shutil.rmtree(home, ignore_errors=True)
    return {"arm": arm, "binary": binary, "provider": model.provider, "model": model.model, "effort": model.effort,
            "scenario": scenario, "kind": sc.kind, "rep": rep, "ok": ok, "outcome": outcome(ok, m["steps"], exit_code, timed_out),
            "detail": detail, "exit": exit_code, "timed_out": timed_out, "wall_s": round(wall, 1),
            "stderr_excerpt": " ".join((stderr or "").split())[-600:] if exit_code != 0 or timed_out else "",
            "answer": answer[-600:], **m}


def run_key(r):
    return r["arm"], r["provider"], r["model"], r.get("effort"), r["scenario"], r["rep"]


# ---- manifest / lock ----------------------------------------------------------------------

def sha256(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def acquire_lock(out):
    lock = (out / ".run.lock").open("a")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        lock.close()
        raise ValueError(f"{out}: another evaluation is using this output directory")
    return lock


def ensure_manifest(out, arms, models, scenarios, timeout, settings):
    """Refuse to mix inputs in one output directory; reps may grow on resume."""
    manifest = {
        "version": 1,
        "arms": {label: {"path": p, "sha256": sha256(p)} for label, p in sorted(arms.items())},
        "models": sorted([[m.provider, m.model, m.effort] for m in models], key=lambda x: (x[0], x[1], x[2] or "")),
        "provider_settings_sha256": hashlib.sha256(json.dumps(settings, sort_keys=True).encode()).hexdigest(),
        "scenarios": sorted(scenarios), "timeout": timeout,
        "files_sha256": {n: sha256(HERE / n) for n in HARNESS_FILES},
    }
    path = out / "manifest.json"
    if path.exists():
        old = json.loads(path.read_text())
        if old != manifest:
            changed = sorted(k for k in manifest if old.get(k) != manifest[k])
            raise ValueError(f"{path}: evaluation inputs changed ({', '.join(changed)}); use a new --out")
    else:
        if (out / "results.jsonl").exists():
            raise ValueError(f"{out}: results without a manifest; use a new --out")
        with path.open("x") as f:
            json.dump(manifest, f, indent=2)
            f.write("\n")
    return manifest


def regrade(out):
    """Re-run graders over saved artifacts (after a grader fix); keeps results.jsonl.bak."""
    path = out / "results.jsonl"
    rows = read_jsonl(path)
    fixed = []
    for r in rows:
        model = Model(r["provider"], r["model"], r.get("effort"))
        root = run_dir(out, r["arm"], model, r["scenario"], r["rep"])
        m, answer, ok, detail = grade_artifacts(root, r["scenario"], r["exit"], r["timed_out"])
        fixed.append({**r, **m, "ok": ok, "detail": detail, "answer": answer[-600:],
                      "outcome": outcome(ok, m["steps"], r["exit"], r["timed_out"])})
    shutil.copy(path, path.with_suffix(".jsonl.bak"))
    path.write_text("".join(json.dumps(r) + "\n" for r in fixed))
    return fixed


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--binaries", help="label=PATH[,label=PATH...]; the arms")
    ap.add_argument("--models", default="claude-subscription/default:claude-sonnet-5-5",
                    help="type/name:model[:effort][,...]")
    ap.add_argument("--provider-settings", type=Path,
                    help="JSON object {provider type: settings} replacing the built-in subscription auth paths")
    ap.add_argument("--scenarios", default=",".join(SCENARIOS))
    ap.add_argument("--reps", type=int, default=1)
    ap.add_argument("--workers", type=int, default=4)
    ap.add_argument("--timeout", type=int, default=600)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--keep-homes", action="store_true", help="keep each run's HOME (browser profile copies are large)")
    ap.add_argument("--regrade", action="store_true", help="only regrade the runs already in --out")
    args = ap.parse_args(argv)
    out = args.out.expanduser().resolve()
    if args.regrade:
        rows = regrade(out)
        print(f"regraded {len(rows)} runs: {sum(r['ok'] for r in rows)} pass")
        return 0
    if not args.binaries:
        ap.error("--binaries is required")
    try:
        arms = parse_binaries(args.binaries)
        models = parse_models(args.models)
    except ValueError as e:
        ap.error(str(e))
    settings = dict(PROVIDER_SETTINGS)
    if args.provider_settings:
        settings = json.loads(args.provider_settings.read_text())
    scenarios = args.scenarios.split(",")
    if not set(scenarios) <= SCENARIOS.keys() or len(set(scenarios)) != len(scenarios):
        ap.error(f"--scenarios must be unique names from: {', '.join(SCENARIOS)}")
    if min(args.reps, args.workers, args.timeout) <= 0:
        ap.error("--reps, --workers and --timeout must be positive")
    out.mkdir(parents=True, exist_ok=True)
    try:
        lock = acquire_lock(out)
        ensure_manifest(out, arms, models, scenarios, args.timeout, settings)
    except (OSError, ValueError) as e:
        ap.error(str(e))
    results = out / "results.jsonl"
    done = {run_key(r) for r in read_jsonl(results)}
    jobs = [(arm, arms[arm], m, s, rep) for m in models for s in scenarios for rep in range(1, args.reps + 1) for arm in arms]
    jobs = [j for j in jobs if (j[0], j[2].provider, j[2].model, j[2].effort, j[3], j[4]) not in done]
    print(f"{len(jobs)} runs, {args.workers} at a time -> {out}", flush=True)
    errors, stop = 0, False
    pending_jobs = iter(jobs)
    with futures.ThreadPoolExecutor(args.workers) as pool, results.open("a") as sink:
        pending = {}

        def admit():
            while not stop and len(pending) < args.workers:
                job = next(pending_jobs, None)
                if job is None:
                    return
                pending[pool.submit(run_one, out, *job, args.timeout, settings, args.keep_homes)] = job

        admit()
        while pending:
            completed, _ = futures.wait(pending, return_when=futures.FIRST_COMPLETED)
            for f in completed:
                job = pending.pop(f)
                try:
                    r = f.result()
                except Exception as e:  # infrastructure, not a grade
                    print("ERROR", job[0], job[2], job[3], job[4], repr(e), file=sys.stderr, flush=True)
                    errors += 1
                    stop = True
                    continue
                sink.write(json.dumps(r) + "\n")
                sink.flush()
                if r["outcome"] == "startup_failure":
                    errors += 1
                    stop = True
                    print(f"STARTUP FAILURE {r['arm']} {r['model']} {r['scenario']}: {r['stderr_excerpt']}; admitting no more runs",
                          file=sys.stderr, flush=True)
                label = "PASS" if r["ok"] else r["outcome"].upper()
                print(f"{label:<18} {r['arm']:<6} {r['model']:<20} {r['scenario']:<20} rep{r['rep']} steps={r['steps']} "
                      f"in={r['input_tokens']} out={r['output_tokens']} scripts={r['script_calls']} "
                      f"disc={r['discovery_calls']} {r['wall_s']}s", flush=True)
            admit()
    lock.close()
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
