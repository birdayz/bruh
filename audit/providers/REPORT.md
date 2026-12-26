# Provider wire and retry audit

Round two of #95, `0238826c`. Advisory: no runtime or spec changes. The model in
`proofs/Bruh/Provider.lean` uses the project's `87d7a4e6` citation pin; the
cited core files are unchanged between those commits. Run `proofs/check.sh`.
The observations below are for that audit snapshot, not subsequent fixes.

## Findings and offline reproductions

These use synthetic streams, the actual Rust accumulators and, for private
stream readers, the reader bodies in a throwaway harness. No requests to a
service. A retry means another call to the provider, **not** proof that a
service charged twice. Tool-call results below mean returned `Item`s, not
that the harness invoked a real tool.

### 1. High: Gemini reads past the terminal event (#197)

`docs/specs/provider.md:370-375` gives terminal success precedence over later
bytes. Both folds define their ends (`crates/google-ai/src/lib.rs:1032-1057`),
but the shared `read_stream` checks `ended()` only on a read error. The
callback at `lib.rs:1136-1141` always returns false. Unlike a read error, an
idle deadline at `lib.rs:1129-1134` becomes a retryable interruption even
after a measured terminal success (`lib.rs:785-787`).

Feed these two SSE events (each followed by a blank line) to the Generate
Content reader with a fresh fold:

```text
data: {"candidates":[{"content":{"parts":[{"text":"done"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":1}}

data: {"candidates":[{"content":{"parts":[{"functionCall":{"name":"demo","args":123}}]}}]}
```

Observed: the late `demo` call is in the result. Replace event two with
`data: not-json` and the success becomes an error. Instead leave the stream
pending after event one: `Interrupted`, losing the measured completion. The
Interactions path also accepted a late `step.start` with a valid call **after**
`interaction.completed`. A terminating callback must also stop parsing the
rest of the same chunk.

### 2. High impact, requires a misbehaving provider: two replay paths (#197)

`docs/specs/provider.md:309-319` deliberately guards even provider-originated
`Item`, `ToolStart` or `ToolEnd`, despite these being outside the normal
sampling contract. Two separate reproductions with a fake `Provider`:

1. `RetryPolicy::stream`, one retry allowed, open output. On attempt one send
   `ToolStart` successfully, then drop the **outer** receiver in the same poll
   and return a retryable error. Attempt two would succeed. Observed: two
   attempts; leave the receiver open and it stops at one. The private channel
   accepts it, but the drain conditions `committed` on a second successful
   send (`crates/core/src/retry.rs:293-295, 321-349`). See the fixtures in
   `crates/core/src/retry/tests.rs:498-529, 674-715` for the event and the
   drop pattern; this trace combines the two.
2. `Agent::run("hi")`, keep output open. First send `ToolStart`, then return
   `ResponseFailure::silent`, `::resample` or `::truncated` with input 17,
   output 4. On call two return ordinary assistant text. In **all three**
   cases the observer gets one start and one retry, the provider is called
   twice, and the turn succeeds. `ResponseFailure::new` as control gives one
   call, one start, no retry. `retry.rs:90-95, 137` declines inner replay but
   returns only the error. `crates/core/src/agent.rs:4129-4130, 2113-2145`
   still authorizes a step retry. Fixing forwarding alone cannot guard this.

### 3. Medium: wrapped measurements are not recorded (#204)

Use the source-wrapped `ResponseFailure` pattern from
`crates/core/src/retry/tests.rs:575-627`, input 17, output 4, and run a human
turn. Both wrapped and direct controls stop at one attempt. `Agent::cost()`
reports **zero steps and zero tokens** for the wrapped failure vs one step,
17 fresh, four output, context 17 otherwise. `retry.rs:252-257` checks both
anyhow downcast and standard error sources; `agent.rs:4138-4145` and the
auxiliary path at `agent.rs:3951-3966` use downcast alone. Prior-attempt TTFT
adjustment at `retry.rs:264-268` has the same limitation. Compare
`docs/specs/token-accounting.md:158-165`. Main path reproduced, auxiliary and
TTFT by inspection.

### 4. Medium-high: malformed function calls become calls with default arguments (#197)

- Independently of terminal ordering, Gemini Interactions accepts
  `step.start` at index 0 with step `{"type":"function_call","id":"demo","name":"demo","arguments":"bad"}`,
  then `interaction.completed` with status `requires_action`. The arguments
  become `{}`. Missing names default to empty, non-string argument deltas are
  ignored (`crates/google-ai/src/wire.rs:770-798, 899-905, 947-965`).
  Generate Content converts a number such as `123` to `{}` as well
  (`crates/google-ai/src/generate.rs:308-331, 443-455`).
- OpenAI-compatible and DeepSeek: send a delta with `tool_calls` equal to
  `[{"index":0,"id":"a","function":{"name":"demo"}}]`, finish reason
  `tool_calls`, then `[DONE]`. Both accumulators emit `args: ""` although no
  delta supplied an argument string. `crates/chat-completions/src/lib.rs:118-124, 170-179`
  never distinguishes absence from explicit empty; final checks in
  `crates/openai-compat/src/wire.rs:304-330` and `crates/deepseek/src/wire.rs:327-364`
  do not recover that distinction. Explicit `""` is legal; missing arguments
  are not (`docs/specs/provider.md:384-390`). A defaulted empty object can
  pass validation for a tool with no required fields (`crates/core/src/execution.rs:652-687`).

### 5. Medium: Chat Completions measurements can be lost (#197)

- Send an ordinary `content` delta with `finish_reason:"stop"`, then
  `{"choices":[],"usage":{"prompt_tokens":13,"completion_tokens":5}}`, then
  clean EOF immediately before `[DONE]`. Both providers correctly fail but
  emit **retryable, unmeasured** `Interrupted`. See
  `crates/openai-compat/src/lib.rs:583-587` and `crates/deepseek/src/lib.rs:514-517`
  vs `crates/openai-compat/README.md:103-113` and `crates/deepseek/README.md:119-131`.
  The OpenAI-compatible reader also treats `{"error":{"code":503},"usage":{"prompt_tokens":13,"completion_tokens":5}}`
  as retryable and unmeasured: it tests `error` before `usage`.
- Split `usage` across two events: `{"prompt_tokens":13,"prompt_tokens_details":{"cached_tokens":9}}`
  followed by `{"completion_tokens":5}`. Both report 0 input, 0 cached, 5
  output on success. A partial replacement zeros earlier fields
  (`crates/openai-compat/src/wire.rs:195-228`, `crates/deepseek/src/wire.rs:227-239`).
  Either reject incomplete snapshots or preserve previous fields; do not
  silently substitute zero. This uses synthetic sparse frames, not a claim
  that any particular hosted API normally emits them.

### 6. Medium: switching to OpenAI-compatible can lose assistant prose (#215)

Build a request for the following neutral history, in order: user `ask`,
assistant `first`, call `a` of `demo` with `{}`, assistant `second`, result
`a` with text `ok`. `crates/openai-compat/src/wire.rs:69-75, 88-95` attaches
the call to the existing assistant message, then **overwrites** its content.
The resulting assistant message contains `second` and the call but not `first`.
The other five encoders preserved both strings. Compare the merge in
`crates/deepseek/src/wire.rs:99-110`. The loss is on the wire, not in the
journal. The agent stores the ordered items before appending results
(`crates/core/src/agent.rs:2211-2226, 2253-2261`).

### 7. Medium: unmeasured or qualified completion mistaken for silence (#197)

With no parts and no usage, `{"candidates":[{"finishReason":"STOP"}]}`
yields `ResponseFailure::silent`. So does `interaction.completed` with
`status:"requires_action"`, measured usage and no steps. The first is
unmeasured, the second is not an ordinary stop. The shared check in
`crates/google-ai/src/lib.rs:914-925` does not know which of these happened;
`lib.rs:955-979, 991-1028` loses the distinction. Compare
`docs/specs/provider.md:392-409`: on an unowed turn this masks an error, on
an owed turn it allows resampling.

### Contract question: repeated Gemini call IDs

A synthetic Interactions `step.start` with index 1 and `function_call` with
id `x`, name `demo`, arguments `{"key":"value"}`, followed by `step.stop`
and the same start, then completion `requires_action`, emits two calls with
different IDs. This bypasses the agent's duplicate-ID check
(`crates/core/src/agent.rs:2084-2091`). Both Gemini APIs explicitly remint
repeated IDs (`crates/google-ai/src/wire.rs:772-784, 809-812`,
`crates/google-ai/src/generate.rs:308-322`). The provider README documents
this policy; `docs/specs/provider.md:666-674` says to retain returned IDs.
Decide whether service duplicates are distinct or an ambiguous repeated call;
no evidence here about how often a real service does this.

## What the model establishes

- `attempts_bounded` and `bound_attained`: one admitted `stream_observed`
  invocation starts at most `2 * (max_retries + 1)` attempts. Zero retries
  disables fallback too. With five retries and one offered fallback, twelve
  attempts are reachable. Waits, jitter, deadlines and remote work are not
  modelled; this is not a bound on all calls in an agent turn.
- `forwarded_guard` and `replay_barrier`: an effect delivered to output or
  either measured-error representation precludes more attempts **in this
  invocation**, including fallback. `accepted_effect_replayed` and
  `effect_before_resample` give the distinct counterexamples in finding 2.
  Event order and delivery outcomes are inputs; this does not verify Tokio.
- `spend_and_context`: for the samples actually passed to `Cost`, each spend
  field is its saturated sum; context is the latest main prompt, not the sum
  or the latest auxiliary prompt. Steps count samples up to u32 overflow.
  This says nothing about whether samples reach `Cost`: `source_measurement_lost`
  shows the gap in finding 3. See `docs/specs/token-accounting.md:112-136`.

## Other checks and limits

- `crates/core/src/provider/sse.rs:96-145, 161-212`: all 46 split positions
  for a BOM, multiline CRLF event containing multibyte text and a DONE sentinel
  produced one intact payload. For both Chat Completions readers, tested all
  167 cuts and all 167 two-chunk splits of one UTF-8 content / usage / DONE
  fixture. Every split preserved the response. Cuts before the final `]` failed;
  complete `[DONE]` at EOF without trailing newlines succeeded as allowed.
- Dropping a pending retry during a 40 ms backoff produced no second dispatch
  after 55 ms (`crates/core/src/retry.rs:98-111`). Code inspection: advice
  overrides local jitter, a fallback also waits for advice and resets its own
  budget (`retry.rs:113-134`). No proof of cancellation of an upstream bill.
- Anthropic `message_start` with fresh/read/write 2/4/6 then a final
  `message_delta` with output 5 and thinking 2 yields input 12, output 5,
  reasoning 2 (`crates/anthropic/src/wire.rs:1135-1166`). The reader stops at
  `message_stop` (`crates/anthropic/src/lib.rs:489-539`).
- A Responses accumulator receiving a completed tool call both as a done
  snapshot and in the completed response returned it once. Six repeated
  request encodings for fixed conversation identity, system and three text
  items were byte-stable (Responses, Anthropic, both Gemini APIs, DeepSeek,
  OpenAI-compatible). Extending a user/assistant/user history by an assistant
  and user preserved the earlier message array prefix on five encoders. On
  Anthropic the last-block cache mark moved as designed
  (`crates/anthropic/src/wire.rs:468-474`); ignoring that mark the prefix was
  identical too. These are sample histories, not proof of cache hits or of
  stability for images, tool-catalog changes or arbitrary histories.
