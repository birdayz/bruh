# Anthropic provider

Talks to Anthropic's Messages API with an Anthropic API key. The seam it
implements is specified in [`docs/specs/provider.md`](../../docs/specs/provider.md);
this file and the doc comments in `src/` specify what is particular to this
provider.

## Configuration

The provider type is `anthropic`. Without configuration, the `anthropic/default`
instance reads its key from `ANTHROPIC_API_KEY` and sends requests to
`ANTHROPIC_BASE_URL`, or `https://api.anthropic.com` when that is unset.
Create a key in the [Anthropic Console](https://console.anthropic.com/settings/keys).

```yaml
providers:
  anthropic:
    default: {}                    # ANTHROPIC_API_KEY
    work:
      api_key: sk-ant-...          # this instance's own key
      base_url: https://gateway.example/anthropic
      model: claude-opus-5-5       # this instance's default model
```

`Anthropic::from_settings(Settings)` constructs one provider without making a
request. `Settings` accepts optional `api_key`, `base_url` and `model` and
rejects unknown fields and blank values. `base_url` must be an absolute HTTP(S)
URL; messages go to `{base_url}/v1/messages` and the catalog is read from
`{base_url}/v1/models`. An instance with its own key or origin keeps its catalog
in memory only, so one account never inherits another's cached model menu.

`extra_headers` maps header names to value templates sent on every messages
request (not on the catalog). A template is literal text plus
`{conversation_id}`, the opaque per-agent, per-session routing id; `{{` and `}}`
are literal braces. A header using `{conversation_id}` is left out of a request
that has none. Unknown variables, invalid names or values, and names the provider
owns (`x-api-key`, `anthropic-version`, `anthropic-beta`, `user-agent`,
`authorization`, `content-type`, `accept`, ...) fail startup.

Every request carries `x-api-key`, `anthropic-version: 2023-06-01`, the public
`interleaved-thinking-2025-05-14` beta and bruh's own `User-Agent`
(`bruh/<version>`). The system prompt is sent as given. Tool names that already
satisfy the API's `[A-Za-z0-9_-]{1,64}` go out unchanged; any other, such as an
MCP tool's `server.tool`, is advertised as a bounded stem plus a hash of the
original and decoded back to it. The system prompt carries a prompt-cache
breakpoint, so the tools and system prompt are cached across a session.

`cache_ttl` (`5m` or `1h`) sets `ttl` on every `cache_control` breakpoint; with
`1h`, requests also carry the `extended-cache-ttl-2025-04-11` beta. Unset,
breakpoints carry no `ttl` and Anthropic keeps them five minutes. A one-hour
write bills at twice base input against 1.25 times for five minutes; reads cost
the same. One hour pays when calls are more than five minutes apart (a long
build or test, a user reading before the next message), since each such gap
otherwise rewrites the whole prefix. Unset stays the default: on coding tasks
run back to back (`bench/hillclimb/script-mode.md`, round 7) one hour cut
uncached input to 0.77× but cost 1.06× more, since such gaps are rare there.

## Refusals

A response that ends with `stop_reason: refusal` is the answer to that
request. It is never sent again, to the same model or another one. When the
model wrote text of its own, that text is the reply. Otherwise the reply says
so: `The model refused this request (category: <category>): <explanation>`,
with the category and explanation from `stop_details` when the service sends
them. A refusal that cut off a tool call fails without executing anything and
is not retryable.

## Model catalog

The provider keeps its own copy of the last live `/v1/models`
catalog at `~/.bruh/cache/anthropic-models.json`, because the TUI
needs the context window and effort choices before its first frame and a live
fetch there costs a network round trip on every start. A copy no more than 24
hours old answers the first request without the network, and one background
fetch per process then replaces both the copy and what that process sees; a
failed refresh keeps the copy. A missing, stale, oversized, malformed, or empty
copy falls back to the live fetch, whose result is written back atomically. The
copy is only ever what the endpoint last said, never a synthesized catalog.
A live fetch is tried up to four times, 0.5, 1 and 2 seconds apart, when it
fails with a rate limit (429), a server error or a dropped connection: many
agents starting at once share one key, and an explicit `--effort` cannot
be checked, so a one-shot run refuses to start, without the catalog. A refused
key or a malformed answer is not retried.

The optional catalog `display_name` is exposed unchanged for its exact model ID,
including any qualifiers. Missing or blank names have no display label. Compatible
older cache entries without this cosmetic field remain valid; model IDs and request
behavior are unchanged.

The copy carries a format version (`CATALOG_CACHE_VERSION`). A copy written
before an entry gained a field requests depend on is a miss and is fetched
again: trusting a copy without `thinking` would have kept sending Haiku 4.5 the
thinking shape it refuses until the background refresh landed.

## Output ceiling

**implemented.** A reply's output ceiling is the model's, not the provider's.
The provider sends each model the `max_tokens` its `/v1/models` entry
advertises (128000 for the 5 family, 64000 for Haiku 4.5), and 32000 only when
the catalog does not say. `with_max_tokens` pins one instead.

Thinking is spent inside that ceiling, and at a high effort adaptive thinking
can spend all of it. A reply that reaches `max_tokens` with nothing but thinking
is unusable. Sending the same request again without feedback can hit the same
limit, so a ceiling below the model's own buys no saving. Seen live: at `max`
effort and a fixed 32000, a request that had to rebuild a 65-step loop's plan
thought for five minutes, was cut off, and did exactly that again on the next
message.

## Thinking shape

Adaptive thinking is the default (see `Mode`). Models take different shapes of
`thinking`, and asking for one a model does not take is a 400 on every request.
`/v1/models` says which per model, in `capabilities.thinking.types`: Opus 5.5
takes only `adaptive`, Haiku 4.5 only `enabled` with a budget. The configured
shape is sent when the model takes it; otherwise the one it does — a budget in
place of adaptive follows the turn's effort when it names one, `medium`
otherwise — and no `thinking` field when it takes neither. Seen live: before
this, Haiku 4.5 answered every request with "adaptive thinking is not supported
on this model".

Effort goes out as `output_config.effort`, without disabling adaptive thinking.

Either shape asks for `display: "summarized"`. Opus 4.7 and later and the
Claude 5 models default to `"omitted"`: thinking blocks arrive with an empty
`thinking` field and only the signature, so no reasoning reaches a frontend.
Seen in journals: every Opus 5.5 reasoning item had empty text. The signature is
the same under either setting, so replay does not change.

## Images

An image on a successful tool result rides inside the `tool_result` it belongs
to, as an `image` block. When `is_error` is `true`, Anthropic refuses non-text
content inside `tool_result` ("all content must be type `text` if `is_error` is
true") and requires every `tool_result` in a turn to precede other user blocks,
so images on a failed `tool_result` follow the result batch in the same user
message, labeled with the call id, while the `tool_result` itself stays text
with `is_error: true`.
Anthropic refuses an image over 8000 pixels on a side ("At least one of the
image dimensions exceed max allowed size: 8000 pixels", measured), so each
image's size is read from its header before every request, and one over it goes
out as a sentence saying so (`withheld` in `src/wire.rs`). The old second rule —
2000 pixels once a request carries more than 20 images — no longer holds: a
2600-pixel image among 100 is answered on every model in the catalog.

## Request limits

`wire::request_limits`: 100 images per request, 600 for models with a window
over 200k, and 32 MiB for the whole request. Measured live: 101 images on a 200k
model and 601 on a 1M model are refused with "Too much media: 0 document pages +
N images > limit", 101 on a 1M model are answered; a 32.25 MiB body is a 413 and
a 31.75 MiB one is not. The 413 comes from the edge before the body is read, so
invalid base64 is enough to measure it. Images are cheap in tokens and heavy in
bytes: 83 contact sheets at 467k of a 1M window made every request a 413, which
is why compaction watches these limits. If compaction still leaves the ordinary
request over its image-count limit, core omits the oldest tool images with
notices on the outgoing copy. It leaves history intact and still stops locally
if the fitted request exceeds the byte budget.

Per image, core sends this provider copies fitted to 2576 pixels and 500 KB
(`image_edge`, `image_bytes`). 2576 is the most any current model keeps,
measured by what an image costs: on Opus 5.5, 3200x1080 costs the 2,943 tokens
2576x869 would, and 8000x500 the 551 of 2576x161; Opus 4.7 and newer keep 2576,
4.6 and older scale to 1568 themselves (3200x1080 costs Haiku 4.5 1,063 tokens).
The catalog states no resolution, so one value serves every model. 500 KB
because every image is resent every step under the 32 MiB cap: those 83 sheets,
at up to 1.4 MB each, were 42.4 MB, and fitted to 2000 pixels and 500 KB were
29.1 MB. History keeps the originals.

## Transport

The shared inference and catalog client allows 30 seconds to connect and
600 seconds of response-read inactivity, the official SDKs' default request
timeout; it is not a total generation deadline. Automatic redirects are
disabled: a 307/308 would replay the `x-api-key` header and the conversation
body to another location. Non-streaming response readers bound the
bytes they retain before decoding, not merely the characters displayed after
downloading an entire body.

Transient failures (`is_retryable`): connection and stream interruptions, and
HTTP 408, 429, 500, 502, 503, 504 and 529, Anthropic's overloaded status.
Unclassified, one rate-limited request ended a 65-step tool loop; the message
sent to resume it started a new turn, at which Anthropic drops the earlier
turns' thinking — the plan the loop was following was gone, and so was the
prompt cache after the first thinking block.

Structured output: the JSON Schema goes out as `output_config.format`
(`{"type": "json_schema", "schema": ...}`, no name), beside any native
`output_config.effort`. The model catalog advertises
`capabilities.structured_outputs.supported` per model, and a model listed as
unsupported is refused before the message request is sent.

## Wire validation

Tool-use blocks must carry nonempty, provider-shaped string IDs and names. A
malformed block fails the response instead of becoming an executable call beside
valid prose. Argument deltas remain strings, including invalid JSON, so core can
return a tool failure to the model. Initial tool input must be an object and is retained when no
argument deltas follow. Initial text is retained; a `signature_delta` replaces
the complete thinking signature, as in the official SDKs, rather than appending
invented signature fragments.

Known streaming frames are validated rather than silently skipped: one message
start precedes indexed blocks, every block index is unique and closes once, and
supported deltas must match their block and carry string payloads. Blocks may
overlap; completed Items retain their content-index order, not stop-event order.
Redacted and unknown blocks participate in the same lifecycle. Unknown event,
block and delta types remain forward-compatible. Completion requires a message
delta with a stop reason and then message stop. Blocks must all close unless
the service reports `max_tokens`. Malformed known frames and terminal failures
retain response id and measured usage, and never return executable partial calls.

`end_turn` and `stop_sequence` are complete assistant answers; `tool_use`
requires completed client calls. A refusal returns assistant prose, preserving its
structured explanation exactly when no text was streamed; without received prose
or an explanation it fails explicitly. It never returns executable client calls.
A terminal `max_tokens` response is an output-limit resample
([provider](../../docs/specs/provider.md)), whether or not its final block closed.
Nothing from the truncated response is replayed or executed, including calls
that closed before the cutoff. Core accounts for the attempt and retries the
step within its usual bound with a notice to the model. An unterminated SSE
stream is still a transport failure, not a confirmed output-limit stop.
`model_context_window_exceeded` remains a terminal failure with measured usage.
`pause_turn` also fails until the provider seam supports continuing that paused
turn. Unknown or missing stop reasons fail explicitly rather than pretending the
turn completed.

A response with no assistant text and no tool call, thinking alone included,
fails as unusable. Only a plain `end_turn` with null `stop_details` reports it
as `ResponseFailure::silent`, the model choosing to say nothing
([provider](../../docs/specs/provider.md)); `stop_sequence`, a refusal without
prose, or an `end_turn` the server qualified (`stop_details` set, such as a
context limit) is an ordinary failure.

Own-model thinking replays only when its block parses with string `thinking`
and nonempty `signature` fields, or string `data` for redacted thinking. Thinking
may open with an empty signature placeholder. A thinking block that closes
without a signature does not fail the response: its text is kept as reasoning
that is never replayed as native thinking (an empty one is dropped), and a
notice says so.
Native thinking and redacted blocks retain their original fields; only fields
updated by streaming deltas change. Their provenance records the actual model
reported by `message_start`, not the requested route or alias. Replay requires
that exact minting model: requesting an alias different from the reported model
currently demotes the reasoning safely rather than replaying its signature. This
prevents wrong-model replay but does not resolve aliases or preserve native
reasoning through an alias; canonical alias policy remains undefined.
Replay preserves the original block unchanged; malformed or foreign reasoning becomes bare prose
with trailing whitespace trimmed, never a forged signed block. Enabled thinking
needs at least 1024 budget tokens below `max_tokens`, so a ceiling of 1024 or
less omits it instead of sending an invalid budget.

### SSE framing

Streaming events are UTF-8, never lossy-decoded: malformed bytes fail the
response rather than changing signed thinking. An event is limited to 8 MiB of
wire bytes between blank lines, including field names and line endings. The
parser processes chunks incrementally and rejects an oversized unterminated
line or event before retaining more than that limit.

LF, CRLF and CR delimit lines, including CRLF split between chunks. Multiple
`data:` lines join with newlines at the event's blank-line boundary; comments
and unrelated fields carry no payload. One initial UTF-8 BOM is ignored. For
compatibility, EOF also dispatches a final event without a blank line or final
newline; incomplete JSON still fails when the payload is decoded. A decoded
`message_stop` completes the response immediately rather than waiting for HTTP
EOF: subsequent keepalives must not stall a completed answer or turn it into a
retry if the connection later breaks.
