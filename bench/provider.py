"""Structured provider selection and explicit declarations in isolated guests."""

import json
import os
import re
import shlex
from pathlib import Path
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


def provider_settings(path: Path | None):
    """Read an explicitly supplied instance's settings, not a bruh config file."""
    if path is None:
        return None
    try:
        settings = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        raise ValueError(f"cannot read provider settings as JSON: {path}") from None
    # The CLI treats explicit null settings as an empty object. Keep that
    # distinct from an absent settings file, which may omit the declaration.
    return {} if settings is None else settings


def provider_config(provider: ProviderId, settings=None, *, keep_default=False) -> dict:
    """Only configure this instance; never generate a custom kind's default as a side effect."""
    kind, name = provider["type"], provider["name"]
    if name == "default" and settings is None:
        return {}
    instances = {"default": {}} if keep_default and settings is None else {}
    instances[name] = settings if settings is not None else {}
    return {"providers": {kind: instances}}


# An explicit credential allowlist is not a way to import the operator's home,
# change bruh's/runtime's startup behavior, or inject shell startup commands.
def provider_env_name(name: str) -> str:
    if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name):
        raise ValueError(f"expected an environment variable name, not {name!r}")
    if name.startswith(("BRUH_", "XDG_", "LD_", "DYLD_", "PYTHON", "BASH_")) or name in {
        "HOME", "USERPROFILE", "PATH", "SHELL", "ENV", "IFS", "PWD", "TMPDIR",
    }:
        raise ValueError(f"{name} is reserved for the harness, not a provider variable")
    return name


def add_provider_options(parser, *env_flags):
    parser.add_argument("--provider-env", *env_flags, type=provider_env_name, action="append", metavar="NAME",
                        help="pass this variable from the invoking environment (repeatable, replaces default names)")
    parser.add_argument("--provider-settings", type=Path, metavar="JSON",
                        help="JSON settings for the selected provider instance, not a full bruh config")


def credential_env(get, defaults=(), explicit=None, *, required=True, denied=()):
    """Copy only the selected names, requiring an explicit name to be set."""
    names = defaults if explicit is None else tuple(provider_env_name(name) for name in explicit)
    env = {}
    for i, name in enumerate(names):
        if name in denied:
            raise ValueError(f"{name} is not supported in this suite")
        value = get(name)
        if value:
            env[name] = value
        elif explicit is not None or (i == 0 and required):
            raise ValueError(f"set {name} in the environment")
    return env


def write_config(path: Path, config: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    # Create privately; settings may point at credentials, so other local users
    # should not see the generated files in persistent evaluation directories.
    with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600),
                   "w", encoding="utf-8") as sink:
        os.fchmod(sink.fileno(), 0o600)
        json.dump(config, sink, indent=2)
        sink.write("\n")


def guest_provider_config_command(provider: ProviderId, *, staged=None, keep_default=True) -> str | None:
    """Install config without reading, logging, or replacing any existing config.

    For generated defaults leave a preexisting config to bruh. For explicit
    settings, fail if the staged config cannot be installed.
    """
    config = provider_config(provider, keep_default=keep_default)
    if staged is None and not config:
        return None
    text = json.dumps({"version": 1, **config}, indent=2) + "\n"
    script = (
        "import os\n"
        "from pathlib import Path\n"
        "home = os.environ['HOME']\n"
        "if not home.startswith('/'):\n"
        "    raise ValueError('guest HOME must be absolute')\n"
        "path = Path(home) / '.bruh' / 'config.yaml'\n"
        "path.parent.mkdir(parents=True, exist_ok=True)\n"
    )
    if staged is None:
        script += (
            "try:\n"
            "    with path.open('x') as stream:\n"
            f"        stream.write({text!r})\n"
            "except FileExistsError:\n"
            "    pass\n"
        )
    else:
        script += (
            f"source = Path({staged!r})\n"
            "try:\n"
            "    data = source.read_bytes()\n"
            "    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)\n"
            "    with os.fdopen(fd, 'wb') as stream:\n"
            "        stream.write(data)\n"
            "finally:\n"
            "    source.unlink(missing_ok=True)\n"
        )
    return f"python3 -c {shlex.quote(script + f'print({PROVIDER_CONFIG_READY!r})')}"
