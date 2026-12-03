"""Harbor's Claude Code adapter, with its release taken from a tbench-ready image.

Identical to the stock adapter (`--agent claude-code`) in everything it does
during a trial. Only installation differs: when the task image was prepared by
`bench/tbench.py prepare`, the pinned release is already in it under
/opt/tbench/claude/<version>, off PATH so bruh's trials never find a `claude`,
and it is linked into place instead of downloaded. Anywhere else, the stock
installer runs.
"""

from __future__ import annotations

from pathlib import PurePosixPath
from typing import override

from harbor.agents.installed.claude_code import ClaudeCode as HarborClaudeCode
from harbor.environments.base import BaseEnvironment

BAKED = PurePosixPath("/opt/tbench/claude")


class ClaudeCode(HarborClaudeCode):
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
