#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.12"
# dependencies = ["harbor==0.27.0"]
#
# [tool.uv]
# exclude-newer = "2026-11-29T00:00:00Z"
# ///
"""Terminal-Bench, bruh against Claude Code (or bruh against itself), one command.

    uv run bench/tbench.py run smoke                 # wiring check, minutes
    uv run bench/tbench.py run core                  # the hill-climbing set
    uv run bench/tbench.py run core --arms bruh,bruh-script
    uv run bench/tbench.py report bench/runs/<run>
    uv run bench/tbench.py compare bench/runs/<a> bench/runs/<b> --arm bruh
    uv run bench/tbench.py history

Suites, arms and pins are in bench/tbench.toml. Each run is a directory under
bench/runs holding the Harbor job file(s) it ran, a manifest of every version
that went into it, Harbor's trial results, and report.{md,json}. One line per
arm goes into bench/runs/ledger.jsonl, which is what `history` reads.

Isolation is Harbor's: every trial is a fresh container from the task's image,
the agent installed into it, the host untouched but for the logs directory.
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import math
import os
import random
import re
import shutil
import signal
import time
import statistics
import subprocess
import sys
import threading
import tomllib
from collections import Counter, defaultdict
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Mapping

ROOT = Path(__file__).resolve().parents[1]
# Python put this script's directory first, where bench/harbor/ would shadow the
# real Harbor package; the repository root is what imports resolve against.
sys.path[:] = [p for p in sys.path if Path(p or ".").resolve() != Path(__file__).resolve().parent]
sys.path.insert(0, str(ROOT))
from bench.cost import cache_ttl, cost_units  # noqa: E402  (stdlib only)
from bench.harbor import claude_auth  # noqa: E402  (stdlib only)
from bench.harbor.journal import session_stats  # noqa: E402  (stdlib only)
from bench.harbor.provider import API_KEY_ENV, credentials, selected_provider  # noqa: E402
from bench.provider import credential_env  # noqa: E402

SUITES = ROOT / "bench" / "tbench.toml"
RUNS = ROOT / "bench" / "runs"
LEDGER = RUNS / "ledger.jsonl"
BINARY = ROOT / "bench" / "dist" / "bruh"
HARBOR = "harbor==0.27.0"
IMAGES = ROOT / "bench" / "images"
READY_COMPOSE = IMAGES / "ready.compose.yaml"
DATASETS = ROOT / "bench" / ".cache" / "datasets"
# Task lists other leaderboards score, so a run here scores the same tasks:
# a suite's `tasks = "@hlb:<benchmark>:<subset>"` reads them.
SUBSETS = ROOT / "bench" / "hlb_subsets.json"
# What the agents would install at trial start, as apt packages: Harbor's
# Claude Code install (curl bash nodejs npm procps) and bruh_agent's
# "claude-code" toolchain on top (ripgrep python3 coreutils).
READY_PACKAGES = ("curl", "bash", "nodejs", "npm", "procps", "ripgrep", "python3", "coreutils")

# Relative token prices (cost units) are in bench/cost.py, shared with compare_arms.py.

# Why tool calls failed; bruh_agent.error_kind and claude_failure agree on these.
FAILURE_KINDS = ("timeout", "exit", "rejected", "edit", "syntax", "unsupported", "other")

# Trial exceptions that say nothing about the agent, so the trial is reported
# but not scored. A verifier that hangs for its whole budget after the agent
# has exited has so far been the verifier's own setup stalling, not the agent.
# A cancelled trial was cut off by us (a stopped run), not by the task; a
# resume re-runs it, as `harbor job resume` does.
UNSCORED = {"VerifierTimeoutError", "CancelledError", "CredentialsExpiredError"}

BOOTSTRAP = 4000
SEED = 20261129  # fixed: the same results always print the same intervals


# --------------------------------------------------------------------- config


def load_suites() -> dict[str, Any]:
    with SUITES.open("rb") as f:
        return tomllib.load(f)


def resolve(cfg: dict[str, Any], args: argparse.Namespace) -> dict[str, Any]:
    """The suite with defaults and command-line overrides applied."""
    if args.suite not in cfg["suites"]:
        sys.exit(f"tbench: no suite {args.suite!r}; have {', '.join(cfg['suites'])}")
    plan = {**cfg["defaults"], **cfg["suites"][args.suite], "suite": args.suite}
    for key in ("model", "effort", "attempts", "concurrency", "max_retries", "chunk", "lanes"):
        if (value := getattr(args, key, None)) is not None:
            plan[key] = value
    if args.prune is not None:
        plan["prune"] = args.prune
    if args.arms:
        plan["arms"] = [a.strip() for a in args.arms.split(",") if a.strip()]
    if args.tasks:
        plan["tasks"] = [t.strip() for t in args.tasks.split(",") if t.strip()]
    unknown = [a for a in plan["arms"] if a not in cfg["arms"]]
    if unknown:
        sys.exit(f"tbench: unknown arm(s) {unknown}; have {', '.join(cfg['arms'])}")
    if "parts" in cfg["suites"][args.suite]:
        resolve_parts(cfg, plan, args.tasks)
    else:
        plan["dataset"] = {"key": plan["dataset"], **cfg["datasets"][plan["dataset"]]}
        plan["tasks"] = task_list(plan["tasks"])
    plan["arm_specs"] = {a: cfg["arms"][a] for a in plan["arms"]}
    return plan


def task_list(tasks: Any) -> Any:
    """A suite's tasks: a list, `"*"`, or `"@hlb:<benchmark>:<subset>"`."""
    if isinstance(tasks, str) and tasks.startswith("@hlb:"):
        _, benchmark, subset = tasks.split(":")
        return json.loads(SUBSETS.read_text())[benchmark][subset]
    return tasks


def resolve_parts(cfg: dict[str, Any], plan: dict[str, Any], only: str | None) -> None:
    """A suite of several datasets: `parts`, each `{dataset, tasks}` or
    `{suite = "<name>"}` (that suite's dataset and tasks). Every Harbor job
    runs one part's tasks; `--tasks` keeps only the named ones of each part.
    Model, effort, attempts and arms are the suite's, the same for all parts."""
    parts = []
    for part in plan["parts"]:
        if "suite" in part:
            part = cfg["suites"][part["suite"]]
        tasks = task_list(part["tasks"])
        if not isinstance(tasks, list):
            sys.exit(f"tbench: suite {plan['suite']}: a part needs a task list")
        parts.append({"dataset": {"key": part["dataset"], **cfg["datasets"][part["dataset"]]}, "tasks": tasks})
    if only:
        wanted = [t.strip() for t in only.split(",") if t.strip()]
        known = {t for p in parts for t in p["tasks"]}
        if missing := [t for t in wanted if t not in known]:
            sys.exit(f"tbench: not in suite {plan['suite']}: {', '.join(missing)}")
        parts = [{**p, "tasks": [t for t in p["tasks"] if t in wanted]} for p in parts]
        parts = [p for p in parts if p["tasks"]]
    plan["parts"] = parts
    plan["dataset"] = parts[0]["dataset"]  # what a single-dataset reader shows
    plan["tasks"] = [t for p in parts for t in p["tasks"]]


def agent_config(arm: str, spec: dict[str, Any], plan: dict[str, Any]) -> dict[str, Any]:
    agent: dict[str, Any] = {"model_name": plan["model"]}
    if ":" in spec["agent"]:
        agent["import_path"] = spec["agent"]
    else:
        agent["name"] = spec["agent"]
    agent["kwargs"] = {"reasoning_effort": plan["effort"], **spec.get("kwargs", {})}
    # The arm's name rides along in the trial's own config, so a result file
    # says which arm it was without anyone matching kwargs back to a name.
    agent["env"] = {"BENCH_ARM": arm, **spec.get("env", {})}
    return agent


# What Claude Code would sign in with in preference to a credentials file.
CLAUDE_CODE_KEY_ENV = ("ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN")


def claude_code_subscription(spec: dict[str, Any]) -> bool:
    """A Claude Code arm signed in with the Claude subscription (`kwargs.subscription`)."""
    return "claude_code" in spec["agent"] and bool((spec.get("kwargs") or {}).get("subscription"))


def claude_subscription(arms: dict[str, Any], model: str) -> bool:
    """Whether any arm runs on the Claude subscription (bench/harbor/claude_auth.py)."""
    def provider(spec: dict[str, Any]) -> str | None:
        try:
            return selected_provider(model, spec.get("env", {}).get("BRUH_PROVIDER",
                                                                   os.environ.get("BRUH_PROVIDER")))["type"]
        except ValueError:  # reported by credential_source
            return None
    return any(("bruh_agent:" in spec["agent"] and provider(spec) == "claude-subscription")
               or claude_code_subscription(spec) for spec in arms.values())


def job_config(plan: dict[str, Any], run_dir: Path, name: str, tasks: list[str] | None,
               ready: bool = False, source: dict[str, Any] | None = None) -> dict[str, Any]:
    source = source or plan["dataset"]  # a part's dataset, in a suite of several
    if "repo" in source:
        # A dataset pinned to a repository commit: Harbor runs the local copy.
        dataset: dict[str, Any] = {"path": str(git_dataset(source))}
    else:
        dataset = {"name": source["name"], "version": source["version"]}
    if tasks is not None and "repo" in source:
        # Harbor matches a local copy's tasks by directory name.
        dataset["task_names"] = [t.split("/")[-1] for t in tasks]
    elif tasks is not None:
        # Harbor matches package names: `terminal-bench/fix-git`, not `fix-git`.
        org = source["name"].split("/")[0]
        dataset["task_names"] = [t if "/" in t else f"{org}/{t}" for t in tasks]
    return {
        "job_name": name,
        "jobs_dir": str(run_dir),
        "n_attempts": plan["attempts"],
        "n_concurrent_trials": plan["concurrency"],
        "retry": {"max_retries": plan["max_retries"], "min_wait_sec": 30, "max_wait_sec": 300},
        "environment": {"type": "docker", "delete": True,
                        **({"extra_docker_compose": [str(READY_COMPOSE)]} if ready else {}),
                        # The sanitized sign-in, read-only, agent container only.
                        **({"mounts": [claude_auth.mount()]}
                           if claude_subscription(plan["arm_specs"], plan["model"]) else {})},
        "datasets": [dataset],
        "agents": [agent_config(a, s, plan) for a, s in plan["arm_specs"].items()],
    }


# ------------------------------------------------------------------ preflight


def git(*args: str) -> str:
    return subprocess.run(["git", "-C", str(ROOT), *args], capture_output=True, text=True).stdout.strip()


def source_state(*pathspec: str) -> dict[str, Any]:
    """The checkout as it is now, optionally limited to some paths."""
    spec = ["--", *pathspec] if pathspec else []
    dirty = git("status", "--porcelain", "--untracked-files=no", *spec)
    # Raw bytes, exactly what bench/build.sh pipes through sha256sum.
    diff = (subprocess.run(["git", "-C", str(ROOT), "diff", "HEAD", *spec], capture_output=True).stdout
            if dirty else b"")
    return {
        "commit": git("rev-parse", "HEAD"),
        "subject": git("log", "-1", "--format=%s"),
        "dirty": bool(dirty),
        "diff_sha256": hashlib.sha256(diff).hexdigest()[:16] if dirty else None,
    }


# What bench/build.sh compiles: everything but bench/ itself.
BINARY_PATHS = (".", ":!bench")


def binary_digest(path: Path) -> str | None:
    if not path.is_file():
        return None
    try:
        with path.open("rb") as f:
            return hashlib.file_digest(f, "sha256").hexdigest()
    except (FileNotFoundError, IsADirectoryError):
        return None  # the path changed between is_file and open


def binary_state() -> dict[str, Any] | None:
    if (digest := binary_digest(BINARY)) is None:
        return None
    info_path = BINARY.with_name("bruh.json")
    info = json.loads(info_path.read_text()) if info_path.is_file() else {}
    info["sha256"] = digest
    return info


def default_bruh_arms(arms: dict[str, Any]) -> dict[str, Any]:
    return {arm: spec for arm, spec in arms.items()
            if "bruh_agent:" in spec["agent"] and not (spec.get("kwargs") or {}).get("binary")
            and not spec.get("env", {}).get("BRUH_BINARY")}


def check_distinct_bruh_arms(arms: dict[str, Any], env: Mapping[str, str]) -> str | None:
    """Reject different recorded revisions resolving to identical bytes in one run."""
    seen: dict[str, tuple[str, str]] = {}
    cached: dict[Path, tuple[str, str] | None] = {}
    for arm, spec in arms.items():
        if "bruh_agent:" not in spec["agent"]:
            continue
        # Same precedence as the adapter: binary kwarg, arm env, host env, default.
        override = (spec.get("kwargs") or {}).get("binary") or spec.get("env", {}).get(
            "BRUH_BINARY", env.get("BRUH_BINARY"))
        path = ROOT / Path(override).expanduser() if override else BINARY
        if path not in cached:
            try:
                build = json.loads(path.with_name(path.name + ".json").read_text())
                commit = build.get("commit") if isinstance(build, dict) else None
                digest = binary_digest(path) if commit else None
            except (OSError, ValueError):
                commit = digest = None
            cached[path] = (commit, digest) if commit and digest else None
        if recorded := cached[path]:
            commit, digest = recorded
            earlier_arm, earlier_commit = seen.setdefault(digest, (arm, commit))
            # An A/B of revisions measures no binary change when the bytes
            # match, even if the commits differ only in non-code files.
            if commit != earlier_commit:
                return (f"bruh arms {earlier_arm!r} ({earlier_commit}) and {arm!r} ({commit}) "
                        f"run the same binary (SHA-256 {digest}); this comparison measures nothing "
                        "about the binary. If intended, pass --allow-identical-binaries.")
    return None


def check_run_binary(manifest: dict[str, Any], env: dict[str, str]) -> str | None:
    """Keep Harbor's dotenv from changing the checked path; report a mismatch."""
    expected = (manifest.get("bruh_binary") or {}).get("sha256")
    if not expected:
        return None  # the run didn't record a default build (e.g. all arms are pinned)
    if "BRUH_BINARY" not in env:
        dotenv = ROOT / ".env.local"
        if dotenv.is_file():
            from dotenv import dotenv_values  # installed with Harbor

            if dotenv_values(dotenv, interpolate=False).get("BRUH_BINARY") is not None:
                return (f"{dotenv} defines BRUH_BINARY. Earlier trials may have used that binary "
                        "instead of the one recorded in the manifest. Verify the prior trial binary "
                        "before resuming with an explicit shell BRUH_BINARY matching the recorded "
                        "digest, or start a fresh run with an explicit override.")
    # Prevent Harbor from filling in the key after this check.
    env.setdefault("BRUH_BINARY", "")
    # Check what the formerly default arms will actually upload. An override
    # supplied on resume is fine only if it points to the original build.
    paths = set()
    for spec in default_bruh_arms(manifest["arms"]).values():
        override = spec.get("env", {}).get("BRUH_BINARY", env["BRUH_BINARY"])
        # harbor() starts its process in ROOT; its adapter expands '~'.
        paths.add(ROOT / Path(override).expanduser() if override else BINARY)
    for path in sorted(paths):
        actual = binary_digest(path)
        if actual != expected:
            found = f"has SHA-256 {actual}" if actual is not None else "is missing"
            return (f"{path} {found}; this run recorded SHA-256 {expected}. "
                    "Restore the original binary before resuming.")
    return None


def credential_source(arms: dict[str, Any], model: str, *, check: bool = True) -> str:
    """Preflight each arm's credential names without persisting any values."""
    names = set()
    get = os.environ.get if check else lambda _: "dry run"
    for arm, spec in arms.items():
        arm_env = spec.get("env", {})
        try:
            if "bruh_agent:" in spec["agent"]:
                kwargs = spec.get("kwargs", {})
                provider = selected_provider(model, arm_env.get("BRUH_PROVIDER", os.environ.get("BRUH_PROVIDER")))
                selected = credentials(provider, get, kwargs.get("provider_env"),
                                       has_config=kwargs.get("config") is not None)
            elif claude_code_subscription(spec):
                # The mounted sign-in, no key; one in the arm env would reach the
                # CLI, which prefers it, and be saved to disk with the job.
                if keys := sorted(arm_env.keys() & set(CLAUDE_CODE_KEY_ENV)):
                    raise ValueError(f"{', '.join(keys)} in the arm env would bypass the subscription sign-in")
                selected = {}
            else:
                # Another harness: the variables its arm names (`credential_env`), else Anthropic's key.
                selected = credential_env(get, tuple(spec.get("credential_env", ("ANTHROPIC_API_KEY",))))
            overlap = selected.keys() & arm_env.keys()
            if overlap:
                raise ValueError(f"set {', '.join(sorted(overlap))} in the invoking shell; arm env is saved to disk")
        except ValueError as error:
            sys.exit(f"tbench: arm {arm}: {error}")
        names.update(selected)
    return "env " + ", ".join(sorted(names)) if names else "no forwarded credential variables"


# Open files a task container needs: databases in task images (MongoDB in
# DeepSWE) fail with "Too many open files" at Docker's usual soft limit of 1024,
# so tasks fail even with their reference solution.
MIN_NOFILE = 65536


def container_nofile() -> int | None:
    """The soft open-file limit a container gets on this Docker, if it can be read."""
    done = subprocess.run(["docker", "run", "--rm", "--entrypoint", "sh", "alpine", "-c", "ulimit -Sn"],
                          capture_output=True, text=True)
    try:
        return int(done.stdout.strip())
    except ValueError:
        return None


def check_nofile() -> None:
    """Warn, before any trial, when containers get too few open files. Harbor's
    per-job compose overrides do not reach a task's separate verifier container,
    so the Docker daemon's default is what counts."""
    limit = container_nofile()
    if limit is not None and limit < MIN_NOFILE:
        print(f"tbench: warning: containers get {limit} open files (soft limit); databases in task images "
              f"fail at that, scoring tasks as failed that have nothing to do with the agent. Set "
              f"default-ulimits nofile >= {MIN_NOFILE} in /etc/docker/daemon.json and restart Docker "
              f"(see bench/README.md).", file=sys.stderr)


def require_guest_key_opt_in(args: argparse.Namespace) -> None:
    """Trials can pass credentials into task containers that run model commands."""
    if not args.allow_key_in_guest:
        sys.exit("tbench: trials pass provider credentials into each task container, which runs model-chosen\n"
                 "commands; pass --allow-key-in-guest to accept that, with a separate, spend-limited key\n"
                 "you can revoke after the run")


def harbor_env() -> dict[str, str]:
    env = dict(os.environ)
    env["PYTHONPATH"] = os.pathsep.join(filter(None, [str(ROOT), env.get("PYTHONPATH")]))
    env.pop("CLAUDE_CODE_OAUTH_TOKEN", None)
    return env


def docker_images() -> dict[str, str]:
    out = subprocess.run(["docker", "image", "ls", "--no-trunc", "--format", "{{.ID}} {{.Repository}}:{{.Tag}}"],
                         capture_output=True, text=True, check=True, timeout=DOCKER_CLEANUP_TIMEOUT).stdout
    images: dict[str, str] = {}
    for line in out.splitlines():
        image_id, _, ref = line.partition(" ")
        images.setdefault(image_id, ref)
    return images


def task_images(run_dir: Path) -> set[str]:
    """The images a run's (or one job's) tasks name, read back from the trials' task copies."""
    refs: set[str] = set()
    for config in [*run_dir.glob("*/*/config.json"), *run_dir.glob("*/config.json")]:
        try:
            path = json.loads(config.read_text())["task"].get("path")
        except (OSError, KeyError, ValueError, AttributeError):
            continue
        toml = Path(path or "") / "task.toml"
        if toml.is_file():
            env = tomllib.loads(toml.read_text()).get("environment", {})
            if image := env.get("docker_image"):
                refs.add(image)
    return refs


def compose_prefix(trial: str) -> str:
    """What every Docker Compose project Harbor names after a trial starts with: its
    environment is `<trial>__env`, a separate verifier `<trial>__verifier__<key>`, sanitized
    as Harbor does (lower case, other characters as `-`). Returns `<sanitized trial>__`."""
    name = trial.lower()
    if not re.match(r"^[a-z0-9]", name):
        name = "0" + name
    return re.sub(r"[^a-z0-9_-]", "-", name) + "__"


def trial_dirs(run_dir: Path) -> list[Path]:
    """Every trial directory of a run, its jobs' and those moved to infra-excluded/: one
    whose Harbor config.json names a `trial_name` (a job directory's config names a job)."""
    def is_trial(config: Path) -> bool:
        try:
            return "trial_name" in json.loads(config.read_text())
        except (OSError, ValueError):
            return False
    return sorted(p.parent for p in run_dir.glob("**/config.json") if is_trial(p))


def remove_trial_containers(trials: list[Path]) -> None:
    """Remove containers and networks Harbor left behind for these trials.

    Harbor stops a trial's environment when the trial ends, but not when its
    process is stopped or killed mid-trial (a stopped unit, a SIGTERM while an
    agent is being set up): those containers keep running for hours. Only
    Compose projects named after these trials are touched.
    """
    prefixes = tuple(compose_prefix(t.name) for t in trials)
    if not prefixes:
        return
    label = '{{.ID}}\t{{.Label "com.docker.compose.project"}}'
    for kind, listing in (("container", ["ps", "-a"]), ("network", ["network", "ls"])):
        done = subprocess.run(["docker", *listing, "--filter", "label=com.docker.compose.project",
                               "--format", label], capture_output=True, text=True)
        ids = [line.split("\t")[0] for line in done.stdout.splitlines()
               if "\t" in line and line.split("\t", 1)[1].startswith(prefixes)]
        if not ids:
            continue
        print(f"tbench: removing {len(ids)} {kind}(s) left behind by this run's trials", file=sys.stderr)
        remove = ["rm", "-f"] if kind == "container" else ["network", "rm"]
        try:
            subprocess.run(["docker", *remove, *ids], capture_output=True, text=True,
                           timeout=DOCKER_CLEANUP_TIMEOUT)
        except subprocess.TimeoutExpired:
            print(f"tbench: removing leftover {kind}(s) timed out after {DOCKER_CLEANUP_TIMEOUT}s",
                  file=sys.stderr)


def prune(run_dir: Path, before: dict[str, str]) -> None:
    """Delete images that appeared during this run and that a task named.

    Never an image that was here before the run started: those belong to
    whoever pulled them, and a benchmark has no business deciding otherwise.
    """
    wanted = task_images(run_dir)
    doomed = [ref for image_id, ref in docker_images().items() if image_id not in before and ref in wanted]
    if doomed:
        print(f"tbench: pruning {len(doomed)} task image(s) this run pulled", file=sys.stderr)
        subprocess.run(["docker", "image", "rm", *doomed], capture_output=True, text=True,
                       timeout=DOCKER_CLEANUP_TIMEOUT)


# Harbor's Docker environment asks once per process whether the daemon's kernel
# can enforce an egress allowlist, by running a container under a 30 s timeout,
# and takes a timeout for "no": on a loaded host every trial of the job then fails
# ("cannot change network policy after start"). tbench asks first, with time to
# answer, and hands harbor the answer in this variable ("1" or "0").
EGRESS_ENV = "TBENCH_EGRESS_CONTROL"
EGRESS_PROBE_TIMEOUT = 300
EGRESS_PROBE_DELAYS = (30, 120)

HARBOR_MAIN = f"""\
import os, sys
sys.argv[0] = 'harbor'
support = os.environ.get({EGRESS_ENV!r})
if support in ('0', '1'):
    from harbor.environments.docker.docker import DockerEnvironment
    if '_egress_control_kernel_support' not in DockerEnvironment.__dict__:
        sys.exit('tbench: this harbor has no DockerEnvironment._egress_control_kernel_support to answer; '
                 'update the launcher in bench/tbench.py')
    DockerEnvironment._egress_control_kernel_support = classmethod(lambda cls, s=support == '1': s)
from harbor.cli.main import app
app()
"""


# Set on SIGINT or SIGTERM (see stop_on_signal): no harbor starts after
# it, and one that started as it was set is stopped like the ones before it.
STOPPING = threading.Event()


@contextmanager
def stop_on_signal():
    """Cancel workers before joining them, including Docker in its own session."""
    STOPPING.clear()
    received = []

    def stop(signum, frame):
        if not received:
            received.append(signum)
        STOPPING.set()

    previous = {}
    if threading.current_thread() is threading.main_thread():
        for signum in (signal.SIGINT, signal.SIGTERM):
            previous[signum] = signal.signal(signum, stop)
    try:
        yield received
    finally:
        for signum, handler in previous.items():
            signal.signal(signum, handler)


# A harbor still running this long after the stop began missed the SIGTERM
# (it started as the stop was being signalled) and is sent one.
HARBOR_STOP_GRACE = 10.0


def harbor(args: list[str], env: dict[str, str]) -> int:
    if STOPPING.is_set():
        return 128 + signal.SIGTERM
    command = [sys.executable, "-c", HARBOR_MAIN]
    process = subprocess.Popen(command + args, cwd=ROOT, env=env)
    stopping_since = None
    while True:
        try:
            return process.wait(timeout=1)
        except subprocess.TimeoutExpired:
            pass
        if STOPPING.is_set() and stopping_since is None:
            stopping_since = time.monotonic()
        if stopping_since is not None and time.monotonic() - stopping_since >= HARBOR_STOP_GRACE:
            process.terminate()
            stopping_since = math.inf  # once


class EgressProbeError(RuntimeError):
    """Docker gave no answer to whether it can enforce an egress allowlist; the job is not run."""


def egress_probe_command() -> list[str]:
    """Harbor's own probe, taken from harbor so the two cannot drift apart."""
    from harbor.environments.docker.docker import DockerEnvironment as D
    return D._engine_cmd("container", "run", "--rm", D._EGRESS_CONTROL_KERNEL_PROBE_IMAGE,
                         "sh", "-c", D._EGRESS_CONTROL_KERNEL_PROBE_SCRIPT)


def egress_control_support(timeout: int = EGRESS_PROBE_TIMEOUT,
                           delays: tuple[int, ...] = EGRESS_PROBE_DELAYS) -> bool:
    """Whether the daemon's kernel can enforce an egress allowlist, by harbor's probe.

    The probe's script exits 1 when the kernel lacks the rule (a real "no");
    anything else that is not 0 (docker's own 125-127, a timeout) says nothing
    about the kernel, so it is tried again, and EgressProbeError if it never answers.
    """
    command = egress_probe_command()

    def attempt() -> tuple[bool, Any]:
        try:
            done = subprocess.run(command, capture_output=True, text=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            return False, f"no answer within {timeout}s"
        if done.returncode in (0, 1):
            return True, done.returncode == 0
        return False, failure_reason(done)
    return retried("docker's egress-control probe", attempt, delays, EgressProbeError)


def needs_egress_control(task_dirs: list[Path]) -> bool:
    """Whether harbor will ask about egress control for these tasks: one of them restricts a
    phase's network (a `network_mode` other than public, or the old `allow_internet = false`)."""
    def restricts(value: Any) -> bool:
        if isinstance(value, dict):
            return (value.get("network_mode", "public") != "public" or value.get("allow_internet") is False
                    or any(restricts(v) for v in value.values()))
        return isinstance(value, list) and any(restricts(v) for v in value)
    return any(restricts(tomllib.loads((d / "task.toml").read_text())) for d in task_dirs)


def job_dataset_tasks(manifest: dict[str, Any], run_dir: Path, name: str) -> tuple[dict[str, Any], list[str] | None]:
    """A job's dataset and its task names (None: all of the dataset's)."""
    job = json.loads((run_dir / f"{name}.json").read_text())
    names = job["datasets"][0].get("task_names")
    tasks = [t.split("/")[-1] for t in names] if names is not None else None
    return (manifest.get("job_datasets") or {}).get(name, manifest["dataset"]), tasks


def job_needs_egress_control(manifest: dict[str, Any], run_dir: Path, name: str, env: dict[str, str]) -> bool:
    """Whether harbor will ask about egress control in this job; True when its tasks cannot be
    read (probing a job that did not need it costs one container)."""
    dataset, tasks = job_dataset_tasks(manifest, run_dir, name)
    try:
        dirs = dataset_tasks(dataset, env, tasks)
    except (SystemExit, OSError, subprocess.CalledProcessError) as e:
        print(f"tbench: {name}: cannot read its tasks ({e}); probing egress control anyway", file=sys.stderr)
        return True
    return needs_egress_control([d for t, d in dirs.items() if tasks is None or t in tasks])


def failure_reason(done: subprocess.CompletedProcess) -> str:
    return (done.stderr or done.stdout or "").strip()[-600:] or f"exit status {done.returncode}"


def retried(what: str, attempt: Any, delays: tuple[int, ...], error: type[Exception]) -> Any:
    """attempt() until it returns (True, value), trying again after each delay and logging each
    failure's reason; `error` with the last reason once every try has failed, or as soon as
    the run is stopping (STOPPING), which also cuts a wait short."""
    for n in range(len(delays) + 1):
        ok, value = attempt()
        if ok:
            return value
        if n == len(delays) or STOPPING.is_set():
            raise error(f"{what} failed {n + 1} times: {value}")
        print(f"tbench: {what} failed (try {n + 1} of {len(delays) + 1}), "
              f"trying again in {delays[n]}s: {value}", file=sys.stderr)
        if STOPPING.wait(delays[n]):
            raise error(f"{what} failed {n + 1} times, and the run is stopping: {value}")
    raise AssertionError("unreachable")


# ----------------------------------------------------------- ready images


def git_dataset(dataset: dict[str, Any]) -> Path:
    """A dataset pinned to a repository commit, checked out into the cache.

    `agent_allowed_hosts` turns a task whose agent runs with no network into
    one whose agent reaches only those hosts: the model's API. That is the
    task's intent (no internet for the agent) on a harness that calls its
    model from inside the container, where a leaderboard that meters calls
    through an in-sandbox proxy gets the same effect. The verifier's network
    is left alone. Every change is recorded in the copy's PATCHED file.
    """
    name = dataset["name"].replace("/", "-")
    root = DATASETS / f"{name}-{dataset['commit'][:12]}"
    tasks_dir = root / dataset.get("subdir", "")
    hosts = list(dataset.get("agent_allowed_hosts", []))
    stamp = root / "PATCHED"
    want = json.dumps({"commit": dataset["commit"], "agent_allowed_hosts": hosts})
    if stamp.exists() and stamp.read_text() == want:
        return tasks_dir
    if not (root / ".git").exists():
        root.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "clone", "-q", dataset["repo"], str(root)], check=True)
    subprocess.run(["git", "-C", str(root), "checkout", "-q", "--force", dataset["commit"]], check=True)
    subprocess.run(["git", "-C", str(root), "clean", "-qfdx"], check=True)
    if hosts:
        for toml in tasks_dir.glob("*/task.toml"):
            text = toml.read_text()
            agent = re.search(r"(?ms)^\[agent\]\n(.*?)(?=^\[|\Z)", text)
            if agent and re.search(r'(?m)^network_mode\s*=\s*"no-network"', agent.group(1)):
                body = re.sub(r'(?m)^network_mode\s*=\s*"no-network"\s*$',
                              'network_mode = "allowlist"\nallowed_hosts = ' + json.dumps(hosts),
                              agent.group(1))
                toml.write_text(text[:agent.start(1)] + body + text[agent.end(1):])
    stamp.write_text(want)
    return tasks_dir


def dataset_tasks(dataset: dict[str, Any], env: dict[str, str],
                  wanted: list[str] | None = None) -> dict[str, Path]:
    """The pinned dataset's task directories, downloaded into the cache.

    Downloaded again when a wanted task is missing: an interrupted download
    leaves a partial copy that would otherwise look complete.
    """
    if "repo" in dataset:
        tasks = {}
        for toml in git_dataset(dataset).glob("*/task.toml"):
            name = tomllib.loads(toml.read_text()).get("task", {}).get("name", toml.parent.name)
            tasks[name.split("/")[-1]] = toml.parent
        return tasks
    target = DATASETS / dataset["version"].replace(":", "-")

    def found() -> dict[str, Path]:
        tasks = {}
        for toml in target.glob("**/task.toml"):
            name = tomllib.loads(toml.read_text()).get("task", {}).get("name", toml.parent.name)
            tasks[name.split("/")[-1]] = toml.parent
        return tasks

    tasks = found()
    if not tasks or any(t not in tasks for t in wanted or []):
        target.mkdir(parents=True, exist_ok=True)
        if harbor(["download", f"{dataset['name']}@{dataset['version']}", "-o", str(target),
                   "--overwrite"], env) != 0:
            sys.exit(f"tbench: could not download {dataset['name']}@{dataset['version']}")
        tasks = found()
    return tasks


def ready_name(base: str) -> str:
    """The image ready.compose.yaml runs for a task whose image is `base`."""
    return f"tbench-ready-{base}"


def claude_versions(plan: dict[str, Any]) -> list[str]:
    """Every Claude Code release any configured arm runs, not only this plan's.

    The ready image's tag is the base image's, so two runs with different
    arms must bake the same thing into it; otherwise each rebuilds over the
    other's image and neither starts a trial."""
    specs = [*plan["arm_specs"].values(), *load_suites()["arms"].values()]
    return sorted({(s.get("kwargs") or {}).get("version") for s in specs
                   if s["agent"] == "claude-code" or "claude_code" in s["agent"]} - {None})


def recipe(versions: list[str]) -> str:
    """What a ready image was built from; a change in any of it rebuilds."""
    digest = hashlib.sha256((IMAGES / "Dockerfile").read_bytes())
    digest.update(" ".join(READY_PACKAGES).encode() + b"\0" + " ".join(versions).encode())
    return digest.hexdigest()[:16]


def docker_inspect(ref: str, template: str) -> str | None:
    done = subprocess.run(["docker", "image", "inspect", "-f", template, ref], capture_output=True, text=True,
                          timeout=DOCKER_CLEANUP_TIMEOUT)
    return done.stdout.strip() if done.returncode == 0 else None


def prune_build_cache() -> int:
    """Delete the build cache our ready-image builds left, and nothing else.

    Every ready image is a different base plus ~1.7 GB of packages, so its
    cache is never reused, and it outlives the image: a few sweeps left 200 GB.
    Records are recognised by the Dockerfile's own RUN steps and removed one by
    one; other projects' cache on the same Docker is not touched.

    Not with the containerd image store: there images and build cache share
    their content, and pruning these records deletes layers the task images
    (ready and base alike) still use, so trials then fail pulling an image
    that only ever existed locally. Prune by hand there (`docker buildx prune`)."""
    try:
        if containerd_store():
            return 0
    except (subprocess.TimeoutExpired, subprocess.CalledProcessError) as e:
        print(f"tbench: skipping build-cache cleanup: {e}", file=sys.stderr)
        return 0
    listing = build_cache_command(["docker", "buildx", "du", "--verbose"])
    if listing is None or listing.returncode != 0:
        return 0
    steps = [line.strip() for line in (IMAGES / "Dockerfile").read_text().splitlines()
             if line.strip().startswith("RUN ")]
    marks = ("CLAUDE_VERSIONS", "/opt/tbench/claude", "tbench: no apt-get here", "${PACKAGES}")
    ours = []
    for record in re.split(r"\n(?=ID:)", listing.stdout):
        fields = dict(re.findall(r"^(\w[\w ]*):\s+(.*)$", record, re.M))
        description = fields.get("Description", "")
        if (fields.get("ID") and fields.get("Shared") != "true"
                and steps and any(mark in description for mark in marks)):
            ours.append(fields["ID"])
    count = 0
    for record in ours:
        done = build_cache_command(["docker", "buildx", "prune", "-f", "--filter", f"id={record}"])
        if done is None or STOPPING.is_set():
            break
        count += done.returncode == 0
    return count


def build_cache_command(command: list[str]) -> subprocess.CompletedProcess | None:
    try:
        return run_docker_group(command, DOCKER_CLEANUP_TIMEOUT)
    except subprocess.TimeoutExpired:
        print(f"tbench: {' '.join(command)} timed out after {DOCKER_CLEANUP_TIMEOUT}s; skipping build-cache cleanup",
              file=sys.stderr)
        return None


def containerd_store() -> bool:
    """Whether Docker keeps images in the containerd image store."""
    info = subprocess.run(["docker", "info", "--format", "{{json .DriverStatus}}"],
                          capture_output=True, text=True, check=True, timeout=DOCKER_CLEANUP_TIMEOUT).stdout
    return "io.containerd.snapshotter" in info


def other_runs_active() -> bool:
    """Whether another tbench run or resume is going on this machine."""
    mine = os.getpid()
    found = subprocess.run(["pgrep", "-f", r"tbench\.py (run|resume)"], capture_output=True, text=True,
                           timeout=DOCKER_CLEANUP_TIMEOUT)
    return any(int(pid) not in (mine, os.getppid()) for pid in found.stdout.split())


def prune_ready(images: list[str], before: dict[str, str]) -> None:
    """Delete the ready images among these that this job built.

    Not one that was here before the job: another run, or a later sweep, may
    be about to use it. And none while another tbench run is going, since it
    may have prepared one of them and not started its trials yet."""
    if other_runs_active():
        return
    current = docker_images()
    built = {ref for image_id, ref in current.items() if image_id not in before}
    running = set(subprocess.run(["docker", "ps", "--format", "{{.Image}}"],
                                 capture_output=True, text=True, check=True,
                                 timeout=DOCKER_CLEANUP_TIMEOUT).stdout.split())
    doomed = [image for image in images if image in built and image not in running]
    if doomed:
        subprocess.run(["docker", "image", "rm", *doomed], capture_output=True, text=True,
                       timeout=DOCKER_CLEANUP_TIMEOUT)


# Do not prune while another lane is preparing ready images. The workers
# within a preparation still build in parallel, and Harbor never takes this lock.
READY_IMAGE_LOCK = threading.Lock()
# Per invocation, including time waiting for any Docker CLI plugin's output.
READY_BUILD_TIMEOUT = 15 * 60
PULL_TIMEOUT = 15 * 60
DOCKER_CLEANUP_TIMEOUT = 120


def run_docker_group(command: list[str], timeout: float) -> subprocess.CompletedProcess:
    """Bound the whole invocation, even if a Docker CLI plugin holds a pipe open."""
    started = time.monotonic()
    with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, start_new_session=True) as process:
        try:
            while not STOPPING.is_set():
                remaining = timeout - (time.monotonic() - started)
                if remaining <= 0:
                    raise subprocess.TimeoutExpired(command, time.monotonic() - started)
                try:
                    stdout, stderr = process.communicate(timeout=min(1, remaining))
                    return subprocess.CompletedProcess(command, process.returncode, stdout, stderr)
                except subprocess.TimeoutExpired:
                    pass
            return subprocess.CompletedProcess(command, 128 + signal.SIGTERM, "", "the run is stopping")
        finally:
            if process.returncode is None:
                # Even if the leader exited, its group can still hold the pipes.
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                # Popen's context manager closes the pipes before reaping the leader.


def build_with_timeout_retry(command: list[str], image: str) -> subprocess.CompletedProcess:
    for attempt in range(2):
        if STOPPING.is_set():
            raise ReadyImageError(f"building {image} stopped: the run is stopping")
        try:
            done = run_docker_group(command, READY_BUILD_TIMEOUT)
        except subprocess.TimeoutExpired as e:
            reason = f"building {image} timed out after {e.timeout:.1f}s"
            if attempt:
                raise ReadyImageError(f"{reason} on the retry") from e
            print(f"tbench: {reason}; killed the build process group, retrying once", file=sys.stderr)
        else:
            if STOPPING.is_set():
                raise ReadyImageError(f"building {image} stopped: the run is stopping")
            if attempt and done.returncode:
                raise ReadyImageError(f"building {image} failed on the retry after timeout: {failure_reason(done)}")
            return done
    raise AssertionError("unreachable")


# Waits between tries of a failed `docker pull`: a registry or the network
# fails for a moment now and then; a pull that still fails skips only its job.
PULL_RETRY_DELAYS = (15, 60, 180)


def pull_image(base: str, delays: tuple[int, ...] = PULL_RETRY_DELAYS) -> None:
    """Pull a task's image, trying again after each delay; ReadyImageError (the job is not run,
    the others are) with the last error once every try has failed."""
    def attempt() -> tuple[bool, Any]:
        try:
            done = run_docker_group(["docker", "pull", "-q", base], PULL_TIMEOUT)
        except subprocess.TimeoutExpired as e:
            return False, f"timed out after {e.timeout:.1f}s"
        return (True, None) if done.returncode == 0 else (False, failure_reason(done))
    retried(f"pulling {base}", attempt, delays, ReadyImageError)


class ReadyImageError(RuntimeError):
    """A task's image could not be pulled or its ready image built; the job that needs it cannot run."""


def prepare_images(plan: dict[str, Any], tasks: list[str] | None, env: dict[str, str],
                   parallel: int = 2) -> dict[str, Any]:
    """Build (or find) the ready image of every task in the plan.

    Each is the task's own image plus what the agents install at trial start,
    so setup inside a trial finds it all present and takes seconds. Images are
    kept between runs and rebuilt only when their recipe changes.
    """
    from concurrent.futures import ThreadPoolExecutor

    dirs = dataset_tasks(plan["dataset"], env, tasks)
    names = tasks if tasks is not None else sorted(dirs)
    missing = [t for t in names if t not in dirs]
    if missing:
        sys.exit(f"tbench: not in {plan['dataset']['name']}: {', '.join(missing)}")
    bases = {}
    for t in names:
        base = tomllib.loads((dirs[t] / "task.toml").read_text()).get("environment", {}).get("docker_image")
        if not base:
            sys.exit(f"tbench: {t} builds its own image; run it with --no-ready")
        bases[t] = base
    versions = claude_versions(plan)
    label = recipe(versions)

    def build(base: str) -> tuple[str, str]:
        ready = ready_name(base)
        if docker_inspect(ready, '{{index .Config.Labels "tbench.recipe"}}') == label:
            return base, "cached"
        if docker_inspect(base, "{{.Id}}") is None:
            pull_image(base)
        user = docker_inspect(base, "{{.Config.User}}") or "root"
        # Package mirrors fail for minutes at a time (a security pool that
        # 404s while its index is already updated), so try a few times. An
        # image whose Node.js does not come from Debian (NodeSource's) cannot
        # take Debian's npm; the last try leaves out what only Claude Code needs.
        lean = tuple(p for p in READY_PACKAGES if p not in ("nodejs", "npm"))
        for attempt, packages in enumerate((READY_PACKAGES, READY_PACKAGES, lean)):
            # A stopping run builds nothing more; its job is not run anyway.
            if STOPPING.is_set() or (attempt == 1 and STOPPING.wait(120)):
                raise ReadyImageError(f"building {ready} stopped: the run is stopping")
            command = ["docker", "build", "-q", "-t", ready, "--label", f"tbench.recipe={label}",
                 "--build-arg", f"BASE={base}", "--build-arg", f"PACKAGES={' '.join(packages)}",
                 "--build-arg", f"CLAUDE_VERSIONS={' '.join(versions)}", "--build-arg", f"BASE_USER={user}",
                 str(IMAGES)]
            done = build_with_timeout_retry(command, ready)
            if done.returncode == 0:
                return base, "built" if packages == READY_PACKAGES else "built without nodejs/npm"
        # The task's own image then: agents install at trial start, as they did
        # before ready images, and meet the same mirror the build met. Untagged
        # with the recipe, so the next run tries to build it again.
        print(f"tbench: building {ready} failed; its trials use the task's own image and install "
              f"at trial start:\n{done.stderr[-600:]}", file=sys.stderr)
        if subprocess.run(["docker", "tag", base, ready], capture_output=True,
                          timeout=DOCKER_CLEANUP_TIMEOUT).returncode != 0:
            raise ReadyImageError(f"building {ready} failed, and so did tagging {base} in its place")
        return base, "fallback"

    try:
        with READY_IMAGE_LOCK:
            unique = sorted(set(bases.values()))
            print(f"tbench: preparing {len(unique)} ready image(s)", file=sys.stderr)
            with ThreadPoolExecutor(parallel) as pool:
                outcome = dict(pool.map(build, unique))
            built = sum(1 for v in outcome.values() if v != "cached")
            print(f"tbench: ready images: {built} built, {len(unique) - built} cached", file=sys.stderr)
            if built:
                prune_build_cache()
            # Every trial runs from its ready image, which exists only here: one that
            # is gone (pruned by anyone) fails each of its trials as "pull access
            # denied". Build again what is missing; a job that still lacks one is not run.
            gone = [b for b in unique if docker_inspect(ready_name(b), "{{.Id}}") is None]
            if gone:
                print(f"tbench: {len(gone)} ready image(s) disappeared after preparing; building them again",
                      file=sys.stderr)
                for base in gone:
                    build(base)
                still = [ready_name(b) for b in gone if docker_inspect(ready_name(b), "{{.Id}}") is None]
                if still:
                    raise ReadyImageError(f"ready image(s) missing after a rebuild: {', '.join(still)}")
            return {"recipe": label, "packages": list(READY_PACKAGES), "claude_versions": versions,
                    "images": {t: {"base": b, "ready": ready_name(b), "id": docker_inspect(ready_name(b), "{{.Id}}")}
                               for t, b in bases.items()}}
    except subprocess.TimeoutExpired as e:
        raise ReadyImageError(f"preparing ready images: {e}") from e


def ready_wanted(plan: dict[str, Any], args: argparse.Namespace) -> bool:
    if getattr(args, "no_ready", False) or plan.get("ready") is False:
        return False
    lean = [a for a, s in plan["arm_specs"].items()
            if "bruh_agent" in s["agent"] and (s.get("kwargs") or {}).get("toolchain", "claude-code") != "claude-code"]
    if lean:
        print(f"tbench: note: not using ready images, since {', '.join(lean)} measure(s) a container "
              "without those packages", file=sys.stderr)
        return False
    return True


def cmd_prepare(args: argparse.Namespace) -> int:
    plan = resolve(load_suites(), args)
    images: dict[str, Any] = {}
    with stop_on_signal() as stopped:
        try:
            for part in plan.get("parts") or [{"dataset": plan["dataset"], "tasks": plan["tasks"]}]:
                if stopped:
                    break
                tasks = None if part["tasks"] == "*" else list(part["tasks"])
                images.update(prepare_images({**plan, "dataset": part["dataset"]}, tasks, harbor_env(),
                                             parallel=args.parallel)["images"])
        except ReadyImageError:
            if not stopped:
                raise
    if stopped:
        return 128 + stopped[0]
    for task, image in sorted(images.items()):
        print(f"{task:28} {image['ready']}  {(image['id'] or '')[:19]}")
    return 0


# ------------------------------------------------------------------------ run


def binary_staleness(built: dict[str, Any], now: dict[str, Any], same_source: bool) -> str:
    """Whether the bruh binary measures the checkout: "ok", "note" or "stale". built and now are
    {commit, dirty, diff_sha256} of the binary's source and of the checkout's compiled paths;
    same_source: nothing compiled differs between the two commits (only bench/ changed)."""
    clean_head = same_source and not built["dirty"]
    if clean_head and now["dirty"]:
        # BRUH_BUILD_REV=HEAD: the binary is the commit, and the manifest
        # says so; uncommitted changes in the checkout are not in it.
        return "note"
    # A clean build of an earlier commit is this commit's binary when only bench/ changed since.
    return "stale" if built != now and not clean_head else "ok"


def cmd_run(args: argparse.Namespace) -> int:
    cfg = load_suites()
    plan = resolve(cfg, args)
    # Arms that pin a binary (the `binary` kwarg, or BRUH_BINARY for all) are
    # not checked against the checkout: they say which build they measure.
    default_arms = {} if os.environ.get("BRUH_BINARY") else default_bruh_arms(plan["arm_specs"])

    source = source_state()
    binary = binary_state() if default_arms else None
    if default_arms:
        if binary is None:
            sys.exit(f"tbench: no {BINARY}; run bench/build.sh (`just bench` does both)")
        built = {k: binary.get(k) for k in ("commit", "dirty", "diff_sha256")}
        compiled = source_state(*BINARY_PATHS)
        now = {k: compiled[k] for k in ("commit", "dirty", "diff_sha256")}
        # A clean build of an earlier commit is still this one's binary when
        # nothing it compiles changed since: only bench/ (never compiled) did.
        same_source = built["commit"] == now["commit"] or (
            bool(built["commit"]) and subprocess.run(
                ["git", "-C", str(ROOT), "diff", "--quiet", built["commit"], "HEAD", "--", *BINARY_PATHS]
            ).returncode == 0)
        staleness = binary_staleness(built, now, same_source)
        if staleness == "note":
            print("tbench: note: the binary is a clean build of HEAD; uncommitted changes "
                  "in the checkout are not in it", file=sys.stderr)
        elif staleness == "stale" and not args.allow_stale:
            sys.exit(f"tbench: {BINARY} was built from {built}, the checkout is {now}. Rebuild "
                     "(bench/build.sh), or pass --allow-stale to measure the old binary on purpose.")
        if not binary.get("extras") and claude_subscription(default_arms, plan["model"]):
            sys.exit(f"tbench: {BINARY} needs the extras build for claude-subscription; "
                     "run BRUH_BUILD_EXTRAS=<bruh-extras checkout> bench/build.sh")

    if not getattr(args, "allow_identical_binaries", False):
        if error := check_distinct_bruh_arms(plan["arm_specs"], os.environ):
            sys.exit(f"tbench: {error}")

    if not args.dry_run:
        require_guest_key_opt_in(args)
        check_nofile()
    key_source = credential_source(plan["arm_specs"], plan["model"], check=not args.dry_run)
    tasks = None if plan["tasks"] == "*" else list(plan["tasks"])
    stamp = dt.datetime.now().strftime("%Y%m%d-%H%M%S")
    run_id = f"{stamp}-{plan['suite']}" + (f"-{args.label}" if args.label else "")
    run_dir = RUNS / run_id

    if tasks is None and plan["chunk"]:
        tasks = all_task_names(plan["dataset"], harbor_env())
    # (dataset, tasks) per job: a suite of several datasets chunks each part
    # on its own, since a Harbor job here runs one dataset.
    chunks: list[tuple[dict[str, Any], list[str] | None]] = []
    for part in plan.get("parts") or [{"dataset": plan["dataset"], "tasks": tasks}]:
        part_tasks = part["tasks"]
        if part_tasks is not None and plan["chunk"]:
            chunks += [(part["dataset"], part_tasks[i:i + plan["chunk"]])
                       for i in range(0, len(part_tasks), plan["chunk"])]
        else:
            chunks.append((part["dataset"], part_tasks))

    jobs = [(f"job-{i + 1:02d}" if len(chunks) > 1 else "job", c) for i, (_, c) in enumerate(chunks)]
    job_datasets = {name: dataset for (name, _), (dataset, _) in zip(jobs, chunks)}
    use_ready = ready_wanted(plan, args)
    manifest = {
        "run": run_id,
        "created": dt.datetime.now().astimezone().isoformat(timespec="seconds"),
        "suite": plan["suite"],
        "label": args.label,
        "note": args.note,
        "dataset": plan["dataset"],
        # Suites of several datasets only: which dataset each job runs.
        **({"job_datasets": job_datasets} if plan.get("parts") else {}),
        "tasks": tasks if tasks is not None else "*",
        "model": plan["model"],
        "effort": plan["effort"],
        "attempts": plan["attempts"],
        "concurrency": plan["concurrency"],
        "lanes": plan.get("lanes", 1),
        "max_retries": plan["max_retries"],
        "arms": plan["arm_specs"],
        "source": source,
        "bruh_binary": binary,
        "harbor": HARBOR,
        "credential_source": key_source,
        "host": {"node": os.uname().nodename, "cpus": os.cpu_count(),
                 "docker": subprocess.run(["docker", "version", "--format", "{{.Server.Version}}"],
                                          capture_output=True, text=True).stdout.strip()},
        "jobs": [name for name, _ in jobs],
        "ready_images": None,
    }
    if args.dry_run:
        print(json.dumps({"manifest": manifest, "jobs": [job_config(plan, run_dir, n, c, use_ready, job_datasets[n])
                                                        for n, c in jobs]}, indent=2))
        return 0
    # Ready images are built per job, just before it runs, so a chunked sweep
    # starts its first trials without first building every task's image.
    manifest["ready"] = use_ready

    run_dir.mkdir(parents=True)
    (run_dir / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    for name, chunk in jobs:
        (run_dir / f"{name}.json").write_text(
            json.dumps(job_config(plan, run_dir, name, chunk, use_ready, job_datasets[name]), indent=2) + "\n")
    print(f"tbench: {run_id}: {len(plan['arms'])} arm(s) x "
          f"{len(tasks) if tasks is not None else 'all'} task(s) x {plan['attempts']} attempt(s), "
          f"{plan['model']} at effort {plan['effort']}", file=sys.stderr)
    return execute(run_dir, plan.get("prune", False))


def execute(run_dir: Path, prune_images: bool, lanes: int | None = None) -> int:
    """Run the run's jobs, `lanes` of them at a time.

    A job ends only when its slowest trial does, and the next job's ready
    images are built only once it starts. With two lanes, one job's slow tail
    and the next one's image builds overlap with the other lane's trials.
    Trials in flight are lanes × concurrency.
    """
    from concurrent.futures import ThreadPoolExecutor

    manifest_path = run_dir / "manifest.json"
    manifest = json.loads(manifest_path.read_text())
    credential_source(manifest["arms"], manifest["model"])
    # Reopen jobs with cancelled or credential-expired trials before deciding
    # whether any work still needs this run's recorded binary.
    for name in manifest["jobs"]:
        drop_cancelled(run_dir / name)
    pending = [name for name in manifest["jobs"] if not job_done(run_dir / name)]
    if pending and (error := check_run_binary(manifest, harbor_env())):
        sys.exit(f"tbench: {error}")
    stop_sync = None
    if claude_subscription(manifest["arms"], manifest["model"]):
        # The mounted copy exists before any trial and follows every refresh.
        try:
            stop_sync = claude_auth.keep_synced(claude_auth.host_path())
        except (OSError, ValueError, RuntimeError) as error:
            sys.exit(f"tbench: Claude sign-in: {error}")
    lanes = max(1, lanes or manifest.get("lanes") or 1)
    lock = threading.Lock()
    # Decided here, one job after another: reading a job's tasks may download
    # its dataset, which two lanes must not do into one directory at once.
    egress_jobs = {name: job_needs_egress_control(manifest, run_dir, name, harbor_env())
                   for name in pending}

    def run_job(name: str) -> int:
        if STOPPING.is_set():
            return 128 + signal.SIGTERM
        env = harbor_env()
        # Taken before this job's images are built, so its prune removes
        # exactly what this job pulled.
        try:
            before = docker_images()
        except (subprocess.TimeoutExpired, subprocess.CalledProcessError) as e:
            print(f"tbench: {name} not run: cannot list images: {e}", file=sys.stderr)
            return 1
        if manifest.get("ready"):
            dataset, tasks = job_dataset_tasks(manifest, run_dir, name)
            plan = {"dataset": dataset, "arm_specs": manifest["arms"]}
            try:
                ready = prepare_images(plan, tasks, env, parallel=4)
            except ReadyImageError as e:
                # This job only: the others still run, and a resume retries it.
                print(f"tbench: {name} not run: {e}", file=sys.stderr)
                return 1
            with lock:
                images = manifest.get("ready_images") or {"recipe": ready["recipe"], "images": {}}
                images["images"].update(ready["images"])
                manifest["ready_images"] = images
                manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")
        try:
            if egress_jobs.get(name):
                env = {**env, EGRESS_ENV: "1" if egress_control_support() else "0"}
        except EgressProbeError as e:
            print(f"tbench: {name} not run: {e}", file=sys.stderr)
            return 1
        if error := check_run_binary(manifest, env):
            print(f"tbench: {name} not run: {error}", file=sys.stderr)
            code = 1
        else:
            code = harbor(["run", "-c", str(run_dir / f"{name}.json"), "--yes"], env)
        remove_trial_containers(trial_dirs(run_dir / name))
        if prune_images:
            # Only this job's trials: another lane may still need its images.
            try:
                with READY_IMAGE_LOCK:
                    prune(run_dir / name, before)
                    if manifest.get("ready"):
                        # A full sweep would otherwise keep ~1.7 GB per task for the
                        # next one; rebuilding a chunk overlaps the other lane's trials.
                        with lock:
                            mine = (manifest.get("ready_images") or {}).get("images", {})
                            job_tasks = {t.split("/")[-1] for t in
                                         json.loads((run_dir / f"{name}.json").read_text())["datasets"][0]
                                         .get("task_names") or []}
                            images = sorted({v["ready"] for t, v in mine.items() if t in job_tasks})
                        prune_ready(images, before)
            except (subprocess.TimeoutExpired, subprocess.CalledProcessError) as e:
                print(f"tbench: {name}: skipping image cleanup: {e}", file=sys.stderr)
        return code

    # Containers an earlier, killed attempt of this run left running.
    remove_trial_containers(trial_dirs(run_dir))

    # Let Harbor receive the terminal/service signal as before, but cancel
    # isolated Docker workers explicitly before waiting for the lanes to finish.
    with stop_on_signal() as stopped:
        try:
            with ThreadPoolExecutor(lanes) as pool:
                codes = list(pool.map(run_job, pending))
        finally:
            remove_trial_containers(trial_dirs(run_dir))
            if stop_sync:
                stop_sync()
    if STOPPING.is_set():
        print("tbench: stopped; `tbench resume` continues the run", file=sys.stderr)
        return 128 + (stopped[0] if stopped else signal.SIGTERM)
    status = next((c for c in codes if c), 0)
    report = build_report([run_dir])
    write_report(run_dir, report)
    append_ledger(run_dir, report)
    print(render(report))
    return status


def credentials_expired(trial_dir: Path) -> bool:
    """bruh exited before its first model request because the model catalog
    could not be fetched, which is how a revoked or invalid API key shows
    (the catalog is its first request). Infrastructure, not the agent: it never
    worked on the task."""
    agent = trial_dir / "agent"
    try:
        text = (agent / "bruh.txt").read_text(errors="replace")
    except OSError:
        return False
    if (agent / "bruh" / "session.jsonl").exists():
        return False
    # bruh names the cause; builds before that said only "(have: none)".
    return "model catalog is unavailable" in text \
        or ("is not available for" in text and "(have: none)" in text)


def drop_cancelled(job_dir: Path) -> None:
    """Delete trials a stopped run cancelled, so Harbor runs them again.

    `harbor run` on an existing job keeps every trial that left a result;
    `harbor job resume` first removes the cancelled ones. This does the same."""
    for result in job_dir.glob("*/result.json"):
        try:
            kind = (json.loads(result.read_text()).get("exception_info") or {}).get("exception_type")
        except (OSError, ValueError):
            continue
        if kind == "CancelledError" or (kind == "NonZeroAgentExitCodeError"
                                         and credentials_expired(result.parent)):
            shutil.rmtree(result.parent)


def job_done(job_dir: Path) -> bool:
    """Harbor finished this job and every trial left a result, so a resume
    need not build its images or start Harbor again."""
    try:
        result = json.loads((job_dir / "result.json").read_text())
    except (OSError, ValueError):
        return False
    trials = sum(1 for _ in job_dir.glob("*/result.json"))
    return bool(result.get("finished_at")) and trials >= result.get("n_total_trials", 1 << 30)


def all_task_names(dataset: dict[str, Any], env: dict[str, str]) -> list[str]:
    if "repo" in dataset:
        return sorted(dataset_tasks(dataset, env))
    script = ("import asyncio, json\n"
              "from harbor.registry.client.package import PackageDatasetClient\n"
              f"m = asyncio.run(PackageDatasetClient()._get_dataset_metadata({dataset['name'] + '@' + dataset['version']!r}))\n"
              "print(json.dumps(sorted(t.name.split('/')[-1] for t in m.task_ids)))\n")
    out = subprocess.run([sys.executable, "-c", script], capture_output=True, text=True, env=env, check=True)
    return json.loads(out.stdout.strip().splitlines()[-1])


def cmd_resume(args: argparse.Namespace) -> int:
    """Re-enter a run: Harbor keeps finished trials and runs only the rest."""
    require_guest_key_opt_in(args)
    run_dir = Path(args.run).resolve()
    if not (run_dir / "manifest.json").is_file():
        sys.exit(f"tbench: {run_dir} is not a tbench run")
    return execute(run_dir, args.prune, args.lanes)


# --------------------------------------------------------------------- trials


@dataclass
class Trial:
    run: str
    arm: str
    task: str
    reward: float
    valid: bool  # the agent actually ran; infrastructure failures are not scored
    exception: str | None
    agent_sec: float | None
    total_sec: float | None
    setup_sec: float | None = None
    tokens: dict[str, int] = field(default_factory=dict)
    steps: int | None = None
    tool_calls: int | None = None
    tool_errors: int | None = None
    calls_by_tool: dict[str, int] = field(default_factory=dict)
    errors_by_tool: dict[str, int] = field(default_factory=dict)
    compactions: int | None = None
    context_peak: int | None = None
    version: str | None = None
    model_sec: float | None = None  # waiting on the model, per each harness's own measure
    tool_sec: float | None = None  # in tool calls, summed per call
    failures: dict[str, int] = field(default_factory=dict)  # error_kind -> count
    trial_id: str | None = None  # Harbor's id of the trial (result.json `id`)

    @property
    def solved(self) -> bool:
        return self.reward >= 0.999

    @property
    def cost_units(self) -> float | None:
        t = self.tokens
        if not t:
            return None
        return cost_units(t.get("input", 0), t.get("cache_read", 0), t.get("cache_write", 0), t.get("output", 0),
                          cache_write_1h=t.get("cache_write_1h", 0))


def seconds(timing: dict[str, Any] | None) -> float | None:
    if not timing or not timing.get("started_at") or not timing.get("finished_at"):
        return None
    start = dt.datetime.fromisoformat(timing["started_at"])
    end = dt.datetime.fromisoformat(timing["finished_at"])
    return (end - start).total_seconds()


_CLAUDE_EDIT_TOOLS = {"Edit", "MultiEdit", "Write", "NotebookEdit"}


def claude_failure(name: str, content: str) -> str:
    """Claude Code's failed results, in bruh_agent.error_kind's buckets."""
    if name in _CLAUDE_EDIT_TOOLS:
        return "edit"
    if "<tool_use_error>" in content:
        return "rejected"
    if re.search(r"timed out", content, re.IGNORECASE):
        return "timeout"
    if re.search(r"Exit code -?\d+", content):
        return "exit"
    return "other"


# Claude Code's Code Mode logs each call a REPL script makes as its own
# tool_use, with an id of this shape; the REPL call itself is only in the
# session transcript.
_CODE_MODE_CALL = "toolu_cc_"


def claude_transcript(trial_dir: Path) -> dict[str, Any]:
    """Calls and failures from Claude Code's own session transcript.

    The one place that has both a Code Mode script (`REPL`) and the calls it
    made, which are counted as nested (`REPL>Bash`, failures as `script>…`),
    as bruh's are. Outside Code Mode every call is direct.
    """
    files = sorted((trial_dir / "agent" / "sessions" / "projects").glob("*/*.jsonl"))
    if not files:
        return {}
    names: dict[str, str] = {}
    calls: Counter[str] = Counter()
    errors: Counter[str] = Counter()
    failures: Counter[str] = Counter()
    for path in files:
        for line in path.read_text(errors="replace").splitlines():
            try:
                event = json.loads(line)
            except ValueError:
                continue
            content = (event.get("message") or {}).get("content") if isinstance(event, dict) else None
            if not isinstance(content, list) or event.get("isSidechain"):
                continue
            for block in content:
                if not isinstance(block, dict):
                    continue
                if block.get("type") == "tool_use":
                    call_id, name = block.get("id", ""), block.get("name", "?")
                    nested = call_id.startswith(_CODE_MODE_CALL)
                    names[call_id] = f"REPL>{name}" if nested else name
                    calls[names[call_id]] += 1
                elif block.get("type") == "tool_result" and block.get("is_error"):
                    key = names.get(block.get("tool_use_id", ""), "?")
                    errors[key] += 1
                    text = block.get("content")
                    if isinstance(text, list):
                        text = "".join(p.get("text", "") for p in text if isinstance(p, dict))
                    kind = claude_failure(key.split(">")[-1], str(text or ""))
                    failures["script>" + kind if ">" in key else kind] += 1
    return {"calls": dict(calls), "errors": dict(errors), "failures": dict(failures)}


def claude_stream(trial_dir: Path) -> dict[str, Any]:
    """Timing and failures from Claude Code's stream-json log.

    Model time is Claude Code's own `duration_api_ms` from its final result
    event, the counterpart of bruh's summed request `elapsed_ms`. Tool time is
    each result's timestamp minus that of the event that issued the call.
    """
    path = trial_dir / "agent" / "claude-code.txt"
    try:
        lines = path.read_text(errors="replace").splitlines()
    except OSError:
        return {}
    issued: dict[str, tuple[str, dt.datetime]] = {}
    tool_sec = 0.0
    failures: Counter[str] = Counter()
    model_ms = turns = None
    for line in lines:
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if not isinstance(event, dict):
            continue
        if event.get("type") == "result":
            model_ms, turns = event.get("duration_api_ms"), event.get("num_turns")
            continue
        stamp = event.get("timestamp")
        at = dt.datetime.fromisoformat(stamp.replace("Z", "+00:00")) if stamp else None
        message = event.get("message")
        content = message.get("content") if isinstance(message, dict) else None
        for block in (content if isinstance(content, list) else []):
            if not isinstance(block, dict):
                continue
            if block.get("type") == "tool_use" and at:
                issued[block.get("id", "")] = (block.get("name", "?"), at)
            elif block.get("type") == "tool_result":
                name, started = issued.get(block.get("tool_use_id", ""), ("?", None))
                if started and at:
                    tool_sec += max((at - started).total_seconds(), 0.0)
                if block.get("is_error"):
                    content = block.get("content")
                    if isinstance(content, list):
                        content = "".join(part.get("text", "") for part in content if isinstance(part, dict))
                    kind = claude_failure(name, str(content or ""))
                    nested = block.get("tool_use_id", "").startswith(_CODE_MODE_CALL)
                    failures["script>" + kind if nested else kind] += 1
    return {"model_sec": model_ms / 1000 if model_ms is not None else None,
            "tool_sec": tool_sec, "failures": dict(failures), "turns": turns}


def atif_spend(trial_dir: Path) -> dict[str, Any]:
    """Steps, tool calls and errors from an ATIF trajectory (Claude Code's adapter)."""
    path = trial_dir / "agent" / "trajectory.json"
    try:
        trajectory = json.loads(path.read_text())
    except (OSError, ValueError):
        return {}
    calls: Counter[str] = Counter()
    errors: Counter[str] = Counter()
    model_calls = long_writes = 0
    for step in trajectory.get("steps") or []:
        if step.get("source") not in (None, "agent"):
            continue
        metrics = step.get("metrics") or {}
        if metrics:
            model_calls += int(step.get("llm_call_count") or 1)
            creation = (metrics.get("extra") or {}).get("cache_creation") or {}
            long_writes += int(creation.get("ephemeral_1h_input_tokens") or 0)
        names = [c.get("function_name", "?") for c in step.get("tool_calls") or []]
        calls.update(names)
        results = ((step.get("observation") or {}).get("results")) or []
        # Not strict: a trajectory cut off by a timeout can hold fewer results.
        for name, result in zip(names, results, strict=False):
            if ((result.get("extra") or {}).get("tool_result_is_error")):
                errors[name] += 1
    final = trajectory.get("final_metrics") or {}
    extra = final.get("extra") or {}
    return {
        "steps": model_calls or final.get("total_steps"),
        "calls": dict(calls),
        "errors": dict(errors),
        "cache_write": extra.get("total_cache_creation_input_tokens"),
        "cache_write_1h": long_writes,
    }


def load_trials(run_dir: Path) -> list[Trial]:
    trials: list[Trial] = []
    for result_path in sorted(run_dir.glob("*/*/result.json")):
        try:
            r = json.loads(result_path.read_text())
        except (OSError, ValueError):
            continue
        if "task_name" not in r:
            continue
        agent_cfg = (r.get("config") or {}).get("agent") or {}
        arm = (agent_cfg.get("env") or {}).get("BENCH_ARM") or (r.get("agent_info") or {}).get("name", "?")
        rewards = (r.get("verifier_result") or {}).get("rewards") or {}
        reward = float(rewards.get("reward", next(iter(rewards.values()), 0.0)) or 0.0)
        exception = (r.get("exception_info") or {}).get("exception_type")
        if exception == "NonZeroAgentExitCodeError" and credentials_expired(result_path.parent):
            exception = "CredentialsExpiredError"
        agent_exec = r.get("agent_execution") or {}
        result = r.get("agent_result") or {}
        meta = result.get("metadata") or {}
        journal = result_path.parent / "agent" / "bruh" / "session.jsonl"
        if journal.is_file():
            # Re-read rather than trust what the adapter computed when the trial
            # ran: a metric added to the parser since then applies here too.
            meta = {**meta, **session_stats(journal)}
        t = Trial(
            run=run_dir.name, arm=arm, task=r["task_name"].split("/")[-1], reward=reward,
            valid=bool(agent_exec.get("started_at")) and exception not in UNSCORED, exception=exception,
            agent_sec=seconds(agent_exec), total_sec=seconds({"started_at": r.get("started_at"),
                                                               "finished_at": r.get("finished_at")}),
            setup_sec=seconds(r.get("agent_setup")),
            version=(r.get("agent_info") or {}).get("version"), trial_id=r.get("id"),
        )
        if result.get("n_input_tokens") is not None:
            t.tokens = {"input": result.get("n_input_tokens") or 0, "cache_read": result.get("n_cache_tokens") or 0,
                        "output": result.get("n_output_tokens") or 0}
        if "steps" in meta:  # bruh's adapter
            t.tokens["cache_write"] = meta.get("cache_write", 0) + (meta.get("auxiliary") or {}).get("cache_write", 0)
            if cache_ttl(r) == "1h":  # the arm's provider set cache_ttl: 1h
                t.tokens["cache_write_1h"] = t.tokens["cache_write"]
            t.tokens["reasoning"] = meta.get("reasoning", 0)
            t.steps = meta.get("steps")
            nested = meta.get("nested_calls") or {}
            # In script mode the work is inside `script`: count what the model
            # actually did, the nested calls, alongside the envelope.
            t.calls_by_tool = {**meta.get("tool_calls", {}), **{f"script>{k}": v for k, v in nested.items()}}
            t.errors_by_tool = {**meta.get("tool_errors", {}),
                                **{f"script>{k}": v for k, v in (meta.get("nested_errors") or {}).items()}}
            t.tool_calls = meta.get("tool_call_total")
            t.tool_errors = meta.get("tool_error_total")
            t.compactions = meta.get("compactions")
            t.context_peak = meta.get("context_peak")
            if meta.get("model_ms") is not None:
                t.model_sec = meta["model_ms"] / 1000
            if meta.get("tool_ms") is not None:
                t.tool_sec = meta["tool_ms"] / 1000
            t.failures = dict(meta.get("error_kinds") or {})
        else:  # an ATIF trajectory (Claude Code)
            spend = atif_spend(result_path.parent)
            if spend:
                if t.tokens and spend.get("cache_write") is not None:
                    t.tokens["cache_write"] = spend["cache_write"]
                    t.tokens["cache_write_1h"] = spend["cache_write_1h"]
                t.steps = spend.get("steps")
                t.calls_by_tool, t.errors_by_tool = spend["calls"], spend["errors"]
                t.tool_calls = sum(spend["calls"].values())
                t.tool_errors = sum(spend["errors"].values())
            stream = claude_stream(result_path.parent)
            if stream:
                t.model_sec, t.tool_sec, t.failures = stream["model_sec"], stream["tool_sec"], stream["failures"]
                # Claude Code's own count of model turns: in Code Mode the
                # trajectory also holds a synthetic step per call a script made.
                if stream.get("turns") is not None:
                    t.steps = stream["turns"]
            transcript = claude_transcript(result_path.parent)
            if transcript:
                t.calls_by_tool, t.errors_by_tool = transcript["calls"], transcript["errors"]
                t.failures = transcript["failures"]
                direct = {k: v for k, v in transcript["calls"].items() if ">" not in k}
                t.tool_calls = sum(direct.values())
                t.tool_errors = sum(v for k, v in transcript["errors"].items() if ">" not in k)
        trials.append(t)
    return trials


# --------------------------------------------------------------------- report


def median(xs: list[float]) -> float | None:
    return statistics.median(xs) if xs else None


def mean(xs: list[float]) -> float | None:
    return statistics.fmean(xs) if xs else None


def bootstrap(by_task: dict[str, list[float]], rng: random.Random) -> tuple[float, float]:
    """95% interval for the mean over tasks, resampling tasks.

    Tasks are the unit: attempts of one task are not independent draws of the
    harness's quality, and treating them as such shrinks the interval by
    roughly the square root of the attempt count for nothing.
    """
    keys = list(by_task)
    if not keys:
        return (math.nan, math.nan)
    per = [mean(by_task[k]) for k in keys]
    samples = sorted(mean([per[rng.randrange(len(per))] for _ in per]) for _ in range(BOOTSTRAP))
    return samples[int(0.025 * BOOTSTRAP)], samples[int(0.975 * BOOTSTRAP) - 1]


def summarize(arm: str, trials: list[Trial]) -> dict[str, Any]:
    rng = random.Random(SEED)
    valid = [t for t in trials if t.valid]
    by_task: dict[str, list[float]] = defaultdict(list)
    for t in valid:
        by_task[t.task].append(1.0 if t.solved else 0.0)
    solve = mean([mean(v) for v in by_task.values()]) if by_task else None
    lo, hi = bootstrap(by_task, rng)
    exceptions = Counter(t.exception for t in trials if t.exception)
    timeouts = exceptions.get("AgentTimeoutError", 0)
    agent_errors = sum(1 for t in valid if t.exception and t.exception != "AgentTimeoutError")
    calls = sum(t.tool_calls or 0 for t in valid)
    errors = sum(t.tool_errors or 0 for t in valid)
    tool_calls: Counter[str] = Counter()
    tool_errors: Counter[str] = Counter()
    for t in valid:
        tool_calls.update(t.calls_by_tool)
        tool_errors.update(t.errors_by_tool)
    solved = [t for t in valid if t.solved]
    cost = [t.cost_units for t in valid if t.cost_units is not None]
    failures: Counter[str] = Counter()
    for t in valid:
        failures.update(t.failures)
    timed = [t for t in valid if t.model_sec is not None and t.agent_sec]

    def tok(key: str) -> float | None:
        return mean([t.tokens.get(key, 0) for t in valid if t.tokens])

    return {
        "arm": arm,
        "versions": sorted({t.version for t in trials if t.version}),
        "trials": len(trials),
        "valid": len(valid),
        "tasks": len(by_task),
        "solve_rate": solve,
        "solve_ci95": [lo, hi],
        "pass_at_k": mean([1.0 if any(v) else 0.0 for v in by_task.values()]),
        "pass_all_k": mean([1.0 if all(v) else 0.0 for v in by_task.values()]),
        "timeout_rate": timeouts / len(valid) if valid else None,
        "error_rate": agent_errors / len(valid) if valid else None,
        "infra_failures": len(trials) - len(valid),
        "exceptions": dict(exceptions),
        "agent_sec_median": median([t.agent_sec for t in valid if t.agent_sec is not None]),
        "agent_sec_mean": mean([t.agent_sec for t in valid if t.agent_sec is not None]),
        "agent_sec_solved_median": median([t.agent_sec for t in solved if t.agent_sec is not None]),
        "setup_sec_median": median([t.setup_sec for t in trials if t.setup_sec is not None]),
        "input_mean": tok("input"),
        "cache_read_mean": tok("cache_read"),
        "cache_write_mean": tok("cache_write"),
        "output_mean": tok("output"),
        "cost_units_median": median(cost),
        "cost_units_mean": mean(cost),
        "cost_units_per_solve": (sum(cost) / len(solved)) if solved and cost else None,
        "model_sec_median": median([t.model_sec for t in timed]),
        "tool_sec_median": median([t.tool_sec for t in valid if t.tool_sec is not None]),
        # Of the agent's wall time, the share spent waiting on the model.
        "model_share": (sum(t.model_sec for t in timed) / sum(t.agent_sec for t in timed)) if timed else None,
        "failures": {k: failures.get(k, 0) for k in FAILURE_KINDS} | {
            k: v for k, v in failures.items() if k not in FAILURE_KINDS},
        "steps_median": median([t.steps for t in valid if t.steps is not None]),
        "tool_calls_median": median([t.tool_calls for t in valid if t.tool_calls is not None]),
        "tool_error_rate": errors / calls if calls else None,
        "tool_calls": dict(tool_calls.most_common()),
        "tool_errors": dict(tool_errors.most_common()),
        "compactions": sum(t.compactions or 0 for t in valid),
        "context_peak_median": median([t.context_peak for t in valid if t.context_peak]),
        "per_task": {k: {"solved": int(sum(v)), "n": len(v)} for k, v in sorted(by_task.items())},
    }


def paired(a: list[Trial], b: list[Trial]) -> dict[str, Any]:
    """B against A on the tasks both ran: the comparison hill-climbing needs."""
    rng = random.Random(SEED)

    def per_task(trials: list[Trial]) -> dict[str, list[Trial]]:
        out: dict[str, list[Trial]] = defaultdict(list)
        for t in trials:
            if t.valid:
                out[t.task].append(t)
        return out

    pa, pb = per_task(a), per_task(b)
    common = sorted(set(pa) & set(pb))
    deltas = {k: mean([t.solved for t in pb[k]]) - mean([t.solved for t in pa[k]]) for k in common}
    wins = [k for k, d in deltas.items() if d > 0]
    losses = [k for k, d in deltas.items() if d < 0]
    lo, hi = bootstrap({k: [d] for k, d in deltas.items()}, rng)

    def log_ratio(metric) -> float | None:
        ratios = []
        for k in common:
            ma = median([x for t in pa[k] if (x := metric(t)) is not None])
            mb = median([x for t in pb[k] if (x := metric(t)) is not None])
            if ma and mb:
                ratios.append(math.log(mb / ma))
        return math.exp(mean(ratios)) if ratios else None

    n = len(wins) + len(losses)
    # Exact two-sided sign test on tasks that moved.
    p = min(1.0, 2 * sum(math.comb(n, i) for i in range(min(len(wins), len(losses)) + 1)) / 2 ** n) if n else 1.0
    return {
        "tasks": len(common),
        "delta_solve": mean(list(deltas.values())) if deltas else None,
        "delta_ci95": [lo, hi],
        "better": wins,
        "worse": losses,
        "sign_test_p": p,
        "cost_ratio": log_ratio(lambda t: t.cost_units),
        "time_ratio": log_ratio(lambda t: t.agent_sec),
        "steps_ratio": log_ratio(lambda t: t.steps),
    }


def build_report(run_dirs: list[Path], arms: list[str] | None = None) -> dict[str, Any]:
    trials: list[Trial] = []
    manifests = {}
    for d in run_dirs:
        trials += load_trials(d)
        if (d / "manifest.json").is_file():
            manifests[d.name] = json.loads((d / "manifest.json").read_text())
    multi = len(run_dirs) > 1
    groups: dict[str, list[Trial]] = defaultdict(list)
    for t in trials:
        if arms and t.arm not in arms:
            continue
        groups[f"{t.run}:{t.arm}" if multi else t.arm].append(t)

    # Baseline first: the first run given, then arms in the order the run
    # declared them. Every other group is compared against it.
    def order(key: str) -> tuple[int, int, str]:
        run, _, arm = key.rpartition(":") if multi else ("", "", key)
        names = [d.name for d in run_dirs]
        declared = list((manifests.get(run or run_dirs[0].name) or {}).get("arms") or {})
        return (names.index(run) if run in names else 0,
                declared.index(arm) if arm in declared else len(declared), arm)

    keys = sorted(groups, key=order)
    summaries = {k: summarize(k, groups[k]) for k in keys}
    comparisons = {}
    if len(keys) >= 2:
        base = keys[0]
        for other in keys[1:]:
            comparisons[f"{other} vs {base}"] = paired(groups[base], groups[other])
    return {"runs": manifests, "arms": summaries, "comparisons": comparisons}


def fmt(x: Any, kind: str = "") -> str:
    if x is None or (isinstance(x, float) and math.isnan(x)):
        return "–"
    if kind == "pct":
        return f"{100 * x:.1f}%"
    if kind == "k":
        return f"{x / 1000:,.0f}k"
    if kind == "s":
        return f"{x:,.0f}s"
    if kind == "x":
        return f"{x:.2f}x"
    if isinstance(x, float):
        return f"{x:.1f}".rstrip("0").rstrip(".")
    return str(x)


def render(report: dict[str, Any]) -> str:
    out: list[str] = []
    for run, m in report["runs"].items():
        b = m.get("bruh_binary") or {}
        src = m.get("source") or {}
        out.append(f"## {run}\n")
        names = sorted({d['name'] for d in (m.get('job_datasets') or {}).values()} - {m['dataset']['name']})
        more = f" + {', '.join(names)}" if names else ""
        out.append(f"{m['suite']} · {m['dataset']['name']}@{(m['dataset'].get('version') or m['dataset'].get('commit', ''))[:19]}{more} · {m['model']} · "
                   f"effort {m['effort']} · {m['attempts']} attempt(s) · checkout {src.get('commit', '')[:10]}"
                   f"{' (dirty)' if src.get('dirty') else ''} · bruh {b.get('sha256', '–')[:12]}\n")
    arms = report["arms"]
    if not arms:
        return "\n".join(out + ["no trials yet"])
    rows = [
        ("solve rate", lambda s: f"{fmt(s['solve_rate'], 'pct')} [{fmt(s['solve_ci95'][0], 'pct')}, {fmt(s['solve_ci95'][1], 'pct')}]"),
        ("pass@k / pass^k", lambda s: f"{fmt(s['pass_at_k'], 'pct')} / {fmt(s['pass_all_k'], 'pct')}"),
        ("trials (valid)", lambda s: f"{s['trials']} ({s['valid']})"),
        ("timeouts", lambda s: fmt(s["timeout_rate"], "pct")),
        ("agent errors", lambda s: fmt(s["error_rate"], "pct")),
        ("agent time, median", lambda s: fmt(s["agent_sec_median"], "s")),
        ("agent time, mean", lambda s: fmt(s["agent_sec_mean"], "s")),
        ("time to solve, median", lambda s: fmt(s["agent_sec_solved_median"], "s")),
        ("agent install, median", lambda s: fmt(s["setup_sec_median"], "s")),
        ("model time, median", lambda s: fmt(s["model_sec_median"], "s")),
        ("tool time, median", lambda s: fmt(s["tool_sec_median"], "s")),
        ("model share of agent time", lambda s: fmt(s["model_share"], "pct")),
        ("input tokens, mean", lambda s: fmt(s["input_mean"], "k")),
        ("  cache read", lambda s: fmt(s["cache_read_mean"], "k")),
        ("  cache write", lambda s: fmt(s["cache_write_mean"], "k")),
        ("output tokens, mean", lambda s: fmt(s["output_mean"], "k")),
        ("cost units, median", lambda s: fmt(s["cost_units_median"], "k")),
        ("cost units per solve", lambda s: fmt(s["cost_units_per_solve"], "k")),
        ("model steps, median", lambda s: fmt(s["steps_median"])),
        ("tool calls, median", lambda s: fmt(s["tool_calls_median"])),
        ("tool error rate", lambda s: fmt(s["tool_error_rate"], "pct")),
        ("  " + " · ".join(FAILURE_KINDS), lambda s: " · ".join(str(s["failures"].get(k, 0)) for k in FAILURE_KINDS)),
        ("  inside script", lambda s: " · ".join(f"{k[7:]} {v}" for k, v in s["failures"].items()
                                                 if k.startswith("script>") and v) or "–"),
        ("compactions", lambda s: fmt(s["compactions"])),
        ("version", lambda s: ", ".join(s["versions"]) or "–"),
    ]
    names = list(arms)
    out.append("| | " + " | ".join(names) + " |")
    out.append("|---|" + "---|" * len(names))
    for label, f in rows:
        out.append(f"| {label} | " + " | ".join(f(arms[n]) for n in names) + " |")

    tasks = sorted({t for s in arms.values() for t in s["per_task"]})
    out.append("\n| task | " + " | ".join(names) + " |")
    out.append("|---|" + "---|" * len(names))
    for task in tasks:
        cells = []
        for n in names:
            pt = arms[n]["per_task"].get(task)
            cells.append(f"{pt['solved']}/{pt['n']}" if pt else "–")
        out.append(f"| {task} | " + " | ".join(cells) + " |")

    for n in names:
        s = arms[n]
        if s["exceptions"]:
            out.append(f"\n{n} exceptions: " + ", ".join(f"{k} ×{v}" for k, v in s["exceptions"].items()))
        if s["tool_calls"]:
            top = ", ".join(f"{k} {v}" + (f" ({s['tool_errors'][k]} err)" if s["tool_errors"].get(k) else "")
                            for k, v in list(s["tool_calls"].items())[:10])
            out.append(f"\n{n} tool calls: {top}")

    for name, c in report["comparisons"].items():
        out.append(f"\n**{name}** over {c['tasks']} shared task(s): solve {fmt(c['delta_solve'], 'pct')} "
                   f"[{fmt(c['delta_ci95'][0], 'pct')}, {fmt(c['delta_ci95'][1], 'pct')}], "
                   f"sign test p={c['sign_test_p']:.2f}; cost {fmt(c['cost_ratio'], 'x')}, "
                   f"time {fmt(c['time_ratio'], 'x')}, steps {fmt(c['steps_ratio'], 'x')} (geometric mean of per-task medians)")
        if c["better"]:
            out.append(f"  better on: {', '.join(c['better'])}")
        if c["worse"]:
            out.append(f"  worse on: {', '.join(c['worse'])}")
    return "\n".join(out) + "\n"


def write_report(run_dir: Path, report: dict[str, Any]) -> None:
    (run_dir / "report.json").write_text(json.dumps(report, indent=2, default=str) + "\n")
    (run_dir / "report.md").write_text(render(report))


def append_ledger(run_dir: Path, report: dict[str, Any]) -> None:
    manifest = report["runs"].get(run_dir.name, {})
    with LEDGER.open("a") as f:
        for arm, s in report["arms"].items():
            row = {
                "run": run_dir.name, "suite": manifest.get("suite"), "arm": arm, "model": manifest.get("model"),
                "effort": manifest.get("effort"), "label": manifest.get("label"), "note": manifest.get("note"),
                "commit": (manifest.get("source") or {}).get("commit"),
                "dirty": (manifest.get("source") or {}).get("dirty"),
                "bruh_sha256": (manifest.get("bruh_binary") or {}).get("sha256"),
                **{k: s[k] for k in ("versions", "trials", "valid", "tasks", "solve_rate", "solve_ci95", "pass_at_k",
                                     "pass_all_k", "timeout_rate", "error_rate", "agent_sec_median",
                                     "cost_units_median", "cost_units_per_solve", "steps_median", "tool_error_rate")},
            }
            f.write(json.dumps(row, default=str) + "\n")


def cmd_report(args: argparse.Namespace) -> int:
    dirs = [Path(r).resolve() for r in args.runs]
    report = build_report(dirs, args.arm or None)
    if len(dirs) == 1 and not args.arm:
        write_report(dirs[0], report)
    print(json.dumps(report, indent=2, default=str) if args.json else render(report))
    return 0


def cmd_backfill(args: argparse.Namespace) -> int:
    """Write ATIF trajectories for bruh trials that lack one, from their journals."""
    from harbor.models.trajectories.trajectory import Trajectory

    from bench.harbor.journal import trajectory

    written = 0
    for run in args.runs:
        for result_path in sorted(Path(run).resolve().glob("*/*/result.json")):
            agent_dir = result_path.parent / "agent"
            journal = agent_dir / "bruh" / "session.jsonl"
            target = agent_dir / "trajectory.json"
            if not journal.is_file() or (target.is_file() and not args.force):
                continue
            r = json.loads(result_path.read_text())
            meta = (r.get("agent_result") or {}).get("metadata") or {}
            build = meta.get("build") or {}
            data = trajectory(journal, model=(r.get("agent_info") or {}).get("model_info", {}).get("name", "?"),
                              version=(r.get("agent_info") or {}).get("version") or "unknown",
                              extra={"provider": meta.get("provider"), "tool_mode": meta.get("tool_mode"),
                                     "commit": build.get("commit"), "dirty": build.get("dirty")})
            target.write_text(json.dumps(Trajectory.model_validate(data).to_json_dict(), indent=2,
                                         ensure_ascii=False))
            written += 1
    print(f"wrote {written} trajectories")
    return 0


def cmd_history(args: argparse.Namespace) -> int:
    if not LEDGER.is_file():
        print("no runs yet")
        return 0
    rows = [json.loads(line) for line in LEDGER.read_text().splitlines() if line.strip()]
    rows = [r for r in rows if (not args.suite or r["suite"] == args.suite) and (not args.arm or r["arm"] == args.arm)]
    print("| run | arm | commit | solve | 95% CI | time | cost | steps | tool err |")
    print("|---|---|---|---|---|---|---|---|---|")
    for r in rows[-args.n:]:
        ci = r.get("solve_ci95") or [None, None]
        print(f"| {r['run']} | {r['arm']} | {(r.get('commit') or '')[:8]}{'+' if r.get('dirty') else ''} | "
              f"{fmt(r['solve_rate'], 'pct')} | {fmt(ci[0], 'pct')}–{fmt(ci[1], 'pct')} | "
              f"{fmt(r['agent_sec_median'], 's')} | {fmt(r['cost_units_median'], 'k')} | "
              f"{fmt(r['steps_median'])} | {fmt(r['tool_error_rate'], 'pct')} |")
    return 0


# Shapes of a credential the redaction does not know by value: a key from
# another provider, or one a task printed. A match stops the upload.
SECRET_PATTERNS = (
    re.compile(rb"sk-[A-Za-z0-9_-]{20,}"),
    re.compile(rb"hf_[A-Za-z0-9]{30,}"),
    re.compile(rb"gh[pousr]_[A-Za-z0-9]{30,}"),
    re.compile(rb"AKIA[0-9A-Z]{16}"),
)


def redact_tree(root: Path, secrets: dict[str, str]) -> tuple[int, list[str]]:
    """Replace every secret value under root in place; then list files that still
    hold one, or anything shaped like a credential."""
    replaced = 0
    values = {name: value.encode() for name, value in secrets.items() if len(value) >= 8}
    for path in root.rglob("*"):
        if not path.is_file() or path.is_symlink():
            continue
        data = path.read_bytes()
        new = data
        for name, value in values.items():
            new = new.replace(value, f"<redacted:{name}>".encode())
        if new != data:
            path.write_bytes(new)
            replaced += 1
    leftover = []
    for path in root.rglob("*"):
        if not path.is_file() or path.is_symlink():
            continue
        data = path.read_bytes()
        if any(v in data for v in values.values()) or any(p.search(data) for p in SECRET_PATTERNS):
            leftover.append(str(path.relative_to(root)))
    return replaced, leftover


def cmd_publish(args: argparse.Namespace) -> int:
    """Upload a run's Harbor jobs to Harbor Hub, credentials redacted first.

    The task containers saw the provider key (an agent may print its environment),
    so the run is copied, every provider credential value from this environment is
    replaced, the copy is scanned again for those values and for anything shaped
    like a key, and only a clean copy is uploaded. Uploads are private unless
    --public. Needs `harbor auth login` once.
    """
    run_dir = args.run.resolve()
    manifest = json.loads((run_dir / "manifest.json").read_text())
    names = {n for names in API_KEY_ENV.values() for n in names} | set(args.secret_env or [])
    secrets = {n: os.environ[n] for n in names if os.environ.get(n)}
    if not secrets:
        sys.exit("tbench publish: no provider credential is set in this environment, so none can be redacted; "
                 "export the key the run used (or name it with --secret-env)")
    stage = ROOT / "bench" / ".cache" / "publish" / run_dir.name
    if stage.exists():
        shutil.rmtree(stage)
    stage.mkdir(parents=True)
    # Regular files only: a trial can leave named pipes and sockets behind.
    def special(directory: str, names: list[str]) -> list[str]:
        return [n for n in names if not (Path(directory, n).is_dir() or Path(directory, n).is_file())
                or Path(directory, n).is_symlink()]
    jobs = [job for job in manifest["jobs"] if (run_dir / job).is_dir()]  # a stopped run lacks later chunks
    for job in jobs:
        shutil.copytree(run_dir / job, stage / job, ignore=special)
    shutil.copy(run_dir / "manifest.json", stage / "manifest.json")
    replaced, leftover = redact_tree(stage, secrets)
    print(f"tbench publish: redacted {', '.join(sorted(secrets))} in {replaced} file(s)", file=sys.stderr)
    if leftover:
        print("tbench publish: still credential-shaped after redaction, nothing uploaded:", file=sys.stderr)
        for path in leftover[:20]:
            print(f"  {path}", file=sys.stderr)
        return 1
    if args.dry_run:
        print(f"tbench publish: clean copy at {stage}; --dry-run, nothing uploaded", file=sys.stderr)
        return 0
    status = 0
    for job in jobs:
        cmd = ["upload", str(stage / job), "--public" if args.public else "--private"]
        for org in args.share or []:
            cmd += ["--share", org]
        status |= harbor(cmd, harbor_env())
    return status


def cmd_suites(_: argparse.Namespace) -> int:
    cfg = load_suites()
    d = cfg["defaults"]
    for name, s in cfg["suites"].items():
        parts = [cfg["suites"][p["suite"]] if "suite" in p else p for p in s.get("parts") or [s]]
        tasks = "*" if any(p["tasks"] == "*" for p in parts) else [t for p in parts for t in p["tasks"]]
        datasets = " + ".join(dict.fromkeys(cfg["datasets"][p["dataset"]]["name"] for p in parts))
        print(f"{name:8} {datasets:36} "
              f"{'all' if tasks == '*' else len(tasks):>4} tasks x {s.get('attempts', d['attempts'])}")
    print("arms: " + ", ".join(cfg["arms"]))
    return 0


def main() -> int:
    if shutil.which("docker") is None:
        sys.exit("tbench: needs docker")
    p = argparse.ArgumentParser(prog="tbench", description=__doc__.split("\n\n")[0])
    sub = p.add_subparsers(dest="cmd", required=True)

    r = sub.add_parser("run", help="run a suite")
    r.add_argument("suite", nargs="?", default="core")
    r.add_argument("--arms", help="comma-separated arms (default: the suite's)")
    r.add_argument("--tasks", help="comma-separated task subset")
    r.add_argument("-k", "--attempts", type=int)
    r.add_argument("-m", "--model")
    r.add_argument("--effort")
    r.add_argument("-n", "--concurrency", type=int)
    r.add_argument("--max-retries", type=int)
    r.add_argument("--chunk", type=int, help="tasks per Harbor job (images pruned between)")
    r.add_argument("--lanes", type=int, help="Harbor jobs at once; trials in flight are lanes x concurrency")
    r.add_argument("--prune", action=argparse.BooleanOptionalAction, default=None,
                   help="delete task images this run pulled")
    r.add_argument("--label", help="suffix for the run directory, e.g. a branch name")
    r.add_argument("--note", help="free text kept in the manifest and ledger")
    r.add_argument("--allow-stale", action="store_true", help="run a bruh binary not built from this checkout")
    r.add_argument("--allow-identical-binaries", action="store_true",
                   help="allow bruh arms from different recorded commits to run the same binary")
    r.add_argument("--no-ready", action="store_true",
                   help="install the agents' packages at every trial start instead of using ready images")
    r.add_argument("--dry-run", action="store_true", help="print the manifest and job files, run nothing")
    r.add_argument("--allow-key-in-guest", action="store_true",
                   help="pass provider credentials into task containers; use a separate, spend-limited, revocable key")
    r.set_defaults(fn=cmd_run)

    pr = sub.add_parser("prepare", help="build the suite's ready images without running anything")
    pr.add_argument("suite", nargs="?", default="core")
    pr.add_argument("--arms")
    pr.add_argument("--tasks")
    pr.add_argument("--parallel", type=int, default=2, help="concurrent image builds")
    for key in ("model", "effort", "attempts", "concurrency", "max_retries", "chunk"):
        pr.set_defaults(**{key: None})
    pr.set_defaults(fn=cmd_prepare, prune=None)

    s = sub.add_parser("resume", help="finish an interrupted run")
    s.add_argument("run")
    s.add_argument("--prune", action=argparse.BooleanOptionalAction, default=False)
    s.add_argument("--allow-key-in-guest", action="store_true",
                   help="pass provider credentials into task containers; use a separate, spend-limited, revocable key")
    s.add_argument("--lanes", type=int, help="Harbor jobs at once (default: the run's)")
    s.set_defaults(fn=cmd_resume)

    rp = sub.add_parser("report", help="summarize one run, or compare several")
    rp.add_argument("runs", nargs="+")
    rp.add_argument("--arm", action="append", help="only these arms (repeatable)")
    rp.add_argument("--json", action="store_true")
    rp.set_defaults(fn=cmd_report)

    c = sub.add_parser("compare", help="paired comparison: first run is the baseline")
    c.add_argument("runs", nargs="+")
    c.add_argument("--arm", action="append")
    c.add_argument("--json", action="store_true")
    c.set_defaults(fn=cmd_report)

    h = sub.add_parser("history", help="the ledger, newest last")
    h.add_argument("--suite")
    h.add_argument("--arm")
    h.add_argument("-n", type=int, default=30)
    h.set_defaults(fn=cmd_history)

    b = sub.add_parser("backfill", help="write missing ATIF trajectories from bruh's journals")
    b.add_argument("runs", nargs="+")
    b.add_argument("--force", action="store_true", help="rewrite existing ones too")
    b.set_defaults(fn=cmd_backfill)

    pub = sub.add_parser("publish", help="upload a run to Harbor Hub with credentials redacted")
    pub.add_argument("run", type=Path)
    pub.add_argument("--public", action="store_true", help="visible to everyone (default: private)")
    pub.add_argument("--share", action="append", metavar="ORG", help="share with a Harbor organization")
    pub.add_argument("--secret-env", action="append", metavar="NAME", help="another variable whose value to redact")
    pub.add_argument("--dry-run", action="store_true", help="redact and scan a copy, upload nothing")
    pub.set_defaults(fn=cmd_publish)
    sub.add_parser("suites", help="list suites and arms").set_defaults(fn=cmd_suites)

    args = p.parse_args()
    return args.fn(args)


if __name__ == "__main__":
    sys.exit(main())
