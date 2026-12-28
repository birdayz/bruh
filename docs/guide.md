# bruh guide

Detailed usage and behaviour. The [README](../README.md) has the overview and quick start.

```
crates/core       the harness: items, provider trait, tool trait, event stream, the loop
crates/goal       native goal plugin: commands, durable state, structured stop checks
crates/anthropic  provider: Anthropic Messages API, using an Anthropic API key
crates/kimi-code  provider: Kimi Code, using a subscription-backed Console key
crates/google-ai  provider: Gemini, on a Google AI Ultra plan or with a Gemini API key
crates/openai-compat  provider: OpenAI-compatible Chat Completions, including Ollama
crates/cli        frontend: argument parsing, terminal UI, stdout, daemon wiring
crates/tui        the terminal UI
crates/web        the web server and the embedded UI
crates/script     the script tool: Oxc and QuickJS
crates/browser    Firefox over WebDriver BiDi, live view
crates/secrets    vault providers, handles, approval
crates/deepseek   provider: DeepSeek
crates/review     code review: plan, validate, merge, verify, render, post (see Code review)
skills/bruh-code-review  the skill that tells an agent how to call it
```

## License and notices

Bruh's original code is [MIT licensed](../LICENSE). Third-party code and assets
retain their own terms in [THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md).
`bruh licenses` prints the complete embedded notices without configuration or
network access; the web UI also serves `/licenses/third-party-notices.txt`.
Provider service terms are separate from the license to Bruh's own code. See [release preparation](releasing.md).

## Design

Five things, and the loop is 40 lines of the five.

- **`Item`** — the neutral conversation model. Message, Reasoning, ToolCall,
  ToolResult. Everything that crosses a boundary is a list of these. Only a
  provider crate is allowed to know what a vendor calls things.
- **`Provider`** — takes items, returns items. Streams display deltas out
  through the event channel while it works; the return value is the truth.
- **`Tool`** — everything the model can do to the machine. Core provides read,
  write, edit, bash, and tasks; interface crates add browser and desktop. Search
  is `bash` running ripgrep.
- **`Event`** — how a running turn talks to whatever is displaying it. The core
  never prints. Swapping the stdout renderer for ratatui touches nothing else.
- **`SessionStore` / `SessionWriter`** — core knows only the storage contracts and
  neutral data. All codecs, file I/O, SQLite, recovery and migration live in the
  storage crate. Both local backends keep version-3 JSONL journals under
  `~/.bruh/sessions/`. The default **experimental** `sqlite-jsonl` backend indexes
  them and keeps mutable metadata in `~/.bruh/state.sqlite`. The `jsonl` backend
  scans their headers without a metadata database.

## Auth

Every provider uses a credential its vendor issues for third-party use.

- **Anthropic** (the default, `anthropic/default`): create an API key in the
  [Anthropic Console] and set `ANTHROPIC_API_KEY`, or set `api_key` on a
  configured instance. `ANTHROPIC_BASE_URL` or `base_url` points it at another
  origin, such as a gateway.
- **Kimi Code:** create a revocable key in the [Kimi Code Console], then set
  `KIMI_CODE_API_KEY`. This is a Kimi Code key whose requests spend the same
  subscription quota as Kimi's clients, not a pay-per-token Open Platform key.
  Installing Kimi Code CLI is not required. `kimi-code` defaults to the global
  `https://api.kimi.ai/coding/v1`; set `KIMI_CODE_BASE_URL` to
  `https://api.kimi.com/coding/v1` for a mainland-China account.
- **Google AI** (`google-ai-ultra`, `gemini`): `bruh providers
  google-ai-ultra/default login` signs in to a Google AI Ultra plan; the `gemini`
  type uses `GEMINI_API_KEY`. See [crates/google-ai](../crates/google-ai/README.md).
- **OpenAI-compatible** (`openai-compat`): `OPENAI_API_KEY`, `OPENAI_BASE_URL`
  and `OPENAI_MODEL`, or the same settings on a configured instance.

[Anthropic Console]: https://console.anthropic.com/settings/keys
[Kimi Code Console]: https://www.kimi.ai/code/console

## Use

From source, the `go run` equivalent — `--` separates cargo's flags from ours,
and `-q` keeps cargo's build chatter out of the terminal UI:

```
cargo run -q -p bruh-cli --bin bruh --                             # interactive TUI
cargo run -q -p bruh-cli --bin bruh -- --plain -p "fix the parser bug"
```

Or build it once:

```
cargo build --release
./target/release/bruh                       # read turns from stdin
./target/release/bruh -p "fix the parser bug"  # one turn, then exit
./target/release/bruh --think ...           # show reasoning summaries
./target/release/bruh --resume s.jsonl ...  # continue a session
./target/release/bruh --provider anthropic/work -p "fix it"                    # a named Anthropic instance
./target/release/bruh --provider kimi-code/default -p "fix it"                 # Kimi subscription
./target/release/bruh --provider openai-compat/default -m qwen3.8:27b -p "fix it" # local Ollama
```

### Full-screen terminal

Run `bruh --fullscreen` for a scrollable transcript in the alternate screen.
The usual inline terminal remains the default. The flag also works with
`--attach` and `--resume`; it does not change one-shot or plain output.

Press **Ctrl-G** or type `:panel` to show the session's live progress beside
the conversation. Scroll it with Alt-↑/↓ or the wheel over the panel. In a
narrow window it opens over the conversation; Esc closes it. Ctrl-T opens the
agent tree, Ctrl-B shows background tasks, and Ctrl-N opens the browser.
Inside the browser Ctrl-G hands control back to the agent. If the panel is
empty, ask the agent to “track progress in the session panel.” Terminal
sessions do not ask agents to publish sections automatically.

Drag to copy via OSC 52, or press Alt-M to use your terminal's own selection.
Colours follow the terminal: light backgrounds, 256 or 16 colours and
`NO_COLOR` are detected. `tui.theme` and `tui.colors` in the config, or
`BRUH_THEME=dark|light` and `BRUH_COLORS=truecolor|256|16|none` for one run,
override ([full-screen colours](specs/config.md#full-screen-colours)).
Press F1 for the key map. The renderer is experimental: for sign-in, secrets,
dictation or the full script call log, use inline. See the [renderer guide](../crates/tui-fullscreen-tachyonfx/README.md)
for the remaining differences and scrollback options.

For an embedded, ChatGPT-style browser UI, run:

```sh
bruh web --listen 127.0.0.1:7777 --cwd /your/workspace
```

Open the printed URL and enter the key from `~/.bruh/web-token`. The binary
includes the complete React / Vercel AI Elements UI: streamed Markdown, saved
chats, image and file uploads, tool activity, model settings, and measured context
usage. No Node runtime or separate client installation is needed.
See [web setup, Tailscale access, and verification](web.md).

To keep conversations running when a terminal disconnects, start a daemon and
attach explicitly:

```sh
bruh daemon                                # owner-only Unix socket; no TCP listener
bruh --attach                              # new conversation in this directory
bruh --attach --resume "$HOME/.bruh/sessions/web-<id>.jsonl"
bruh daemon --web                          # also serve the browser on 127.0.0.1:7777
```

`--http` also enables HTTP, as does `--listen <IP:port>`; `bruh web` keeps its
browser-first behavior. `--socket <path>` selects the socket on the server and
attached client. Ordinary `bruh` remains in-process. Attached terminals and
browsers use the same typed Protobuf `BruhService` and `Watch` stream, with no
second protocol or exact-build handshake. A signal or terminal loss detaches
without stopping daemon work; normal Quit stops the current turn before
detaching. Tools use the daemon's environment, not the attaching shell's.
Automatic terminal reconnect and several host controls are not yet available;
see [daemon behavior and limits](specs/daemon.md).

`openai-compat` defaults to Ollama at `http://127.0.0.1:11434/v1`. Set
`OPENAI_BASE_URL`, `OPENAI_API_KEY`, and `OPENAI_MODEL` for another compatible
server. The API key is optional.

Transient model-request failures are retried by core, with five retries after the
initial attempt and 200ms exponential base delay with +/-10% jitter by default.
Explicit user retry settings take precedence. Partial text/reasoning may remain
visible from a failed sampling attempt; retry notices mark the boundary, and only
a successful response enters history or executes tools. Committed Items/tool
activity and measured terminal failures still prevent replay. Eligible providers
may offer one visible fallback stage after the primary budget is exhausted.
Cancellation cancels the request/backoff, never starts another attempt.
Configure this in `~/.bruh/config.yaml` (CLI/TUI and web):

```yaml
retry:
  max_retries: 5         # additional attempts; 0 disables retries, maximum 100
  initial_backoff_ms: 200
  max_backoff_ms: 30000  # local exponential cap; maximum 300000
```

Compaction uses one summary request by default, preserving the conversation's
system prompt, tools and history prefix for provider cache reuse. Cache hits are
provider-controlled; generation still takes time. Select the engine in config:

```yaml
compaction:
  engine: default          # one request; chunked is the explicit bounded alternative
  structured_output: false # optional strict JSON summary (Anthropic/OpenAI-compatible)
  # When automatic compaction runs: one of
  #   trigger_percent: 80      (of the model's max input; the default)
  #   trigger_tokens: 366000   (measured input tokens, at most 90% of the window)
  trigger_percent: 80
  overrides:               # optional; model entries beat provider entries
    - provider: {type: claude-subscription}
      trigger_tokens: 366000
    - provider: {type: claude-subscription}
      model: claude-haiku-5-5
      trigger_percent: 70
      prompt: checkpoint   # strategy settings may be overridden per provider/model too
  # Strategies (defaults shown; all optional):
  prompt: default          # or checkpoint: requirements, verified state, knowledge, dead ends, next
  summary_chars: 12000     # the summary length asked for (at most 24000)
  tail_items: 32           # recent history kept verbatim after the checkpoint
  tail_bytes: 32768
  file_ledger: false       # list the files read/modified through the file tools
  reattach_bytes: 0        # attach current content of recently modified files (0: off)
  reattach_file_bytes: 12288
  transcript: false        # write the replaced history to the scratchpad and point to it
  mask: false              # preview old tool results first; summarize only if that frees too little
  mask_min_freed_percent: 30
```

Both engines preserve the latest instruction/recent exchanges and only replace
history after a valid complete summary. A failed default request never silently
switches engines. Structured output is opt-in because a new response schema can
change prompt-cache behavior.

The TypeScript `script` tool checks source size and complexity before parsing.
Scripts can also run child processes with Node's `node:child_process`
(`exec`, `execFile`, `execSync`, `execFileSync`) and `node:util` `promisify`;
each call is admitted and gated as the agent's `bash`. Configure its time and
source budgets in `~/.bruh/config.yaml` (shown with defaults):

```yaml
script:
  wall_time_ms: 600000     # whole script, including builds it waits for
  cpu_time_ms: 5000        # interpreter-active time; waits do not count
  result_bytes: 32768      # model-facing result; the rest is saved to a file
  max_calls: 100000        # host calls per script; a runaway-loop backstop
  source:
    bytes: 262144          # UTF-8 bytes, including whitespace
    characters: 262144     # non-whitespace characters
    lexical_units: 32768   # conservative units, not JavaScript tokens
    delimiter_depth: 256   # nested parentheses, brackets and braces
```

All values must be positive integers; omitted fields use the defaults.
Literal and comment contents also count toward these conservative checks.
Raising limits permits more compiler work; the interpreter runs in-process, not
in an OS sandbox. Other execution limits (heap, output and outstanding calls) are fixed;
see `crates/script/README.md`. Install the updated
binary and restart existing processes once to pick up this configuration support;
a running older binary does not acquire new code through config reloads.

Compaction settings, retry policy and script time and source limits reload
through the shared [component runtime](specs/configuration.md); the palette and
scrollback settings apply to the next terminal you start. Each operation
keeps the instance and settings it started with; replacements apply to new
operations. Invalid edits or failed construction keep the last working state.
Unrelated edits do not reset compaction checkpoints. Startup-only sections report when a restart is required.

Providers have a type and an instance name. Configure multiple accounts under
their type and select an exact instance with `--provider type/name`, the TUI
picker, or the web model selector:

```yaml
providers:
  anthropic:
    personal:
      api_key: sk-ant-...   # or omit and set ANTHROPIC_API_KEY
    work:
      api_key: sk-ant-...
      base_url: https://gateway.example/anthropic
selection:
  provider: {type: anthropic, name: personal}
  model: claude-sonnet-4-6
```

Provider references in config, sessions, agent settings and APIs are structured
`{type, name}` objects; `type/name` is only the CLI/display spelling. Omitted
types retain their `default` instance; defining a type replaces it with exactly
the named entries, and an empty map disables it. There is no implicit first
account or bare-type alias. This breaks older flat provider settings and saved
provider strings; update them to the new shape. See [configuration](specs/config.md#named-provider-instances)
for the full contract. Automatic account fallback is not implemented yet.

For subscription quota, open Ctrl-P and press `u`; press `r` to refresh,
Esc/`u` to return, or `q` to close. Kimi Code reports
its allowances when existing credentials permit the read. Bars and
percentages show remaining allowance; unavailable readings and stale data stay
explicit. Quota is advisory, never changes model selection, and does not poll
automatically. The
[web UI](web.md#using-the-ui) offers the same data in its model popover.

User and Bruh turns have full-width background colors, chosen from separate
pools to avoid similar shades in adjacent blocks. Customize them in
`~/.bruh/config.yaml` (these are the defaults):

```yaml
palette:
  turns:
    user: ['#24283b', '#183933', '#3d2436']
    bruh: ['#141827', '#122316', '#2c181e']
```

Each human turn rotates the preferred starting point in both pools, skipping
colors too similar to the neighboring block. If all candidates are similar, the
most distinct available color wins. Tools and provider rounds keep the same Bruh
color. Use a single color for a constant background, or `[]` to disable shading
for that role. Omitted pools keep their defaults. Changes apply to the next human
turn; resize/redraw preserves colors already shown.

`--provider`, `--model`, `--effort`, `--storage`, `--session`, `--no-session`.

```sh
bruh                         # default: sqlite-jsonl, indexed catalog + persistent names
bruh --storage sqlite-jsonl   # explicit default (experimental)
bruh --storage jsonl          # journals only, no metadata database
```

Both backends use the same current journal format and writer locks. Resume any
current journal with either backend; the printed resume command keeps your choice.
`--no-session` disables persistence regardless of backend. JSONL mode never touches
an existing metadata database: SQLite names are preserved but not shown there.
Explicit external journals are remembered only for that JSONL process; SQLite
registers their paths durably.

Resuming restores the model's history and renders that same projected history into
TUI scrollback before accepting another prompt. It does not append duplicate
records to the session. Ctrl-S opens a session table with names, recent activity,
project/model metadata, and a current-session marker. It shares the blue headings
and highlighted selection used by Ctrl-P and Ctrl-M. PgUp/PgDn page through it
and `r` refreshes out-of-band file changes. SQLite pages use indexes; JSONL pages
scan headers. With `sqlite-jsonl`, `:name <text>` assigns a manual name, `:name`
shows it, and `:name -` clears it. JSONL mode explicitly refuses name changes. Names live in SQLite, so
back up the database as well as the journals (use SQLite's backup API for a live
database, not a copy of only `state.sqlite`). No model generates names.

`:goal <text>` sets a session goal immediately and starts working. Goal changes
and clears also apply while busy, without queued chat messages or interrupted
tools; the next model request receives the updated goal. Before stopping, a private
same-model check decides whether the goal is achieved, needs more work, or is
blocked. It allows up to five automatic continuations, then pauses for you.
The TUI status bar shows only a short label such as `goal working` or
`goal completed`, never the goal text; no goal adds nothing to the bar. Each
accepted check also gets a distinct outcome line in chat, including its explanation.
`:goal` shows status, `:goal clear` removes it, and `:goal resume` resumes a paused
goal with a fresh limit. Goals survive compaction and session storage, but opening
a saved session never starts autonomous work. Checks require strict JSON Schema
support (currently Anthropic and OpenAI-compatible routes); unsupported routes pause
explicitly rather than claiming success. See [the goal contract](specs/goal.md).

Ctrl-K shows available and loaded skills. Load one with `:skill <name> [task]`,
and stop using it with `:skill unload <name>`. Bruh finds `~/.claude/skills` and
project `.claude/skills` automatically, alongside personal `~/.bruh/skills` and
`~/.agents/skills`. `--project-skills` enables project `.bruh/skills` and
`.agents/skills`; `--skills-dir <folder>` adds another folder. `--no-skills`
disables the plugin. Each skill lives in `<name>/SKILL.md`; YAML metadata is optional.
New, changed, and deleted files appear automatically, including while Ctrl-S is
open. Enter shows a skill's full description and file path. Instructions already
loaded into a chat remain available after compaction and resume, even if their
files are deleted; load a skill again to use its changed instructions.

The SQLite backend is experimental: formats and APIs may change. Multiple local processes
can share the metadata database, but SQLite serializes their brief write
transactions—even for different rows. Each journal has a separate writer lease.
Do not share this database over a network filesystem.

The named-instance change also breaks saved bare-provider identities. Old
journals and SQLite catalogs containing them are rejected without guessing an
account; no identity-aware migration is provided. The converter below changes
journal codec versions, not provider identities.

Historical journals are not read or converted during normal startup. Stop old
bruh processes, back up your data, then run the offline one-shot converter:

```sh
bruh storage migrate                          # default: convert without a database
bruh --storage sqlite-jsonl storage migrate    # also register in SQLite; include external paths
bruh storage migrate /path/session.jsonl       # selected files only
```

Conversion retains an exact `<journal>.v1.bak` or `<journal>.v2.bak`, installs a version-3 journal at the
same path, and preserves catalog names. The selected backend controls catalog
registration; JSONL migration never opens SQLite. It is safe to rerun after interruption;
conflicting backups are never overwritten. Unsupported/corrupt files are reported
and left unchanged; any failure gives a nonzero exit status. No provider, browser,
or agent is initialized for this command.

Owned Firefox profiles live under `~/.bruh/browser/firefox/`. Run
`:browser-profile` once and select your Firefox profile. Each newly opened
browser then gets a **fresh private snapshot of that profile's current state**
(`default-session-<unix-seconds>-<pid>-<random>`), so login refreshes are picked up
without repeating the command. Selection authorizes future copies of cookies,
saved logins and localStorage across sites. Bruh never writes back to your Firefox
profile; its changes are discarded on close, and existing browsers stay independent.
`:browser-profile <name-or-path>` selects directly; `:browser-profile --unlink`
stops future source access and returns to the original static import. Older,
unlinked bases remain static until you explicitly select a source.
Startup and browser launches garbage-collect abandoned clones. Old PID-only
fallback profiles get a seven-day grace period; active profiles and the base
are never deleted just because they are old.
`--browser-profile` / `BRUH_FIREFOX_PROFILE` select a different base to clone.
Startup moves inactive legacy `firefox` / `firefox-<pid>` directories there
without overwriting existing profiles. Live profiles and conflicts stay in place
with a diagnostic. Explicit profile overrides opt out; screenshots and session
files keep their existing locations.

Close/reopen bruh's browser to take a fresh snapshot of the selected profile;
already-open browsers do not resync. A frozen import can lose authentication even
before its cookies expire. Live profile copying is best-effort; closing ordinary
Firefox cleanly first is the reliable way to flush unsaved state. A dedicated
Firefox profile can limit which accounts are copied. These local commands do not
transfer credentials to remote computers.

Sites may refuse sign-in in an automated browser. Google does, with **“This
browser or app may not be secure”**. bruh reports such a refusal and does not
work around it; use the service's supported OAuth or API integration instead.

At startup bruh loads `~/.bruh/AGENTS.md`, then one context file from each
ancestor of the working directory, broadest first. Per directory the precedence
is `AGENTS.override.md`, `AGENTS.md`, then `CLAUDE.md`. The TUI lists the files
it loaded. Use `--no-context-files` to disable discovery.

The TUI uses the terminal's last row. Some terminals leave spare pixels below
their cell grid. Kitty can put them at the top instead:

```conf
placement_strategy bottom-left
window_padding_width 0
```

Foot 1.27 cannot bottom-align its grid.

### Terminal resizing

After a width change settles, the TUI rewraps the displayed conversation, including
Markdown lists and tables. A height-only change, such as a phone's on-screen
keyboard opening, only refits the prompt: row wrapping depends on width alone.

Rebuilding replaces **all terminal scrollback**, including shell output from before
bruh started, and may reset your scroll position. It writes only the newest 30
entries (a message, a tool call with its result, a block of answer text), under a
line counting the ones left out, so it stays fast over slow links however long the
conversation is. Resuming a session shows the same tail. Ctrl-L (or `:redraw`)
rebuilds with the entire conversation; Ctrl-L keeps your draft and caret intact,
even while a response is streaming.

```yaml
tui:
  scrollback-items: 30          # 0 rewrites everything
  resize-scrollback: preserve   # default: rebuild; keeps earlier terminal history
  theme: auto                   # --fullscreen only: auto | dark | light
  colors: auto                  # --fullscreen only: auto | truecolor | 256 | 16 | none
```

`preserve` only refits the live prompt; older transcript rows retain their original
wrapping. Both settings reload live, and Ctrl-L remains available in either mode.

## Code review

Code review is built in ([review](specs/review.md)). Ask for one in any session:

```
review my changes
review PR 123
review PR 123 and post it
```

The agent calls the harness's review from a script (the `bruh-code-review` skill tells it
how). The harness pins the target, starts one reviewer agent per lens (correctness, tests,
maintainability, intent, and the repository's own lenses), awaits them, has a fresh agent
verify every finding that can block, computes the verdict and returns one report ending in
`bruh-code-review: ACK <sha>` or `NAK <sha>`. No model orchestrates or states the verdict.
Reports include wall time and the tokens the review used. Reviewers run on the asking
agent's model unless it picks others.

Headless, for scripts and CI:

```
bruh review [target] [--post]
```

It prints the report and exits 0 on ACK, 4 on NAK, 3 when the PR has moved past the reviewed
commit (nothing posted). In GitHub Actions it reviews the event's pull request and reads the
repository and token from the environment. `--post` keeps one summary comment on the PR,
sets a `bruh/review` commit status a repository can require, re-checks the PR's open bruh
threads and resolves the fixed ones, posts a review only of new findings, hides nothing and
never mentions anyone; the token is `GH_TOKEN`, `GITHUB_TOKEN` or `gh auth token --hostname <host>` for the API's host. What an
older bruh posted on a PR is left as it is.

A repository tunes its reviews in `.bruh/review/`: `config.yaml` sets the blocking severity,
paths never reviewed and disabled core rules; each other Markdown file is a repository lens
with the paths it applies to. See [review](specs/review.md),
[RFC 0021](rfcs/0021-code-review.md), [RFC 0022](rfcs/0022-review-in-the-harness.md)
and [RFC 0023](rfcs/0023-tidy-pull-requests.md) for the design.

## Tool outputs

**Ctrl-R** (or **`:outputs`**) opens the full retained tool output without
rewriting terminal scrollback. It starts at the latest completed result;
←/→ selects another result, and ↑/↓, PgUp/PgDn or Home/End scrolls its arguments
and output. Esc, q or Ctrl-R closes it without changing your draft or stopping
work. Tool-level truncation still applies: the viewer cannot recover text the
tool did not return.

## Script detail

A script shows in the transcript as what it did, one row per kind of thing:
`Explored 4 files, 1 search`, `Edited 2 files +5 -1`, `✘ Ran sh build.sh ·
exit 101` with the line that says what failed, `Tested`, `Committed`,
`Pushed`, `Messaged`, `Spawned`, `Called`, then the diffs of what it changed.
Its source is not in the transcript. **Ctrl-O** (or **`:scripts`**) opens the
latest script whole: its source, every call with its arguments and result,
logs, returned value and error. ←/→ goes to earlier scripts; a script that made
more calls than its result lists offers `m` to page the rest in, 200 at a
time. Esc, q or Ctrl-O closes it.

**Ctrl-F** or `:fork` copies the current session’s committed history into a new
session and opens it. The source keeps running. Use **Ctrl-S** to return to a
saved session.

## Diagnostics

**Ctrl-W** (or **`:diagnostics`**) opens warnings, errors, retries and runtime
notices without cluttering the conversation. A small status-bar badge shows the
retained count; new entries highlight it until you open the panel.
The panel keeps the latest 200 entries for this process, newest first, with full
wrapped messages and their sources. Use ↑/↓, PgUp/PgDn or Home/End to scroll;
Esc, q or Ctrl-W closes it. Your draft and running work are left alone.
Tool failures stay with their tool results in chat.

## Background tasks

**Ctrl-B** (or **`:tasks`**) opens the session's background tasks, newest first:
each one's state (queued, running, ready, finished, failed, cancelled), how long
it has run, and the command or script it was started with. Enter shows a task
whole, with its other arguments and where its result went; Esc goes back, and q
or Ctrl-B closes it. The web UI lists them in the session panel, below the
agents; a task opens to its command and its stdout and stderr, streamed live.
Neither collects nor cancels: that stays with the model.

## Compaction

`:compact` compacts completed history immediately. The same engine runs
automatically, through a model interceptor, once the last request's input reaches
80% of the model's context window, unless configured otherwise: a different
percentage or a fixed number of input tokens, globally or per provider and model
(see the configuration above), never above 90% of the window. A configuration
change applies to running sessions from their next model step. Image count and
request size against the provider's limits trigger it at the same percentage (80%
with a token trigger). Manual and automatic compaction do not have separate
algorithms.

The built-in engine is a hybrid, not just “send everything to an LLM and ask it
to be shorter”:

1. Split immediately before the newest real user message. That latest turn — the
   request, subsequent tool exchange, and answer if one exists — stays verbatim.
2. Prepare only the older prefix for summarization. Provider-native opaque state
   is removed. Old tool calls and results remain paired, but outputs above 2,000
   bytes (and results carrying images) become small markers containing the call
   id, success/error status, original size, image count, and a 400-character
   preview. The marker tells the next model it can rerun the tool.
3. Ask the current model for a checkpoint containing decisions, constraints,
   paths, commands and results that matter, unresolved work, and next steps.
4. Replace live history with one synthetic user summary followed by the retained
   latest turn. The JSONL session stays append-only: old item lines remain and a
   compaction record changes the projection loaded by `--resume`.

After explicit `:compact`, the frontend displays replacement items inserted before
that retained suffix, including the built-in engine's newly generated summary.
This is derived from the replacement history returned by `Compactor`, so custom
compactors do not need UI-specific display logic.

The shape follows lessons from three implementations: [ai-sdk-go] prunes large,
already-read tool results to addressable markers before dropping old turns;
[OpenCode] bounds tool output before summarization and preserves a recent tail;
[Codex] treats the result as a durable checkpoint for another model to resume.
bruh currently uses a byte trigger and one exact recent turn; model-token budgets,
a reactive retry after provider overflow, and a larger token-budgeted tail are
future refinements.

Compaction policy is replaceable Rust code. `Compactor` is independent of
`ModelInterceptor`. Install a strategy through
`Agent::with_plugin("compaction", |host| host.compactor(MyCompactor))`; the core
uses it for both automatic compaction and `:compact`. Tools, commands, model
middleware, and tool gates use that same native plugin entry point.

[ai-sdk-go]: https://github.com/redpanda-data/ai-sdk-go/blob/main/agent/llmagent/compaction.go
[OpenCode]: https://github.com/anomalyco/opencode/blob/dev/packages/opencode/src/session/compaction.ts
[Codex]: https://github.com/openai/codex/blob/main/codex-rs/core/src/compact.rs

## Native plugins

To build a binary with extra providers, create a separate Rust binary crate. Point these paths at the same bruh checkout
and pin that checkout to a revision. The application owns the choice of
providers; bruh does not load code from its YAML configuration.

```toml
[dependencies]
bruh-cli = { path = "../bruh/crates/cli" }
bruh-core = { path = "../bruh/crates/core" }
anyhow = "1"
async-trait = "0.1"
serde = { version = "1", features = ["derive"] }

[patch.crates-io]
rquickjs-sys = { path = "../bruh/third_party/rquickjs-sys" }
```

Cargo only applies patches from the workspace root: add that patch to your own
root manifest even though bruh's workspace already declares it. Implement
`bruh_cli::NativePlugin` and link it with `Extensions::default().register_plugin(…)`.
The plugin registers provider kinds through `ProcessPluginHost`; its optional
session hook uses `bruh_core::PluginHost` to install tools and commands. Before
starting any threads, return `unsafe { bruh_cli::run(extensions) }` from `main`:
startup removes inherited credentials before creating its runtime. See
[the offline example](../crates/cli/examples/extension/src/main.rs) for a provider
factory, browser sign-in, a named setup action and an instance-bound tool and
command. The [native plugin spec](specs/plugins.md) has the contracts.

Use your executable (including when starting the daemon) and configure its
provider under `providers.<kind>.<name>` in `~/.bruh/config.yaml`. For example,
with the offline example's `providers: {example-echo: {work: {label: hello}}}`,
run `bruh-example-extension --provider example-echo/work --plain -p 'Hello'`.

## Tests

```
cargo test
```

`cargo clippy --workspace --all-targets -- -D warnings` must be clean as well.

All tests run without network access. The agent loop is tested against a scripted provider —
control flow is the point of the loop, and a live model will not reproduce the
same control flow twice.

Provider wire layers are tested against recorded streams such as
`crates/anthropic/tests/fixtures/*.sse`, replayed a byte at a time, with
identifiers and signatures replaced by fixture values.

Tests that drive a real Firefox, Docker, a VM or a terminal are marked `#[ignore]`;
run them with `cargo test -- --ignored` on a machine that has them.

### Linux test prerequisites

Normal Linux `cargo test` requires the real foreign-UID socket test in
`bruh-web`; missing prerequisites fail the test rather than skip it. Run the
suite as an unprivileged user with:

- util-linux `unshare` on `PATH`, with support for `--map-auto` and
  `--map-root-user`.
- The `newuidmap` and `newgidmap` helpers (commonly provided by the `uidmap`
  package), with their distribution-provided privileges intact.
- Subordinate UID and GID ranges assigned to the test user in `/etc/subuid`
  and `/etc/subgid`. Namespace UID 1 must map to a host UID different from
  the test user's effective UID.
- Unprivileged user namespaces enabled, with kernel, container and security
  policies (including seccomp/AppArmor where applicable) permitting their
  creation and the required UID/GID mappings. Ubuntu 23.10 and later create
  such namespaces without capabilities unless
  `kernel.apparmor_restrict_unprivileged_userns=0` (or an AppArmor profile for
  the test binary allows `userns`); namespace root then cannot change UID.

Check the environment as the same user, inside the same container or sandbox
that will run the tests:

```sh
unshare --user --map-auto --map-root-user --fork --kill-child cat /proc/self/uid_map
```

The command must succeed and print a mapping covering namespace UID 1 to a
foreign host UID, not merely a single-UID mapping of namespace root to the
current user. The test starts a listener as namespace UID 1, connects to it,
checks the kernel-reported foreign UID and verifies that discovery rejects it.
This coverage is mandatory on Linux and does not require these tools on other
platforms. An environment that blocks these prerequisites cannot run the full
Linux test suite; use a suitably provisioned Linux host or sandbox rather than
skipping this assertion.

### macOS test prerequisites

macOS's `TMPDIR` lies under `/var`, a symlink to `/private/var`. bruh reports
canonical paths, and many tests compare them with the temporary paths they
created. It is also long: a test's sockets would overflow the 104 bytes a Unix
socket path may have, and its terminal banner would wrap. Run the suite with a
short canonical temporary directory, as CI does:

```sh
TMPDIR=/private/tmp/ cargo test --workspace
```

Tests of Linux-only features (docs/specs/platforms.md) are compiled only on
Linux, and so are tests that need what only Linux has: `/proc`, `setsid(1)`,
non-UTF-8 file names, loopback addresses beyond 127.0.0.1, paths over 1024
bytes or bash 4. Each says why where it is gated.

## Not done yet

Tool approval: the model runs whatever it likes. WASM plugins.

## MCP servers

Configure servers in `~/.bruh/config.yaml`. Each entry has exactly one transport:

```yaml
version: 1
mcp:
  local:
    stdio:
      command: your-mcp-server
      args: []
  weather:
    http:
      url: https://weather.example.com/mcp/v1/usa-national-weather-service
      # headers: {Authorization: "Bearer your-provisioned-token"}
```

Both transports use the official [`rmcp` Rust SDK](https://github.com/modelcontextprotocol/rust-sdk).
HTTP means Streamable HTTP, not the older HTTP+SSE transport. HTTPS is required
except for loopback development servers.

**Ctrl-M** (or **`:mcp`**) opens the server list. Use ↑/↓ and Enter to open a
server's details, see its state and tool count, and choose an action:

- **AUTHORIZATION_REQUIRED → Authenticate:** discovers OAuth metadata, registers
  bruh dynamically, and opens your system browser for consent. PKCE and resource
  indicators bind the login to that server. No browser opens merely on startup.
- **READY:** tools are available as `<server>.<tool>`. Reconnect starts a fresh
  connection; **DISCONNECTED** includes a diagnostic and offers the same action.
- **Disable / Enable:** persists `enabled: false/true` on the entry. Disabling
  revokes tools and cancels any pending connection or login.

By default the model reaches MCP tools only through the `script` tool: they are
not offered as tools of their own. `script`'s description names the servers; the
model finds the tools it needs with `tools.search`, reads one with
`tools.describe`, and calls it, e.g.
`await weather.forecast({...})`. No MCP catalog
is loaded into any request, however many servers you configure, and one script
can combine several calls. To offer them as ordinary tools again, select
standard mode as well as direct MCP exposure:

```yaml
tools:
  mode: standard         # minimal mode keeps MCP tools behind script
featureflags:
  tools_mcp_only: false   # default true; applies live, without reconnecting
```

OAuth tokens are saved privately in `~/.bruh/mcp/auth/` and refreshed automatically.
Servers without OAuth do not require a login; static Authorization headers are
left under your control. Escape returns to the list, then to your unchanged chat.


### Computers (experimental)

Every agent runs its machine tools on exactly one computer: `local` until it
calls `compute.attach` inside `script`. Manage computers through the top-level
`compute` namespace, using a configured provider:

```ts
await compute.create({computer: 'dev', provider: 'docker-host', cpu_millis: 4000, memory_bytes: 8589934592});
await compute.attach({computer: 'dev'});   // bash, read, write, edit now run on dev
const inventory = await compute.list({});
await compute.detach({});                  // back to local
return inventory;
```

Attachment is per agent and lasts for the session; nothing falls back to the
controller, and browser and desktop are refused while a remote computer is
attached. See [the computer spec](specs/computers.md).

Provider setup, mounts, forwards, snapshots and deletion are also `compute.*`
methods, not direct tools. Discover them with `tools.search('compute')` and inspect
one with `tools.describe('compute.create')`. See [the compute guide](compute.md).

For direct sandbox-host commands without an agent, use `bruh sandbox`:

```sh
bruh sandbox list
bruh sandbox mount dev ~/mnt/dev --background
bruh sandbox umount ~/mnt/dev
bruh sandbox --host 'ssh://alex@vm-host' exec dev --shell 'git status --short'
```

Mounts are local and read-only unless `--read-write` is explicit; `dev` is a
sandbox ID or name on the selected host. See the [sandbox CLI guide](../crates/sandbox-cli/README.md)
for SSH transport, mount requirements and lifecycle commands.

SSH hosts are providers under `computer_providers` in `~/.bruh/config.yaml`;
each SSH provider is exactly one computer, named after the provider:

```yaml
version: 1
computer_providers:
  laptop:
    ssh:
      host: laptop
      user: alex
      port: 22
      cwd: /home/alex/project # omit to use the remote home directory
      # identity_file: /home/alex/.ssh/id_ed25519
      # known_hosts: /home/alex/.ssh/known_hosts
```

An SSH provider is a computer an agent can attach with
`compute.attach({computer: 'laptop'})`. There are no SSH CLI flags. Config hot reload
applies additions, removals and changes without restart; invalid edits retain the
last-known-good config. Changed connections are revoked before replacement, and
superseded connection attempts are cancelled. Unchanged computers stay connected.

SSH uses **russh** and **russh-sftp**, with existing known-hosts trust and an SSH
agent or standard key files. Unknown/changed host keys are refused. OpenSSH
config aliases, ProxyJump, passwords and agent forwarding are not yet supported.
The remote needs SFTP, bash and Python 3 (for command lifetime supervision).

`bash`, `read`, `write` and `edit` take an optional `computer` argument that only
confirms the attached target; naming another computer is refused with how to
attach it. Browser and desktop are local-only. Startup instructions, skills, MCP services,
provider authentication and session storage remain controller-side. No project or
credential files are automatically copied. See [the computer spec](specs/computers.md).

An explicitly invoked live smoke test creates and removes only its own directory
under `/tmp`:

```sh
cargo run -p bruh-computers --example ssh_smoke -- alex@laptop
```

Normal `cargo test` does not connect to any SSH server.
