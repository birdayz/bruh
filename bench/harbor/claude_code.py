"""Harbor's Claude Code adapter, with its release taken from a tbench-ready image.

Identical to the stock adapter (`--agent claude-code`) in everything it does
during a trial. Only installation differs: when the task image was prepared by
`bench/tbench.py prepare`, the pinned release is already in it under
/opt/tbench/claude/<version>, off PATH so bruh's trials never find a `claude`,
and it is linked into place instead of downloaded. Anywhere else, the stock
installer runs.

`subscription = true` signs Claude Code in with the host's Claude subscription
instead of an API key: the same sanitized, read-only, kept-current credentials
mount the bruh arms use (bench/harbor/claude_auth.py), linked to where Claude
Code looks for its sign-in (`$CLAUDE_CONFIG_DIR/.credentials.json`, which Harbor
points at the trial's logs). No token is put in the trial's environment: a key
Harbor would forward from the host is dropped, and one set in the arm's own env
stops the trial, so the CLI cannot fall back to API billing.
"""

from __future__ import annotations

import shlex
from pathlib import PurePosixPath
from typing import override

from pydantic import Field

from bench.harbor import claude_auth
from harbor.agents.installed.claude_code import ClaudeCode as HarborClaudeCode
from harbor.agents.installed.claude_code import ClaudeCodeOptions as HarborClaudeCodeOptions
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

BAKED = PurePosixPath("/opt/tbench/claude")

# Credentials Claude Code would otherwise prefer over a sign-in file.
_KEY_ENV = ("ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN")


class ClaudeCodeOptions(HarborClaudeCodeOptions):
    subscription: bool = Field(
        default=False,
        description="Sign in with the mounted Claude subscription credentials, not an API key.",
    )


class ClaudeCode(HarborClaudeCode):
    options_model = ClaudeCodeOptions
    options: ClaudeCodeOptions

    @override
    async def install(self, environment: BaseEnvironment) -> None:
        if self._version:
            release = BAKED / self._version / "claude"
            result = await self.exec_as_agent(
                environment,
                command=(
                    f"if [ -x {release} ]; then "
                    f'mkdir -p "$HOME/.local/bin" && ln -sf {release} "$HOME/.local/bin/claude" '
                    f'&& "$HOME/.local/bin/claude" --version; fi; true'
                ),
            )
            if self._version in (result.stdout or ""):
                return
        await super().install(environment)

    @override
    def _resolve_auth_env(self) -> dict[str, str]:
        env = super()._resolve_auth_env()
        if self.options.subscription:
            for name in _KEY_ENV:
                env.pop(name, None)
        return env

    @override
    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        if self.options.subscription:
            # Harbor applies the arm's env to every exec as is, past
            # _resolve_auth_env: a key there would win over the sign-in.
            if keys := sorted(k for k in _KEY_ENV if self._extra_env.get(k)):
                raise RuntimeError(f"{', '.join(keys)} set for a subscription arm; remove it from the arm's env")
            await self._link_subscription(environment)
        await super().run(instruction, environment, context)

    async def _link_subscription(self, environment: BaseEnvironment) -> None:
        """Point `$CLAUDE_CONFIG_DIR/.credentials.json` at the mounted copy, or fail."""
        mounted = shlex.quote(f"{claude_auth.GUEST_DIR}/{claude_auth.FILE}")
        config_dir = (self.environment_logs_dir / "sessions").as_posix()
        target = shlex.quote(f"{config_dir}/{claude_auth.FILE}")
        result = await self.exec_as_agent(environment, command=(
            f"if [ -r {mounted} ]; then mkdir -p {shlex.quote(config_dir)} && "
            f"ln -sfn {mounted} {target} && echo linked; fi; true"))
        if "linked" not in (result.stdout or "").splitlines():
            raise RuntimeError(f"no mounted Claude sign-in at {claude_auth.GUEST_DIR}; "
                               "run Claude Code subscription arms through bench/tbench.py")
