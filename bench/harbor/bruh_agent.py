"""Harbor adapter: bruh as an agent under Terminal-Bench.

Harbor brings up a task container, hands the agent an instruction, then throws
the agent away and scores what is left on disk with the task's own verifier.
This class is the whole seam between that and bruh: put a binary in the
container, run it once, report what the run cost.

    PYTHONPATH=. uvx --from harbor==0.27.0 harbor run \\
        --dataset terminal-bench/terminal-bench-2-1 \\
        --agent bench.harbor.bruh_agent:Bruh \\
        --model anthropic/claude-sonnet-5-5

`bench/tbench.py` is the usual way in: it pins the dataset, the model, the
effort and both harnesses' versions in one job, and reads the results back.

The binary comes from `bench/build.sh` — statically linked against musl, so it
runs in whatever base image a task happens to ship, with no toolchain, no
package manager, and no per-trial build.

The point of the exercise is a *harness* comparison, so the model has to be
held fixed on both sides. Anything else is a comparison of model choice
wearing a benchmark as a disguise.
"""

from __future__ import annotations

import json
import shlex
import uuid
from pathlib import Path, PurePosixPath
from typing import Annotated, Any, Literal, override
from urllib.parse import urlsplit

import yaml
from pydantic import Field

from harbor.agents.capabilities import AgentCapabilities
from harbor.agents.installed.base import (
    AgentAuthenticationError,
    BaseInstalledAgent,
    ContextWindowExceededError,
    ErrorPattern,
    with_prompt_template,
)
from harbor.agents.options import Cli, InstalledAgentOptions
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

from bench.harbor import claude_auth
from bench.harbor.journal import session_stats, trajectory
from bench.harbor.provider import API_KEY_ENV, credentials, selected_provider
from bench.provider import ProviderId, provider_selector

# What each `toolchain` option puts into the task container (see install).
_TOOLCHAINS: dict[str, tuple[str, ...]] = {
    "claude-code": ("curl", "bash", "nodejs", "npm", "procps", "ripgrep", "python3", "coreutils"),
    "minimal": ("ripgrep", "python3", "coreutils"),
    "none": ("coreutils",),
}
# Harbor dependency name -> the command that proves it is there.
_COMMANDS = {"nodejs": "node", "ripgrep": "rg", "procps": "pgrep", "coreutils": "stdbuf"}
# Recorded per trial: the tools whose presence changes how a task goes.
_PROBED = ("gcc", "make", "xz", "python3", "node", "npm", "rg", "git", "curl", "bash",
           "pgrep", "stdbuf", "dpkg-source")
_UNPROBED: set[str] = set()

_REPO_ROOT = Path(__file__).resolve().parents[2]
_DEFAULT_BINARY = _REPO_ROOT / "bench" / "dist" / "bruh"


class BruhOptions(InstalledAgentOptions):
    # No default on purpose. bruh thinks adaptively unless an effort is named,
    # so defaulting this would quietly pin every run to a budget nobody chose.
    # bench/tbench.py always names one, the same one for every arm.
    reasoning_effort: Annotated[
        Literal["minimal", "low", "medium", "high", "xhigh", "max"] | None,
        Cli("--effort", fallback="BRUH_EFFORT"),
    ] = Field(default=None, description="Model reasoning effort.")
    tool_mode: Literal["standard", "minimal", "script"] | None = Field(
        default=None,
        description="tools.mode in the guest config; unset keeps bruh's default.",
    )
    only: Annotated[str | None, Cli("--only")] = Field(
        default=None, description="Comma-separated tool allow-list (--only)."
    )
    binary: str | None = Field(
        default=None,
        description="Host path of the static bruh binary (default bench/dist/bruh).",
    )
    provider_env: list[str] | None = Field(
        default=None,
        description="Environment variable names to pass to bruh instead of the built-in credential defaults.",
    )
    goal: Annotated[bool, Cli("--goal")] = Field(
        default=False,
        description="Check the task as a session goal before stopping (bruh --goal).",
    )
    instructions: str | None = Field(
        default=None,
        description="Text for the guest's ~/.bruh/AGENTS.md, which bruh adds to its "
        "system prompt: a prompt variant as a config arm of one binary.",
    )
    toolchain: Literal["claude-code", "minimal", "none"] = Field(
        default="claude-code",
        description="Packages installed before bruh: claude-code matches what Harbor's "
        "Claude Code adapter installs into the same image.",
    )


class Bruh(BaseInstalledAgent):
    """bruh, installed by upload rather than by package manager."""

    # skills: a task that ships skills (task.toml `skills_dir`) gets them, as
    # Claude Code does. Harbor refuses such a trial for an agent without it.
    # mcp_servers: likewise a task's MCP servers (see _mcp_servers). Not
    # mcp_http_headers: Harbor hands header values over as private exec env
    # variables, which bruh's config cannot reference, so Harbor keeps refusing
    # a server with headers rather than bruh running without them.
    capabilities = AgentCapabilities(
        reasoning_effort=True, native_config=True, skills=True, mcp_servers=True
    )
    options_model = BruhOptions
    options: BruhOptions

    _REMOTE_BIN = "/usr/local/bin/bruh"
    _SESSION_DIR = "bruh"
    _OUTPUT_FILENAME = "bruh.txt"
    _EXIT_FILENAME = "bruh.exit"

    # The inherited defaults already catch "too many requests" and friends.
    # These are the shapes only bruh produces: `{provider}: {status}: {detail}`
    # out of the request path, and the login errors from the auth modules.
    ERROR_PATTERNS = BaseInstalledAgent.ERROR_PATTERNS + [
        ErrorPattern(r"prompt is too long", ContextWindowExceededError),
        ErrorPattern(
            r"(ANTHROPIC|OPENAI|KIMI_CODE|DEEPSEEK)_API_KEY", AgentAuthenticationError
        ),
    ]

    def __init__(self, logs_dir: Path, *args: Any, **kwargs: Any) -> None:
        super().__init__(logs_dir, *args, **kwargs)
        self._toolchain = True
        self._present: list[str] = []
        self._binary = Path(
            self.options.binary or self._get_env("BRUH_BINARY") or _DEFAULT_BINARY
        ).expanduser()

    @staticmethod
    @override
    def name() -> str:
        return "bruh"

    @override
    def get_version_command(self) -> str | None:
        # bruh has no --version. The binary's own digest is the honest
        # identifier and the thing that actually varies between sweeps; the
        # commit it was built from is in the trial metadata (`build`).
        return f"sha256sum {self._REMOTE_BIN} | cut -c1-12"

    @override
    def parse_version(self, stdout: str) -> str:
        # No digest means sha256sum found no binary, which is the install
        # having failed. Say that, rather than raising IndexError from a
        # traceback that names neither the binary nor the step.
        lines = stdout.strip().splitlines()
        if not lines:
            raise RuntimeError(
                f"no digest for {self._REMOTE_BIN}: the upload did not land"
            )
        return lines[-1].strip()

    @property
    def _provider(self) -> ProviderId:
        """bruh's exact provider identity for the model Harbor was given."""
        return selected_provider(self.model_name, self._get_env("BRUH_PROVIDER"))

    @property
    def _model(self) -> str:
        if "/" not in (self.model_name or ""):
            raise ValueError(
                f"--model must be <vendor>/<model>; got {self.model_name!r}"
            )
        return self.model_name.split("/", 1)[1]

    def _build_info(self) -> dict[str, Any] | None:
        """What bench/build.sh recorded next to the binary: commit, dirty, image."""
        info = self._binary.with_name(self._binary.name + ".json")
        try:
            return json.loads(info.read_text())
        except (OSError, ValueError):
            return None

    @override
    async def install(self, environment: BaseEnvironment) -> None:
        if not self._binary.is_file():
            raise FileNotFoundError(
                f"no bruh binary at {self._binary}. Run bench/build.sh, or point "
                f"the `binary` agent kwarg (or BRUH_BINARY) at one. It has to be statically linked: a task image "
                f"is not obliged to carry a libc bruh was built against."
            )

        # The container every agent in a comparison is entitled to: the same one.
        #
        # Harbor's Claude Code adapter installs `curl bash nodejs npm procps`
        # into the task image before Claude Code, and on Debian that npm brings
        # a whole build toolchain with it: gcc, make, python3, xz, dpkg-dev.
        # bruh, one static binary, needs none of it, so left alone the two
        # agents would work in different machines from the same image. On
        # `build-pmars` that was the whole gap: Claude Code's `apt-get source`
        # unpacked and built at once, bruh spent its first two minutes
        # installing a compiler. Neither harness's doing.
        #
        # So by default bruh gets exactly that package list too, plus ripgrep
        # (its search is `bash` running rg; Claude Code bundles its own) and
        # coreutils (the run command pipes through `stdbuf`). That erases a real
        # bruh advantage, running in a bare container, which is not what these
        # tasks measure. `toolchain = "minimal"` or `"none"` measures it.
        #
        # Best effort on purpose: a task may run under a network policy with no
        # route to a package mirror, and losing a whole trial over this is
        # worse than running without it. What was actually there is probed and
        # recorded either way, so a degraded run can be told apart afterwards.
        self._toolchain = True
        try:
            await self.ensure_system_dependencies(
                environment, _TOOLCHAINS[self.options.toolchain]
            )
        except Exception as exc:
            self._toolchain = False
            self.logger.warning("toolchain unavailable, run degrades: %s", exc)

        # Harbor's helper logs and returns when a task image has no package
        # manager it recognises, so the absence of an exception is not evidence
        # that anything got installed. Ask the container instead.
        #
        # `|| true` and a `try` because this probe must not be able to fail the
        # install: `exec_as_agent` raises on a nonzero exit.
        self._present = []
        try:
            probe = await self.exec_as_agent(
                environment,
                command="for c in " + " ".join(_PROBED) + "; do "
                'command -v "$c" >/dev/null 2>&1 && echo "$c"; done; true',
            )
            self._present = [c for c in probe.stdout.split() if c in _PROBED]
        except Exception as exc:
            self.logger.warning("toolchain probe failed: %s", exc)
        wanted = {_COMMANDS.get(d, d) for d in _TOOLCHAINS[self.options.toolchain]}
        if not wanted <= set(self._present) | _UNPROBED:
            self._toolchain = False
            self.logger.warning("toolchain incomplete after setup: %s", sorted(self._present))

        await environment.upload_file(self._binary, "/tmp/bruh.bin")
        await self.exec_as_root(
            environment,
            command=(
                f"cp /tmp/bruh.bin {self._REMOTE_BIN} && "
                f"chmod 0755 {self._REMOTE_BIN} && "
                f"rm -f /tmp/bruh.bin && "
                f"{self._REMOTE_BIN} --help > /dev/null"
            ),
        )

    async def _guest_home(self, environment: BaseEnvironment) -> str:
        # The agent user's home is the container's business, not ours, so ask
        # it rather than assuming /root or /home/agent. An empty answer has to
        # stop the run: `f"{home}/{relative}"` would quietly resolve to an
        # absolute path at the filesystem root and write files there.
        result = await self.exec_as_agent(environment, command='printf "%s" "$HOME"')
        lines = result.stdout.strip().splitlines()
        home = lines[-1].strip() if lines else ""
        if not home.startswith("/"):
            raise RuntimeError(
                f"container reported no usable $HOME (got {home!r}); "
                f"refusing to guess where bruh's files belong"
            )
        return home

    def codex_auth_text(self) -> str:
        """The host's Codex sign-in for a guest, without its refresh token.

        Read from `BRUH_CODEX_AUTH` (default: the Codex CLI's own file). Guests get
        only the access token: a refresh in a container would rotate the
        refresh token and sign the host out, so a guest whose token expires
        fails instead. Refresh on the host before a long run.
        """
        path = Path(self._get_env("BRUH_CODEX_AUTH") or Path.home() / ".codex" / "auth.json")
        auth = json.loads(path.read_text())
        tokens = dict(auth.get("tokens") or {})
        tokens.pop("refresh_token", None)
        if not tokens.get("access_token"):
            raise ValueError(f"{path}: no Codex access token; sign in with codex on the host")
        return json.dumps({**auth, "tokens": tokens})

    def claude_auth_text(self) -> str:
        """The host's Claude subscription sign-in for a guest, without its refresh token.

        Read from `BRUH_CLAUDE_AUTH` (default: the Claude CLI's own file), refreshed
        on the host first when it would expire within two hours. Only for a guest
        without the mounted copy (bench/harbor/claude_auth.py), as under a bare
        `harbor run`: such a guest fails once that token expires.
        """
        return claude_auth.guest_text(claude_auth.host_path(self._get_env))

    async def _link_claude_auth(self, environment: BaseEnvironment, home: str) -> None:
        """Point the guest's Claude credentials at the read-only mounted copy.

        `bench/tbench.py` mounts the host's sanitized copy and keeps it current, so
        a trial of any length sees each refreshed access token. Without the mount
        (a bare `harbor run`), upload a copy instead.
        """
        claude_auth.sync(claude_auth.host_path(self._get_env))
        mounted = shlex.quote(f"{claude_auth.GUEST_DIR}/{claude_auth.FILE}")
        target = shlex.quote(f"{home}/.claude/{claude_auth.FILE}")
        result = await self.exec_as_agent(environment, command=(
            f"if [ -r {mounted} ]; then mkdir -p {shlex.quote(home + '/.claude')} && "
            f"ln -sfn {mounted} {target} && echo linked; fi; true"))
        if "linked" in result.stdout.splitlines():
            return
        self.logger.warning("no mounted Claude sign-in at %s; uploading a copy that cannot be refreshed",
                            claude_auth.GUEST_DIR)
        await self._upload_home_file(environment, home, f".claude/{claude_auth.FILE}", self.claude_auth_text())
        await self.exec_as_agent(environment, command=f"chmod 600 {target}")

    async def _upload_home_file(
        self, environment: BaseEnvironment, home: str, relative: str, content: str
    ) -> None:
        remote = f"{home}/{relative}"
        await self.exec_as_agent(
            environment,
            command=f"mkdir -p {shlex.quote(str(PurePosixPath(remote).parent))}",
        )
        await self._upload_config_text(
            environment,
            content=content,
            remote_path=remote,
            filename=PurePosixPath(relative).name,
        )

    def _credential_env(self) -> dict[str, str]:
        """The trial's environment: the selected provider type's API key.

        Taken from Harbor's environment (`--ae` or the arm's `env`), never
        from files on the host.
        """
        return credentials(self._provider, self._get_env, self.options.provider_env,
                           has_config=self.config_source is not None)

    def guest_config(self) -> dict[str, Any] | None:
        """The guest's ~/.bruh/config.yaml, or None to leave bruh on its defaults.

        Built from what this trial was asked for and nothing else: host-side
        settings never leak in, so a run measures the configuration its job
        file names. Layers, later winning: the `config` kwarg (a YAML/JSON file
        or an inline object), then the selected non-default provider instance,
        then `tool_mode`, then the task's MCP servers (see _mcp_servers), added
        to `mcp.servers`: a name the arm's config already defines is an error,
        not an override. YAML is a superset of JSON, so it is written as JSON.
        """
        source = self.config_source
        if isinstance(source, Path):
            config = yaml.safe_load(source.read_text()) or {}
        else:
            config = dict(source or {})
        if not isinstance(config, dict):
            raise ValueError("bruh config must be a mapping")

        provider = self._provider
        if provider["name"] != "default":
            # Keep the omitted kind's built-in default available alongside.
            default = {"default": {}} if provider["type"] in API_KEY_ENV else {}
            instances = config.setdefault("providers", {}).setdefault(provider["type"], default)
            instances.setdefault(provider["name"], {})
        if self.options.tool_mode is not None:
            config.setdefault("tools", {})["mode"] = self.options.tool_mode
        if servers := self._mcp_servers():
            mcp = config.setdefault("mcp", {})
            if not isinstance(mcp, dict):
                raise ValueError("bruh config `mcp` must be a mapping")
            if mcp and "servers" not in mcp:
                # The old shape, where `mcp` is the server map itself.
                mcp = config["mcp"] = {"servers": mcp}
            existing = mcp.setdefault("servers", {})
            if clash := sorted(set(existing) & set(servers)):
                raise ValueError(f"the arm's config already defines MCP server(s) {clash}, "
                                 f"which the task also configures")
            existing.update(servers)
        if not config:
            return None
        config.setdefault("version", 1)
        return config

    def _mcp_servers(self) -> dict[str, dict[str, Any]]:
        """The task's MCP servers (task.toml `[[environment.mcp_servers]]`) as
        bruh's `mcp.servers` entries.

        The same servers Harbor's Claude Code adapter writes into its
        `.claude.json`: stdio as command and args, sse and streamable-http as
        the URL with that transport pinned (no auto-detection, as there). A task
        server usually lives on the compose network (`http://playwright-mcp:3080/sse`),
        so plain HTTP to a non-loopback host is allowed explicitly, which bruh
        otherwise refuses.
        """
        servers: dict[str, dict[str, Any]] = {}
        for server in self.mcp_servers:
            if server.transport == "stdio":
                if not server.command:
                    raise ValueError(f"MCP server {server.name!r}: stdio without a command")
                stdio: dict[str, Any] = {"command": server.command}
                if server.args:
                    stdio["args"] = list(server.args)
                servers[server.name] = {"stdio": stdio}
                continue
            if not server.url:
                raise ValueError(f"MCP server {server.name!r}: {server.transport} without a url")
            if server.headers:
                # Harbor refuses this before setup (no mcp_http_headers); never
                # connect without headers the task said the server needs.
                raise ValueError(f"MCP server {server.name!r}: HTTP headers are not supported")
            http: dict[str, Any] = {
                "url": server.url,
                "transport": "sse" if server.transport == "sse" else "streamable_http",
            }
            parsed = urlsplit(server.url)
            if parsed.scheme == "http" and parsed.hostname not in ("localhost", "127.0.0.1", "::1"):
                http["allow_insecure_http"] = True
            servers[server.name] = {"http": http}
        return servers

    async def _install_config(
        self, environment: BaseEnvironment, home: str, config: dict[str, Any]
    ) -> None:
        """Write the guest config, unless the guest already has one.

        An existing config is never read, merged or replaced: it belongs to the
        image, and a trial that silently ran on somebody else's settings would
        report them as this job's. Staged and moved so that check and write
        are one step in the guest.
        """
        target = f"{home}/.bruh/config.yaml"
        staged = f"{target}.tbench"
        await self._upload_home_file(
            environment, home, ".bruh/config.yaml.tbench", json.dumps(config, indent=2) + "\n"
        )
        t, s = shlex.quote(target), shlex.quote(staged)
        result = await self.exec_as_agent(
            environment,
            command=(
                f"if [ -e {t} ] || [ -L {t} ]; then rm -f {s}; echo exists; "
                f"else mv {s} {t} && echo installed; fi"
            ),
        )
        if "installed" not in result.stdout.splitlines():
            raise RuntimeError(
                f"the guest already has {target}; refusing to replace a config "
                f"this trial did not write"
            )

    async def _install_instructions(
        self, environment: BaseEnvironment, home: str, text: str
    ) -> None:
        """Write the guest's ~/.bruh/AGENTS.md, refusing to replace one the
        image ships, as _install_config does."""
        target = f"{home}/.bruh/AGENTS.md"
        staged = f"{target}.tbench"
        await self._upload_home_file(environment, home, ".bruh/AGENTS.md.tbench", text.strip() + "\n")
        t, s = shlex.quote(target), shlex.quote(staged)
        result = await self.exec_as_agent(
            environment,
            command=(
                f"if [ -e {t} ] || [ -L {t} ]; then rm -f {s}; echo exists; "
                f"else mv {s} {t} && echo installed; fi"
            ),
        )
        if "installed" not in result.stdout.splitlines():
            raise RuntimeError(
                f"the guest already has {target}; refusing to replace instructions "
                f"this trial did not write"
            )

    def _skills_flag(self) -> str:
        """`--skills-dir <dir> ` for the task's skills, or nothing.

        Harbor passes a task's `skills_dir` (a path in the container) to the
        agent. Claude Code's adapter copies it into Claude's personal skills
        directory; bruh is pointed at it instead, the same catalog without
        writing into the guest's home. bruh would not find it on its own: a
        task may keep it below the working directory (`/app/site/.agents/skills`
        under `/app`), and bruh discovers only the project `.claude/skills` on
        the way up. A directory that turns out to be missing is no error.
        """
        if not self.skills_dir:
            return ""
        return f"--skills-dir {shlex.quote(self.skills_dir)} "

    @override
    @with_prompt_template
    async def run(
        self,
        instruction: str,
        environment: BaseEnvironment,
        context: AgentContext,
    ) -> None:
        home = await self._guest_home(environment)
        env = self._credential_env()
        if self._provider["type"] == "codex":
            await self._upload_home_file(environment, home, ".codex/auth.json", self.codex_auth_text())
            await self.exec_as_agent(environment, command=f"chmod 600 {shlex.quote(home + '/.codex/auth.json')}")
        elif self._provider["type"] == "claude-subscription":
            await self._link_claude_auth(environment, home)
        if (config := self.guest_config()) is not None:
            await self._install_config(environment, home, config)
        if self.options.instructions is not None:
            await self._install_instructions(environment, home, self.options.instructions)

        load_env = ""
        if self.options.provider_env is not None and env:
            # Harbor's execution logs only know how to redact conventional
            # credential names. Upload explicit values privately by name.
            relative = f".bruh/provider-{uuid.uuid4().hex}.env"
            await self._upload_home_file(environment, home, relative,
                                         "".join(f"export {name}={shlex.quote(value)}\n" for name, value in env.items()))
            path = shlex.quote(f"{home}/{relative}")
            load_env = f". {path} && rm -f {path} || exit 1; "
            env = {}

        # The instruction goes in on stdin, not argv: every bruh since
        # --prompt-stdin reads it the same way, so a pinned baseline binary from
        # before `-p` became the one-shot flag still runs under this adapter.
        relative = f".bruh/prompt-{uuid.uuid4().hex}.txt"
        await self._upload_home_file(environment, home, relative, instruction)
        prompt = shlex.quote(f"{home}/{relative}")

        flags = self.build_cli_flags()
        skills = self._skills_flag()
        agent_dir = self.environment_logs_dir
        session = agent_dir / self._SESSION_DIR / "session.jsonl"
        log = agent_dir / self._OUTPUT_FILENAME
        status = agent_dir / self._EXIT_FILENAME
        bruh = (
            f"bruh --provider {shlex.quote(provider_selector(self._provider))} "
            f"--model {shlex.quote(self._model)} "
            f"{flags + ' ' if flags else ''}"
            f"{skills}"
            f"--session {session} "
            f"--prompt-stdin <{prompt}"
        )
        # bruh's own exit status, whatever shell runs this: `pipefail` is not
        # POSIX, and without it a pipeline reports `tee`'s status, which turns
        # every failed run into a clean one. A nonzero exit stays an error, so
        # Harbor can classify it (rate limit, auth, context) and retry it.
        command = (
            f"{load_env}mkdir -p {session.parent} && "
            f"{{ {bruh} 2>&1; echo $? > {status}; }} | stdbuf -oL tee {log}; "
            f'exit "$(cat {status} 2>/dev/null || echo 1)"'
        )
        await self.exec_as_agent(environment, command=command, env=env)

    @override
    def populate_context_post_run(self, context: AgentContext) -> None:
        """Read the session log back and turn it into Harbor's numbers."""
        session = self.logs_dir / self._SESSION_DIR / "session.jsonl"
        stats = session_stats(session) if session.exists() else None

        context.cost_usd = None  # tokens are reported; pricing is left to the reader
        metadata: dict[str, Any] = {
            "provider": self._provider,
            "tool_mode": self.options.tool_mode or "standard",
            "toolchain": self.options.toolchain,
            "toolchain_complete": self._toolchain,
            "toolchain_present": self._present,
            "build": self._build_info(),
            "skills_dir": self.skills_dir,
            "mcp_servers": sorted(server.name for server in self.mcp_servers),
            "session_found": stats is not None,
        }
        if stats is not None:
            context.n_input_tokens = stats["input"] + stats["auxiliary"]["input"]
            context.n_cache_tokens = stats["cached_input"] + stats["auxiliary"]["cached_input"]
            context.n_output_tokens = stats["output"] + stats["auxiliary"]["output"]
            metadata.update(stats)
            self._write_trajectory(session)
        context.metadata = metadata

    def _write_trajectory(self, session: Path) -> None:
        """Best effort: a trajectory that fails validation is logged, not fatal."""
        try:
            from harbor.models.trajectories.trajectory import Trajectory

            build = self._build_info() or {}
            data = trajectory(
                session,
                model=self._model,
                version=self.version() or build.get("commit") or "unknown",
                extra={"provider": self._provider, "tool_mode": self.options.tool_mode or "standard",
                       "commit": build.get("commit"), "dirty": build.get("dirty")},
            )
            checked = Trajectory.model_validate(data)
            (self.logs_dir / "trajectory.json").write_text(
                json.dumps(checked.to_json_dict(), indent=2, ensure_ascii=False)
            )
        except Exception as exc:  # noqa: BLE001 - the numbers above already stand
            self.logger.warning("could not write the ATIF trajectory: %s", exc)
