# TODO

Scratchpad. Work we know we need to do, with enough context to start.
Specs live in `docs/specs/`; this is the queue, not the design of record.

## Next: onboarding and v0.1.0

### First five minutes

- [x] Follow the README on a clean install with no configuration. In both the
  terminal and the web UI, check that the first screen makes the next step
  clear. Connect a real provider and get a small coding task to pass its tests.
- [x] Try a bad key and a missing provider dependency. Verify that the user can
  recover through setup without editing YAML. Restart and check that setup
  stays closed unless requested.
- [x] Improve contrast for the selected provider description. Check the setup
  hints at 80×24 and 60×16, including the full Esc action after resizing.

Verified with staged binaries and bundled skills in fresh homes. A local Qwen
model fixed a failing Node test through each client. Test the downloadable
installer separately against the release draft.

### Fullscreen terminal

- [x] Check scrollback, search and navigation while output streams and after a
  resize. Check colours and narrow layouts in a real terminal.
- [x] Make the active model and reasoning setting easy to find at startup.
- [x] Check that tool calls, results and failures are easy to follow, especially
  when one script runs several tools.
- [x] Exercise the secret approval prompt with a disposable Vaultwarden account.
  Test approval and denial and check that the value stays out of the transcript.

### Release readiness

- [x] Diagnose the failing `check (macos-15)` on `main` and get CI green.
- [ ] Update the local integration build and lockfile, run the locked build,
  Clippy and tests, then install from `main` and smoke-test the new binary.
- [x] Prepare the version and changelog in a release PR. Run the release
  workflow in dry-run mode and inspect the packages before tagging.
  Verified all three archives, a clean Linux install and the Arch binary
  package in [the dry run](https://github.com/birdayz/bruh/actions/runs/53328137982).
- [x] Follow [Cutting a release](releasing.md#cutting-a-release): tag the
  reviewed commit, verify the signed draft assets and test the installer
  against the draft in a clean environment. Verified the [signed build](https://github.com/birdayz/bruh/actions/runs/53342986801)
  with signature enforcement on Linux x86_64 and provenance for all three archives.
- [x] Publish only after explicit approval. Merge the release PR preserving
  the tag, and remove the pre-release labels from the site and footer.
- [x] Verify the public README installer and AUR instructions on clean systems.
  Both the shell installer and `yay -S bruh-bin` reported `0.1.0 (a3497da5dad3)`.

### After launch

- [ ] Publish a blog post on the independent benchmark results, whether or not
  Hugging Face lists bruh. Distinguish independent results from official scores.

## Shared status for long-running frontend work

- [ ] One status concept that the TUI and the web UI both render (a status bar
  line, a web indicator), instead of each frontend hard-coding its own. First
  users: model loading, MCP startup, anything else that makes the human wait
  without a word.

## Skill cards: known limitations

- [ ] A load a script submitted is accepted by the agent independently of the
      script: if the script ends (a timeout) before the agent accepts it, the
      script's result is built without it. The instructions are retained, but
      the card may be missing. Fix: the coordinator waits for its submitted
      fact settlements before building its result.
- [ ] Reused tool call IDs. A call ID reused within one conversation (a
      provider repeating an ID across responses, our hashed ID rewriting
      colliding) is keyed by ID everywhere: core restores a
      result's presentation by call ID (so a reused ID, or a background
      script's final audit after its receipt, can decorate another result),
      the web transcript merges a second exchange into the first, and live
      copies (ToolStart, ToolEnd, nested progress) name whichever exchange has
      the ID. Proposed fix: make call IDs unique in core when a response is
      appended (renaming a reused ID and its result, in a form every provider
      accepts; check stateful providers that refer to calls by original ID),
      then pair execution records with results by place.

## Script friction

A survey of `script` calls in agent sessions found the friction classes below.
`evals/script-friction` replays what models wrote
and grades whether it works or fails saying how to fix it (designed cases plus
held-out real failures). Done: shell literals keep their backslashes, JSON-like
arguments, schema coercion of the usual guesses, names that say what exists,
no-match and NUL hints, whole values for code, stable session ids with
`query` and byte-bounded pages, wall-time and parse hints.

- [ ] A wall-time kill names the call in flight; a bash `timeoutMs` beyond
      the remaining foreground wall time warns before it runs.
- [ ] The script description carries one-line signatures generated from the
      schemas for the harness namespaces (many scripts only discover), instead of
      hand-written prose that drifts.
- [ ] Re-mine the journals after a week with the fixes (with the survey's classifiers) and turn new top failures into cases.
- [ ] `edit` benchmark: exact old/new replacement (not-found and ambiguous
      matches are its common failures) against line-range and
      hash-anchored line edits, as an optional mode if one wins. Measure
      first-try success and tokens per edit across models.
- [ ] `node:crypto` (hashes, random bytes) and `node:zlib` in the runtime, if
      their failures come back now that the description and errors say why.

## Provider reliability audit follow-up

Provider-specific policy remains in each provider's README, not this queue.

- [ ] Extend terminal/incomplete-response guarantees to the other streaming
      providers before accepting executable calls from an unterminated stream.
- [ ] Define canonical model-alias and native-ID replay policies, and explicit
      continuation semantics for provider responses that have not ended a turn.
- [ ] Buffer mixed streamed/snapshot-only output in display order instead of
      rejecting backfill that would require retroactive insertion.
- [ ] Preserve measured interrupted-attempt usage without duplicating retry spend,
      and represent unavailable usage explicitly rather than as measured zero.
- [ ] Close the audited richer-content/replay gaps with recorded regressions and
      explicit unsupported-feature behavior; never silently omit needed content.
- [ ] Verify the hardened adapters against opt-in live reproductions. Structural
      logs alone cannot establish whether the reported empty responses contained
      recoverable text; do not enable raw-body capture implicitly.

---

## 1. Token accounting: split measurement from accumulation

**The bug.** `Usage` mixes two kinds of quantity and implements `AddAssign`
over both:

- `output` is a **flow** — tokens generated. Summing across round trips is right.
- `input` is a **level** — the size of the prompt at the moment of the request.
  Summing it is a category error. A 26-step turn printed `712144 in` next to a
  one-step turn's `65500 in`; only the second is a context size.

**The separation.** Provider reports, and has no opinion. Core turns it into its
own type with counters and levels.

```rust
// bruh-core: one round trip, as measured. Levels, not flows.
pub struct Usage {
    /// Total prompt size, INCLUDING the cached and cache-write portions.
    /// Providers whose API reports these separately must add them up here.
    pub input: u64,
    pub cached_input: u64,   // subset of `input`, billed cheap
    pub cache_write: u64,    // subset of `input`, billed at a premium
    pub output: u64,
    pub reasoning: u64,      // subset of `output`
}
// no AddAssign — deliberately, that is what caused this
```

```rust
// bruh-core: accumulated. The one place level-vs-flow is decided.
pub struct Cost {
    pub steps: u32,
    pub fresh_input: u64,    // Σ
    pub cached_input: u64,   // Σ
    pub cache_write: u64,    // Σ
    pub output: u64,         // Σ
    pub context: u64,        // LAST, not Σ
}
```

**Done.** The design of record moved to
[`docs/specs/token-accounting.md`](specs/token-accounting.md); what is left is
listed at the bottom of that file.

- [x] `Usage`: add `cache_write`, `reasoning`, `fresh_input()`. Drop `AddAssign`.
- [x] `Cost` + `Cost::record(Usage)` in core. Agent keeps a session `Cost`.
- [x] Document the `input` contract on the field. **This is the load-bearing
      part** — see below.
- [x] One shared conformance test every provider crate runs against its own
      fixtures: `input >= cached_input + cache_write`, and `input` equals the
      whole prompt.
      `bruh_core::item::assert_usage_contract`, one implementation, called from
      both provider crates. Anthropic has no recorded `.sse` fixture to run it
      over — it replays the wire shapes inline instead. Record one.
- [x] Renderer: `26 steps · 62k ctx · 15k new + 697k cached · 9.6k out`.
      No arithmetic in the frontend beyond what `Cost` already did.
      Cache writes get a fourth term, `+ 3k written`, when non-zero: they are
      the expensive ones and the specified line had nowhere to show them.
- [x] Session file: record per-step usage (`Line::Usage`?) so cost and the edit
      failure rate are answerable from the logs, not from lost scrollback.
      Usage lines land; the edit failure rate was already answerable from
      `is_error` on the tool results. `--resume` now seeds the agent's `Cost`
      from the recorded samples and appends to the existing log.

**Why the contract matters.** The same field name means different things:

| | what `input_tokens` means |
|---|---|
| OpenAI Responses | total prompt, **including** cached |
| Anthropic Messages | the fresh part **only**; cached is `cache_read_input_tokens`, writes are `cache_creation_input_tokens` |

Both crates currently produce a correct total. Nothing enforces it — the next
provider that maps `input_tokens → Usage.input` reports a 5k context when it is
65k, and nothing fails. *(Now enforced by the conformance test.)*

> Providers measure. Core accumulates. Frontends format. Nobody does two.

---

## 2. Model metadata

We need `context_window` for a status line (`62k/272k · 23%`), and it is model
knowledge the core cannot have. Question is where it comes from.

- [x] Anthropic `GET /v1/models` returns `max_input_tokens` per model.
- [ ] **Wire the context windows.** Catalogs that carry them are already
      fetched; only `Provider::context_window` and the plumbing into
      `Status.window` are missing. That is the whole status-line denominator.
- [ ] Cache the catalogs across runs; every provider fetches once per process.
      Never invent a hardcoded table.
- [ ] `fn context_window(&self, model: &str) -> Option<u64>` on `Provider`.
      `Option` because a local llama.cpp router genuinely may not know, and
      `62k` beats a fabricated percentage.

**Blocks item 3** — the lookup needs somewhere to look.

---

## 3. Model ownership → the `Request` owns it

Decided: **(B)**. Mid-session model switching is a feature we want (pi's Ctrl+P),
and it should not mean rebuilding the provider and dropping its connection pool.

Today the model has two owners: the provider is constructed with one, and
`Request` carries one. `Agent::new` copies `provider.default_model()` into
itself and hands it back on every request. Two sources of truth that agree by
accident.

- [ ] `Request.model` is the only source of truth. `Agent` owns the current
      model; `Agent::with_model` / `set_model` is how it changes.
- [ ] Providers become stateless w.r.t. model — no `with_model`, no
      `default_model` baked into the client.
- [ ] Keep a way to answer "what model if none was chosen" — a provider-level
      default is fine, as a fallback, not as state.
- [ ] `context_window(model)` takes the model, per item 2.
- [ ] Session `Meta` records the model; a switch mid-session means the recorded
      model is only the first one. Record switches as they happen.

---

## 4. Core state machine

To design. A strict machine for the turn, so that commands — model switch,
provider switch, compaction, cancel, queued user input — have exactly one legal
insertion point and safety falls out of the structure instead of being argued
case by case.

**A GUI frontend is committed** (iced), which upgrades this from a good
refactor to a prerequisite. An Elm-style `Message → update → view` loop cannot
`agent.run(..).await` from inside `update`; a GUI can only hand off a command
and receive events. So enqueue-only is not a preference, it is the difference
between a second frontend being possible and not.

The other constraint driving it: **a switch is only safe at a turn
boundary.** Mid-turn, between a tool call and its result, the history holds a
dangling `tool_call` with no `tool_result`, and providers reject that pairing
outright. Same shape as the reasoning-blob break — something crossing a
boundary it should not have been able to reach.

---

## 5. Foreign reasoning — remaining

Spec: [`specs/provider.md`](specs/provider.md). Landed: tagged `Opaque`
(provider + model), the `own_opaque` gate, parse-or-drop in both providers,
degrade-to-prose, tool id rewriting.

- [ ] **`cache_control` on a thinking block.** We stamp the cache breakpoint on
      the last content block, which can be a thinking block. Anthropic requires
      those to go back "complete and unmodified" and does not document whether
      an added `cache_control` counts as a modification. `strip_cache_control`
      in the anthropic tests marks the spot. Verify against the live API; pi
      places the breakpoint on the last *user* block instead.
- [ ] Cross-provider degradation silently loses assistant text `phase`;
      same-provider session resume preserves it.
- [ ] Nothing tells the user when a blob was dropped or demoted. A switch that
      makes the next turns dumber should say so.
- [ ] Orphaned `tool_call` / `tool_result` pairs are not detected. Compaction
      and aborted turns both create them, and both providers reject half a pair.
- [ ] No cross-provider replay test — needs an anthropic fixture, which does not
      exist yet (see item 1).

---

## Agents — follow-ups

F1–F5 of the message-delivery assessment are fixed. Remaining, from comparing Claude Code's subagents:

- [ ] **Cap running agents, not live ones.** `agents.max_live` counts idle agents;
  long sessions will hit it. Claude Code caps concurrently running subagents and
  dropped its total cap for this reason.
- [ ] **A human stop could be sticky.** Today a stopped agent runs again on the
  next message from anyone; Claude Code refuses agent messages to a user-stopped
  subagent until the user resumes it.
- [ ] **Typed request metadata.** Request IDs travel as a `[request #N from X]`
  text header parsed back from committed items; a typed field would remove the parse.
- [ ] **F6 — Observability.** [RFC 0018](rfcs/0018-observability.md): OpenTelemetry
  and opt-in full provider body capture. RFC only; not enabled.

---

## Codex provider — OpenAI's route for open-source clients

- [ ] Move `codex` to ChatGPT plan usage through "Sign in with ChatGPT". Today it
      signs in with the Codex CLI's OAuth client ID and calls
      `chatgpt.com/backend-api` ([README](../crates/codex/README.md#which-login-this-uses)).
      OpenAI documents a route for open-source apps
      ([overview](https://developers.openai.com/siwc/token-sharing-open-source)):
      each user registers bruh as a client at sign-in, and requests go to
      `https://api.openai.com/v1/responses`, not to `backend-api`
      ([models and inference](https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference)).
      It is a preview and has no image generation.
- [ ] Test gaps found in review: the browser callback and its `state` check, the
      CLI's `codex_login` with an `auth_path`, refresh-and-resend after a 401 on
      each route, the key cut from catalog and image error bodies, and
      `extra_headers` on the websocket handshake.
- [ ] Two processes that refresh the shared login at once: the loser reports a
      refused login although the file already holds the winner's tokens. Read the
      file again on a 400/401 before giving that verdict.

## Code review (RFC 0021) — follow-ups

- [ ] **GitHub App for CI.** Reviews in CI should post as a bot identity, not the user.
      `bruh-review post`/`status` already take any token from `GH_TOKEN`/`GITHUB_TOKEN`, so an
      installation token works without code changes. Needed: register the app (permissions:
      pull requests write, issues write for the status comment, contents read, checks read),
      install it on the repositories, and a workflow that mints the token
      (`actions/create-github-app-token`), runs headless bruh with the skill, then `post` and
      `gate`. With a non-author identity, `post` could use APPROVE / REQUEST_CHANGES for
      ACK / NAK instead of always COMMENT; decide then.
- [x] **Headless bruh dies on an empty model turn while agents are pending.** Seen twice in
      the code-review eval (Anthropic, opus 5.5): after a reviewer's reply arrives,
      Anthropic returns end_turn with no content (2 output tokens) and `bruh "<prompt>"`
      exits 1 with "completed without usable output", losing the whole review. With delegated
      work still pending, an empty turn should mean "keep waiting", not a fatal error.
      Fixed: silence answers input that asked for none ([input](specs/input.md#answers)).
- [ ] Silence for kimi-code and openai-compat (unmeasured plain errors today).
- [ ] **Await agent replies in a script.** The review orchestrator makes ~20 requests per
      review (eval, 12 pilot cases): ~5–7 are wake-ups for single agent replies and ~12 drive
      steps that are mechanical once models are chosen (create reviewers, merge, create the
      verifier, verify, render). Each re-reads its 40–60k context; together about 0.15 M
      weighted tokens, 14% of a review. Letting a script create agents and `await` their
      replies would run steps 2–5 as one script call: ~4 orchestrator requests, ~0.1 M (8–10%)
      saved per review. Design questions: the agents spec has no collect/await on purpose
      ([agents](specs/agents.md#idle-and-reply-delivery)) and the script tool forbids awaiting
      replies; a script would block 10–30 min (script time limits, cancellation, quit), and a
      reply the script consumes must not also reach the inbox. Fire-and-forget creation is
      today's behaviour and saves nothing.

## The terminal on the daemon (RFC 0028) — remaining work

Explicit attachment uses the shared typed `bruh.web.v1.BruhService` and `Watch`
stream ([daemon](specs/daemon.md)), including snapshot lag recovery, transcript
paging for root and child agents, and client-local session selection that joins
already hosted conversations without stopping other clients' work, and
automatic reconnect after transport loss or a daemon restart. Ordinary `bruh` without a daemon runs its
terminal on an embedded host through the same service, and renders its messages
(RFC 0037); there is no separate native protocol or exact-build handshake. Open:

- [ ] **Host controls over the socket.** `:mcp` (state, enable/disable,
      authorization URLs opened on the client), provider sign-in (and providers
      taking new credentials without a daemon restart), configuration diagnostics
      as a stream, `:detach`. (`:browser-profile` and forks are RPCs since
      RFC 0037 stage 2; the terminal's computers panel was removed.)
- [ ] **Service management and upgrades.** `bruh service install` (RFC 0030) installs
      the systemd unit and restarts it when the binary is replaced. Still open:
      socket activation, `Type=notify`, and `bruh daemon --drain`, so that a
      restart after `just install` waits for running turns instead of cancelling
      them. No live conversation handoff or drain is implemented today.
- [ ] **Durable execution: resume interrupted work after a restart** ([RFC 0035](rfcs/0035-durable-execution.md), superseding [RFC 0031](rfcs/0031-resume-after-restart.md)).
      Each agent's state is a fold over its journal, every transition is written ahead
      of its effect, and any live executor (daemon or TUI) drives every agent that still
      needs work under a per-journal lease. Calls are rerun or reported `lost` by
      effect class, messages go through a transactional outbox into a durable keyed
      inbox, and crash loops are bounded. The state machine is model checked in TLA+.
- [ ] **Client environment.** Carry the client's environment into a terminal-profile
      conversation (bash, stdio MCP, desktop, elevation).
- [ ] `ssh://` attach through a `bruh daemon dial-stdio` relay, as the sandbox API does.

## Script activity (RFC 0036) — remaining

- [ ] **Live activity.** While a script runs, frontends have only its nested-call
      reports, so the terminal's running block lists calls, not groups. Core could
      report the activity as it accumulates; then the running block would grow the
      rows the settled exchange shows
      ([RFC 0036 § The terminal](rfcs/0036-script-activity.md#the-terminal)).
- [ ] **Merges** in the activity: commands do not report merges yet.
- [ ] **Direct calls**: classify a direct `bash` call the same way, so the web shows
      `Explored` for an exploring command.

## Intermittent macOS test failures

Both failed on `b4801cf5` and passed on `11ccaedf`. Keep the assertions.

- [ ] In `render.rs`, check whether the empty-session test reads the status
  before asynchronous model metadata replaces `0` with `0/200k`.
- [ ] In `durable_frontends.rs`, trace the journal around the mid-call kill
  and recovery. The turn resumed but the expected lost-call message was absent.

## Test flakes under extreme load

- [ ] `crates/cli/tests/render.rs` pty tests fail only with the machine far over capacity
      (40 busy loops on 24 cores, load average 50–65): `delayed_provider_metadata_*` and
      `quit_does_not_wait_for_delayed_provider_metadata` time out waiting for a screen
      shape; `no_sequence_of_edits_turns_and_resizes_detaches_or_duplicates_the_live_frame`
      and `resizing_while_the_region_holds_rows_keeps_one_attached_frame` see duplicated
      frame rows. 183/183 pass under normal load. Duplicated rows may be a real render
      race worth a look; the timeouts are likely the tests' wall-clock waits.

- [ ] `attach::reconnect_tests` fails about one run in six under normal load, on
      the base checkout too (seen 2026-11-24: one of
      `a_broken_stream_rejoins_the_live_conversation_and_its_running_turn`,
      `a_restarted_daemon_reopens_the_journal_as_it_was_built_and_shows_it_again`).

## Also known, not scheduled

- **`edit`**: normalized-match fallback. Specified in
  `docs/specs/core-tools.md`, marked *intended*.
- **Process lifecycle — remaining** ([lifecycle](specs/lifecycle.md)). The
  Firefox children have their own kill paths outside `process::Group`.
- **No approval gate.** The model runs whatever `bash` it likes, immediately.
- **TUI** (ratatui, inline viewport so scrollback survives).
- **Request limits — remaining.** The 413 class is handled: tool images are
  fitted as they arrive (`docs/specs/core-tools.md#images`), providers declare
  their per-request limits, and compaction fires on image count and request size
  as well as tokens (`docs/specs/plugins.md`). Measured live on Claude: Haiku
  compacted at exactly 80 of 100 images; 45 near-500 KB images tripped the byte
  level with the summary at 30.2 MB under the 32 MiB cap. Left:
  - *kimi-code declares no limits; openai-compat only one configured with
    `max_request_bytes` (its default and its image count stay unprobed).* Probe with valid 1x1 PNGs
    padded by a `tEXt` chunk (cheap in tokens, heavy in bytes) — invalid images
    are refused before the size check on some services, which hides the limit.
  - *Thrash when each step brings half a limit.* 25 near-500 KB images per step
    pushes history past 32 MiB every second step; compaction keeps the newest
    exchange (half the cap), so it compacts every step after that, and the
    fitted summary request drops the oldest images, which the model then reads
    again. It survives and answers correctly; it is not cheap.
- **Type on Wayland in-process, instead of shelling out to `wtype`.** Decided
  against for now; the groundwork is done, so this is a decision rather than an
  investigation. `wtype` is an ordinary Wayland client with no privilege we lack:
  it binds `zwp_virtual_keyboard_manager_v1`, uploads an XKB keymap as text over
  a file descriptor, and sends raw evdev keycodes. `wayland-client` 0.31 (pure
  Rust by default — the C libwayland is an opt-in `system` feature, so the musl
  bench build survives) plus `wayland-protocols-misc` 0.3, which ships
  `virtual-keyboard-unstable-v1.xml`, are all that is needed.
  What it would fix, all measured in `crates/desktop/tests/keys.rs`: `event.code`
  is fiction today because `wtype` parks symbols on scratch keycodes, so an
  application matching a shortcut on the physical key cannot see it; a held shift
  does nothing because a generated keymap has one level per keycode; and a
  modifier can be clobbered because the mask is asserted per character while
  typing text. Owning the keymap fixes all three, removes a process spawn per
  keystroke call, and turns a lying exit code into a real protocol error. What it
  would not fix: GNOME and KDE still do not expose the global, so the ceiling is
  unchanged — that needs libei and a portal dialog.
- **Markdown that is shipped, and what is not.** Streaming Markdown landed:
  [`docs/specs/markdown.md`](specs/markdown.md) is the design of record,
  `crates/md` the implementation. Left deliberately undone, in order of
  usefulness: **syntax highlighting inside a fence** — the per-line incremental
  shape is already there (`open_code_prefix` seals complete lines only), so this
  is a dependency decision, and `syntect` is a heavy one for the eight languages
  models actually emit; **math**, which omp
  spends two files on and which no coding answer needs; and **Markdown in the
  plain stdout renderer**, which stays raw on purpose — see the spec.
- **WASM plugins.**
