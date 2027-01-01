# Claude Code SDK provider

`claude-code-sdk` uses **Claude Agent SDK 0.3.323**, the user's installed
**Claude Code >=2.1.292**, and **cc-session-io 0.4.0**. Bruh remains the conversation
and tool executor; the SDK is a derived inference runtime, not a replacement
agent backend. Initial support is **Linux, Node >=20, npm**.

## Which login this uses

The login of the Claude Code installed on your machine: a Claude subscription or an
API key, whichever Claude Code is signed in with. Claude Code handles it. You sign in
with its own `claude auth login`; Claude Code stores and refreshes the credentials and
makes the requests to Anthropic. This provider does **not** read, export, refresh or
forward Claude credential files, implement Anthropic HTTP, or provide a Claude login
flow. Requests count against that account, and the documented SDK client-app
identifier names bruh as the caller.

Bruh is not affiliated with Anthropic, and Anthropic has not reviewed or approved
this provider. Your agreement with Anthropic applies, including its rules on using
the Agent SDK with a subscription login; no claim is made that it permits a
particular use, or about how requests are billed or classified.

## Use

```sh
# Explicit dependency download; not run by cargo build/test or first inference.
bruh providers claude-code-sdk/default setup

# Install Claude Code separately; its native updater owns executable updates.
# Only if the official CLI is not already signed in:
claude auth login

bruh --provider claude-code-sdk/default --model sonnet
```

Setup embeds the bridge/package files and attribution NOTICE into a content-addressed
0700 directory under `~/.bruh/claude-code-sdk/installations/`. It runs locked
`npm ci --omit=optional --ignore-scripts --no-audit --no-fund`, verifies the
pinned SDK, and publishes atomically. The SDK's bundled Claude Code is not installed
or used. Each new actor resolves `claude` on PATH, or the absolute executable path
in `BRUH_CLAUDE_PATH`, and checks its version without sending a prompt. Relative
PATH entries retain the launching process's directory, not the private actor's. Claude
Code's own updater supplies newer executables without a bruh rebuild or provider
setup; bruh never invokes an updater or changes that installation. Existing
changed installations are refused, not overwritten. A source checkout is not
needed by an installed bruh binary. Rerun setup after a bruh update that
changes the embedded bridge.

### Setup checks

`ready()` checks Linux, the local bridge installation, and whether `node` and
`claude` are executable. It never starts a program or checks an account.

The host lists **Claude Code SDK** under **Coding subscription** (or **Ready**
when the local checks above pass). Clients implementing provider setup ask
for its checklist on selection, including the login check even for an
installed bridge.
`requirements(settings, false)` returns
one line per prerequisite. On Linux it checks Claude Code and Node versions,
looks for npm if the pinned bridge is missing, checks the bridge, and asks
`claude auth status --json` about the selected login. It uses the same account
and route as the quota check below. It returns no account details. Signing in
is still up to the user. On other platforms it stops at the Linux requirement.

Only after the user confirms the download may the caller pass `true`. If the
bridge is the first missing requirement, that runs the same pinned install as
the CLI setup command above. Neither call prints or makes an inference request.

## Per-instance settings

`ClaudeCodeSdk::from_settings(Settings) -> anyhow::Result<ClaudeCodeSdk>` accepts
`config_dir: Option<PathBuf>`. Settings deserialize with unknown fields rejected.
An explicit path must be absolute; relative paths (including `~`) are rejected,
not expanded. Construction does not read credentials or require the directory
to exist. `new()`, `Default` and empty settings retain native CLI defaults.

```rust
use std::path::PathBuf;
use bruh_claude_code_sdk::{ClaudeCodeSdk, Settings};

let work = ClaudeCodeSdk::from_settings(Settings {
    config_dir: Some(PathBuf::from("/home/me/.claude-work")),
    ..Settings::default()
})?;
```

Sign in to each selected directory with the official CLI, for example
`CLAUDE_CONFIG_DIR=/home/me/.claude-work claude auth login`. Catalog and inference
actors both receive that instance's `CLAUDE_CONFIG_DIR` in their child environment;
bruh never changes its process-wide environment. An explicit directory overrides
ambient `CLAUDE_CONFIG_DIR` and removes the conflicting ambient credential
variables `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`,
`CLAUDE_CODE_OAUTH_REFRESH_TOKEN`, `CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR`,
`CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR` and `CLAUDE_CODE_SESSION_ACCESS_TOKEN`
from those children. With no explicit directory or gateway route, these variables
are inherited unchanged. Other environment remains inherited; `config_dir` selects
native CLI configuration, not a general environment sandbox. Each provider instance owns
its own catalog, parked actors and observed context-window cache.

Optional gateway routing uses `base_url: Option<String>`,
`api_key_command: Vec<String>` and `extra_headers` (both default empty). The URL must be absolute HTTP(S)
with a host and no userinfo, query or fragment. The command requires a URL;
its program and every argument must be nonempty and contain no NUL. It runs
directly as argv, never through a shell. Each provider instance caches a successful
key in memory for five minutes, shared by inference and catalog actors. Concurrent
actor startups share a single helper execution; failures, timeouts and cancelled
executions are not cached. Keys are never persisted and instances do not share
them.
It must exit successfully within twenty
seconds (a failed run is retried once per actor startup) and emit at most 8192 bytes of UTF-8 stdout. Surrounding whitespace is
trimmed; the key must be nonempty, printable ASCII. Stderr is
discarded. Failure stops startup without fallback or helper details in errors.

An explicit URL sets only child `ANTHROPIC_BASE_URL`. `extra_headers` maps header
names to value templates, with the
[rules every provider shares](../../docs/specs/configuration.md): literal text,
`{conversation_id}`, and `{{`/`}}` for braces. Here a template may also use
`{api_key}`, the helper's output. A helper and `{api_key}` need each other: one
without the other fails startup. The CLI sends the headers, so they are rendered when
an actor starts and merged into its `ANTHROPIC_CUSTOM_HEADERS`, replacing any
existing line for the same header case-insensitively and preserving other headers.
Catalog and quota actors serve no conversation, so a header that uses
`{conversation_id}` is left out there. Without `extra_headers`, custom headers remain
inherited unchanged.

```yaml
providers:
  claude-code-sdk:
    gateway:
      base_url: https://gateway.example/anthropic
      api_key_command: [gateway-cli, print-key]
      extra_headers:
        x-gateway-key: "{api_key}"
```

Native authentication
and backend environment variables are otherwise unchanged.
Bruh never sets `ANTHROPIC_API_KEY` or replaces native OAuth Authorization.
Native Claude login remains responsible for authentication; routing alone
preserves native OAuth environment tokens. An explicit `config_dir` still
applies its existing credential-override removal described above. The helper
key is passed only in child environment, never written to disk by bruh or placed
in protocol messages. Native CLI behavior and the chosen gateway remain outside
bruh's credential handling. Instances do not modify process-wide environment.

## Ownership and isolation

- The complete bruh system prompt, tool descriptions and original JSON schemas
  are retained. No prompt filtering for billing/detection is performed. Native
  built-in tools, workspace settings, plugins, hooks, automatic memory and
  automatic compaction are disabled. The SDK still adds its own framing.
- The CLI works in one shared, empty working directory
  (`~/.bruh/claude-code-sdk/workspace`), not the user's project; actor state
  (temp, caches, imported transcripts) stays in private actor directories. The
  CLI renders its working directory into the first user message, so a
  per-actor directory would change the prompt prefix on every new process.
  Bruh tools operate separately in their actual selected computer/context.
- Inert MCP handlers report calls to bruh and wait for its results. They never
  execute host tools. Results are paired by exact native tool-use ID, including
  parallel and reversed batches; missing IDs are never guessed by order.
- Tool-boundary queries and successful final responses are retained for matching
  continuations. A text-only completion waits for the SDK's successful `result`
  before becoming idle; `message_stop` alone is not success. Follow-up user turns
  reuse that native query, preserving the SDK-injected historical framing and
  its cache prefix instead of reconstructing history after every final answer.
  The exception is a response with no visible text that stops with `end_turn`
  or `stop_sequence`. The native CLI would prompt the model again with a hidden
  meta message (`[Your previous response had no visible output. …]`). Instead,
  the bridge ends that response at its `message_stop`, kills the CLI and
  reports a silent answer. The nudge's API request may already be in flight.
- A `refusal` stop (the API's safety classifier, e.g. `category=cyber`) ends
  the same way: the CLI would answer it with its own classifier notice and
  infer again. Such a classifier often cuts a tool call short; that call never
  runs, the boundary is final and no native checkpoint resumes there. A cut
  call fails the response with the refusal's category and explanation from
  `stop_details`; without calls, the explanation is the assistant reply unless
  the model already said something.
- Reuse compares the **full Item prefix, including image payloads**, and model,
  effort, system, tool schemas and output policy—not counts. An input-free
  health probe also verifies the boundary kind and exact pending-ID set. Idle
  final queries accept only a nonempty user-message suffix, never tool results.
  Divergence, expired/dead state or a failed health probe falls back to a
  native checkpoint (below), else rebuilds from the request, before delivering
  any new results. Once continuation is sent, failure is terminal, not
  automatically retried.
- Every inference runtime with a conversation identity persists the CLI's own
  transcript (`persistSession`) under a bruh-generated session ID. Each response
  boundary reports its **checkpoint**: the native entry ending that API message,
  only if an entry was observed for every content block. When no live runtime
  matches, the latest checkpoint the request extends is resumed
  (`resume`+`resumeSessionAt`) with only the new input. That replays exactly what
  the CLI sent before, so the prompt cache prefix survives runtime expiry,
  eviction, a bruh restart and auxiliary branches. Automatic session naming
  uses a separate system prompt and therefore a separate runtime and
  checkpoint record, even with the same conversation ID. At a tool
  boundary the result batch is appended to the transcript as the CLI's own result
  entries (a killed CLI's dangling calls would otherwise resume as
  "interrupted" errors) and the prompt is the user steering after it, or
  `Continue from the preceding conversation and tool results.` This path has no
  MCP clipping, so oversized results resume natively instead of rebuilding.
  A checkpoint that cannot be resumed before any model output (missing entry,
  mismatched batch, CLI resume error) rebuilds into a new native session.
  An assistant API error during resume is terminal, not a reason to rebuild.
  Checkpoints match by chained SHA-256 digests of the Items, image payloads
  included, and of the request controls.
- Concurrent requests with the same conversation ID fail explicitly rather than
  consume each other's state. Different conversations are independent.

There are at most **8 active requests + 8 parked actors + 1 catalog actor + 1 quota actor**.
Parked actors expire after five minutes at a final answer and thirty minutes at a
tool boundary (a 15-second reaper interval); saturated request queues discard
their held cached actor instead of escaping the bound. A just-parked runtime gets
up to 500 ms to persist its last entries before another process resumes its
transcript: the originally tested CLI writes every 100 ms, and a tool call's entry was
measured about 45 ms after its boundary (a final answer's before it).

Checkpoint records (digests and native IDs only, no conversation content) are
kept in memory for up to 64 histories and in
`~/.bruh/claude-code-sdk/native/`, keyed by configuration directory,
conversation and system prompt. Records and the transcripts they reference
expire after 24 hours unused; a transcript no checkpoint references any more
is deleted immediately.
Each instance sweeps expired records, and transcripts in the shared workspace's
native project directory untouched for 24 hours, once on first use.
**Transcripts hold the conversation, including tool output**, in the CLI's
configuration directory (`$CLAUDE_CONFIG_DIR/projects/`, normally
`~/.claude/projects/`) for that long, as native Claude Code sessions do.
`max_request_bytes` (at most 32 MiB) declares a smaller request limit for a
gateway route, so compaction and image fitting keep history under it. A gateway
that rejects bodies over, say, 10 MiB answers with a 413, which the CLI reports
only as `invalid_request`; without the setting, a session past that size fails
every request, compaction included.

`cache_ttl` (`5m` or `1h`) picks the prompt cache lifetime: inference actors
get `CLAUDE_CODE_PROMPT_CACHE_TTL` and `CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL`,
and lose an ambient `FORCE_PROMPT_CACHING_5M` or `ENABLE_PROMPT_CACHING_1H`,
which would otherwise override it. Unset, the CLI chooses; on subscription and
enterprise accounts that has been one hour. A one-hour write bills at twice base
input against 1.25 times for five minutes, so `5m` is cheaper unless turns are
often more than five minutes apart. The CLI ignores `1h` while a subscription
draws on usage credits.

Requests are limited to **32 MiB encoded history**, frames to **8 MiB**, and the
sum of response frames to **64 MiB**. Catalog/setup protocol waits are 30 seconds;
response-read inactivity is 600 seconds. These are transport safety bounds, not
promises about the API's admission limits or total runtime framing size.

Cancellation kills the entire owned process group. A supervisor reaps it and
removes its private directory even after Tokio teardown. Native CLI termination
must precede graceful SDK closure/callback settlement: the opposite ordering was
observed to start unwanted inference on fabricated interrupted-tool results.
This is subprocess ownership, **not an OS sandbox** for a program deliberately
escaping its group. Host and child SDK caches/debug/temp output are redirected
inside the actor; native authentication remains in its normal or explicitly
selected configuration location. Normal CLI metadata/config updates may still
occur. Linux payload-artifact probes pass;
macOS is deliberately unsupported until its non-XDG SDK cache path is isolated.

## Private history compatibility and explicit projections

There is no official neutral assistant-history import API. Reconstruction writes
a private native-format transcript and resumes its absolute path, forking it into
a new native session (`forkSession`, `sessionId`) when the request has a
conversation identity. Reconstructed records carry the installed CLI's version.
This private format was first verified against Claude Code 2.1.292; the minimum
version is a compatibility floor, not a promise that every future CLI preserves
these private seams. Real-runtime probes remain necessary when investigating
compatibility regressions. Native editor/rewind snapshots, subagents and native
agent state are not reconstructed.

Reconstruction is **not byte-identical continuation**. For result-ended history,
the CLI inserts assistant text `No response requested.`, and bruh supplies
`Continue from the preceding conversation and tool results.` as the next user
prompt. User text after the last tool results is not result-ended. A fresh query
splits it from the results it would otherwise merge with and sends it as the
prompt. A compaction instruction after a tool call is the common case. Imported
as history behind that synthetic continuation, it drew thinking-only answers. The SDK adds context/reminders and changes cache placement. Uninterrupted
MCP continuation adds a native token-budget reminder instead. These differences
can affect both behavior and cache reuse. In particular the CLI renders its
context (working directory, model, date) into the *last* user message of an
imported transcript but the *first* of a native one, so **every reconstruction is
a full prompt-cache miss** after the system prompt and tools. Retention and
native checkpoints avoid it; only edited or compacted history, changed request
controls and a first request without a checkpoint reconstruct. They preserve the
request prefix, not a guarantee that the service will return a cache hit.

The native CLI emits `tool_progress` heartbeats every 30 seconds while a
top-level tool is pending. Their `parent_tool_use_id` names that tool, not a
subagent. The bridge ignores these liveness-only frames; actual subagent output
still fails closed.

Other deliberate projections leave authoritative bruh Items unchanged:

- Signed reasoning is replayed only from this provider and the same resolved
  model. Foreign/unsupported reasoning becomes plain prose, never a forged native
  signature. Tool names and invalid foreign IDs use collision-checked hashes.
- A thinking block that closes without a signature does not fail the response.
  The bridge forwards the CLI's own copy of each thinking block and its
  signature is used when the text matches. Otherwise the text is kept as
  reasoning with no replayable native block, a warning with the last stream
  events goes to the frontend as a notice, and an empty such block is dropped.
- Malformed/non-object argument strings reach core verbatim for tool failure.
  Such a response is not parked. On reconstruction, the required native object
  is `{}` plus an explicit assistant explanation preserving the original argument
  string; it is not silently discarded or re-executed.
- Empty/whitespace-only textual results become `(empty tool result)`. Successful
  image-only results omit empty text blocks.
- **Error-result images move to labeled sibling user image blocks after the full
  parallel result batch.** The error result keeps its error flag. The native SDK
  otherwise silently drops these images on both live MCP and imported history.
- Native MCP text can be clipped or replaced by a saved-file notice. The bridge
  raises its documented token/character settings and preflights the whole batch
  before delivering anything. Results exceeding **500,000 UTF-8 bytes** (success)
  or **10,000 bytes** (error) bypass retained MCP entirely and rebuild using the
  complete history. Rust's byte test is conservative relative to the CLI's
  UTF-16 character count. Large imported results were verified intact.
- Images remain image blocks, but the CLI can resize them: 8193×1 became 2000×1
  in the real wire probe. Bruh advertises a 2000-pixel fitting edge, which also
  meets the API's tighter per-image limit past 20 images. Its image budget is
  **40 per request**: 20 were verified preserved in order, and the CLI rejected
  100/101 before sending an image-bearing request. Core compacts at 80% of the
  budget, and 20 compacted browser sessions every 16 screenshots.

User prompts and steering are verbatim (no slash/@ expansion); SDK framing around
them remains observable. Native schema/result transformations are guarded and
covered by actual-runtime probes, rather than assumed away.

## Catalog, output policy, retries and accounting

Model/effort choices come from the installed CLI's `supportedModels()`, cached
for 60 seconds. Bruh does not set `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`:
the native CLI can fetch its server-managed model catalog automatically. Ambient
traffic/privacy settings are preserved; setting that variable, `DISABLE_TELEMETRY`
or `DO_NOT_TRACK` yourself can prevent native catalog refreshes. Bruh neither
maintains a model allowlist nor reads or refreshes native credentials. The
catalog initializes without inference. If that fails, `models()` returns
`default` and `catalog_error()` reports why until the next successful load.
In the same prompt-free actor, each advertised selector is passed to `setModel()` and
`getContextUsage({ detail: 'summary' })`. Only a finite, positive, safe-integer
`rawMaxTokens` becomes its context capacity; `maxTokens` can describe the native
compaction window and is not used. Discovery has a five-second shared budget
inside the existing 30-second catalog deadline. The bridge publishes the required
model list before starting optional discovery. If initialization consumes most of
the outer deadline, or optional enrichment fails, Rust retains that list with
unknown capacities and terminates the actor instead of failing the provider.
A model's failed/invalid control response leaves its capacity unknown without
discarding the model or other successful discoveries. A discovery timeout closes
the actor and publishes completed observations; if the outer deadline wins first,
only the preliminary list is retained. No prompt, token-count API call, or
inference fallback is used to obtain missing metadata.

Capacity belongs to the exact advertised selector, not every alias with the same
resolved model ID: native variants can have different windows. Native aliases
are still resolved for the inference request snapshot where the catalog supplies
a resolved model. When discovery supplies no capacity, an observed final SDK
result remains the fallback. Thus a first long tool loop can use an early known
window; if both sources are unknown, only the byte/image budgets and explicit
compaction remain available. Structured JSON-schema output is explicitly
unsupported.
`ToolChoice::None` withholds definitions because the SDK cannot separate the
controls; this changes the prompt/cache prefix.

Early context discovery is adapted from OpenCode v2.2.3; see [NOTICE](NOTICE)
for the source and MIT attribution. The existing prompt, history, authentication,
parallel-tool correlation and process-ownership behavior is unchanged.

The SDK can retry internally. Bruh adds no automatic retry layer and rejects a
repeated model attempt after stream output rather than duplicate visible text or
executable calls. When the attempt follows a completed response (for example
max-output-tokens recovery), the error names that response's `stop_reason`.
A well-formed bruh wire name the request did not advertise (typically a tool
only history still calls, after the catalog changed) is not a provider failure.
It returns to core under the name history used, and core rejects it as a tool
failure the model sees. The CLI would answer such a call itself and infer again,
so the bridge waits up to 500 ms for that response's checkpoint entry to reach
disk, kills the CLI and reports a non-reusable tool boundary. The result batch
then resumes that checkpoint natively, or rebuilds if it never persisted.
The CLI has usually already persisted its own `No such tool available` answer
as a sibling of the call's entry. On resume it splices such siblings back into
the chain and keeps the first result per call, so the append drops exactly
those answers to the checkpoint's calls (atomic rewrite) and nothing else; no
bruh checkpoint can follow an answer bruh never accepted.
A native Claude Code tool the model reaches for unprompted (`Write`, `Edit`,
`Bash`: a bare, unprefixed name) or an invented `mcp__bruh__` name takes the
same path: it returns to core under its own name and core rejects it as an
unknown tool. A malformed name, or any call while tools are withheld, still
fails the response.
**Known limitation:** the CLI's own missing-tool answer can start another API
request before the kill. Some probes saw two API requests before termination.
No native tool execution was observed, but zero wasted inference is not
guaranteed.

Usage comes from each individual model response, not re-added cumulative SDK
query totals. Input includes fresh, cache-read and cache-written tokens. TTFT
includes queueing/catalog/startup time. Measured terminal failures retain known
usage; unseen internal retry spend cannot be reconstructed reliably from the
returned step alone. Runtime errors are never empty successful responses.
Assistant errors retain the pinned SDK's error category (for example `rate_limit`
or `invalid_request`); unrecognized categories become `unknown`. An authentication
failure tells the user that the login may have expired and to run `claude auth login`
with the same `CLAUDE_CONFIG_DIR` if configured, then retry. The failed actor is
closed; a user retry reconstructs from bruh's history. Bruh does not refresh
credentials or launch login automatically. Raw error text, SDK exceptions and
subprocess stderr stay private because they may contain prompts or credentials.
A diagnostic's `message=unknown` means no model response ID was received, not that
the SDK's error category was unknown.
A completed response with no assistant text and no tool call fails; it is
`ResponseFailure::silent` ([provider](../../docs/specs/provider.md)) only when
the message stopped with `end_turn` and its usage was measured. Any other stop
reason, or unmeasured usage, is an ordinary failure.

Runs set the CLI setting `showThinkingSummaries: true`. Opus 4.7 and later
default the API's thinking display to `omitted`, so without it every thinking
block arrives empty and no reasoning reaches a frontend. The setting asks for
summaries and leaves the CLI's own per-model thinking shape alone.

## Plan usage (quota)

`Provider::quota` reports the claude.ai plan allowances that Claude Code's
`/usage` shows, only when a quota view is opened or refreshed: never on
construction, catalog lookup or inference. Bruh still reads no credentials and
does not call the usage endpoint itself. Both steps go through the installed CLI
with this instance's `CLAUDE_CONFIG_DIR` selection, `base_url` and the shared
empty working directory:

1. **Account:** `claude auth status --json`, resolved like the bridge's CLI
   (`BRUH_CLAUDE_PATH` or PATH), bounded to 5 seconds and 64 KiB of output.
   `loggedIn: false` is `Unavailable(AuthenticationRequired)`. The cache key is
   a private, memory-only SHA-256 of the explicit configuration directory,
   `base_url` and the reported `authMethod`, `apiProvider`, `apiKeySource`,
   `email`, `orgId`, `subscriptionType`, `planTier` and `configDirectory`.
   Login expiry is not part of it, so a refreshed token keeps the data. Any
   account, plan, directory or route change discards it. This check runs before
   every cache hit and after every read (about 160 ms measured).
2. **Read:** one prompt-free actor sends the Agent SDK's `get_usage` control
   request (`usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET({ skipBehaviors: true })`).
   The CLI then reads the plan usage endpoint with its own login. No prompt is
   queued, so there is no inference, and the local transcript scan is skipped.
   Only `subscription_type`, `rate_limits_available` and `rate_limits` cross
   the bridge, not session cost. The actor is then killed and its directory
   removed, like the catalog actor.

The pinned SDK 0.3.323 marks `get_usage` experimental. Its typed reply lists the
fixed windows, a derived `model_scoped` list and `extra_usage`. Claude Code
2.1.325 passes the endpoint's whole body through as `rate_limits`, including the
server-defined `limits[]` inventory. A live read on 2026-11-20 and the CLI's
embedded handler both confirmed this. Present `limits`, including `[]`, is
authoritative: `kind` becomes the window label, plus group, display name, model and
surface scope labels, `percent` as a used fraction, severity, `is_active` as
the source's headline pick, and the reset. The SDK documents `percent` as
"Share of the window used, 0-100". `model_scoped` is the CLI's projection of the
same rows and is not repeated. The CLI strips the inventory when it answers from
rate-limit headers. In that case the five fixed windows (`five_hour` is 5 hours,
the `seven_day*` windows 7 days) and the `model_scoped` rows (documented as
per-model weekly windows, scope label `display_name`) are reported. If none of
these is present, the result is `Unavailable(NoData)`. Applicability stays
unspecified, and extra usage and spend are out of scope.

`rate_limits_available: false` means plan limits do not apply (API key,
Bedrock, Vertex) or the login lacks the profile scope. It becomes
`Unavailable(PermissionDenied)` when a `subscription_type` is still reported,
otherwise `Unavailable(NoData)`. An available plan with `rate_limits: null`
means the CLI's own endpoint read failed. That, a bridge or SDK error, and a
CLI that rejects the control request are `Failed(Transport)`, which keeps
same-account data as stale. A malformed reply is `Failed(InvalidResponse)`.
Bridge diagnostics never become quota detail.

Caching is core's `QuotaCache`: memory only, one read at a time, 60 seconds
fresh, a 10-second deadline covering both account checks and the actor, at
least 5 seconds between reads, and capped backoff. In single live samples, a cold
read took 1.25 s and a cached one 150 ms.

## How well it works: evidence

Regular Rust/Node tests are offline; dependency setup and live probes are opt-in.
A separate offline suite, whose harness and captures are not in this repository,
ran the **historically pinned SDK/CLI over genuine-origin loopback HTTPS**, with
fake auth:

- **51 cases, 63 message requests**: expected success/failure boundaries, full
  system/schema fidelity, private transcript import, parallel/reversed results,
  steering, signatures, images and image-count stress, oversized results,
  HTTP/SSE failures, retries, cancellation and payload-artifact audits.
- The suite found real defects missed by mocks: result clipping/file persistence,
  error-image loss, payload-bearing native logs, and post-cancel inference. Fixes
  were re-probed; the remaining missing-tool retry race is explicitly reported.
- The **Rust tests** exercise encoding, malformed histories, full snapshots,
  native checkpoints, health checks, limits, concurrency, installation,
  process-tree teardown and cleanup. The **Node tests** exercise actual MCP
  schemas/metadata, native resume and mock SDK protocol races.

The installed-CLI change was checked with SDK **0.3.323** and Claude Code
**2.1.321**: 13 fake-auth replay cases passed for catalog, text, tools,
parallel/reversed results, history reconstruction, retained turns, native
checkpoints, health probes and cancellation. Hooks did not execute and all
query directories were removed. A separate native-auth, prompt-free catalog
check advertised `fable` resolving to **claude-fable-5-2**, with a **1,000,000**
token context window. These checks do not re-record the historical fixtures.

A **four-request native-auth smoke run** on the Sonnet alias, effort `low`, passed:

| Case | Wall time | TTFT | Cache-read input |
|---|---:|---:|---:|
| Cold inert arithmetic call | 3.707 s | 3.034 s | 0 |
| Retained tool continuation (`SUM=5`) | 1.495 s | 1.415 s | 1,073 |
| Result-ended reconstruction (`SUM=5`) | 2.109 s | 2.020 s | 0 |
| Fresh text (`SDK_OK`) | 2.301 s | 2.164 s | 0 |

These are **single samples, not benchmark averages**. The rebuilt arithmetic case
also changed system instructions, so its cache miss cannot be attributed solely
to reconstruction. SDK-reported context was 1,000,000, not a tested admission
capacity. Tiny tasks do not establish coding quality or
long-running agent reliability.

A further **three-request live image run** verified the discovered error-image
adaptation end to end. With the same system and result-ended history, both the
parked and reconstructed routes correctly identified a synthetic red image whose
color was not disclosed in the prompt. Parked: **0.937 s**, 1,064 cached input
tokens; rebuilt: **3.229 s**, no cache read. These are also single samples. An
earlier one-request probe failure exposed the valid empty-argument-string case;
the harness and unnecessary cache invalidation were fixed and regression-tested.
Total live inference across those two earlier
probes: **eight requests**, no host tool execution.

### Current live context and native-CLI comparison

A new live-service run with the existing official Claude login verified early
capacity discovery (**1,000,000 before inference**), the inert arithmetic call,
parked continuation, result-ended reconstruction, and fresh text. The tool call
finished in **2.568 s**, its retained continuation in **0.962 s** (1,073 cached
input tokens), and reconstruction in **1.760 s**. Cold catalog discovery took
**1.196–1.729 s**, separately from inference; the catalog cache lasts 60 seconds.

For a tiny text-only comparison, both paths used the exact pinned **Claude Code
2.1.292**, resolved **claude-sonnet-5-5**, effort **low**, the same explicit short
system prompt and `Reply exactly SDK_OK.`, with tools/settings/hooks disabled.
This compares the provider with native `claude -p`, not the default interactive
Claude Code prompt/tool experience or full bruh coding workloads.

| Path | Samples | Median wall time | Observed range | Input tokens | Output tokens |
|---|---:|---:|---:|---:|---:|
| Native CLI | 3 | 1.526 s | 1.440–2.325 s | 609 | 8 |
| Bruh SDK provider | 4 | 2.987 s | 1.729–21.288 s | 610–612 | 8 |

These are sequential convenience samples, not a randomized or interleaved
benchmark. The provider row deliberately includes the slow **21.288 s** fresh
reply from the first smoke, rather than hiding it; three subsequent provider
samples were 1.729, 2.443 and 3.530 seconds. We cannot attribute the outlier or
latency differences to local bridge overhead versus service variance or native
internal retries. No speed parity or coding-quality claim follows. All replies
and the tool handshake were correct. This new run used ten small live model
requests: four provider smoke requests, three native comparisons and three
provider text repeats; no host tools were executed. A subsequent four-request
live smoke after the catalog-fallback review fix also passed early discovery,
tool continuation, reconstruction and fresh text. It is not folded into the earlier
latency comparison.

### Prompt cache across runtimes

Offline, against the pinned CLI with raw request capture, every transition kept
the previous request's complete content (tools, system, messages; ignoring
`cache_control` markers and the per-request billing header) as a prefix: live
continuation, native resume after the runtime was killed at a final answer and at
a tool boundary, resuming an earlier checkpoint after an auxiliary branch, and
resume after a reconstruction. A reconstruction of the same history shared only
the tools and system.

Live, Sonnet, effort `low`, a ~32K-token conversation, a fresh provider instance
for each restart (`live_cache_probe`, six requests):

| Step | Cache read / previous request's input |
|---|---:|
| Live continuation | 31,880 / 31,866 |
| Restart at a final answer (record from disk) | 31,916 / 31,884 |
| Restart at a tool boundary (results appended natively) | 31,916 / 31,920 |
| Auxiliary branch (live continuation) | 32,033 / 32,037 |
| Main turn after the branch (resumed at the earlier checkpoint) | 32,033 / 32,037 |

A first run killed the provider immediately after the tool call, before the CLI
had written that entry; the resume check refused it and the request rebuilt with
a full miss. That run motivated the settle window above. Single samples.

```sh
cargo test -p bruh-claude-code-sdk
npm ci --prefix crates/claude-code-sdk/bridge --omit=optional --ignore-scripts --no-audit --no-fund
npm test --prefix crates/claude-code-sdk/bridge
# Explicit account-usage probes after setup:
cargo run -p bruh-claude-code-sdk --example live_probe -- --live
# Optional explicit dependency setup from the same build, not binary installation:
cargo run -p bruh-claude-code-sdk --example live_probe -- --live --setup
# Three text-only live samples, plus separately timed prompt-free catalog discovery:
cargo run -p bruh-claude-code-sdk --example live_probe -- --live --text-only
cargo run -p bruh-claude-code-sdk --example live_media_probe -- --live
# Cache reads across live continuation, restarts and an auxiliary branch:
cargo run -p bruh-claude-code-sdk --example live_cache_probe -- --live
# Passive plan-usage read (no inference); prints meter facts, not identity:
cargo run -p bruh-claude-code-sdk --example live_quota_probe -- --live
```

**Assessment:** useful and concretely tested for bruh-controlled tool loops, with
real retained-query cache benefit. Still experimental: private transcript imports,
native framing/transformations and SDK-internal retries are genuine compatibility
costs, not a transparent replacement for a stateless API transport.

Design reference: [pi-claude-bridge](https://github.com/elidickinson/pi-claude-bridge)
by Eli Dickinson, reviewed at `5fb69c49e1548add3686dfeecd1a040001622e6d`.
The parked-inert-MCP boundary is independently implemented here; no prompt
censorship or credential handling was copied.
