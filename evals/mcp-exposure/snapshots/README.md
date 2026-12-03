# MCP exposure comparison — 2026-10-16

Two 72-run batches: two models, six scenarios, both exposure modes, three repetitions. Opus uses high effort; Haiku uses its provider default. Four workers, 600-second per-run timeout. All MCP tools and company data are fake. See the [harness README](../README.md) for isolation, commands, grading and metric definitions.

- **Before:** installed binary from a pre-publication revision. [Provenance](before/provenance.json), [records](before/results.jsonl), [scenario report](before/report.md), [friction](before/friction.txt).
- **After:** the same revision plus the script runtime changes. [Manifest](after/manifest.json), [records](after/results.jsonl), [scenario report](after/report.md), [friction](after/friction.txt).

The baseline predates manifests; its binary identity and known settings are recorded separately. Prompts and generated data are unchanged. Graders were tightened to reject unintended writes, nonzero exits and non-exact requested write text; all baseline sessions were regraded offline and still pass.

An initial candidate attempt was stopped when the provider returned HTTP 429 before any model step. The complete after batch ran after the rate limit cleared. Those blocked attempts remain in the local ignored `results/after` directory and are not mixed into these measurements. All 72 runs in the complete after batch exited successfully without timeouts.

## Correctness

| Model | Before direct | Before script-only | After direct | After script-only |
|---|---:|---:|---:|---:|
| Opus, high | 18/18 | 18/18 | 18/18 | 18/18 |
| Haiku | 18/18 | 18/18 | 16/18 | 18/18 |
| **Total** | **36/36** | **36/36** | **34/36** | **36/36** |

The two after failures are Haiku direct-mode refund counts: **32** and **31**, where ground truth is **33**. Both fetched all four search pages and did not write. Script-only refund counting passed all six before and all six after runs. This small sample shows a failure mode, not a statistically established accuracy advantage.

## Script-only before and after

Arithmetic means across all 18 runs per model:

| Model | Steps, before → after | Prompt tokens, before → after | Output tokens, before → after | Wall time, before → after |
|---|---:|---:|---:|---:|
| Opus, high | 5.44 → 4.17 | 21,187 → 20,232 | 1,058 → 905 | 17.99s → 14.39s |
| Haiku | 6.78 → 4.11 | 27,015 → 20,855 | 1,196 → 969 | 12.62s → 9.23s |

The targeted failed-call categories disappeared:

| Failed top-level script calls | Before | After |
|---|---:|---:|
| Missing import / undefined SDK namespace | 27 | 0 |
| Top-level return rejected | 3 | 0 |
| More than 16 host calls outstanding | 3 | 0 |
| Wrong argument names | 2 | 0 |
| Non-JSON result | 1 | 3 |
| Value-shape assumption | 2 | 1 |
| Expected missing/archived customer error | 6 | 6 |

These count failed calls, not failed scenarios. All script-only scenarios recovered and passed. Four non-targeted scripting errors remain after the changes: three non-JSON results and one value-shape assumption. The stricter JSON result contract was not weakened.

## After: direct versus script-only

Arithmetic means across 18 runs per model and mode, including the two completed incorrect direct answers:

| Model | Mode | Steps | Prompt tokens | Fresh+written tokens | Output tokens | Wall time |
|---|---|---:|---:|---:|---:|---:|
| Opus, high | Direct | 4.06 | 31,388 | 4,526 | 907 | 16.01s |
| Opus, high | Script-only | 4.17 | 20,232 | 4,621 | 905 | 14.39s |
| Haiku | Direct | 3.39 | 29,262 | 6,854 | 1,298 | 9.38s |
| Haiku | Script-only | 4.11 | 20,855 | 5,213 | 969 | 9.23s |

Script-only used **35.5% fewer accumulated prompt tokens for Opus** and **28.7% fewer for Haiku** in this batch. That is token traffic, not a price calculation. Fresh+written input did not improve uniformly: Opus is slightly higher than direct mode, and Haiku increased from its own baseline. Shared prompt caches and different provider/model behavior make cost claims inappropriate here.

Simple tasks still expose discovery overhead. Posting a message takes three steps in script-only mode versus two direct for both models. Haiku email lookup takes four versus three; Opus email lookup now matches direct at three. Complex work often benefits from filtering results inside JS. It is not uniformly faster: Opus escalations have an after median of 27s script-only versus 23s direct.

Direct mode intentionally retains `script`; it is the real legacy configuration, not a forced no-code control. Opus chose script more often in the after direct batch, so runtime improvements can affect both modes. The model's choices and the account's cache/load state differ across batches. Three repetitions, no randomized order and a 24-tool catalog do not support broad causal or production-scale claims.

## Reproduce reports

From this directory's parent (`evals/mcp-exposure`):

```sh
python3 report.py snapshots/before
python3 report.py snapshots/after
```

The curated records contain fictional task answers and compact metrics, not session homes, credentials, auth symlinks or full journals. Friction reports were generated from the local full journals; they are saved here because the compact records do not contain individual failed calls. To repeat the live experiment, use the full command in the harness README with a new output directory.
