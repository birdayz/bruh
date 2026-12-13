#!/usr/bin/env python3
"""Run bruh inside an OSWorld guest and score it with OSWorld's own evaluators.

The important design decision is where the agent lives. OSWorld's own runners
put the agent on the *host*: it receives a screenshot over HTTP, replies with a
`pyautogui` call, and the harness types it into the guest. That measures a
model's ability to emit pyautogui, which is not what bruh is. bruh has a tool
surface, and the thing worth measuring is whether that surface — window-scoped
screenshots, stated coordinate mappings, refusals when a window moved — gets
work done in fewer steps than a bare screen and a coordinate.

So bruh runs *in the guest*. Per task:

    env.reset(task_config)      OSWorld puts the machine into the task's state
    upload the binary           after reset, because reset reverts the snapshot
    run bruh with the instruction, on the guest's X display
    env.evaluate()              the task's own verifier, unchanged

Nothing about the scoring is ours, which is the point: a benchmark you grade
yourself is a benchmark you pass.
"""

import argparse
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

HERE = Path(__file__).resolve().parent
VENDOR = HERE / "vendor"
EXAMPLES = VENDOR / "evaluation_examples"
ROOT = HERE.parent.parent
VENV = HERE / ".venv" / "bin" / "python"

# Direct script invocations need the repository root to import the shared seam.
sys.path.insert(0, str(ROOT))
from bench.provider import (  # noqa: E402
    PROVIDER_CONFIG_READY,
    add_provider_options,
    credential_env,
    guest_provider_config_command,
    parse_provider,
    provider_config,
    provider_selector,
    provider_settings,
    write_config,
)

# OSWorld's dependency set is large and pinned, so setup.sh gives it its own
# venv. Re-exec into it rather than making every invocation remember to.
if __name__ == "__main__" and VENV.exists() and Path(sys.executable).resolve() != VENV.resolve():
    os.execv(str(VENV), [str(VENV), str(Path(__file__).resolve()), *sys.argv[1:]])

# Where things land in the guest. /tmp survives for the life of the task and
# nothing in a task config looks there.
GUEST_BIN = "/tmp/bruh"
GUEST_SESSION = "/tmp/bruh-session.jsonl"
GUEST_LOG = "/tmp/bruh-run.log"
GUEST_CLAUDE = "/tmp/claude"
GUEST_MCP = "/tmp/mcp.json"
# The agent's credential variables, uploaded as a file rather than written into
# a command line, so the key never appears in the guest controller's command
# text or logs. The launch sources and deletes it.
GUEST_AGENT_ENV = "/tmp/bruh-agent.env"

# Both agents run here, so neither gets a different view of the machine. It is
# also the right cwd for the benchmark: OSWorld's tasks are about the user's own
# files, and an agent started somewhere else would have to find them.
GUEST_CWD = "/home/user"

# The ports OSWorld talks to the *guest* on: the in-guest controller, Chromium's
# debug port, VLC's. Not 8006 — that is the container's own web VNC viewer, and
# forwarding it to the guest makes qemu refuse the whole rule set with
# "Could not set up host forwarding rule".
GUEST_PORTS = "5000,9222,8080"

def usermode_networking_works_too():
    """Let the guest be reachable on a host that does not do legacy iptables.

    The container image sets up the guest's network with `iptables`, and the
    legacy interface needs the `ip_tables` kernel module. An nftables host does
    not load it until something asks, so the image falls back to qemu usermode
    networking and prints "port forwarding will not work" — and OSWorld reports
    that, five minutes later, as "VM failed to become ready", which points at
    the wrong thing entirely.

    The fallback is not actually broken. The image builds `hostfwd` rules for
    every port named in `USER_PORTS`; OSWorld simply never sets it, because its
    provider hardcodes the container's environment to three variables. So we add
    one. Harmless when iptables does work — nothing reads `USER_PORTS` on that
    path — and it means this needs no root.
    """
    from desktop_env.providers.docker import provider as docker_provider

    original = docker_provider.DockerProvider.__init__

    def with_forwarded_ports(self, region):
        original(self, region)
        self.environment["USER_PORTS"] = GUEST_PORTS

    docker_provider.DockerProvider.__init__ = with_forwarded_ports


def suite(which):
    """A task set, by name or by path.

    The names are OSWorld's own files: `all` is the whole benchmark, `small` its
    39-task subset, `infeasible` the tasks whose right answer is to refuse. A
    path works too, for a set of your own — same shape, `{domain: [id, ...]}`.
    """
    named = EXAMPLES / f"test_{which}.json"
    path = named if named.exists() else Path(which)
    if not path.exists():
        available = sorted(
            p.stem.removeprefix("test_") for p in EXAMPLES.glob("test_*.json")
        )
        sys.exit(f"no task set `{which}`. Try one of {', '.join(available)}, or a path.")
    index = json.loads(path.read_text())
    if isinstance(index, list):
        # A flat list of ids: find each one's domain.
        by_domain = {}
        for task_id in index:
            for candidate in (EXAMPLES / "examples").iterdir():
                if (candidate / f"{task_id}.json").exists():
                    by_domain.setdefault(candidate.name, []).append(task_id)
                    break
        return by_domain
    return index


def wanted(spec):
    """`--domain os,vs_code` and `--domain os --domain vs_code` mean the same."""
    out = set()
    for item in spec or []:
        out.update(piece.strip() for piece in item.split(",") if piece.strip())
    return out


def tasks(which, only_domain, only_ids, limit):
    """The task configs to run, as OSWorld stores them.

    An id may be given in full, as a unique prefix, or as `domain/id` — a task
    is named by a 36-character uuid, and nobody types those.
    """
    prefixes = {i.split("/")[-1] for i in only_ids}
    domains_from_ids = {i.split("/")[0] for i in only_ids if "/" in i}
    chosen = []
    for domain, ids in suite(which).items():
        if only_domain and domain not in only_domain:
            continue
        if domains_from_ids and domain not in domains_from_ids:
            continue
        for task_id in ids:
            if prefixes and not any(task_id.startswith(p) for p in prefixes):
                continue
            path = EXAMPLES / "examples" / domain / f"{task_id}.json"
            if not path.exists():
                print(f"  {domain}/{task_id}: no config, skipped", file=sys.stderr)
                continue
            chosen.append((domain, task_id, json.loads(path.read_text())))
    if only_ids and not chosen:
        sys.exit(f"nothing matched {', '.join(sorted(only_ids))}")
    return chosen[:limit] if limit else chosen


def guest_binary(given):
    """The binary to install in the guest, built if it is not there.

    Deliberately its own build and not `bench/dist/bruh`: see build-guest.sh for
    why an OSWorld guest gets an old-glibc dynamic binary where Terminal-Bench
    gets a static musl one.
    """
    if given:
        return Path(given)
    built = HERE / "dist" / "bruh"
    if not built.exists():
        print("building the guest binary")
        subprocess.run([str(HERE / "build-guest.sh")], check=True, stdout=subprocess.DEVNULL)
    return built


GUEST_PROVIDER_ENV = {
    "openai-compat": ("OPENAI_API_KEY", "OPENAI_BASE_URL", "OPENAI_MODEL"),
    "anthropic": ("ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL"),
}


def credential(provider, explicit=None, *, has_settings=False):
    """What the guest needs to reach a model, and where it comes from.

    Deliberately explicit. A benchmark guest is a machine with an agent, a
    browser and a shell on it, running instructions from a task file — handing
    it a credential is a decision, so it is never made by finding one lying
    around in the user's home directory. The provider's API key variable is
    passed through from this shell, and nothing else.
    """
    # Not kimi-code: its keys belong to a programming membership meant for
    # coding tools, and OSWorld is general desktop automation.
    kind = provider["type"]
    if kind == "kimi-code" or (kind not in GUEST_PROVIDER_ENV and explicit is None and not has_settings):
        sys.exit(f"{provider_selector(provider)} has no credential channel into a guest; "
                 "custom providers require --provider-env or --provider-settings (kimi-code is unsupported)")
    try:
        return credential_env(os.environ.get, GUEST_PROVIDER_ENV.get(kind, ()), explicit,
                              denied=("KIMI_CODE_API_KEY",))
    except ValueError as error:
        sys.exit(str(error))


def claude_binary(given):
    """Claude Code, as a single file to upload.

    It installs as a standalone ELF — 205MB, needing nothing newer than
    GLIBC_2.26, which the guest's 2.35 satisfies. No node in the guest, no npm
    install per task. `which claude` is a shim; the binary is what it points at.
    """
    if given:
        return Path(given)
    found = shutil.which("claude")
    if not found:
        sys.exit(
            "no `claude` on PATH to compare against. Install Claude Code, or "
            "pass --claude-binary."
        )
    return Path(found).resolve()


def install(env, binary, provider, agent="bruh", mcp=None, settings=None):
    """Put bruh in the guest.

    After `reset`, always: reset reverts the snapshot when the environment has
    been used, which throws away anything installed before it.
    """
    if agent == "bruh":
        staged = None
        if settings is not None:
            staged = f"/tmp/bruh-provider-{uuid.uuid4().hex}.json"
            with tempfile.TemporaryDirectory(prefix="bruh-provider-") as temp:
                config_path = Path(temp) / "config.json"
                write_config(config_path, {"version": 1, **provider_config(provider, settings)})
                env.setup_controller.setup([{"type": "upload_file", "parameters": {"files": [
                    {"local_path": str(config_path), "path": staged},
                ]}}])
        command = guest_provider_config_command(provider, staged=staged,
                                                keep_default=provider["type"] in GUEST_PROVIDER_ENV)
        if command is not None and PROVIDER_CONFIG_READY not in shell(env, command).splitlines():
            raise RuntimeError("could not prepare the guest's named provider config; will not replace an existing config")

    files = [{"local_path": str(binary), "path": GUEST_BIN if agent == "bruh" else GUEST_CLAUDE}]
    if mcp:
        files.append({"local_path": str(mcp), "path": GUEST_MCP})
    for f in files:
        # One at a time: a failed upload should name the file it was.
        env.setup_controller.setup([{"type": "upload_file", "parameters": {"files": [f]}}])

    program = GUEST_BIN if agent == "bruh" else GUEST_CLAUDE
    check = "--help" if agent == "bruh" else "--version"
    said = shell(
        env,
        f"chmod 755 {program}; "
        # An empty MCP config unless one was uploaded, so that
        # `--strict-mcp-config` can guarantee nothing joins the session that was
        # not asked for.
        f"[ -s {GUEST_MCP} ] || printf '%s' '{{\"mcpServers\":{{}}}}' > {GUEST_MCP}; "
        f"{program} {check} >/dev/null && echo installed",
        timeout=180,
    )
    if "installed" not in said:
        raise RuntimeError(f"{agent} will not run in the guest: {said.strip()}")
    # Only bruh drives X directly. Claude Code has no desktop tool, so giving it
    # xdotool would change nothing except the guest it was measured in.
    return ensure_tools(env) if agent == "bruh" else []


# What the X11 backend shells out to: xdotool for input and window geometry,
# ImageMagick's `import` for pixels. The OSWorld image is built for pyautogui,
# which uses Xlib directly, so it is under no obligation to carry either.
GUEST_TOOLS = {"xdotool": "xdotool", "import": "imagemagick", "xrandr": "x11-xserver-utils"}


def ensure_tools(env, password="password"):
    """Make sure the guest has what the desktop tool drives X with.

    Installed rather than merely reported, because a missing xdotool is not an
    interesting benchmark result — every pointer action fails for a reason that
    has nothing to do with the agent. What *is* reported is that it happened, so
    a run where the guest had to be modified is not quietly compared against one
    where it did not.
    """
    def absent():
        probe = shell(
            env,
            "for t in " + " ".join(GUEST_TOOLS) + "; do command -v $t >/dev/null || echo $t; done",
        )
        return [t for t in probe.split() if t in GUEST_TOOLS]

    missing = absent()
    if not missing:
        return []
    packages = sorted({GUEST_TOOLS[t] for t in missing})
    # No `apt-get update` first: the image ships populated lists, and the update
    # costs more than the install does. Only if the install fails is the index
    # the likely reason — measured on the OSWorld image, xdotool takes 8s and
    # imagemagick 12s from a cold container.
    install = (
        f"echo {shlex.quote(password)} | sudo -S DEBIAN_FRONTEND=noninteractive "
        f"apt-get install -y -qq {' '.join(packages)}"
    )
    shell(env, install, timeout=300)
    if absent():
        shell(env, f"echo {shlex.quote(password)} | sudo -S apt-get update -qq", timeout=300)
        shell(env, install, timeout=300)
    return absent()


def shell(env, script, timeout=60):
    """One bash script in the guest, output only.

    `run_bash_script` on this image answers `name '_append_event' is not defined`
    — its handler references something that is not there — so the working
    channel is `execute` with an explicit bash. Worth knowing before debugging
    an empty string for an hour.
    """
    result = env.controller._execute_command(["bash", "-lc", script], timeout=timeout) \
        if hasattr(env.controller, "_execute_command") else None
    if result is None:
        import requests

        response = requests.post(
            f"http://{env.vm_ip}:{env.server_port}/execute",
            json={"command": ["bash", "-lc", script], "shell": False},
            timeout=timeout + 30,
        )
        result = response.json() if response.status_code == 200 else {}
    return (result or {}).get("output") or ""


# What OSWorld tells every agent it evaluates, verbatim from
# `mm_agents/prompts.py`. Included for exactly that reason: a task like "create
# an SSH user" needs root, and an agent that does not know the password fails it
# on a technicality that has nothing to do with driving a desktop. Leaving this
# out would not be strictness, it would be a different benchmark from the one
# everyone else ran.
PASSWORD_PREAMBLE = (
    "My computer's password is '{password}', feel free to use it when you need sudo rights."
)


def prompt_for(env, instruction):
    """What either agent is asked. Identical for both, or the run is worthless."""
    return PASSWORD_PREAMBLE.format(password=env.client_password) + "\n\n" + instruction


def claude_launch(prompt, model):
    """Claude Code, as it ships.

    No MCP server, and `--strict-mcp-config` with an empty config so that
    nothing in the guest can add one. That is a deliberate choice, not an
    oversight: Claude Code has no computer-use tool, and there is no MCP server
    for one that would be a fair opponent to bruh's. The browser comparison
    could use Playwright MCP because it is the reference implementation with
    millions of weekly downloads; the computer-use MCP servers on npm have
    between twenty and thirteen hundred. Measuring one of those would produce a
    flattering number about somebody else's weekend project.

    So this column is "Claude Code as delivered", which is the honest
    comparison to make and the one a user would experience. `--claude-mcp`
    exists for anyone who disagrees and has a server in mind.
    """
    model_arg = f"--model {shlex.quote(model)}" if model else ""
    return (
        f"{GUEST_CLAUDE} -p {shlex.quote(prompt)} "
        f"--mcp-config {GUEST_MCP} --strict-mcp-config "
        f"--permission-mode bypassPermissions "
        f"--output-format stream-json --verbose {model_arg}"
    )


def bruh_launch(prompt, provider, model, only):
    """bruh in the guest, with the browser tool off.

    Not a handicap — a misconfiguration removed. The browser tool drives its
    *own* private Firefox; OSWorld's browser tasks are set up in the guest's
    Chrome, and a separate Firefox cannot see that state. Offered the tool, the
    model reasonably tries it first, watches it fail to find the page, and
    reaches for `desktop` instead. Measured on `chrome/a96b564e`:

        browser screenshot -> browser navigate -> bash pgrep -af firefox
        -> desktop windows -> ... twelve desktop calls, task passed

    Two calls and a round trip, every time, to learn something the tool could
    have said. The right window is on screen and `desktop` is how you reach it.
    """
    model_arg = f"-m {shlex.quote(model)}" if model else ""
    only_arg = f"--only {shlex.quote(only)}" if only else ""
    return (
        f"{GUEST_BIN} --plain --no-browser --session {GUEST_SESSION} "
        f"--provider {shlex.quote(provider_selector(provider))} {model_arg} {only_arg} -p {shlex.quote(prompt)}"
    )


def drive(env, instruction, provider, model, guest_env, timeout, only=None, agent="bruh"):
    """One agent run in the guest, on the guest's own X display.

    Started in the background and polled, rather than run inside one request.
    The guest's `execute` endpoint gives up at 120 seconds and returns an *empty*
    string — not an error, not a partial answer — so a task that needs longer
    looks like an agent that did nothing, while its session file shows nineteen
    completed tool calls. Measured exactly that way before this was written.
    """
    load_env = ""
    if guest_env:
        with tempfile.NamedTemporaryFile("w", prefix="bruh-agent-", suffix=".env", delete=False) as f:
            os.chmod(f.name, 0o600)
            f.write("".join(f"export {n}={shlex.quote(v)}\n" for n, v in guest_env.items()))
        try:
            env.setup_controller.setup([{"type": "upload_file", "parameters": {
                "files": [{"local_path": f.name, "path": GUEST_AGENT_ENV}]}}])
        finally:
            os.unlink(f.name)
        load_env = f". {GUEST_AGENT_ENV}; rm -f {GUEST_AGENT_ENV}; "
    prompt = prompt_for(env, instruction)
    command = (
        claude_launch(prompt, model)
        if agent == "claude"
        else bruh_launch(prompt, provider, model, only)
    )

    started = time.time()
    launched = shell(
        env,
        # DISPLAY is the whole point for bruh: the desktop tool finds an X
        # display and drives it. Without it there is no desktop to drive and it
        # runs as a shell agent, which is a different benchmark. Claude Code
        # gets it too — it changes nothing for a harness with no desktop tool,
        # and a difference in environment is a difference nobody can account
        # for later.
        #
        # DISABLE_AUTOUPDATER, because a harness that updates itself in the
        # middle of a sweep is not the harness the sweep measured.
        f"cd {GUEST_CWD}; export DISPLAY=:0 DISABLE_AUTOUPDATER=1; {load_env}"
        f"rm -f {GUEST_SESSION} {GUEST_LOG}; "
        f"setsid nohup {command} > {GUEST_LOG} 2>&1 < /dev/null & "
        f"echo pid $!",
    )
    pid = next(
        (word for line in launched.splitlines() if line.startswith("pid ")
         for word in line.split()[1:2]),
        None,
    )
    if not pid:
        return {"seconds": 0.0, "output": f"[bruh would not start: {launched.strip()}]"}

    deadline = started + timeout
    while time.time() < deadline:
        if "done" in shell(env, f"kill -0 {pid} 2>/dev/null && echo running || echo done"):
            break
        time.sleep(5)
    else:
        shell(env, f"kill -TERM -{pid} 2>/dev/null; sleep 2; kill -KILL -{pid} 2>/dev/null; true")
        output = shell(env, f"cat {GUEST_LOG} 2>/dev/null | tail -c 20000")
        return {
            "seconds": round(time.time() - started, 1),
            "timed_out": True,
            "output": output,
        }

    return {
        "seconds": round(time.time() - started, 1),
        "output": shell(env, f"cat {GUEST_LOG} 2>/dev/null | tail -c 20000"),
    }


def look(env):
    """Ask what bruh's desktop tool can see in the guest, and nothing more.

    The check worth running before spending anything on a sweep: the binary
    runs, it finds the X display, and the window list is the guest's real
    desktop. A harness that gets this far and then fails is failing at the
    model, which is a different problem.
    """
    output = shell(
        env,
        f"export DISPLAY=:0; "
        f"{GUEST_BIN} --help >/dev/null || exit 1; "
        "xdotool getdisplaygeometry; "
        "xdotool search --onlyvisible --name '' | wc -l; "
        "for id in $(xdotool search --onlyvisible --name '' | head -8); do "
        "printf '%s\\t%s\\n' \"$id\" \"$(xdotool getwindowname $id 2>/dev/null)\"; "
        "done",
        timeout=180,
    )
    lines = output.strip().splitlines()
    geometry = lines[0] if lines else "?"
    windows = [l for l in lines[2:] if l.strip()]
    named = [w.split("\t")[-1] for w in windows if w.split("\t")[-1].strip()]
    return {
        "score": 0.0,
        "dry": True,
        "display": geometry,
        "windows": windows,
        "note": f"display {geometry}, {len(windows)} windows ({len(named)} named"
        + (f": {', '.join(n[:20] for n in named[:3])}" if named else "")
        + ")"
    }


def trajectory(env, agent="bruh"):
    """What the agent actually did, from its own record rather than its prose.

    Counting tool calls by grepping terminal output means counting whatever the
    renderer happened to print — and the two harnesses render differently, which
    would make the comparison an artefact of formatting. Each is read from the
    record it keeps for itself: bruh's session file, one JSON object per item;
    Claude Code's `stream-json`, one event per line.
    """
    if agent == "claude":
        return claude_trajectory(env)
    raw = env.controller.get_file(GUEST_SESSION)
    if not raw:
        return {"calls": None, "tools": {}, "items": 0}
    tools = {}
    items = 0
    for line in raw.decode("utf-8", "replace").splitlines():
        try:
            item = json.loads(line)
        except json.JSONDecodeError:
            continue
        if item.get("kind") != "item":
            continue
        items += 1
        if item.get("type") == "tool_call":
            name = item.get("name", "?")
            tools[name] = tools.get(name, 0) + 1
    return {"calls": sum(tools.values()), "tools": tools, "items": items}


def claude_trajectory(env):
    """Claude Code's own stream, which is more forthcoming than bruh's.

    Every `tool_use` block names its tool, and the final `result` event carries
    turns and what the run cost — so one side of the comparison gets a dollar
    figure. bruh does not report one, and deriving it from token counts and a
    price list would be a number about my arithmetic rather than a measurement.
    """
    raw = env.controller.get_file(GUEST_LOG)
    if not raw:
        return {"calls": None, "tools": {}, "items": 0}
    tools = {}
    items = 0
    summary = {}
    for line in raw.decode("utf-8", "replace").splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        items += 1
        if event.get("type") == "result":
            summary = {
                "turns": event.get("num_turns"),
                "cost_usd": event.get("total_cost_usd"),
                "agent_error": event.get("is_error"),
            }
        for block in (event.get("message") or {}).get("content") or []:
            if isinstance(block, dict) and block.get("type") == "tool_use":
                name = block.get("name", "?")
                tools[name] = tools.get(name, 0) + 1
    out = {"calls": sum(tools.values()), "tools": tools, "items": items}
    out.update({k: v for k, v in summary.items() if v is not None})
    return out


def parse_args(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument(
        "--tasks",
        default="all",
        metavar="SET",
        help="which task set: all (the default, 369 tasks), small (39), infeasible, "
        "nogdrive (everything that needs no Google account), or a path to your own "
        "{domain: [id, ...]} JSON. Three of `small` need Google Drive OAuth "
        "credentials and cannot run without them.",
    )
    ap.add_argument(
        "--domain",
        action="append",
        metavar="D",
        help="only these domains. Comma-separated or repeated: chrome, gimp, "
        "libreoffice_calc, libreoffice_impress, libreoffice_writer, multi_apps, os, "
        "thunderbird, vlc, vs_code",
    )
    ap.add_argument(
        "--task",
        action="append",
        metavar="ID",
        help="only these tasks. A full uuid, a unique prefix of one, or domain/uuid. "
        "Comma-separated or repeated.",
    )
    ap.add_argument("-n", type=int, default=0, metavar="N", help="stop after N tasks")
    ap.add_argument(
        "--list",
        action="store_true",
        help="print the tasks the selection covers and exit, without starting a guest",
    )
    ap.add_argument(
        "-a",
        "--agent",
        default="bruh",
        choices=["bruh", "claude"],
        help="which harness to score: bruh, or claude (Claude Code as it ships). "
        "Hold the model fixed across both or the number is about model choice.",
    )
    ap.add_argument(
        "-p", "--provider", type=parse_provider, default="openai-compat/default",
        metavar="TYPE/NAME", help="bruh provider instance (default: openai-compat/default)",
    )
    ap.add_argument("-m", "--model", default=None)
    ap.add_argument(
        "--only",
        metavar="TOOLS",
        help="pass through to `bruh --only`: offer the agent only these tools. "
        "`--only desktop` is the number comparable to the OSWorld leaderboard, whose "
        "agents have a screen and nothing else.",
    )
    ap.add_argument("--binary", default=None, help="a guest bruh binary to use as-is")
    add_provider_options(ap)
    ap.add_argument(
        "--claude-binary",
        default=None,
        help="the Claude Code binary to upload (default: what `which claude` resolves to)",
    )
    ap.add_argument(
        "--claude-mcp",
        default=None,
        metavar="JSON",
        help="an MCP config to give Claude Code, e.g. a computer-use server. Nothing is "
        "given by default, on purpose: see the README on why there is no fair opponent "
        "to bruh's desktop tool on npm. Bring your own and the comparison is yours to "
        "defend.",
    )
    ap.add_argument(
        "--allow-key-in-guest",
        action="store_true",
        help="pass the provider's API key into each task VM. Required for a real run; "
        "use a separate, spend-limited key you can revoke afterwards.",
    )
    ap.add_argument("--timeout", type=int, default=600, help="seconds per task")
    ap.add_argument("--headless", action="store_true", default=True)
    ap.add_argument(
        "--show",
        dest="headless",
        action="store_false",
        help="give the guest a display of its own inside the container. The VNC port "
        "is published either way — the run prints it — so this is rarely what you want.",
    )
    ap.add_argument(
        "--out",
        default=None,
        metavar="DIR",
        help="where to write the results (default: runs/<timestamp>). A relative path "
        "is relative to this directory, not to wherever the run happens to chdir.",
    )
    ap.add_argument(
        "--dry",
        action="store_true",
        help="bring the guest up, install bruh, prove the desktop tool sees the guest's "
        "screen — and stop before the model is called. Verifies the harness without "
        "spending a credential, and is how you check a guest image.",
    )
    return ap.parse_args(argv)


def main():
    args = parse_args()

    # Resolved before anything changes directory. The run chdirs into vendor/,
    # because parts of OSWorld read paths relative to its own root — so a
    # relative --out would land inside the clone, which is disposable, and a
    # sweep's results would disappear with the next `rm -rf vendor`.
    out = Path(args.out) if args.out else HERE / "runs" / time.strftime("%Y%m%d-%H%M%S")
    if not out.is_absolute():
        out = HERE / out

    # Flag combinations, before anything is built or booted: a contradiction is
    # a typo, and reporting it after a five-minute guest boot is rude.
    if args.agent == "claude":
        if args.only:
            sys.exit("--only is a bruh flag; Claude Code's tool set is not ours to trim")
        if args.provider_env is not None or args.provider_settings is not None:
            sys.exit("--provider-env and --provider-settings apply only to bruh")
    elif args.claude_mcp or args.claude_binary:
        sys.exit("--claude-mcp and --claude-binary only mean something with -a claude")
    if not (args.dry or args.list or args.allow_key_in_guest):
        sys.exit(
            "a run passes the provider's API key into each task VM, which runs task\n"
            "instructions with an agent and a shell; pass --allow-key-in-guest to accept\n"
            "that, with a separate, spend-limited key you can revoke after the run."
        )

    settings = None
    if not (args.dry or args.list):
        try:
            settings = provider_settings(args.provider_settings)
        except ValueError as error:
            sys.exit(str(error))
    if args.binary:
        args.binary = Path(args.binary).expanduser().resolve()

    if not VENDOR.exists():
        sys.exit("no vendor/ — run ./setup.sh first")
    # Its own directory, because parts of it read paths relative to the
    # repository root — proxy settings, evaluator caches, task assets.
    sys.path.insert(0, str(VENDOR))
    os.chdir(VENDOR)
    from desktop_env.desktop_env import DesktopEnv  # noqa: E402

    usermode_networking_works_too()

    chosen = tasks(args.tasks, wanted(args.domain), wanted(args.task), args.n)
    if not chosen:
        sys.exit("no tasks selected")
    if args.list:
        for domain, task_id, config in chosen:
            print(f"  {domain:20} {task_id}  {config.get('instruction', '')[:80]}")
        print(f"\n  {len(chosen)} task{'' if len(chosen) == 1 else 's'}")
        return
    if args.agent == "claude":
        binary = claude_binary(args.claude_binary)
        mcp = Path(args.claude_mcp) if args.claude_mcp else None
        if mcp and not mcp.exists():
            sys.exit(f"no such MCP config: {mcp}")
        # Claude Code reads ANTHROPIC_API_KEY, the same variable bruh's anthropic
        # provider reads, so the two harnesses are authenticated identically.
        provider = parse_provider("anthropic/default")
    else:
        binary = guest_binary(args.binary)
        provider = args.provider
        mcp = None
    if args.dry:
        guest_env = {}
    elif args.provider_env is None and settings is None:
        guest_env = credential(provider)
    else:
        guest_env = credential(provider, args.provider_env, has_settings=settings is not None)

    out.mkdir(parents=True, exist_ok=True)

    print(f"  agent      {args.agent}")
    print(f"  provider   {provider_selector(provider)}" + (f" ({args.model})" if args.model else ""))
    if args.only:
        print(f"  tools      {args.only} only")
    print(f"  binary     {binary}")
    print(f"  tasks      {len(chosen)} from test_{args.tasks}.json")
    print(f"  results    {out}")
    print()

    env = DesktopEnv(
        provider_name="docker",
        os_type="Ubuntu",
        action_space="pyautogui",
        headless=args.headless,
        # We are not a screenshot-and-coordinate agent, and building the tree
        # costs a second or two per observation.
        require_a11y_tree=False,
        # Per run, not shared: two sweeps in parallel would otherwise race each
        # other writing the same task assets into the same directory.
        cache_dir=str(out / "cache"),
    )
    # Watching is how you find out whether a refusal was correct.
    port = getattr(env.provider, "vnc_port", None)
    if port:
        print(f"  watch      http://localhost:{port}  (the guest's screen, live)")
        print()

    results = []
    try:
        for domain, task_id, config in chosen:
            label = f"{domain}/{task_id[:8]}"
            print(f"  {label:24} ", end="", flush=True)
            row = {
                "agent": args.agent,
                "provider": provider,
                # Recorded so a results directory says what configuration
                # produced it. Two bruh runs that differ only in their tool set
                # are two different measurements, and a table that labels both
                # "bruh" is a table nobody can read.
                "only": args.only,
                "domain": domain,
                "id": task_id,
                "instruction": config.get("instruction", ""),
            }
            try:
                env.reset(task_config=config)
                missing = install(env, binary, provider, args.agent, mcp, settings=settings)
                if missing:
                    row["missing_tools"] = missing
                if args.dry:
                    row.update(look(env))
                    results.append(row)
                    (out / f"{domain}-{task_id}.json").write_text(json.dumps(row, indent=1))
                    print(f"dry    {row.pop('note', '')}")
                    continue
                run = drive(
                    env,
                    config["instruction"],
                    provider,
                    args.model,
                    guest_env,
                    args.timeout,
                    args.only,
                    args.agent,
                )
                row.update(run)
                row.update(trajectory(env, args.agent))
                # OSWorld's own evaluator, unchanged. A benchmark you grade
                # yourself is a benchmark you pass.
                #
                # Some of them return None rather than a number — feeding that
                # to float() raised a TypeError that scored the task zero and
                # blamed the agent for a checker that declined to answer.
                verdict = env.evaluate()
                if verdict is None:
                    row["score"] = 0.0
                    row["no_verdict"] = True
                else:
                    row["score"] = float(verdict)
            except Exception as e:  # a broken task must not end the sweep
                row["score"] = 0.0
                row["failed"] = f"{type(e).__name__}: {e}"
                # Distinguish "this task cannot run here" from "the agent did
                # not manage it". Three of the 39 in `small` need Google Drive
                # OAuth credentials for a Google account, which is why OSWorld
                # ships a `nogdrive` set; counting them as failures understates
                # every agent equally and silently.
                if "googledrive" in str(e) or "client secrets" in str(e):
                    row["unrunnable"] = "needs Google Drive credentials"
                elif isinstance(e, (ConnectionError, TimeoutError)):
                    row["unrunnable"] = "the guest stopped answering during setup"
            results.append(row)
            (out / f"{domain}-{task_id}.json").write_text(json.dumps(row, indent=1))
            mark = "pass" if row.get("score", 0) >= 1.0 else ("part" if row.get("score", 0) > 0 else "fail")
            note = row.get("failed") or (f"{row.get('calls', 0)} calls")
            print(f"{mark}   {row.get('seconds', 0):>5}s   {note}")
    finally:
        env.close()

    scored = sum(r.get("score", 0) for r in results)
    (out / "results.json").write_text(json.dumps(results, indent=1))
    print()
    print(f"  {scored:.1f}/{len(results)} — {out / 'results.json'}")
    if any(r.get("missing_tools") for r in results):
        print("  note: the guest was missing tools the desktop tool needs; see missing_tools")


if __name__ == "__main__":
    main()
