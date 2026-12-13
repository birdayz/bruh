#!/usr/bin/env python3
"""Score bruh on driving a browser.

Ten tasks in the shape MiniWoB++ uses: a small page, one goal, a programmatic
verdict. Each page reports its own success by fetching `/done`, so scoring needs
no access to the browser the agent is driving and cannot be fooled by an agent
that says it finished.

Hermetic on purpose. The pages are served from this directory by this script;
nothing here touches the internet, so a number from today is comparable with a
number from next year.

    ./bench/browser/run.py                      # everything
    ./bench/browser/run.py -n dialog new-tab    # some of it
    ./bench/browser/run.py --headful            # watch it work
"""

import argparse
import http.server
import json
import os
import pathlib
import re
import shutil
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import urlparse, parse_qs

# The coordinate space every task is scored in. Pinned here rather than taken
# from the environment: it is part of the benchmark, not part of the setup.
VIEWPORT = "1280x800"

HERE = pathlib.Path(__file__).resolve().parent
TASKS = HERE / "tasks"
ROOT = HERE.parent.parent

# Direct script invocations need the repository root to import the shared seam.
sys.path.insert(0, str(ROOT))
from bench.provider import (  # noqa: E402
    add_provider_options, credential_env, parse_provider, provider_config, provider_selector,
    provider_settings, write_config,
)

# Filled by the request handler, read by the runner. One task at a time, so a
# single dict needs no locking beyond the GIL.
REPORTED = {}

# Tasks whose verdict arrived from outside a page. Not a score — a warning.
OUTSIDE = set()

# Playwright's MCP server, pinned: a floating tag would change the opponent
# between runs without anything in this repository saying so.
PLAYWRIGHT_MCP = "@playwright/mcp@0.0.86"

# The one variable each agent reads its API key from. Only that variable (and
# the provider's base URL, where it has one) reaches the agent; every other
# credential in the operator's shell is stripped.
API_KEY_ENV = {
    "anthropic": ("ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL"),
    "openai-compat": ("OPENAI_API_KEY", "OPENAI_BASE_URL"),
}
# Not kimi-code: its keys belong to a programming membership meant for coding
# tools, and these are general browser tasks.

ANSI = re.compile(r"\x1b\[[0-9;]*[a-zA-Z]")


def strip_ansi(text):
    """The terminal output is styled; counting tool calls in it is not."""
    return ANSI.sub("", text)


class Serve(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *a, **kw):
        super().__init__(*a, directory=str(TASKS), **kw)

    def do_GET(self):
        if urlparse(self.path).path == "/done":
            q = parse_qs(urlparse(self.path).query)
            task = q.get("task", [""])[0]
            # A verdict has to come from the page. Every agent here has a
            # shell, and `curl .../done?what=ok` would score a task nobody did
            # — a browser's own fetch sends `Sec-Fetch-Site`, and curl does not.
            if self.headers.get("Sec-Fetch-Site") != "same-origin":
                # Recorded with enough to identify it: an unexplained request to
                # the scoring endpoint is how a benchmark stops being evidence.
                OUTSIDE.add(
                    f"{task or '(no task)'} "
                    f"[site={self.headers.get('Sec-Fetch-Site', 'absent')} "
                    f"mode={self.headers.get('Sec-Fetch-Mode', 'absent')} "
                    f"dest={self.headers.get('Sec-Fetch-Dest', 'absent')} "
                    f"ua={(self.headers.get('User-Agent') or 'none')[:40]} "
                    f"path={self.path[:80]}]"
                )
                self.send_response(403)
                self.end_headers()
                return
            REPORTED[task] = q.get("what", [""])[0]
            self.send_response(204)
            self.end_headers()
            return
        super().do_GET()

    def log_message(self, *a):
        pass  # the runner's output is the output


def serve():
    httpd = socketserver.ThreadingTCPServer(("127.0.0.1", 0), Serve)
    httpd.daemon_threads = True
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    return httpd, httpd.server_address[1]


def bruh_provider(args):
    """Hold Claude models fixed across harnesses unless explicitly overridden."""
    if args.provider:
        return args.provider
    if args.model and args.model.startswith("claude"):
        return parse_provider("anthropic/default")
    return parse_provider("openai-compat/default")


def bruh_command(bruh, prompt, profile, args):
    """bruh, driving its own `browser` tool over WebDriver BiDi."""
    cmd = [bruh, "--plain", "--no-session"]
    cmd += ["--browser-profile", profile]
    cmd += ["--browser-viewport", VIEWPORT]
    if not args.headful:
        cmd += ["--browser-headless"]
    if args.firefox:
        cmd += ["--browser", args.firefox]
    cmd += ["--provider", provider_selector(bruh_provider(args))]
    if args.model:
        cmd += ["-m", args.model]
    cmd += ["-p", prompt]
    return cmd


def claude_command(prompt, profile, args):
    """Claude Code, driving Playwright's MCP server.

    Its own MCP config, not the user's: their servers would join the session,
    cost startup time, and make the run depend on someone's global setup.
    `--isolated` gives Playwright a throwaway profile, the same bargain bruh
    gets here.
    """
    config = pathlib.Path(profile) / "mcp.json"
    server = {
        "command": "npx",
        "args": [PLAYWRIGHT_MCP, "--isolated", f"--viewport-size={VIEWPORT}"],
    }
    if not args.headful:
        server["args"].append("--headless")
    config.write_text(json.dumps({"mcpServers": {"playwright": server}}))

    cmd = ["claude", "-p", prompt]
    cmd += ["--mcp-config", str(config), "--strict-mcp-config"]
    # Non-interactive print mode cannot answer permission prompts; bruh's run
    # has none either. Both act only on the throwaway profile and local pages.
    cmd += ["--permission-mode", "bypassPermissions"]
    cmd += ["--output-format", "stream-json", "--verbose"]
    if args.model:
        cmd += ["--model", args.model]
    return cmd


# How each agent's browser calls appear in its output, once the styling is gone.
ACTIONS = {
    "bruh": re.compile(r"●.{0,12}?browser"),
    "claude": re.compile(r'"name":"mcp__playwright__browser_'),
}

# Every tool call, not only the browser ones. "Browser actions" alone flatters a
# harness that shells out: Claude Code reads Playwright's snapshot with `cat` and
# fetches pages with `curl`, and those are model round trips exactly like a click
# is.
CALLS = {
    "bruh": re.compile(r"●\s*\S+"),
    "claude": re.compile(r'"type":"tool_use"'),
}


def agent_env(profile, args):
    """The agent's environment: an isolated HOME and selected provider variables.

    Neither agent sees the operator's home, so no CLI login, config or MCP
    setup there can authenticate or shape a run. npm keeps its package cache,
    which holds no credentials, so the pinned MCP server is not refetched.
    """
    kind = "anthropic" if args.agent == "claude" else bruh_provider(args)["type"]
    if kind == "kimi-code":
        sys.exit("kimi-code is not supported here: use a general-purpose provider")
    settings = None
    try:
        if args.agent == "bruh":
            settings = provider_settings(args.provider_settings)
        if kind not in API_KEY_ENV and args.provider_env is None and settings is None:
            sys.exit(f"{kind}: opt in with --provider-env or --provider-settings")
        selected = credential_env(os.environ.get, API_KEY_ENV.get(kind, ()), args.provider_env,
                                  denied=("KIMI_CODE_API_KEY",))
    except ValueError as error:
        sys.exit(str(error))
    home = pathlib.Path(profile) / "home"
    home.mkdir()
    # Every browser setting arrives as a flag, and the environment that could
    # have set it otherwise is stripped. A number that moves because of a
    # variable in the operator's shell is not a number anyone can compare —
    # and the viewport is the coordinate space, so inheriting it would change
    # the task, not just the setting.
    keep = ("PATH", "LANG", "LC_ALL", "TZ", "TERM", "DISPLAY", "WAYLAND_DISPLAY", "XDG_RUNTIME_DIR")
    env = {k: os.environ[k] for k in keep if k in os.environ}
    env.update(selected)
    if args.agent == "bruh":
        config = provider_config(bruh_provider(args), settings)
        if config:
            write_config(home / ".bruh/config.yaml", {"version": 1, **config})
    env.update(HOME=str(home), XDG_CONFIG_HOME=str(home / ".config"),
               XDG_CACHE_HOME=str(home / ".cache"), XDG_DATA_HOME=str(home / ".local/share"),
               npm_config_cache=os.environ.get("npm_config_cache", str(pathlib.Path.home() / ".npm")))
    return env


def run_one(bruh, task, port, args):
    """One task, one agent, one throwaway browser profile."""
    url = f"http://127.0.0.1:{port}/{task['task']}.html"
    # Deliberately agent-neutral: no tool named, no hint about how to drive.
    prompt = f"{task['instruction']} The page is at {url} — use the browser."

    # A throwaway profile per task, and never the operator's own: a benchmark
    # must not touch the browser someone is logged into, and a task must not
    # inherit the last task's cookies.
    profile = tempfile.mkdtemp(prefix="bruh-bench-")

    REPORTED.pop(task["task"], None)
    started = time.monotonic()
    try:
        env = agent_env(profile, args)
        cmd = (claude_command(prompt, profile, args) if args.agent == "claude"
               else bruh_command(bruh, prompt, profile, args))
        done = subprocess.run(
            cmd,
            env=env,
            cwd=profile,
            capture_output=True,
            text=True,
            timeout=task.get("timeout", 150),
        )
        output, timed_out = done.stdout + done.stderr, False
    except subprocess.TimeoutExpired as e:
        output = (e.stdout or "") + (e.stderr or "")
        if isinstance(output, bytes):
            output = output.decode(errors="replace")
        timed_out = True
    finally:
        shutil.rmtree(profile, ignore_errors=True)

    verdict = REPORTED.get(task["task"])
    return {
        "task": task["task"],
        "provider": bruh_provider(args) if args.agent == "bruh" else None,
        "pass": verdict == "ok",
        "verdict": "timeout" if timed_out and verdict is None else (verdict or "never finished"),
        "seconds": round(time.monotonic() - started, 1),
        # How much browsing it took. A pass in three actions beats a pass in
        # twenty, and a stuck agent shows up here before it shows up in the
        # verdict.
        "actions": len(ACTIONS[args.agent].findall(strip_ansi(output))),
        "calls": len(CALLS[args.agent].findall(strip_ansi(output))),
        # Tool calls the tool itself refused: a bad argument, a covered ref, an
        # unknown action. The marker is red immediately followed by the result
        # glyph — a provider connection error is also red, and counting that as
        # a refused tool call is how a metric starts lying.
        "refused": output.count("\x1b[31m\u23bf"),
        "output": output,
    }


def parse_args(argv=None):
    p = argparse.ArgumentParser()
    p.add_argument("-n", "--names", nargs="*", help="only these tasks")
    p.add_argument(
        "-p", "--provider", type=parse_provider, metavar="TYPE/NAME",
        help="bruh provider instance (default: openai-compat/default, or anthropic/default for Claude models)",
    )
    p.add_argument("-m", "--model")
    p.add_argument("--firefox", help="which binary to drive")
    p.add_argument("--headful", action="store_true", help="show the window")
    p.add_argument("--bruh", default=str(ROOT / "target" / "debug" / "bruh"))
    add_provider_options(p)
    p.add_argument("-v", "--verbose", action="store_true", help="print each run's output")
    p.add_argument(
        "-a", "--agent", default="bruh", choices=sorted(ACTIONS),
        help="which harness to score: bruh, or claude (Claude Code + Playwright MCP)",
    )
    args = p.parse_args(argv)
    if args.agent == "claude" and (args.provider_env is not None or args.provider_settings is not None):
        p.error("--provider-env and --provider-settings apply only to bruh")
    return args


def main():
    args = parse_args()

    if args.agent == "bruh":
        binary = pathlib.Path(args.bruh).expanduser().resolve()
        if not binary.is_file() or not os.access(binary, os.X_OK):
            sys.exit(f"no executable bruh at {binary} — cargo build first")
        args.bruh = str(binary)

    tasks = json.loads((HERE / "tasks.json").read_text())
    # `tasks/index.html` is for a human to click through, not a task.
    if args.names:
        tasks = [t for t in tasks if t["task"] in args.names]
        if not tasks:
            sys.exit("no such task")

    httpd, port = serve()
    if args.agent == "claude":
        detail = "Claude Code + Playwright MCP (chromium)"
    else:
        detail = f"bruh + its browser tool ({args.firefox or 'first firefox on PATH'})"
    print(
        f"serving {TASKS} on 127.0.0.1:{port}\n"
        f"  agent     {detail}\n"
        f"  browser   viewport {VIEWPORT}   {'headful' if args.headful else 'headless'}\n"
        f"  profile   a fresh temporary one per task, removed after\n"
        f"  cwd       that same throwaway directory — no repo docs, no litter\n"
        f"  model     {args.model or 'each harness default — NOT comparable, pass -m'}\n",
        flush=True,
    )

    results = []
    for task in tasks:
        print(f"  {task['task']:<18} ", end="", flush=True)
        r = run_one(args.bruh, task, port, args)
        results.append(r)
        mark = "pass" if r["pass"] else "FAIL"
        print(
            f"{mark}  {r['seconds']:>5}s  {r['actions']:>2} actions  "
            f"{r['calls']:>2} calls  {r['refused']:>2} refused   {r['verdict']}",
            flush=True,
        )
        if args.verbose or not r["pass"]:
            print("\n".join("      | " + l for l in r["output"].splitlines()[-25:]), flush=True)

    httpd.shutdown()
    if OUTSIDE:
        print(
            f"\n  !! {len(OUTSIDE)} task(s) reported a verdict from outside the page "
            f"and were refused: {', '.join(sorted(OUTSIDE))}",
            flush=True,
        )
    won = sum(1 for r in results if r["pass"])
    print(f"\n{won}/{len(results)} passed"
          f"   {sum(r['seconds'] for r in results):.0f}s total"
          f"   {sum(r['actions'] for r in results)} browser actions"
          f"   {sum(r['calls'] for r in results)} tool calls"
          f"   {sum(r['refused'] for r in results)} refused")
    return 0 if won == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
