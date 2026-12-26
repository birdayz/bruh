"""Cost units: input-token equivalents at Anthropic's relative prices, shared by tbench.py's report
and compare_arms.py so both price a trial the same way.

What Anthropic charges for a cache read, a cache write (five-minute or one-hour lifetime) and an
output token against one uncached input token. Model-independent across the current line-up, so
"cost units" compare two arms on the same model without anyone pretending to know a price.
Claude Code writes one-hour entries; bruh writes five-minute ones unless its provider sets
`cache_ttl: 1h`. The split is priced, not averaged.
"""

from __future__ import annotations

from typing import Any

COST_WEIGHTS = {"uncached": 1.0, "cache_read": 0.1, "cache_write": 1.25, "cache_write_1h": 2.0, "output": 5.0}


def cost_units(input: float, cache_read: float, cache_write: float, output: float,
               cache_write_1h: float = 0, write_weight: float | None = None) -> float:
    """A trial's cost from its token totals. `input` includes cached and written prompt tokens;
    `cache_write_1h` is the part of `cache_write` written for an hour. `write_weight`, when given,
    prices every written token at that weight instead (compare_arms --write-weight)."""
    long_write = min(cache_write_1h, cache_write)
    uncached = max(input - cache_read - cache_write, 0)
    if write_weight is not None:
        writes = cache_write * write_weight
    else:
        writes = (cache_write - long_write) * COST_WEIGHTS["cache_write"] + long_write * COST_WEIGHTS["cache_write_1h"]
    return (uncached * COST_WEIGHTS["uncached"] + cache_read * COST_WEIGHTS["cache_read"] + writes
            + output * COST_WEIGHTS["output"])


def cache_ttl(result: dict[str, Any]) -> str:
    """The prompt-cache lifetime a bruh trial's config asked for: '1h' when any provider instance
    in its inline config sets cache_ttl: 1h, else Anthropic's default '5m'."""
    config = (((result.get("config") or {}).get("agent") or {}).get("kwargs") or {}).get("config")
    providers = config.get("providers") if isinstance(config, dict) else None
    for instances in (providers or {}).values():
        for settings in (instances or {}).values() if isinstance(instances, dict) else ():
            if isinstance(settings, dict) and settings.get("cache_ttl") == "1h":
                return "1h"
    return "5m"
