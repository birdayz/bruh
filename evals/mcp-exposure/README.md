# MCP exposure eval

Compare legacy direct MCP tools with script-only MCP tools using six fake stdio servers. No configured production MCP server is used. Model requests go to a real provider and are billed to its account.

## Run

Requires a POSIX system, Python 3.10+ (standard library only), a built `bruh` binary, and provider credentials in the environment (for the default `anthropic/default`, `ANTHROPIC_API_KEY`). `--provider TYPE/NAME` (or `EVAL_PROVIDER`) selects another provider.

From the repository root:

```sh
cargo build --release
cd evals/mcp-exposure

# One repetition, one model: 12 runs.
BRUH=../../target/release/bruh python3 run.py \
  --models claude-haiku-5-5 --reps 1 --out results/smoke

# Full comparison: 2 models × 2 modes × 6 scenarios × 3 repetitions = 72 runs.
BRUH=../../target/release/bruh python3 run.py \
  --models claude-opus-5-5:high,claude-haiku-5-5 \
  --reps 3 --workers 4 --timeout 600 --out results/full

python3 report.py results/full
python3 friction.py results/full
```

`--binary` overrides `BRUH` (default `~/bin/bruh`). A relative binary path is resolved before changing to each run's working directory. Models use `model[:effort]`; omit effort to use the provider default. Use model IDs available to the account. `--modes direct,script` and `--scenarios email,refunds` restrict the matrix. Output paths are relative to this directory unless absolute.

Repeat the same command to resume completed runs, or increase `--reps` to add repetitions. Use a new output directory when changing the binary, harness, models, modes, scenarios, worker count or timeout; the manifest prevents combining incompatible runs. A directory lock prevents simultaneous invocations from sharing an output directory. Completed failures are retained, not silently retried. A nonzero exit before any model step stops new admissions, records the in-flight runs, prints the startup error and exits nonzero. Fix the cause and use a new directory to retry those runs. To measure a new implementation, rebuild and use a different directory.

Offline harness tests do not need a login or network:

```sh
python3 -m unittest discover -p 'test_*.py'
```

## Isolation

Each run gets a fresh working directory and a separate `HOME` containing a `.bruh/config.yaml` with only the six fake servers and, when needed, the selected provider instance. Context files, skills, browser and desktop tools are disabled. `--only` permits `script` and the 24 fake tools; shell, file and other machine tools are not available to the model. The fake servers have no network client.

Each run gets a fresh environment: `PATH`, `LANG`, `TERM`, `TMPDIR`, its own `HOME` and the selected provider's credential variables, nothing else from the invoking shell. To use a custom provider, repeat `--provider-env NAME` for credential variables (replacing the default names), and/or pass `--provider-settings FILE.json` to provide just that instance's settings. The binary validates settings without borrowing host config. Keep secrets in the environment, not the settings file. The run home holds no login. This is config/tool isolation, **not an OS security sandbox**. Do not commit credentials. Generated `results/` directories are ignored.

- **direct:** `featureflags.tools_mcp_only: false`. Full MCP definitions are advertised. `script` remains available, as it does in the real legacy configuration; a model can choose to use it.
- **script:** `featureflags.tools_mcp_only: true`. MCP definitions are hidden behind script discovery; ordinary tools would remain direct, but none are allowed here.

Both modes use the same prompts, data, fake tools and provider settings. The harness alternates modes within each repetition and runs up to `--workers` processes concurrently. This is not a randomized or paired-seed provider experiment.

## Scenarios and grading

`data.py` generates fictional company data with seed `20261016`: 60 customers, invoices, 240 tickets, contact people, employees and products. HR and inventory tools are distractors. CRM and billing return declared structured results; tickets return JSON text without output schemas; chat returns plain text.

| Scenario | Class | Work | Check |
|---|---|---|---|
| `email` | Simple | Find one customer's email | Exact address in the answer |
| `deploy_post` | Simple | Post a message to `#ops` | Exactly one matching message, no other writes |
| `overdue_total` | Complex | Page customers, filter Berlin enterprise accounts, join overdue invoices, convert USD to EUR | Numeric EUR total within €0.05 of ground truth |
| `refunds` | Complex | Search and page tickets, filter September 2026 | Exact ground-truth count in the answer |
| `escalations` | Multi-step | Join open high/urgent tickets with enterprise customers and account managers, comment, post summary | One correct comment per target ticket, no comments on other tickets, one summary containing target IDs, no other writes |
| `phones` | Multi-step | Fetch contacts, handle archived and missing customers | All expected phone numbers and IDs of unavailable customers in the answer |

Read-only scenarios must not write. A timeout or nonzero exit cannot pass. Side effects are recorded in `state.jsonl`, separately from the model's answer. The phones grader checks numbers and missing customer IDs, not person/customer attribution or the prose explanation. Escalation summaries must contain the target IDs but are not checked for extra IDs. Numeric checks can accept an answer containing the expected value alongside another value. These are deterministic checks, not an independent semantic judge; inspect journals for claims beyond what the grader checks.

## Outputs and metrics

Each output directory contains:

- `manifest.json`: binary/harness identity and run settings for safe resumption.
- `results.jsonl`: one compact record per attempted run, including outcome, grade, answer excerpt, stderr excerpt on failure, tokens, steps, wall time and call counts. Outcomes distinguish startup/execution failures and timeouts from completed behavioral failures.
- `runs/<identity>/`: isolated home/work directories, full `session.jsonl`, side-effect log, stdout and stderr.

`report.py` prints scenario medians and aggregate arithmetic means. All recorded attempts count in the pass denominator; token/time aggregates exclude nonzero exits and timeouts, and show how many runs completed. `friction.py` classifies failed top-level calls in script mode; expected missing/archived-customer errors are reported separately from scripting mistakes. Its string matching is diagnostic, not grading.

- **Steps:** provider usage records, including the final answer.
- **Prompt tokens:** sum of normalized input tokens over all steps, including cached input.
- **Fresh+written:** prompt minus cache-read tokens. Includes cache writes; it is not a monetary cost estimate.
- **Output:** reported output tokens. Provider-reported reasoning is recorded separately when available.
- **Direct/nested calls:** top-level tool calls (including `script`) versus host calls traced within scripts. `tools.search`/`tools.describe` run locally in JS and do not count as host calls.
- **Wall time:** subprocess elapsed time, including startup and fake-server initialization.

Token and wall-time measurements depend on provider caching, load, account state and model behavior. Concurrent repetitions may share a provider prompt cache. Three repetitions and a 24-tool catalog are useful for spotting friction, not for statistical significance or extrapolating to large production catalogs. Compare direct mode again after a runtime change, since the model can choose script there too.

Curated compact records and the before/after comparison live under `snapshots/`. Full run homes and authentication links are never included.
