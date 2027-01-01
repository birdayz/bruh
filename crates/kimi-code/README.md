# Kimi Code provider

The seam it implements is specified in
[`docs/specs/provider.md`](../../docs/specs/provider.md); this file and the doc
comments in `src/` specify what is particular to this provider.

## Access

**implemented.** Kimi Code exposes revocable API keys specifically for CLI and
third-party-agent use. They are created in the Kimi Code Console and consume the
same membership quota as logged-in Kimi clients; they are not Kimi Open
Platform pay-per-token keys. The `kimi-code` provider uses that supported key
surface rather than borrowing browser cookies or a Kimi Code CLI OAuth token.
Installing Kimi Code CLI is therefore not required. Kimi Code asks third-party
tools to keep their real identity in the User-Agent; every request sends
`bruh/<version>`. The keys are part of a programming membership, intended for
coding tools. Provider setup therefore lists it as a coding subscription, not
under API keys.

The global deployment uses `https://api.kimi.ai/coding/v1`; the mainland-China
deployment uses `https://api.kimi.com/coding/v1`. The provider speaks Kimi's
OpenAI-compatible chat protocol, obtains model windows and effort choices from
its authenticated `/models` catalog, and carries Kimi's preserved thinking only
back to the exact model that produced it. With thinking on, every
assistant turn without reasoning of its own gets an empty `reasoning_content`: Kimi answers 400 to a tool-call
turn without one, which a session moved between models would otherwise hit.

## Instance settings

`Settings` is a public, deserializable configuration with optional `base_url`,
`api_key`, and `model` string fields; unknown fields are rejected.
`KimiCode::from_settings(settings)` applies those explicit values using the
existing builders. Explicit values must not be blank (including whitespace-only
strings), and `base_url` must be an absolute HTTP or HTTPS URL. Validation is
local: constructing an instance does not contact Kimi or validate a key remotely.

`extra_headers` maps header names to value templates sent on every completion
request (not on `GET /models` or the quota call). A template is literal text plus
`{conversation_id}`, the opaque per-agent, per-session routing id; `{{` and `}}`
are literal braces. A header using `{conversation_id}` is left out of a request
that has none. Unknown variables, invalid names or values, and names the
provider owns (`authorization`, `content-type`, `accept`, `user-agent`, ...) fail
startup.

Omitted fields retain the ambient defaults used by `KimiCode::new()` and
`Default`: `KIMI_CODE_BASE_URL` (otherwise `https://api.kimi.ai/coding/v1`),
`KIMI_CODE_API_KEY` (otherwise no key), and `KIMI_CODE_MODEL` (otherwise `k3`).
`Settings::default()` leaves every field omitted. Explicit settings affect only
the new instance and never change environment variables. The existing
constructors and builders keep their behavior, including removal of trailing
slashes from the base URL. Construction does not require a key; `ready()` still
reports missing credentials.

## Subscription quota

**implemented.** Opening the quota view fetches `GET <base_url>/usages` with the
configured Code Console key. No browser session, CLI installation, generation,
purchase or Extra Usage setting is involved. Inference/catalog operations do not
fetch quota. The API key and endpoint bind a private, memory-only cache identity;
changing either invalidates observations. The shared quota cache owns the
60-second freshness, ten-second deadline, singleflight, minimum spacing,
cancellation and bounded failure backoff described by the provider seam.

The official CLI's passive endpoint and legacy parser are documented in
[`usage.py`](https://github.com/MoonshotAI/kimi-cli/blob/9ab1286b8fe4e6bcd116949a27ce5e0ac3389c82/src/kimi_cli/ui/shell/usage.py).
An authenticated global `/coding/v1/usages` observation on 2026-10-30 also
contained a higher-precision `usages` object alongside rounded legacy fields:
`limit_5h` and `limit_7d` each supplied `used_ratio` and RFC3339 `reset_time`.
Fixtures retain that structure with fictional readings and dates, not credentials
or account identities.

A present, non-null `usages` inventory is authoritative, including an empty
object. Each row becomes one meter with its source key as the window label.
`used_ratio` is a used fraction, never a remaining fraction or percentage. The
observed `limit_5h` and `limit_7d` keys establish five-hour and seven-day durations;
unknown windows retain their name but no guessed duration or model mapping.
Malformed inventories fail atomically rather than falling back to rounded data.

When `usages` is missing/null, the same reply's legacy `usage` summary and
`limits` array are supported. Numeric strings are accepted; `used` takes
precedence, otherwise `limit - remaining` establishes usage. Unknown/invalid
measurements remain unknown. Explicit window durations use their reported
second/minute/hour/day unit, never an unknown-unit-as-seconds default. The
unlabeled summary stays unlabeled as `usage`, not a fabricated weekly allowance.
No readings from the two representations are merged or summed. Reset timestamps
are preserved; allowance flags and model applicability are not inferred.

Quota units are not established as tokens, requests or currency. New membership
plans need not have a weekly allowance; legacy plans may still expose one. Only
reported windows are shown, not a synthesized monthly membership ceiling. See
[Kimi's membership rules](https://www.kimi.com/code/docs/en/kimi-code/membership.html).
HTTP/auth failures are redacted and do not change inference readiness. Bodies
are bounded to 1 MiB, inventories to 256 meters and source strings to 4096 bytes.

## Images

A `tool` message is text-only here; consecutive `ToolResult` images are
buffered with `bruh_chat_completions::ToolResultImages`
(`crates/chat-completions/src/lib.rs`) and follow as a `user` turn.

## Usage, retries, and wire limits

Usage is read from top-level `usage` or `choices[0].usage`. Present counts
replace earlier values for the same response; omitted fields leave previous
measurements intact. Published usage bounds the details by the reported totals, including on failure. The counts are `prompt_tokens`,
`completion_tokens`, `prompt_tokens_details.cached_tokens`, and
`completion_tokens_details.reasoning_tokens`.

Connect timeout is 30 seconds, `/models` catalog timeout is 30 seconds, and the
per-chunk SSE read-idle timeout is 600 seconds. Error response bodies are
capped at 64 KiB (with up to 600 characters retained and the API key redacted).
SSE framing requires valid UTF-8, bounds each event between blank lines to 8
MiB, and requires the `[DONE]` sentinel; a stream also requires a terminal
`finish_reason` of `stop` or `tool_calls`. A measured `length` is an
output-limit resample ([provider spec](../../docs/specs/provider.md)). Other
`finish_reason` values or missing reasons fail (preserving measured usage on `ResponseFailure`), and a
`stop` response with measured usage and no assistant text or tool call is
reported as a silent `ResponseFailure`.

Connect/timeout/request errors, idle or truncated streams before usage is
measured (including streams ending without `[DONE]`), `408`, `5xx`, and `429`
with an integer-seconds
`Retry-After` header of at most 300 seconds are retryable (and that header sets
the retry deadline). `401` and other `4xx` responses (including `429` without a
valid `Retry-After` within 300 seconds) are terminal. An interruption after any supported count,
including zero, does not replay. Its failure usage bounds cache and reasoning
counts by the reported totals; details without totals are omitted.

Wire function names and call ids use `[A-Za-z0-9_-]{1,64}`. Tool declarations,
history calls, and response decoding use `bruh_core::provider::wire_tool_name`
and `tool_names` (`crates/core/src/provider.rs`). Call ids outside
`[A-Za-z0-9_-]{1,64}` hash deterministically as `call_<hash>`.

## Request limits

Not measured, so none are declared: only the token window (or a configured `compaction.trigger_tokens`) triggers compaction.
