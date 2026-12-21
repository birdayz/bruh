# Edit formats: how should an edit tool address text?

A fast micro-benchmark (no agent loop) comparing seven ways for a model to say
"change this file like so", on 61 realistic edits, with byte-exact grading.

| format | what the model writes | applier (reference behaviour) |
|---|---|---|
| `str_replace` | JSON `{"edits":[{"old","new","replace_all"?}]}` (bruh's `edit`, Anthropic str_replace) | port of `crates/core/src/tools/edit.rs`: exact substring, must be unique unless `replace_all`, all matched against the original, no overlap |
| `apply_patch` | Codex V4A patch (`*** Begin Patch` … `@@ ctx` … ` `/`-`/`+` lines) | port of codex-rs `apply-patch` (openai/codex c97bbfb3): lenient parser, `seek_sequence` (exact → rstrip → trim → Unicode punctuation folded), first match after the cursor, context lines keep original bytes and line endings |
| `udiff` | aider-style unified diff, `@@ ... @@` without line numbers | aider's own code, vendored (`vendor/aider.py`, Aider-AI/aider 5dc9490b): flexible search/replace with relative-indent and blank-line preprocessing, partial hunks; replaces *every* copy of a repeated hunk |
| `search_replace` | aider SEARCH/REPLACE blocks | aider's own code, vendored: whole-line match, first occurrence, missing-leading-whitespace fallback |
| `line_range` | `edit A:B … end_edit` / `insert N` against a numbered view (`N|line`) | line splice, all numbers refer to the original, no overlap, keeps the file's line ending |
| `hashline` | `replace N:hh..M:hh … end`, `insert_after`, `insert_before`, `delete` against a view `N:hh|line` (hh = 2-hex content hash) | as line_range, but every anchor's hash must match the line, else rejected with the real anchors around it (the original oh-my-pi "hashline"; current omp has evolved to a file-hash tag + `PUT/CUT` ops) |
| `whole` | the complete new file | taken verbatim |

Prompts (`formats.py`) use each format's own instructions: Codex's `apply_patch`
section of `gpt_5_2_prompt.md`, aider's `udiff_prompts.py` and
`editblock_prompts.py` reminders, bruh's `edit` tool description. Every applier
is all-or-nothing, and its error message is what the retry round shows.

## Corpus

61 cases (`cases.py`) on 15 fixtures (`fixtures/README.md`): bruh's own Rust, JS,
TSX, Python, YAML, justfile and Markdown, plus requests (Python, 920 lines), cobra
(Go, 2067 lines, tabs), segmentio's Makefile (tabs), Prometheus' Kubernetes
config (YAML with identical blocks), a CRLF `gradlew.bat`, a CRLF copy of a Go
file, a trailing-whitespace copy of a Python file and a German/Japanese locale
file (typographic quotes, en dashes, ellipses, emoji). Categories:
near-duplicate (10: change the 2nd/3rd/4th of identical lines or blocks),
insert (8), delete (7), unicode (7), rename (5, incl. "rename field `from` but not
the other `from`s"), crlf (5), indentation (4), single-line (3), trailing-ws (3),
long-file (3), multi-hunk (2), tabs (2), multi-occurrence (1), block-rewrite (1).
Each case states the exact result; `ops` build the expected file and assert how
often each string occurs, so fixture drift fails the tests.

`test_formats.py` writes the "gold" answer a perfect model would give in every
format (smallest unique context) and checks all 427 apply to exactly the
expected file, plus unit tests of each applier's edge cases.

## Running

    cd evals/edit-formats
    uv run --no-project --with diff-match-patch python -m unittest test_formats
    # one model, all formats, 8 parallel one-shot bruh sessions; resumable
    uv run --no-project --with diff-match-patch python run.py \
        --model codex/default:gpt-6.2-sol:medium --out results/gpt-6.2-sol \
        --home /tmp/edit-formats-home --workers 8
    python3 report.py results/* > RESULTS.md
    # inspect one prompt
    uv run --no-project --with diff-match-patch python run.py --model x:y --out /tmp/x --print-prompt hashline:yaml-third-token

`--home` runs bruh with a HOME that links your provider credentials (`~/.codex`,
`~/.claude*`, `~/.config`, …) but has a minimal config: no MCP servers, so 16
parallel sessions do not start 16 copies of your MCP fleet. Each job is
`bruh -p --plain --prompt-stdin --only read --no-context-files …` in an empty
temp directory; the journal gives the answer, usage and tool calls. Rate limits
(429, codex's intermittent 403) back off globally. Results:
`results/<run>/<format>/<case>.json` (sessions are gitignored).

## Results (2026-12-21)

gpt-6.2-sol (codex, effort medium), claude-sonnet-5-5 (subscription, medium),
deepseek-flash (high). n = 61 per cell; 95% Wilson intervals in RESULTS.md.
"exact" = byte-identical file; "retry" = after feeding the applier's error back once.

| format | gpt-6.2-sol exact / retry | sonnet-5.5 exact / retry | deepseek-flash exact / retry | median output tok (gpt / sonnet / ds) | input vs raw view |
|---|---|---|---|---|---|
| str_replace | **100% / 100%** | **100% / 100%** | **97% / 97%** | 52 / 112 / 168 | 1.00 |
| apply_patch | 97% / 98% | 93% / 97% | 93% / 93% | 117 / 153 / 265 | 1.05 |
| udiff | 97% / 97% | 95% / 97% | 92% / 92% | 136 / 157 / 361 | 1.04 |
| search_replace | 97% / 98% | 84% / 93% | 90% / 92% | 84 / 134 / 218 | 1.05 |
| line_range | **100% / 100%** | 93% / 93% | 85% / 85% | 31 / 47 / 108 | 1.12 chars, 1.13–1.18 tokens |
| hashline | 98% / 98% | 90% / 93% | 93% / 97% | 33 / 47 / 119 | 1.19 chars, 1.29–1.32 tokens |
| whole | 87% / 87% | 87% (95% loose) | 90% (97% loose) | 2426 / 3908 / 2686 | 1.00 |

What the failures were:

- **Silent wrong content dominates; rejections are rare and the retry fixes them.**
  Of all first answers the appliers rejected, the one feedback round fixed 2/2
  (gpt), 11/12 (sonnet), 3/3 (deepseek). The failures that stay are answers that
  applied cleanly but changed the wrong thing or more than asked: 5 (gpt), 15
  (sonnet), 27 (deepseek) outside `whole`. Two cases (a long Rust `format!` line and
  a long Python `raise`) account for 6 (gpt), 12 (sonnet) and 9 (deepseek) of all
  failures, across formats, because the model re-wraps the long line it touches: that is model behaviour, not addressing.
- **str_replace never missed or hit the wrong copy.** Zero `no_match`/`ambiguous`
  for all three models, including the 10 near-duplicate cases, CRLF and
  trailing-whitespace traps.
- **aider SEARCH/REPLACE loses Sonnet** (84%): 7 of its 10 failures are `no_match`
  because Sonnet writes substring SEARCH text (`"requires at least %d arg(s)…"`,
  `ThreadPoolExecutor(args.workers)`), which aider's whole-line matcher rejects.
  The same answers would succeed under str_replace's substring semantics.
- **apply_patch's first-match-after-cursor** picked `merge_hooks` instead of
  `merge_setting` when the model's context was not unique (deepseek); Codex's
  own model rarely trips it (97%, the one `no_match` was retried successfully).
  No measurable advantage for gpt-6.2-sol over str_replace in this setting.
- **Line numbers are excellent for gpt-6.2-sol (100%) and the weakest format for
  deepseek-flash (85%: off-by-one ranges that drop or duplicate a line, which
  apply silently).** Hashline turns exactly those into `anchor_mismatch` errors
  that the retry fixes (deepseek 93% → 97%), i.e. the hash buys safety, not
  first-shot accuracy. Neither beats str_replace for any model here, and the
  annotated view costs +12–19% characters (+13–32% tokens) on every read.
- **Whole-file rewrite** is the least accurate (87–90% exact) at 20–80× the output
  tokens; it drops CRLF (0–1/5 exact on CRLF cases for sonnet/deepseek) and
  accidentally "fixes" neighbouring lines.
- Sonnet occasionally ignored "do not call tools" (14 answers with a `read` call
  first, still graded) and once wrote a tool call as text, which Anthropic ends
  with `stop_reason: tool_use` and no tool block; bruh then fails the turn.

Caveat: one-shot, the file fully visible and fresh. The agent loop adds stale
views (line numbers drift after the first edit; hashes catch that, str_replace is
immune), partial reads, and the model's choice of tool, which is where the
hill-climb saw `write()` fallbacks. n = 61 per cell, so differences under ~8 points
are within noise; only `whole` and sonnet's `search_replace` are clearly worse.

## Recommendation for bruh's `edit`

1. **Keep exact substring replacement as the one addressing scheme.** It is
   best or tied-best for all three models, cheapest in input, fails loudly
   (never ambiguously), and is immune to stale views. Do not switch to line
   numbers or hashes; the gain they promise for weaker models did not show up
   (deepseek-flash is *worse* with line numbers, merely equal with hashes).
2. **Accept other shapes behind the same `edit()`, translated to substring
   edits, so a model's habit never forces a `write()`:**
   - `edit(path, patchText)` / `edit({patch})` with a V4A `*** Begin Patch` body
     for Codex models: parse with the codex grammar, but resolve each hunk's
     old lines as a *unique* match (with codex's rstrip/trim/punctuation
     fallbacks) instead of first-after-cursor, and report ambiguity like `old`
     does. Costs ~250 lines in core; worth it for the trained prior, not for
     accuracy (97% vs 100% here).
   - SEARCH/REPLACE blocks as substring `old/new` pairs (never aider's
     whole-line rule, which is what sank Sonnet).
3. **Invest in success feedback, not addressing.** The residual errors apply
   cleanly and are wrong; only the result can show that. PR #32's context lines
   on success (the changed region with a few lines around it) are the lever
   for the wrong-copy / over-edit class. Keep the miss feedback too: it fixed
   16 of 17 rejected answers here.
4. Small hardening the data supports: normalize CRLF in `old`/`new` when the
   file is CRLF (whole-file and diff writers lose it), and steer away from
   `write()` for existing files (it is the least accurate and by far the most
   expensive way to edit).
