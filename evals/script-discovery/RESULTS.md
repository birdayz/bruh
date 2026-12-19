# Script discovery: results

Recorded December 2026 on subscription providers (`claude-subscription`, `codex`),
10 scenarios, 16 fake MCP servers with 128 tools, the browser and a stub phone.
`base` is `main` before the change (`tools.search`/`tools.describe` returning JSON
handles); the other arms are the prototype steps of the `describe()`/`search()` work.
Means over all runs; pass counts are out of n.

## Final: base vs proto5 (3 reps, 180 runs)

| model | arm | pass | input tokens | steps | failed scripts | discovery calls |
|---|---|---|---|---|---|---|
| claude-haiku-5-5 | base | 30/30 | 43,736 | 5.8 | 0.3 | 2.4 |
| claude-haiku-5-5 | proto5 | 28/30 | 31,753 (−27%) | 4.7 | 0.0 | 1.7 |
| claude-sonnet-5-5 | base | 30/30 | 37,006 | 4.9 | 0.3 | 2.0 |
| claude-sonnet-5-5 | proto5 | 30/30 | 33,304 (−10%) | 4.4 | 0.0 | 1.3 |
| gpt-6.1-sol | base | 30/30 | 28,593 | 5.5 | 0.0 | 2.1 |
| gpt-6.1-sol | proto5 | 30/30 | 24,592 (−14%) | 5.4 | 0.0 | 1.5 |

The two proto5 failures were task reasoning, not discovery: one counted only
invoices with status "overdue" and left out past-due open ones, the other ran the
background script twice. Base failed the same two scenarios the same way in
earlier runs (A/B #1 and #2).

## The climb

| step | change | outcome |
|---|---|---|
| proto1 | `describe`/`search` return compact TypeScript; `mcp.<server>.<tool>` | Sonnet −18% input tokens. GPT +9%: the script tool's description still taught `tools.search`, and GPT used it |
| proto2 | Description and system prompt teach `describe`/`search`; the nested pointer no longer repeats the built-ins the description lists | About 1.7k fewer input tokens per request; Haiku −27% and 20/20 passes vs 18/20 |
| proto3 | Every MCP function name listed in the script tool's description | Fewer discovery calls, input tokens flat, a fixed cost per request in sessions that never use MCP: **rejected** |
| proto5 | proto2 plus enumerable namespaces (`Object.keys(tasks)`, `Object.keys(mcp.notes)`) and `"a" \| "b"` instead of `("a" \| "b") & string` | Final above |

A/B pairs ran close together in time. Two or three reps per cell spot friction
but are not significance tests; per-scenario variance is large (a background
task that a model waits on differently can double a run's tokens).
