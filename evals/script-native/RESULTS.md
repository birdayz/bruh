# Script-Native Evaluation Results

**The bruh arm of these recorded results used a Claude subscription through an earlier build, not an API key.**

## 1. Direct First-Party Anthropic Head-to-Head: `bruh` (`script` — 1 tool) vs `Claude Code` (Standard & Code Mode)

- **When and with what**: recorded in November 2026 with an earlier, unreleased build of bruh. That build reached the Messages API through a Claude subscription instead of an API key, and its system prompt differed slightly from this release. The numbers have not been re-run on the release build; treat them as indicative.
- **Model & backend**: Anthropic Messages API · **`claude-sonnet-5-5` (Claude Sonnet 5.5)** · `effort: low` — all three harnesses calling `api.anthropic.com` directly, token counts taken straight from Anthropic API usage records across both root and subagent sessions.
- **Harnesses**:
  - `bruh` (`tools.mode: script`): **1 advertised tool (`script`)**; all file reads/edits/writes, shell commands, background tasks, skills, subagents, headless Firefox, and MCP servers (`mcp['order-hub'].tools['list-orders']`, etc.) invoked as TypeScript inside `script`.
  - `claude-code-mode` (`Claude Code 2.1.325`, `CLAUDE_CODE_EXPERIMENTAL_CODE_MODE=1`): interactive PTY session with real **Code Mode** active (`REPL` + `Poll`, JS prelude `edit`/`write`/`file`/`$`, inline TypeScript `interface Tools`, `searchTools`/`describeTool`). Every run verified `replMode: true` and `REPL` tool usage (`checks.code_mode_active == true`).
  - `claude-code` (`Claude Code 2.1.325`, `CLAUDE_CODE_EXPERIMENTAL_CODE_MODE=0`): standard multi-tool mode (`Bash`, `Read`, `Edit`, `Write`, `Agent`, `Skill`, `ToolSearch`, `TaskStop`, etc.).
  - Both Claude Code modes used the exact same `order-hub`/`price-catalog` MCP servers and `browser-mcp` wrapping the identical `bruh-browser` headless Firefox engine.
- **Workload**: 6 tasks × 2 repetitions × 3 modes = 36 root runs (+ 12 subagent runs) = **48 live first-party Anthropic agent sessions**.

| Metric | `bruh` (`script` — 1 tool) | `claude-code` (standard) | `claude-code-mode` (`REPL`) | `script` vs `claude-code-mode` | `script` vs `claude-code` |
|---|---:|---:|---:|---:|---:|
| **Passes** | **12/12** | **12/12** | **12/12** | Equal (100%) | Equal (100%) |
| **Total provider steps** | **54** | 61 | 61 | **−11.5%** | **−11.5%** |
| **Root / child steps** | **45** / 9 | 51 / 10 | 53 / 8 | **−15.1% root** | **−11.8% root** |
| **Total prompt tokens (incl. cached)** | **310,005** | 1,326,657 | 1,663,795 | **−81.4% (5.4× lower)** | **−76.6% (4.3× lower)** |
| **Median prompt tokens / task** | **25,551** | 98,338 | 140,440 | **−81.8% (5.5× lower)** | **−74.0% (3.8× lower)** |
| **Fresh + cache-write prompt tokens** | **65,507** | 200,517 | 288,533 | **−77.3% (4.4× lower)** | **−67.3% (3.1× lower)** |
| **Output tokens** | **9,809** | 10,172 | 11,591 | **−15.4%** | **−3.6%** |
| **Direct / nested tool calls** | **38** / 73 | 53 / 0 | 56 / 85 | **−32.1% outer calls** | **−28.3% outer calls** |
| **Median wall time (s)** | **8.38s** | 9.04s | 11.69s | **−28.3% faster** | **−7.3% faster** |
| **Summed attempt wall time (s)** | **102.78s** | 107.57s | 144.86s | **−29.0% faster** | **−4.5% faster** |

### Per-Task Breakdown (Anthropic Messages API · `claude-sonnet-5-5` · `effort: low`)

| Task | `bruh` (`script`, 1 tool) pass · med steps · med prompt · med wall | `claude-code` (standard) pass · med steps · med prompt · med wall | `claude-code-mode` (`REPL`) pass · med steps · med prompt · med wall |
|---|---:|---:|---:|
| `codebase` | **2/2** · 4.0 · **24,926** · 9.8s | **2/2** · 3.0 · 65,196 · **9.3s** | **2/2** · 3.0 · 80,476 · 11.6s |
| `mcp_hyphen` | **2/2** · 5.0 · **33,130** · **8.3s** | **2/2** · 6.0 · 131,148 · 9.2s | **2/2** · **4.5** · 141,380 · 10.8s |
| `bg_tasks` | **2/2** · **2.0** · **9,524** · **4.7s** | **2/2** · 4.0 · 88,863 · 7.4s | **2/2** · 6.0 · 160,716 · 15.2s |
| `skill` | **2/2** · 4.5 · **23,729** · 8.7s | **2/2** · **3.0** · 61,401 · **5.8s** | **2/2** · 3.5 · 96,444 · 8.9s |
| `agents` | **2/2** · **7.5** · **36,176** · **8.0s** | **2/2** · 10.0 · 200,874 · 8.9s | **2/2** · 9.0 · 212,442 · 11.6s |
| `browser` | **2/2** · **4.0** · **27,517** · **12.0s** | **2/2** · 4.5 · 115,846 · 13.1s | **2/2** · 4.5 · 140,440 · 14.3s |

### Why `claude-code-mode` Used 5.4× More Prompt Tokens (and 25% More Than Standard `claude-code`)

1. **Step-1 prompt overhead**:
   - `bruh` (`script` — 1 tool): **~4,382–4,503 input tokens** on step 1 (and **~4,785 tokens** on child subagent step 1).
   - `claude-code` (standard): **~17,804–17,927 input tokens** on step 1 (**4.0× larger**), and **13,758 tokens** per child subagent step.
   - `claude-code-mode` (`REPL`): **~21,838–25,133 input tokens** on step 1 (**5.0×–5.7× larger** than `bruh`), and **19,576 tokens** per child subagent step, because Code Mode layers its long `REPL` tutorial prompt, preload helper docs, and inline TypeScript `interface Tools { ... }` `.d.ts` declarations on top of Claude Code's ~18k system prompt.
2. **Detached REPL + `Poll({})` round-trips vs in-turn `await`**:
   - In `bruh`, `await bash.bg(...)`, `await tasks.status(...)`, `await tasks.cancel(...)`, and `await Promise.all([agents.spawn(...), agents.spawn(...)])` settle inside a single `script` call (`bg_tasks` finished in **1 `script` call / 2 steps / 9,524 tokens / 4.7s**).
   - In `claude-code-mode`, `REPL` detaches evaluations (`(dispatched #N)`) once inner promises exceed its brief synchronous window, forcing extra **`Poll({})`** provider steps (`agents`, `bg_tasks`, and `mcp_hyphen` all incurred `Poll({})` steps), each re-billing the 22k–35k prompt context.

### Short-Session Dominance vs Long-Session Amortization (model, not measured)

This section extrapolates from a simple cost model; none of its long-session figures were measured. Because the runs above are isolated short sessions (median 2–10 steps per task), static step-1 prompt sizes (`~22.5k` in `claude-code-mode`, `~17.9k` in `claude-code`, `~4.5k` in `bruh`) and repeated cold cache writes dominate the `5.4×` headline ratio. In a single continuous session of $N$ steps with per-step history growth $g$, cumulative input tokens follow $B_{\text{write}} + (N-1)B_{\text{cached}} + \frac{N(N-1)}{2}g$:

- **What amortizes (modelled)**: Cold cache-write cost happens once per TTL, and the static base-prompt ratio would shrink from `~4–5×` at 4 steps toward `~1.15–1.3×` past 50–80 steps. Past ~10–12 steps in one session, `claude-code-mode`'s smaller in-JS intermediate growth $g$ overtakes its `+4.6k` larger system prompt and beats standard `claude-code` (`claude-code-mode / bruh` converges toward `~1.5–1.8×` vs `~2.3–2.6×` for standard `claude-code`).
- **What does not amortize**: Subtracting step-1 base prompts from every step ($\sum (I_t - I_1)$) across all 36 runs still leaves **`~66k`** billed history tokens for `bruh` (`script`) vs **`~277k`** for `claude-code` (`4.2×`) and **`~316k`** for `claude-code-mode` (`4.8×`), due to (1) extra `Poll({})` round-trips that re-bill the entire accumulated history, (2) mid-session `ToolSearch` / `describeTool` JSON schema dumps retained in history, and (3) child subagents starting fresh short-lived contexts (`19.6k`/step in `claude-code-mode` and `13.8k`/step in `claude-code` vs `4.8k`/step in `bruh`).

