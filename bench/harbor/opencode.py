"""Harbor adapter: OpenCode 2 as the Hugging Face Harness Leaderboard runs it.

The calibration arm for an `hlb-*` run on the board's own route: one harness
that has published cells for the model and effort, run here against the same
endpoint as bruh, in the same jobs. If its numbers land on the board's, the
setup is like-for-like and bruh's can be read against the board's.

What the board gives OpenCode (harness-hub/harness-leaderboard, `hlb/wiring.py`
`_opencode`, `hlb/harbor_ext/agents.py` `HFOpenCode`, `harnesses.json`):

* OpenCode 2.2.6 (`@opencode/cli`), launched as
  `opencode run --model=huggingface/<model> --format=json --thinking --auto -- <task>`.
* Its Hugging Face provider definition (OpenAI-compatible Chat Completions)
  with the base URL pointed at the route, the key in a variable of our own.
* The model entry: `settings.reasoningEffort` (sent as `reasoning_effort`),
  `limit.context` = the window, `limit.output` = the model's longest reply
  (OpenCode caps it at 256,000), `capabilities.input` = what the model takes.
* Web search off (`websearch: false`), the image-generation tool denied.

Two differences remain, both outside the agent's own calls: the board's meter
sets the run's effort on OpenCode's session-title side call too (OpenCode sends
`reasoning_effort: "none"` there) and counts that call's tokens; here the title
call goes as OpenCode sends it and is not counted (a few hundred tokens a trial).

Installed by upload, like bruh: the release's own executable for the guest's
libc, fetched once on the host with `npm pack` (the npm install would pull
every platform's build, about 1 GB, into every trial).
"""

from __future__ import annotations

import fcntl
import json
import platform
import shlex
import subprocess
import tarfile
import tempfile
from pathlib import Path
from typing import Any, override

from pydantic import Field

from harbor.agents.agent_auth_resolution import ResolvedModelConnection
from harbor.agents.installed.base import NonZeroAgentExitCodeError, with_prompt_template
from harbor.agents.installed.opencode_v2 import OpenCodeV2, OpenCodeV2Options
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

# The board's provider definition (hlb/wiring.py OPENCODE_PROVIDER, OPENCODE_KEY_ENV).
KEY_ENV = "HLB_OPENCODE_API_KEY"
PROVIDER = {"name": "Hugging Face", "package": "@opencode/ai/providers/openai-compatible", "env": [KEY_ENV]}
DENY_IMAGE_TOOL = [{"action": "experimental_image_generate", "resource": "*", "effect": "deny"}]

_CACHE = Path(__file__).resolve().parents[1] / ".cache" / "opencode"
_REMOTE_BIN = "/usr/local/bin/opencode"
_ARCH = {"x86_64": "x64", "amd64": "x64", "aarch64": "arm64", "arm64": "arm64"}


class BoardOpenCodeOptions(OpenCodeV2Options):
    # Not `base_url`: that is Harbor's own --base-url override, which this adapter does not take.
    route_url: str = Field(description="The route's OpenAI-compatible base URL (the board's meter, here the provider).")
    key_env: str = Field(default="DEEPSEEK_API_KEY", description="Host variable holding the route's key.")
    context_window: int = Field(description="The model's window: limit.context.")
    max_output_tokens: int = Field(description="The model's longest reply: limit.output.")
    input_modalities: list[str] = Field(default_factory=lambda: ["text", "image"],
                                        description="What the model takes: capabilities.input.")


def host_binary(version: str, musl: bool) -> Path:
    """The release's executable for a Linux guest, from the npm registry, cached."""
    arch = _ARCH[platform.machine().lower()]
    package = f"@opencode/cli-linux-{arch}{'-musl' if musl else ''}"
    target = _CACHE / version / package.split("/")[1] / "opencode"
    if target.is_file():
        return target
    target.parent.mkdir(parents=True, exist_ok=True)
    with open(_CACHE / ".lock", "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if target.is_file():
            return target
        with tempfile.TemporaryDirectory() as tmp:
            out = subprocess.run(["npm", "pack", "--silent", f"{package}@{version}", "--pack-destination", tmp],
                                 capture_output=True, text=True, check=True).stdout.strip().splitlines()[-1]
            with tarfile.open(Path(tmp) / out) as tar:
                member = tar.extractfile("package/bin/opencode")
                if member is None:
                    raise RuntimeError(f"{package}@{version} has no bin/opencode")
                partial = target.with_suffix(".partial")
                partial.write_bytes(member.read())
                partial.chmod(0o755)
                partial.rename(target)
    return target


class BoardOpenCode(OpenCodeV2):
    """OpenCode 2 with the board's configuration, pointed at `route_url`."""

    options_model = BoardOpenCodeOptions
    options: BoardOpenCodeOptions

    @staticmethod
    @override
    def name() -> str:
        return "opencode"

    # The connection is the native config's alone: no provider variables from
    # Harbor's resolver (for a `huggingface/` model it would pass HF_TOKEN).
    @classmethod
    @override
    def resolve_model_connection_config(cls, model_name, resolve_env, **connection_kwargs):
        return ResolvedModelConnection()

    @property
    @override
    def model_connection(self) -> ResolvedModelConnection:
        return ResolvedModelConnection()

    @property
    def _route_model(self) -> str:
        """The model as the route names it: the job's `<vendor>/<model>` without the vendor."""
        if "/" not in (self.model_name or ""):
            raise ValueError(f"--model must be <vendor>/<model>; got {self.model_name!r}")
        return self.model_name.split("/", 1)[1]

    @override
    def _execution_model_name(self) -> str:
        return f"huggingface/{self._route_model}"

    @override
    def _native_config(self) -> dict[str, Any]:
        o = self.options
        entry = {"settings": {"reasoningEffort": o.reasoning_effort},
                 "limit": {"context": o.context_window, "output": o.max_output_tokens},
                 "capabilities": {"input": o.input_modalities}}
        if o.reasoning_effort is None:
            raise ValueError("the board sets an effort on every call; give reasoning_effort")
        provider = {**PROVIDER, "settings": {"baseURL": o.route_url}, "models": {self._route_model: entry}}
        return {"providers": {"huggingface": provider}, "permissions": DENY_IMAGE_TOOL, "websearch": False}

    @override
    def _runtime_env(self) -> dict[str, str]:
        key = self._get_env(self.options.key_env)
        if not key:
            raise ValueError(f"set {self.options.key_env} in the environment")
        return {**self._location_env(), KEY_ENV: key}

    @override
    async def install(self, environment: BaseEnvironment) -> None:
        if not self._version:
            raise ValueError("pin the OpenCode version (kwargs.version)")
        # What the board's install leaves in the container besides OpenCode
        # (curl, Node and npm); best effort, as for bruh's toolchain.
        try:
            await self.ensure_system_dependencies(environment, ("curl", "bash", "nodejs", "npm", "coreutils"))
        except Exception as exc:
            self.logger.warning("packages unavailable: %s", exc)
        probe = await self.exec_as_agent(
            environment, command="if ldd --version 2>&1 | grep -qi musl || [ -f /etc/alpine-release ]; "
                                 "then echo musl; else echo gnu; fi")
        musl = "musl" in (probe.stdout or "").split()
        await environment.upload_file(host_binary(self._version, musl), "/tmp/opencode.bin")
        await self.exec_as_root(environment, command=(
            f"cp /tmp/opencode.bin {_REMOTE_BIN} && chmod 0755 {_REMOTE_BIN} && rm -f /tmp/opencode.bin && "
            f"{_REMOTE_BIN} --version"))

    @override
    async def configure(self, environment: BaseEnvironment) -> None:
        self._binary_path = _REMOTE_BIN
        installed = await self._detect_version(environment)
        if installed != self._version:
            raise RuntimeError(f"OpenCode {installed} in the guest, {self._version} pinned")
        self._installed_version = installed

    @override
    @with_prompt_template
    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        self._instruction = instruction
        env = await self._prepare_config_and_skills(environment)
        output = shlex.quote((self.environment_logs_dir / self._OUTPUT_FILENAME).as_posix())
        # The board's command line (harnesses.json), the effort in the config, not a variant.
        await self.exec_as_agent(
            environment,
            command=(f"set -o pipefail; {_REMOTE_BIN} run --model={shlex.quote(self._execution_model_name())} "
                     f"--format=json --thinking --auto -- {shlex.quote(instruction)} 2>&1 </dev/null "
                     f"| stdbuf -oL tee {output}"),
            env=env,
        )
        if messages := self._error_messages():
            raise NonZeroAgentExitCodeError("OpenCode emitted error event(s): " + "; ".join(messages[:3]))

    @override
    def populate_context_post_run(self, context: AgentContext) -> None:
        super().populate_context_post_run(context)
        # OpenCode's step tokens split a call's completion into output and
        # reasoning (output + reasoning = the API's completion_tokens), and
        # Harbor's conversion counts only output. Recount every finished step.
        steps = [e.get("part") or {} for e in self._parse_stdout() if e.get("type") == "step_finish"]
        tokens = [s.get("tokens") or {} for s in steps]
        if not tokens:
            return
        cached = sum((t.get("cache") or {}).get("read", 0) or 0 for t in tokens)
        context.n_input_tokens = sum(t.get("input", 0) or 0 for t in tokens) + cached
        context.n_cache_tokens = cached
        context.n_output_tokens = sum((t.get("output", 0) or 0) + (t.get("reasoning", 0) or 0) for t in tokens)
        context.metadata = {**(context.metadata or {}),
                            "reasoning": sum(t.get("reasoning", 0) or 0 for t in tokens), "steps": len(steps)}
