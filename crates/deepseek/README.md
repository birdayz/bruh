# DeepSeek provider

The seam it implements is specified in
[`docs/specs/provider.md`](../../docs/specs/provider.md); this file and the doc
comments in `src/` specify what is particular to this provider.

## Access

A pay-per-token API key from <https://platform.deepseek.com/api_keys>, sent as a
bearer token to `https://api.deepseek.com` (OpenAI Chat Completions format).
The account needs a positive balance; `402` reports that plainly and is not
retried.

## Instance settings

`Settings` has optional `base_url`, `api_key` and `model` string fields and
an optional `max_output_tokens` positive integer; unknown fields are rejected,
explicit values must not be blank or zero, and `base_url` must be an absolute
HTTP(S) URL. Omitted fields fall back to `DEEPSEEK_BASE_URL`
(otherwise `https://api.deepseek.com`), `DEEPSEEK_API_KEY` (otherwise none) and
`DEEPSEEK_MODEL` (otherwise `deepseek-v4-pro`). Construction is local; `ready()`
reports a missing key.

`extra_headers` maps header names to value templates sent on every completion
request (not on `GET /models`). A template is literal text plus
`{conversation_id}`, the opaque per-agent, per-session routing id; `{{` and `}}`
are literal braces. A header using `{conversation_id}` is left out of a request
that has none. Unknown variables, invalid names or values, and names the
provider owns (`authorization`, `content-type`, `accept`, `user-agent`, ...) fail
startup.

```yaml
providers:
  deepseek:
    default:
      api_key: sk-...
```

The same wire serves other hosts of DeepSeek's open checkpoints. DeepInfra, for
example (key in `DEEPSEEK_API_KEY` or `api_key`):

```yaml
providers:
  deepseek:
    deepinfra:
      base_url: https://api.deepinfra.com/v1/openai
      model: deepseek-ai/DeepSeek-V4.1-Flash
      max_output_tokens: 393216
```

## Models

`GET /models` (fetched once, cached) gives each model's `name` (display
label), `context_window`, `input_modalities` (`image` means it takes images)
and `effort.supported_levels`/`default_level`. Observed 2026-12-05:
`deepseek-flash` takes text and images, `deepseek-v4-pro` text only, both
1,048,576 tokens and `low`/`high`/`max` with `high` the default.

DeepInfra's catalog (`GET /v1/openai/models`, observed 2026-12-22) has another
shape: no top-level fields but `metadata.context_length` (the window) and
`metadata.tags` (`vision` means it takes images); its `metadata.max_tokens`
is the window again, not a reply limit, so it is not read. No efforts.

When the catalog is unreachable or omits a field: 1,048,576 tokens, those three
efforts, and images only for ids containing `flash` (any case).

## Request limits

The HTTPS `api.deepinfra.com/v1/openai` route for
`deepseek-ai/DeepSeek-V4.1-Flash` declares 30 images per request. In a live
Terminal-Bench run, after the agent read six PNG files, its next chat request
carried 33 image parts across the conversation and received HTTP 400:
`Too many images in request: 33 > 30`. This establishes the service's reported
ceiling; a request with exactly 30 was accepted on 2027-01-01. The same route also
returned HTTP 413: `Request body exceeds the limit of 45 MB` after a request
carrying 18 PNGs (48,492,484 base64 bytes before text and JSON framing). Bruh
uses 45,000,000 bytes for the whole encoded request, the conservative decimal
interpretation of the reported cap; the exact boundary is unverified.

On the same route `zai-org/GLM-5.3-Flash` and `thinkingmachines/Inkling-2-Mini`
also took 30 images and refused 31 with that error (observed 2027-01-01), so they
declare the image limit too. They did not refuse a 48 MB request for its size, so
they declare no byte limit. No limit is inferred for other routes or model IDs.

## Output limit

The request sends `max_tokens`, including thinking and visible output. The
budget defaults to 128,000 tokens. This leaves room for long reasoning while
limiting how much one reply can spend before it has to produce usable output.

Set `providers.deepseek.<name>.max_output_tokens` to a positive integer to
replace the default for that instance, including to request the full model
budget. The request never asks for more than the model's advertised
`max_output_tokens` (393,216 for `deepseek-flash`, observed 2026-12-19). If the
catalog lacks that field (as on DeepInfra), the instance budget is sent as-is.
The host may still impose a lower limit. To set a different budget for one
model, give it a named instance with that model and budget.

A host may refuse a request whose input plus `max_tokens` passes the window
(DeepInfra: `400`, "accepts at most N combined input and output tokens",
observed 2026-12-22 with 700,010 input tokens and 393,216 asked; OpenAI-style
hosts: `400`, "maximum context length"). Such a `400` of a request that carried
`max_tokens` is answered by sending the same request once more without it, so
the host gives the reply the room left; a second refusal is terminal, and so is
the same text in another status or on a request without `max_tokens`. Where the
input alone passes the window, the second request fails the same way: one
request wasted on a request that could not succeed anyway.

A measured reply that ends with `finish_reason: "length"` is an output-limit
resample ([provider spec](../../docs/specs/provider.md)), even if the host cut
it off below `max_tokens`. Nothing of it is committed, and the step is sampled
again within the retry bound with a notice to the model. A usage object with
no supported counts retains the prior retry without a notice.

## Thinking

Thinking mode is DeepSeek's default and is always requested explicitly as
`"thinking": {"type": "enabled"}`, with the selected effort as
`reasoning_effort`. Offered efforts are the catalog's, plus `none`, which is
ours: it sends `"thinking": {"type": "disabled"}` and no effort.

When a request carries tools in thinking mode, DeepSeek answers `400` unless
every earlier assistant turn carries `reasoning_content`. So streamed
`reasoning_content` is kept as an `Item::Reasoning` whose opaque payload is
bound to this provider and the exact model, and is replayed on its assistant
turn only to that model. Assistant turns without one (another provider's or
model's history, a non-thinking turn) get `"reasoning_content": ""`; another
model's reasoning is never sent.

## Images

A `tool` message is text-only. For a vision model, tool-result images follow
the run of tool messages as one `user` turn
(`bruh_chat_completions::ToolResultImages`). For a model without vision the
images are not sent; the tool message says how many were omitted.

## Structured output

DeepSeek has `json_object` mode but no JSON Schema, so `supports_json_schema`
is false.

## Usage, retries, and wire limits

Usage comes from top-level `usage` (or `choices[0].usage`): `prompt_tokens`
(the whole prompt), `completion_tokens`, `prompt_cache_hit_tokens` (falling
back to `prompt_tokens_details.cached_tokens`) and
`completion_tokens_details.reasoning_tokens`. Each present count replaces its
previous value for the same response; later chunks with omitted fields leave
earlier measurements intact. Published usage bounds the details by the reported totals, including on failure.

Connect timeout 30 s, catalog timeout 30 s, per-chunk SSE idle timeout 600 s;
`: keep-alive` comments sent while a request is queued are not events. The
stream must end with `[DONE]` and a `finish_reason` of `stop` or `tool_calls`;
anything else fails, keeping measured usage on a `ResponseFailure`.

Connect/timeout/request errors, idle or truncated streams before usage is
measured, `408`, `429` and `5xx` are retryable. An interruption after any supported
count, including zero, does not replay. Its failure usage bounds cache and
reasoning counts by the reported totals; details without totals are omitted. DeepSeek's `429` is a concurrency limit that clears when
in-flight requests finish, so it is retried even without `Retry-After`; a
`Retry-After` of at most 300 s sets the retry deadline. `401`, `402`, `400`
and `422` are terminal. Error bodies are capped at 64 KiB, 600 characters
kept, the key redacted.

Wire function names use `bruh_core::provider::wire_tool_name`; call ids outside
`[A-Za-z0-9_-]{1,64}` hash deterministically to `call_<hash>`.

## Request limits

Not measured, so none are declared: only the token window (or a configured `compaction.trigger_tokens`) triggers compaction.
