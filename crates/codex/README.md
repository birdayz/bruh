# Codex provider

Talks to the ChatGPT Codex backend (OpenAI Responses). The seam it implements is
specified in [`docs/specs/provider.md`](../../docs/specs/provider.md); this file
and the doc comments in `src/` specify what is particular to this provider.

## Which login this uses

Your ChatGPT login, the one the Codex CLI uses. Bruh handles it: `bruh providers
codex/default login` runs the browser sign-in with the OAuth client ID of OpenAI's
Codex CLI, and bruh saves the tokens in the CLI's own file, `~/.codex/auth.json`, or
in `auth_path`. If the CLI is already signed in, bruh uses that login without asking
again. It refreshes the tokens and sends them to OpenAI's Codex backend
(`chatgpt.com/backend-api`) with the CLI's `originator`, `codex_cli_rs`, because the
backend refuses ones it does not know; with `base_url` set, model requests carry them
to that gateway instead. Requests count against your ChatGPT plan.

This is not OpenAI's "Sign in with ChatGPT" for third-party apps, which uses a client
registration per app and the public API. Bruh is not affiliated with OpenAI, and
OpenAI has not reviewed or approved this provider. Your agreement with OpenAI applies.

## Instance settings

`Codex::from_settings(Settings)` validates and constructs one provider without
reading credentials or making a request. `Settings` accepts `client` (`native`
by default), `transport` (`auto` by default), and optional `auth_path`. Unknown
fields are rejected. The existing constructors and builders remain available.

`auth_path`, when present, must be an absolute path to a Codex-format auth file.
It selects that instance's credential source for inference, model catalogs and
quota reads; credential refresh writes back to that same file. Omit it to keep
using `~/.codex/auth.json`. Construction does not require the file to exist yet.
Separate instances can select separate files; this does not implement automatic
account switching or quota fallback. `begin_login_at(absolute_path)` starts the
existing OAuth flow with the selected save destination; `begin_login()` retains
the default CLI credential path.

## Gateway routing

Optional `base_url` selects an absolute HTTP(S) API prefix, e.g.
`https://gateway.example/llm/v1/providers/codex`. Responses append `/responses`;
catalogs append `/models?client_version=999.0.0`, keeping native catalog shape.
Userinfo, query strings and fragments are rejected. No direct-backend fallback
or redirects are allowed.

`api_key_command` is a direct argv array (default empty), requiring `base_url`.
Successful helper results are cached per provider instance for five minutes, only
in memory as sensitive header values. Catalog, native/upstream inference and image
requests share this cache; concurrent misses run one helper at a time. Failures and
cancelled calls are not cached. Gateway 401s invalidate it for future requests,
without retrying or resending the refused request. The helper runs without a shell.
Its trimmed UTF-8 stdout is the value of `{api_key}` in `extra_headers` (below); the
native OAuth bearer and ChatGPT account ID go out alongside it. The helper has a 10-second deadline and 16 KiB
output limit, discards stderr, is killed on cancellation, and reports only safe
error categories. Empty, multiline or invalid header output fails closed. No key
is stored in settings. Without a helper, only native credentials are sent.

`extra_headers` maps header names to value templates, with the
[rules every provider shares](../../docs/specs/configuration.md): literal text,
`{conversation_id}`, and `{{`/`}}` for braces. Here a template may also use
`{api_key}`, the helper's output. A helper and `{api_key}` need each other: one
without the other fails startup. The headers go out on Responses requests (HTTP and
the websocket handshake), image requests and catalog requests, never on quota reads or
OAuth refresh. Image and catalog requests have no conversation, so a header that
uses `{conversation_id}` is left out of them. Values that carry the key are marked
sensitive, and response headers that echo it are redacted in diagnostics. Headers
the provider sets itself (`authorization`, `chatgpt-account-id`, `originator`,
`session-id`, ...) are refused.

```yaml
providers:
  codex:
    gateway:
      base_url: https://gateway.example/llm/v1/providers/codex
      api_key_command: [gateway-cli, print-key]
      extra_headers:
        x-gateway-key: "{api_key}"
```

Image generation uses the images routes beside the routed Responses endpoint
(`<base>/images/generations`, `<base>/images/edits`) and the same gateway headers.
Both clients support routed HTTP. Gateway auto is forced to HTTP; explicit
websocket is rejected. Gateway 401s do not mark the native login refused or
trigger refresh-and-resend. OAuth refresh stays on its native endpoint without
gateway headers. Quota for routed instances reads the native `chatgpt.com` usage
endpoint with the native OAuth bearer and account ID, like refresh: the gateway
does not forward `GET /wham/usage`, and the helper never runs nor is its key sent
there. Direct instances retain their existing redirect policy.

## Client modes

`Settings.client` selects `native` (default) or `upstream`. The setting is
fixed per provider instance: an edit to `config.yaml` rebuilds the instance for
later selections, and a running conversation keeps the one it has. Unknown Codex settings or client values fail startup.
The clients are distinct routes: there is no automatic fallback or mixed-decoder
recovery. Authentication and neutral request construction are shared; model
catalog and image-generation routes are unchanged.

**Native** is Bruh's existing Responses decoder. The snapshot reconciliation,
terminal validation, opaque replay and exact HTTP/SSE diagnostics described below
are native-client guarantees, not a promise about the upstream trial.

**Upstream is experimental.** The trial imports `codex-api` and `codex-client`
from OpenAI Codex, pinned to
[`0c329ad2c9d5a2592128a1d536c66e16f9397e46`](https://github.com/openai/codex/tree/0c329ad2c9d5a2592128a1d536c66e16f9397e46/codex-rs).
These are workspace source imports, not a published, stable SDK. Integration
requires the pinned websocket-fork patches and the three Rama utility versions
from upstream's lockfile. Revision updates are deliberate dependency/protocol
migrations and must replay recorded fixtures before installation.

The direct-decoder trial's adapter uses the stock `ReqwestTransport`,
typed `ResponseEvent` conversion, and telemetry to retain original item-done
JSON, terminal usage and empty-output classification evidence. It does not run
native snapshot reconciliation as a compatibility guard, normalize raw framing, or
substitute native results when upstream rejects a stream. A measured ordinary
completion containing only reasoning and blank assistant text is marked
`ResponseFailure::silent`, just as in native. Unowed informational steps treat
this as a quiet end of step, while owed steps (such as human questions,
delegated requests, or post-tool turns) retry boundedly and surface the failure
if all attempts stay empty ([provider](../../docs/specs/provider.md)); direct
provider and auxiliary consumers likewise receive the typed absence of usable output.
Telemetry only certifies the absence of meaningful output for this classification. Refusals,
unsupported/malformed items, nonblank snapshots skipped by the SDK, interrupted
turns and ambiguous terminal metadata cannot be treated as silence. It never
recovers raw snapshots into successful output.

Cancellation retains an owned handle to release the response source, including
when upstream's parser runs in a spawned task. This thin adapter does not preserve
every native-client contract.

The selector changes the decoder, not the compiled dependency feature set.
Importing the SDK unifies reqwest features for **both** modes: HTTP/2 becomes
available (ALPN prefers `h2`), `.text()` gains Content-Type/BOM charset decoding,
and system-proxy discovery includes macOS/Windows OS fallback. Bruh's explicit
Rustls and webpki-root selection remains in force. The added cookie capability
does not install an automatic cookie store; response compression and DNS behavior
are unchanged. The same feature set applies to every other reqwest 0.12 client in the
binary, whose default TLS backend becomes the system's (OpenSSL on Linux), so each
production client selects Rustls explicitly with `use_rustls_tls()`. Selecting native retains its decoder but is not a binary-identical
rollback to a build without the SDK dependencies.

Known differences in the pinned official decoder:

- An event without its final SSE delimiter is dropped at EOF, unlike native's
  acceptance of a valid complete terminal event at connection close.
- Completed text/content-part snapshots, refusal parts, and terminal
  `response.output` are not reconstructed as native does. Item-done events are
  the primary typed item source; silently skipped or unknown fields/shapes do
  not become recovered native output.
- Typed item serialization is lossy. Retaining raw item-done values can preserve
  their opaque extras, but does not recover absent snapshots, terminal-only
  items or every serving-model/provenance distinction.
- Serving-model provenance follows official `ServerModel` events from HTTP
  `OpenAI-Model` or event `response.headers`; payload `response.model` alone is
  ignored. Native's terminal payload-model precedence does not apply.
- SDK `ApiError::Stream` conflates transport interruptions, framing failures and
  malformed completed events. The trial deliberately treats this whole variant
  as transient independently of displayed output; core alone decides whether
  replay is safe. Native's finer failure distinctions remain.
- Stock HTTP errors carry less faithful response evidence than native's exact
  version/header/raw-byte dumps. Do not expect native diagnostic fidelity.
- The API exposes rate-limit/model metadata and websocket support, but their
  presence in the dependency does not mean Bruh uses every capability.

Core remains the sole automatic replay owner in both modes. SDK HTTP retry
configuration is `max_attempts: 0`; bounded authentication refresh stays separate.
Selecting upstream does not adopt the Codex CLI's agent loop, tool execution,
stream-recovery policy, retry budget or every request header. It is **not 100%
Codex CLI parity**.

## Transport selection

**Implemented, experimental.** `providers.codex.<instance>.transport` selects `auto` (default), `http`, or
`websocket`, fixed per instance like `client`. Native remains HTTP for auto/http; native plus
explicit websocket fails validation without network I/O. Upstream auto prefers
the official SDK websocket route. Explicit http/websocket pin that route without
transport fallback; neither transport switches client backends.

Auto may select HTTP when preflight proves the SDK's typed websocket request
cannot represent the original request losslessly (for example unknown native
extras, refusal shapes or unsupported effort). Only unsupported-handshake statuses 400/404/405/426/501 or the 30-second
connection timeout may also fall back **before `response.create` is sent**.
Network, TLS/certificate, policy, authentication and proxy-authentication errors
do not trigger fallback: the SDK conflates TLS verification with generic network
errors, so all such network errors are conservatively excluded. Once sending
starts, no provider-internal HTTP fallback is permitted: an ambiguous send or
later failure is returned to core. The separate core-owned exhausted-budget
fallback stage is described below. A post-create 401 marks the login
refused without refresh-and-resend or fallback. Core remains the only retry owner;
bounded authentication refresh is separate and only safe before send.

Websocket requests carry the full history every time. There is no
`previous_response_id`, incremental upload or bandwidth optimization promise.
As in the official client, instructions become a leading developer message. The
conversion follows the SDK by omitting all input item top-level IDs/status,
including nonempty IDs. The replay comparison exempts these documented identity
fields, optional nulls, empty reasoning content, and empty annotations/logprobs,
not arbitrary field loss. Nonempty known annotations/logprobs are retained when
the SDK represents them. Other data loss forces auto to HTTP or explicit
websocket to fail before send.

Idle websocket connections are reused by conversation ID, capped at 16 and
expired automatically after 60 seconds idle. No conversation ID means no cache.
Concurrent active calls own independent connections; model, auth or account
changes invalidate reuse. Cancellation closes the receiver and aborts the pump
cooperatively; unlike the HTTP source owner it does not promise synchronous
socket release.

Websocket TLS uses the official SDK's Rustls native-root factory with AWS-LC;
custom CA selection checks `CODEX_CA_CERTIFICATE` before `SSL_CERT_FILE`. It is
not Bruh's shared HTTP Rustls/webpki-root contract. SDK `ReqwestDefault` proxy
selection delegates to the forked tungstenite environment-proxy handling:
unlike HTTP's macOS/Windows OS-proxy fallback, websocket proxy discovery is
environment-only. A transport trial must account for these distinctions.

## Sampling retry process

**Implemented.**

Core is the only sampling retry loop: five retries by default, 200ms exponential
base with +/-10% jitter and a bounded local cap. Explicit user policy overrides
these defaults. Native and upstream classify transience independently of visible
output. Partial text/reasoning may be retried, with explicit retry boundaries;
failed-attempt data never becomes durable response Items or executable tools.
Only successful `Response.items` is authoritative. Core pins open/private output
at admission: `Event::Retry.reset_output` is true only for open-output generations.
Auxiliary retries/notices never reset an active main-conversation display draft.
Provider-emitted committed
Items/tool-start/tool-end still block replay conservatively. Measured terminal
`ResponseFailure` is nonretryable even through error context wrappers.
An unmeasured `response.failed` or `error` event is transient in both clients
unless its code is one the official client treats as final
(`context_length_exceeded`, quota and spend codes, `usage_not_included`, the
policy codes, `invalid_prompt`, `flex_unavailable`). The service sends one with
an empty id and "the upstream ended the stream before it finished" when its
model backend drops a stream.

SDK HTTP retries remain disabled (`max_attempts: 0`); websocket sampling has no
internal response retry. A failed connection is dropped; core retries use a fresh
connection. Only upstream auto can offer a single core-owned HTTP fallback stage
after its websocket sampling budget is exhausted, and only for a typed actual
sampling failure **after upgrade**. TLS, auth, policy and negotiation failures do
not qualify. Native, explicit HTTP and explicit websocket never offer this stage.
Core emits a `provider_retry` notice (or `provider_retry_auxiliary` for a closed
private output), resets the fallback-stage budget/server
deadline and uses the same full conversation; there is no hidden after-create
provider resend. This is distinct from the safe pre-send auto selection above.

Auto remembers HTTP fallback for that conversation for the provider process,
bounded to the 256 most recent identities. Direct calls without a conversation
ID use the provider's default session identity for this transport preference
(not websocket connection caching). It does not borrow server history or claim
incremental upload. Provider server retry deadlines are honored by core
without local-cap clamping/restarting. These choices adopt an official-style
retry process, not complete Codex CLI orchestration/history semantics.

Websocket diagnostics retain close code/reason separately from application data,
with escaped reasons and missing payload distinguished from empty reason. Typed
errors and received text/binary body/counts remain intact; close control frames do
not count as application data or invent HTTP statuses.

## Authentication

**implemented.** Codex shares `~/.codex/auth.json` with the official `codex`
CLI. `bruh providers codex/default login` writes that file through OpenAI's
authorization-code flow with PKCE, presented as `google-ai-ultra`'s is
(loopback redirect, or a pasted redirect URL or code). The provider refreshes
five minutes before expiry. HTTP requests and websocket upgrades may retry a 401
once after refreshing, before a response-create send. A websocket 401 after
`response.create` marks the login refused without refresh-and-resend or fallback.

A refused login is a state, not only an error message. OpenAI revokes every
session when an account's sign-in changes — enrolling a security key does it —
and then refuses the access token (401) and the refresh token (400/401) alike.
The provider remembers a digest of the refused access token, and `ready()` fails
while the saved login still holds that token. Any new login clears it, including
one written by the official CLI. A 5xx or a transport failure says nothing about
the login and marks nothing.

Frontends act on `ready()`, never on error text. Ctrl-P offers sign-in instead of
a stale catalog, and when a turn fails while its provider is no longer ready, the
terminal UI opens the same sign-in panel at once. The failed request left its
prompt in history, so after signing in the next message continues; nothing is
resent on its own. The second factor belongs to the browser: Bruh hands over an
authorization URL and waits for the redirect, so a security key, passkey or TOTP
works wherever the browser supports it.

## Subscription quota metadata

**Implemented, optional human metadata.** `Provider::quota` reads passive
`GET /backend-api/wham/usage`, independently of native/upstream Responses and
HTTP/WebSocket selection. It derives the origin from the configured Responses
endpoint, accepts only HTTPS `chatgpt.com` or `chat.openai.com` on port 443, and
never follows redirects. Loopback HTTP is accepted only in compiled unit tests.
It sends the existing subscription bearer token, `ChatGPT-Account-ID`, and a
user agent; it never sends `x-openai-codex-luna-reserve`, a model/prompt, or a
credit purchase, grant, top-up or redemption request. API-key mode is not a
subscription source. No login or broader OAuth scopes are requested.

The protocol baseline is the pinned official revision
`0c329ad2c9d5a2592128a1d536c66e16f9397e46`, backend-client's passive usage read
and generated backend window/additional-limit schemas. An authorized passive
HTTP 200 was verified on 2026-10-14; its whitelist-sanitized recording and a
separately identified official public test fixture live in
[`tests/fixtures/quota`](tests/fixtures/quota). This is not a stable public API
or evidence that every plan has the same inventory.

Normalization is data-only and atomic. Root pool IDs use `codex`; additional
pool IDs use the established `metered_feature`, combined with `status`,
`primary` or `secondary` roles. Missing IDs stay missing; display labels are
inert optional upstream data, never identity or model matching. Duplicate pool
IDs fail rather than fabricate stable IDs. Parent `allowed` and `limit_reached`
are independent facts on status-only unknown meters, not copied onto windows.
Percentages in [0,100] become used fractions; invalid/missing values stay unknown.
Positive exact duration seconds and valid absolute reset seconds are preserved;
relative reset seconds do not manufacture missing timestamps. Window absence
is not zero usage. All applicability is unspecified: pool names and
`normal_model_slug` do not establish exact quota membership. Credits, unlimited
credit balances, workspace spend controls and upsells are intentionally omitted.
No provider code formats presentation strings or chooses a headline meter.

An explicit empty additional array with no ordinary pool is a known empty
inventory; missing/null inventories with no pool are unavailable no-data.
Malformed inventory structure, more than 256 projected meters, labels/IDs beyond
4096 bytes, and bodies beyond 1 MiB fail atomically. Invalid individual values
remain unknown. Returned errors contain only safe categories and bounded retry
advice, never auth paths, account identifiers, raw headers/bodies or backend
banners. Quota-only 401/403 and source failures do not change generation readiness;
only the existing independently verified OAuth refresh `Refused` verdict can
update shared authentication readiness.

Each provider instance owns the shared neutral memory-only quota cache: on-demand
reads, 60-second local freshness capped by resets, 10-second overall deadline,
at least five seconds between completed attempts, bounded retry advice/backoff,
and singleflight/cancellable shared work. Existing credential refresh and its
synchronization are reused. Account, auth path, authenticated origin and credential
fingerprints are checked before hits and after fetches; token/scope rotation is
conservatively treated as unproved continuity and clears old observations.
A changed identity also rejects late completion. Failed refreshes retain data
only for the same verified identity; auth loss clears it. Provider listing,
model navigation, generation and streaming quota hints do not fetch or merge
subscription metadata.

## Model catalog and efforts

Bruh fetches its model catalog from the Codex API with a future SemVer client
version (`999.0.0`) so minimum-client-version gates do not hide models. Each
provider instance owns an in-memory cache for one hour, measured with a monotonic
clock. The next catalog request after expiry refreshes from the API, including
in long-running sessions. Failed fetches are not cached, so the next lookup retries.

The optional catalog `display_name` is exposed unchanged for its exact model ID,
including any qualifiers. Missing or blank names have no display label; model IDs
and request behavior are unchanged.

Bruh neither reads nor writes `~/.codex/models_cache.json`. That file belongs to
the Codex CLI and may contain a narrower, client-version-filtered catalog even
when freshly written. It must never seed or replace Bruh's catalog. Only the
OAuth credentials are shared with the CLI.

Codex intersects catalog efforts (including the default) with the Responses
wire vocabulary: `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, and `max`.
A catalog can advertise levels ahead of the request endpoint, such as `ultra`;
these are not offered or silently mapped to a different effort. This is a
provider-local protocol constraint, not a fallback model catalog. Unsupported
explicit or configured fallback efforts are rejected before sending a response
request, even when the caller bypasses the picker.

Effort goes out as `reasoning.effort`. Requests, including explicit supported
efforts, consult the catalog for model capability policy. An advertised supported
level is kept; otherwise the model's advertised default or first supported wire
level is used. Explicitly empty effort lists omit the field, and omitted catalog
capabilities retain the configured request shape. A nonempty list containing only
unsupported wire levels fails instead of inventing a fallback. The optional
`supports_reasoning_summary_parameter: false` omits `reasoning.summary`; absent
metadata keeps the current `auto` summary.

A reasoning item's summary parts are separated by a blank line (`\n\n`), as the
Codex CLI renders them: both clients emit a `"\n\n"` reasoning delta when
`response.reasoning_summary_part.added` arrives with `summary_index > 0`, and
the neutral reasoning text joins the parts the same way, so the concatenated
live deltas equal the saved text. Only the display text changes; the opaque wire
item is replayed verbatim.

## Opaque replay (native response guarantees)

Assistant messages and reasoning replay their original wire values only when
provider and exact-model provenance match and their known Responses fields pass
structural validation. Message content/role/phase and reasoning summary/content
are validated; IDs, status and encrypted content remain optional as on the wire.
Unknown extra fields are preserved unchanged. A malformed own blob is demoted to
its neutral text instead of being replayed; foreign blobs are gated before their
shape is inspected. Codex reasoning does not require an Anthropic-style signature.
When the response reports a serving model, that identifier—not the request's
alias—is the provenance of its native output. Terminal model metadata takes
precedence and completed snapshots are decoded under it. Missing model metadata
retains the requested identifier for legacy compatibility. Aliases do not bypass
the exact-model replay gate; canonical alias resolution remains a follow-up.
Native function-call metadata is preserved only when its call ID and argument
string still match the neutral call. Its wire name and call ID are re-encoded
consistently with neutral history and results, so non-`call_` IDs are still
normalized on both sides; provenance-aware native ID retention is not implemented.

## Final assistant-message classification

For turn/request reply selection, `Provider::is_final_message` accepts only
assistant messages. A structurally valid Codex-owned message is final when its
`phase` is exactly `final_answer`, or absent/null for legacy compatibility.
`commentary`, `partial_answer`, unknown phases and malformed Codex-owned metadata
are never promoted to final replies. Invalid owned metadata does not fall back to
the neutral text as a final answer.

Classification validates the retained Codex value against its recorded model,
not the requested model alias. This preserves the phase distinction when the
serving model differs from that alias; it does not relax the separate exact-model
replay gate above. Assistant items without Codex-owned metadata, including neutral
items carrying another provider's opaque data, retain the legacy final fallback.
This selects successful completion text, not the last committed assistant message
retained as context when a turn fails or stops.

## Image generation

`Codex::generate_image` calls the routes the official CLI's `image_gen.imagegen` tool
uses (codex-rs `ext/image-generation`, `codex-api/src/endpoint/images.rs`),
recorded through a TLS-intercepting proxy from `codex exec` 0.160.1 on a Pro
subscription (2026-11-27). No reasoning model takes part.

Request, `POST https://chatgpt.com/backend-api/codex/images/generations`:

```http
authorization: Bearer <access token>
chatgpt-account-id: <account id>
originator: codex_exec          # Bruh sends codex_cli_rs; also accepted
x-codex-image-turn-id: <uuid>   # the CLI's turn id; any fresh UUID is accepted
content-type: application/json
version: 0.160.1                # CLI only; not required
```
```json
{ "prompt": "...", "background": "opaque", "model": "gpt-image-2",
  "quality": "auto", "size": "auto" }
```

`images/edits` takes the same body plus
`"images": [{ "image_url": "data:image/png;base64,..." }]` (the CLI allows
up to five, and its request type also has a `{ "file_id": ... }` form). The
response is JSON, not a stream:

```json
{ "created": 1795800251, "background": "opaque",
  "data": [{ "b64_json": "<PNG>", "generation_id": "<uuid>" }],
  "output_format": "png", "quality": "low", "size": "1536x1024",
  "safety_identifier": null,
  "usage": { "input_tokens": 27, "output_tokens": 343,
             "output_tokens_details": { "image_tokens": 343, "text_tokens": 0 } } }
```

Response headers carry the image quota: `x-codex-active-limit: imagegen_premium`,
`x-codex-plan-type`, `x-codex-primary-used-percent`,
`x-codex-primary-window-minutes: 1440` and `x-codex-imagegen-request-id`.

Measured on that account, not documented:

- **The backend picks model, size and quality itself.** `model` values
  `gpt-image-2`, `gpt-image-1.5`, `gpt-image-2.5-sunburst` and
  `totally-made-up-model`, `quality` `high` or `medium`, and `size`
  `1024x1024`, `1024x1536` or `2048x1152` all returned the same
  1536x1024, quality `low`, 343 image tokens for the same prompt. The older
  route (Responses with the built-in `image_generation` tool) echoes the tool
  config rewritten to `"model": "gpt-image-2-codex", "quality": "auto",
  "size": "auto"` whatever was sent.
- **Size follows the prompt.** Appending `Aspect ratio: 16:9, landscape.`
  gave 1672x941; `1:1, square` 1254x1254; `9:16, portrait` 941x1672;
  `4:3, landscape` 1448x1086; `3:2, landscape` 1536x1024. Bruh appends that
  sentence for the requested ratio.
- **Quality follows the prompt too.** A short prompt gets `low`; a detailed
  illustration prompt got `medium` (515 image tokens). `high` was not seen.
- **Plans.** On the free plan the route answers `403 {"detail":"Forbidden"}`,
  the Responses route drops the `image_generation` tool from `tools` (a
  forced `tool_choice` fails with "not found in 'tools'"), and the CLI hides
  its image tool (`PlanType::Free`). A request without a user agent passes
  Cloudflare; one with Python's default user agent gets an HTML 403.
- About 9 to 17 seconds per image.

## Images

`function_call_output.output` is a string on this API, so an image in a tool
result follows as a user turn naming the call id.

## Output limit

Bruh sends no `max_output_tokens`, so the service applies its own reply budget.
It stopped two recorded replies at exactly 128,000 output tokens, after about 43
minutes each.

A `response.incomplete` terminal whose `incomplete_details.reason` is
`max_output_tokens` is an output-limit stop: `ResponseFailure::truncated` in
both clients and on both transports ([provider](../../docs/specs/provider.md)).
Core discards the reply, records its usage and samples the step again with a
notice. It must be well formed and carry valid usage; without a measurement it
is an ordinary error. Any other reason (`content_filter`, none) stays an
ordinary measured failure.

Before that terminal the service closes the item it was writing with
`status: "incomplete"`. A cut-off function call's `arguments` are then not valid
JSON. Such an item is never decoded, committed or executed, and a
`response.completed` after one is a failure. Recorded in
`tests/fixtures/cutoff_tool.sse` and `cutoff_tool_ws.jsonl` with
`max_output_tokens: 300`.

The upstream SDK reports only the reason (`ApiError::ResponseIncomplete`); the
usage comes from the raw terminal frame, and a truncation needs both. The SDK
also drops `response.function_call_arguments.delta`; the raw frames still set the
first-token time, as the native client does, so a reply that is all tool-call
arguments has one.

## Request limits

`request_limits`: no image count and 500 MiB per request — measured, not
documented. OpenAI's API documentation says 50 MB and 500 images; this backend
answered a request carrying 499 MiB of valid images and refused 500 MiB with a
Cloudflare 413, and answered 6500 images in one request, so the count is bounded
only by the context window. Measuring takes valid images: an invalid one is
refused ("The image data you provided does not represent a valid image") before
size or count is checked.

Per image, core sends this provider copies fitted to 2048 pixels on a side
(`image_edge`): the size the service scales a high-detail image to fit anyway,
and the `MAX_DIMENSION` the official Codex CLI resizes to before upload
(`codex-rs/utils/image`). Larger costs upload, every step, for nothing the model
sees. No byte cap (`image_bytes`): a request carrying 62 MiB images was answered.

## Transport

The following framing, snapshot and diagnostic guarantees describe **native**.
Shared request routing, retry ownership and connection settings are called out
separately; upstream decoding differences are listed under Client modes.

Cache routing: the conversation identity goes out in both the `session-id`
header and the `prompt_cache_key` body field. Within one agent turn, HTTP
captures the first `x-codex-turn-state` response header and replays it as a
request header. WebSocket captures the same token from the upgrade response or
stream metadata and replays it in `response.create.client_metadata`. A new
turn starts with no token, even on a reused socket. A change of conversation,
provider instance, or credentials drops the previous token. Turn state lives
only in memory and is not part of the conversation or journal.

The stream ends at the successful `response.completed` event, rather than
requiring a clean HTTP body shutdown afterward. A valid final event without its
newline is also accepted when the connection closes. A stream that ends before
that event is never promoted to success from plausible-looking partial items.

Completed item, text and content-part snapshots are reconciled by output/content
index; a nonempty terminal `response.output` supplements item-done snapshots,
while an empty array does not delete them (all three recorded streams carry
`output: []`). Missing or empty message content parts can be recovered from
matching completed text/content parts, not from partial deltas. The message's
content array itself must be present and valid. Overlapping snapshots
produce one item, never duplicate tool calls. Conflicting identities/text and
malformed supported content fail explicitly. Message refusal parts become visible
assistant replies. Snapshot-only text, or its unstreamed suffix, is displayed
once without inventing a first-token timestamp. If a missing suffix belongs before
later output already displayed, completion fails explicitly rather than corrupting
the append-only transcript; ordered buffering for that mixed-stream case remains
a follow-up. Invisible auxiliary deltas do not advance the display watermark.
Empty/reasoning-only completed responses with valid usage remain measured
failures, not automatic retries; diagnostics include bounded content types and
completed-text lengths. Because `response.completed` is the only ordinary stop
(incomplete and failed responses fail before this check), such a response is
`ResponseFailure::silent` ([provider](../../docs/specs/provider.md)), the model
saying nothing; without measured usage it is an ordinary error. Failed HTTP responses, stream decoding and usable-output
validation include the HTTP version, status, response headers and full received
body (including raw SSE framing and unknown fields). Diagnostic capture buffers
the entire received body in memory, without
a separate size cap, and discards it on success. Capture stops when normal stream
processing stops, including at `response.completed`; it never drains a connection
just for diagnostics. Interrupted streams therefore include only the received
prefix, and bytes already received after a terminal event in the same chunk are
included. Request headers, credentials and request bodies are not captured;
sensitive response headers (including cookies and authorization) are redacted.
In the dump, control characters other than newlines and tabs are escaped for
terminal safety; non-UTF-8 bodies are shown as lossless hex bytes. Response bodies
are not redacted and can contain generated text, encrypted reasoning, tool arguments or echoed
sensitive data (including response-side copies of instructions). Treat these
diagnostics as private.

**Implemented diagnostic boundary:** capture remains full, private and uncapped,
but the report is attached through core's typed summary/report gate rather than
ordinary error text. Human error/retry notices, UI and private auxiliary-failure
records may retain the full report. Automatic delegated replies, `last_problem`,
tool/model results and stop-checker feedback receive only the tagged brief
summary, not arbitrary outer context or raw HTTP/WebSocket bodies. Known HTTP
failures use status-only summaries; unknown cause chains use a short safe label rather than echoing an SDK
HTTP error body or arbitrary payload. The diagnostic attachment's own
Display/Debug is summary-only, but alternate anyhow cause-chain formatting may
still expose an untrusted original cause. Model boundaries must call `model_error`
before flattening; explicit human formatting retrieves the full chain/report.
Typed measured failure, interruption, refused-login and retry-deadline causes survive wrapping.
This is not prefix stripping or provider-specific text parsing in core. A user
may still authorize explicit reading of a saved log as task source material; the
restriction is on automatic injection into model context. OAuth refresh failures
follow the same split: the model summary contains status/login guidance,
while the already-read decoded error response text is a private report, explicitly
labelled decoded rather than raw-byte evidence. Refused-login fingerprints for
400/401 remain intact. Successful OAuth responses/credentials are not dumped.
SDK HTTP error sources are sanitized for body/header/URL payloads while retaining
status and retry advice needed for classification and scheduling; the private
report retains human diagnostic detail.

Transient failures (`is_retryable`): connection and stream interruptions, and
all HTTP 5xx statuses (including 507). HTTP 408 and 429 are not classified as
retryable. Separately, the SDK's typed temporary `ApiError::RateLimitExceeded`
from a stream/websocket is transient and supplies retry-after advice to core;
`QuotaExceeded` remains nontransient. This does not reclassify raw HTTP 429/408
or other HTTP 4xx as retryable. The HTTP classification matches the official
Codex transport at
[`0c329ad`](https://github.com/openai/codex/blob/0c329ad2c9d5a2592128a1d536c66e16f9397e46/codex-rs/codex-client/src/retry.rs),
with `retry_5xx: true` and `retry_429: false`. Authentication refresh remains
separate, but its connection failures and 5xx are transient too. Core still owns the single retry loop, configured count, backoff and
output-delivery guards; the provider does not add upstream's independent retry
loop. Defaults and server-deadline/fallback ownership are specified under Sampling
retry process. Neither imported transport nor provider adds an independent replay
budget; this is not full upstream-client parity.

Connection setup is bounded to 30 seconds and response-read inactivity to five
minutes, including before the first event.

Terminal envelopes require a response object and nonempty string response ID.
Explicit status must agree with the terminal event. Usage may be absent or null;
present usage requires unsigned input/output counts, typed optional detail fields,
and valid cache/reasoning subsets. Invalid wire counts are not repaired into zero
measurements; an optional `total_tokens`, when present, is validated but not used.

Structured output: the JSON Schema goes out as Responses `text.format`.
