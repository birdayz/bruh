"""Structured provider selection and explicit declarations in isolated guests."""

import json
import re
import shlex
from typing import TypedDict


class ProviderId(TypedDict):
    type: str
    name: str


PROVIDER_CONFIG_READY = "bruh provider config ready"


def parse_provider(value: str) -> ProviderId:
    """Accept the same exact type/name grammar as bruh, without aliases."""
    if not re.fullmatch(r"[A-Za-z0-9_-]+/[A-Za-z0-9_-]+", value):
        raise ValueError(
            "provider must be type/name, with nonempty ASCII letters, digits, "
            "underscores or hyphens in each component"
        )
    kind, name = value.split("/", 1)
    return {"type": kind, "name": name}


def provider_selector(provider: ProviderId) -> str:
    """The slash spelling is only for CLI arguments and human-readable output."""
    return f"{provider['type']}/{provider['name']}"


def guest_provider_config_command(provider: ProviderId) -> str | None:
    """Create a missing guest config for a named instance using ambient auth.

    Existing JSON or YAML is never read, logged or changed; it must already
    declare the selected pair. Default selections leave configuration alone.
    """
    if provider["name"] == "default":
        return None
    # Keep the omitted kind's built-in default available alongside the new name.
    config = {"version": 1, "providers": {
        provider["type"]: {"default": {}, provider["name"]: {}},
    }}
    text = json.dumps(config, indent=2) + "\n"
    script = (
        "import os\n"
        "from pathlib import Path\n"
        "home = os.environ['HOME']\n"
        "if not home.startswith('/'):\n"
        "    raise ValueError('guest HOME must be absolute')\n"
        "path = Path(home) / '.bruh' / 'config.yaml'\n"
        "if not path.exists() and not path.is_symlink():\n"
        "    path.parent.mkdir(parents=True, exist_ok=True)\n"
        "    try:\n"
        "        with path.open('x') as stream:\n"
        f"            stream.write({text!r})\n"
        "    except FileExistsError:\n"
        "        pass\n"
        f"print({PROVIDER_CONFIG_READY!r})\n"
    )
    return f"python3 -c {shlex.quote(script)}"
