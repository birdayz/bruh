# OpenAI-compatible provider

Any server speaking the OpenAI chat-completions protocol. The seam it implements
is specified in [`docs/specs/provider.md`](../../docs/specs/provider.md); this
file and the doc comments in `src/` specify what is particular to this provider.

## Instance settings

`Settings` is a public, deserializable configuration with optional `base_url`,
`api_key`, and `model` string fields, plus optional `extra_headers`,
`efforts`, and `context_window`; unknown fields are rejected. An explicit
`context_window` must be a positive integer.
`OpenAiCompat::from_settings(settings)` applies those explicit values using the
existing builders. Explicit values must not be blank (including whitespace-only
strings), and `base_url` must be an absolute HTTP or HTTPS URL. Validation is
local: constructing an instance does not contact a server or validate a key
remotely.

Omitted fields retain the ambient defaults used by `OpenAiCompat::new()` and
`Default`: `OPENAI_BASE_URL` (otherwise `http://127.0.0.1:11434/v1`),
`OPENAI_API_KEY` (otherwise no key), and `OPENAI_MODEL` (otherwise `qwen3.8:27b`).
`Settings::default()` leaves every field omitted. Explicit settings affect only
the new instance and never change environment variables. The existing
constructors and builders keep their behavior, including removal of trailing
slashes from the base URL. An API key remains optional for local servers.

Provider setup ([`setup.md`](../../docs/specs/setup.md)) asks for the address,
saved as `base_url`, and for a key. `ready()` does not ask the server, so setup
lists an instance as working only when its server on this machine answers, or when
an address elsewhere was configured.

## Extra headers

`extra_headers` maps header names to value templates, sent on every
chat-completion request of the instance (not on `GET /models`). A template is
literal text plus `{conversation_id}`, the opaque per-agent, per-session routing
id; `{{` and `}}` are literal braces. A header that uses `{conversation_id}` is
left out of a request that has none. Unknown variables, invalid names or values,
and names the provider owns (`authorization`, `content-type`, `accept`, ...) fail
startup.

## Reasoning efforts

`/models` does not list reasoning efforts, so an instance offers none unless
`efforts` configures them. `efforts.levels` is nonempty, unique, nonblank, and
in increasing order; `efforts.default` is optional and must be one of the levels.
The levels apply to every model of the instance, and a selected level is sent as
`reasoning_effort`. Without the setting no effort is offered or sent and the
server picks. Validation is local.

```yaml
providers:
  openai-compat:
    ergo:
      base_url: https://gateway.example/v1
      model: us.amazon.ergo-1.0
      extra_headers:
        X-Claude-Code-Session-Id: "{conversation_id}"
      efforts:
        levels: [low, medium, high, xhigh, max]
        default: high
```

## Tool-call history

When assistant prose follows tool calls in the same assistant turn, it is
folded into the content of that assistant message. Prose on either side of the
calls is kept in order, with a blank line between nonempty fragments. Matching
tool results follow as separate tool messages.

## Images

A `tool` message is text-only across the servers implementing this API; images
in consecutive `ToolResult` items are buffered with
`bruh_chat_completions::ToolResultImages` (`crates/chat-completions/src/lib.rs`)
until the run of `tool` messages ends and emitted together in a single
following `user` turn.

## Tool names

Tool declarations, history calls, and response decoding use
`bruh_core::provider::wire_tool_name` and `tool_names`
(`crates/core/src/provider.rs`) to map neutral names onto
`[A-Za-z0-9_-]{1,64}` and restore exact neutral tool names from the request's
advertised tools and `ToolCall` history.

## Context window and request limits

- **Context window:** When `context_window` is set on the instance, it applies
  to every model of the instance and overrides `GET /models` without contacting
  the server. When unset, `GET /models` inspects each model entry for a
  positive integer in `context_window`, `context_length`,
  `max_context_length`, `max_input_tokens`, `max_model_len`, or nested
  `limits.context_window` / `limits.max_input_tokens`. If neither supplies a
  window, `context_window` returns `None`. After a failed `GET /models`,
  `context_window` (asked before every request) returns `None` without asking
  again for 5 minutes; listing the models always asks.
- **Request limits:** None are declared by default because the servers behind
  this protocol differ. The shared `max_request_bytes` instance setting
  ([configuration](../../docs/specs/configuration.md)) sets a gateway's.

## Timeouts, SSE framing, and retries

- **Timeouts:** 30 s connect timeout; 300 s HTTP read timeout and per-chunk SSE
  idle deadline (reset whenever bytes arrive); 10 s `GET /models` catalog
  timeout (run without holding the `models` mutex across I/O, falling back to
  `default_model` on failure); and 10 s timeout for reading non-2xx chat
  completion error bodies (truncated to 600 characters).
- **SSE framing:** 8 MiB (`8 * 1024 * 1024` wire bytes) maximum per event
  between blank lines, covering field names, line endings, and unterminated
  lines; strict UTF-8 decoding across chunk boundaries; stops immediately on
  `[DONE]` without waiting for EOF or inspecting trailing bytes.
- **Usage:** Present counts in top-level `usage` (or `choices[0].usage`)
  replace their earlier values for the same response. Omitted fields leave
  previous measurements intact, including cached and reasoning token counts.
  Published usage bounds those details by their corresponding totals; a detail
  without a reported total remains in the fold in case its total arrives later.
- **Retries (`is_retryable`):** connect, timeout, and request send errors; HTTP
  `408`, `429`, and `5xx` responses; interrupted streams (read errors, idle
  timeouts, EOF before `[DONE]`, or truncated trailing UTF-8/JSON) before
  usage is measured (including detail-only counts); and
  transient SSE `"error"` frames received before usage is measured (`type` of
  `"server_error"` or `"rate_limit_error"`, `code` of
  `"internal_server_error"` or `"rate_limit_exceeded"`, or numeric `code`
  `429` or `5xx`) are classified as retryable. Other `4xx` responses, invalid
  UTF-8 inside an event, oversized SSE events, malformed payloads/usage/tool
  calls, non-transient provider `"error"` objects, any error after usage has
  been measured (`ResponseFailure`), incomplete `finish_reason` values, missing
  `finish_reason` at `[DONE]`, and empty completions are not retryable.
- **Output limit:** only a measured `finish_reason` of `length` followed by
  `[DONE]` is an output-limit resample ([provider spec](../../docs/specs/provider.md)):
  core samples the step again with a notice to the model.

## Structured output

the JSON Schema goes out as `response_format`.
