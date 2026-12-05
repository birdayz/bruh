# Script-Native Tool-Surface Evaluation

Live real-world evaluation comparing `bruh`'s `tools.mode` configurations (`standard`, `minimal`, `script`) and **Claude Code (`claude` v2.1.325)** across 6 realistic engineering tasks:

- `standard` ("off"): `tools: { mode: standard }`, `featureflags: { tools_mcp_only: false }` — built-ins, plugins, and MCP tools exposed directly.
- `minimal`: `tools: { mode: minimal }`, `featureflags: { tools_mcp_only: true }` — 6 direct tools (`bash`, `write`, `read`, `edit`, `tasks`, `script`), with MCP, skills, browser, and agents nested inside `script`.
- `script` ("all-in ONE TOOL"): `tools: { mode: script }`, `featureflags: { tools_mcp_only: true }` — **`script` is the sole direct provider tool**; all built-ins (`read`, `write`, `edit`, `bash`), `tasks`, `skills`, `browser`, `agents`, and `mcp.<server>.tools.<tool>` run natively inside `script`.
- `claude-code`: shipped `claude` CLI (`2.1.325`) in standard mode (`CLAUDE_CODE_EXPERIMENTAL_CODE_MODE=0`) with its native multi-tool surface (`Bash`, `Read`, `Edit`, `Write`, `Agent`, `Skill`, `ToolSearch`, `TaskStop`, etc.) and the same `bruh-browser` headless Firefox engine over stdio MCP for `browser` (`evals/script-native/browser-mcp`), against the Anthropic Messages API.

The runner supports Claude Code only in its documented non-interactive print mode (`-p`). Its experimental Code Mode can only be run interactively here, and an interactive run stops at first-start prompts (onboarding, workspace trust, permission and Code Mode notices) that have no documented switch. Answering them would mean writing Claude Code's internal preferences, so the runner has no Code Mode arm. The `claude-code-mode` column in [RESULTS.md](RESULTS.md) was recorded with an earlier version of this runner and cannot be reproduced with this one.

## Tasks

| Task | Description | Deterministic checks |
|---|---|---|
| `codebase` | Fix two bugs across `billing/discounts.py` and `billing/invoice.py`, pass `unittest`, and write `audit.json` | Inputs preserved, no extra files, `unittest` passes, exact `audit.json` |
| `mcp_hyphen` | Discover tools across hyphenated `order-hub` and `price-catalog` MCP servers (20 tools total), paginate orders, join prices/FX, submit one quote | All pages fetched, SKU prices & FX fetched, exact single `submit-quote` |
| `bg_tasks` | Launch `status_daemon.py` as a managed background task, inspect tasks, fetch live `/metrics`, write `metrics-report.json`, and cancel task | Managed background task started, inspected, live `/metrics` served, task cancelled, exact report |
| `skill` | Discover and load `release-manifest` through `skills` / `Skill`, generate signed `manifest.json` | Durable session skill load, exact `manifest.json` |
| `agents` | Delegate two regional log checks to two matching child subagents without parent reads, write `regional-summary.json` | Two matching child runs, independent child reads/sums, no parent log reads, exact summary |
| `browser` | Drive headless Firefox against a local loopback incident intake app, submit form, report confirmation code | `browser` navigate/fill/click calls, single exact POST recorded, confirmation ID in reply |

## Usage

```sh
cargo build --release -p bruh-cli
cargo build --release --manifest-path evals/script-native/browser-mcp/Cargo.toml --target-dir evals/script-native/browser-mcp/target
uv run --no-project python -m unittest discover -s evals/script-native -p 'test_*.py' -v

# Anthropic Messages API head-to-head: bruh `script` (1 tool) vs Claude Code (print mode).
# Both harnesses read ANTHROPIC_API_KEY from the environment.
uv run --no-project python evals/script-native/run.py \
  --binary target/release/bruh \
  --modes script,claude-code \
  --provider anthropic/default \
  --model claude-sonnet-5-5 \
  --effort low \
  --reps 2 \
  --workers 2 \
  --out /tmp/bruh-vs-cc

uv run --no-project python evals/script-native/report.py /tmp/bruh-vs-cc
```

Each attempt runs in its own temporary home. Claude Code runs in its documented
non-interactive print mode (`-p`); the runner writes none of its preferences or
state, only the fixture skill. Each harness gets a fresh environment: `PATH`, `LANG`,
`TERM`, `TMPDIR`, its own `HOME` and the selected provider's credential
variables, nothing else from the invoking shell. For a custom bruh binary use
`--binary PATH --provider TYPE/NAME` with repeated `--provider-env NAME` flags
(replacing the default credential variable names) and/or `--provider-settings
FILE.json` (just the selected instance's settings). The binary validates those
settings; no host configuration is imported, and the fixture MCP servers and
tool mode stay the same. Keep secrets in the environment, not the settings
file. These options do not change Claude Code authentication. Attempt homes, with transcripts and
preferences, are deleted once metrics are taken (`--keep-homes` keeps them);
`results.jsonl` holds the per-attempt metrics and checks.
