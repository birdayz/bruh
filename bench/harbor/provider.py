"""Provider defaults shared by the Harbor adapter and tbench's preflight."""

from bench.provider import credential_env, parse_provider, provider_selector

VENDORS = {"anthropic": "anthropic", "openai": "openai-compat", "moonshot": "kimi-code", "deepseek": "deepseek"}
API_KEY_ENV = {
    "anthropic": ("ANTHROPIC_API_KEY",),
    "openai-compat": ("OPENAI_API_KEY",),
    "kimi-code": ("KIMI_CODE_API_KEY",),
    "deepseek": ("DEEPSEEK_API_KEY",),
}


def selected_provider(model, override):
    if override:
        return parse_provider(override)
    vendor = (model or "").split("/", 1)[0]
    if vendor not in VENDORS:
        raise ValueError(f"unknown model vendor {vendor!r}; set BRUH_PROVIDER=TYPE/NAME explicitly")
    return parse_provider(f"{VENDORS[vendor]}/default")


def credentials(provider, get, explicit, *, has_config):
    defaults = API_KEY_ENV.get(provider["type"], ())
    if not defaults and explicit is None and not has_config:
        raise ValueError(f"{provider_selector(provider)}: opt in with provider_env or config")
    return credential_env(get, defaults, explicit)
