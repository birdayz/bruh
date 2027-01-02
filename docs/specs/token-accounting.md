# Token accounting

Who measures, who accumulates, who formats. Three jobs, three places, no
overlap.

> Providers measure. Core accumulates. Frontends format. Nobody does two.

Status markers: **implemented** — the code does this and there is a test.
**intended** — specified, not yet built.

---

## The distinction everything rests on

Two kinds of quantity arrive from a provider and they do not behave the same
way:

- A **flow** is produced. `output` is a flow: the model generated 370 tokens on
  this step and 400 on the next, and 770 is a real number that means something.
- A **level** is measured. `input` is a level: the prompt was 62k tokens at the
  moment of the request. Adding two prompt sizes together produces a number
  that is not the size of anything.

One type that adds both is how a 26-step turn came to print `712144 in` beside
a one-step turn's `65500 in`. Only the second was a context size. The first was
26 overlapping prompts counted once each.

## `Usage` — one round trip, as measured

**implemented.** `bruh_core::item::Usage`. Deliberately has no `AddAssign`:
adding two of these is exactly the mistake above, and the type refuses to make
it convenient.

```rust
pub struct Usage {
    pub input: u64,          // the WHOLE prompt
    pub cached_input: u64,   // subset of input, billed cheap
    pub cache_write: u64,    // subset of input, billed at a premium
    pub output: u64,
    pub reasoning: u64,      // subset of output
}
```

`fresh_input()` is `input - (cached_input + cache_write)`, saturating.
A provider that receives cumulative counts in separate updates for one response
merges the reported fields, not the whole `Usage` value. An omitted field does
not replace an earlier measurement; an explicit count, including zero, does.
These updates are measurements of one round trip, not amounts to add.

### The `input` contract

**`input` is the total prompt size, including the cached and cache-write
portions.** This is the load-bearing sentence in the whole document, because
the same field name means different things on different wires:

| | `input_tokens` means | cached | cache writes |
|---|---|---|---|
| OpenAI Responses | the whole prompt, **cached included** | `input_tokens_details.cached_tokens` | `input_tokens_details.cache_write_tokens` |
| Anthropic Messages | the fresh part **only** | `cache_read_input_tokens` | `cache_creation_input_tokens` |

So a Responses provider assigns `input_tokens` straight across, and
`crates/anthropic` must add all three together before it does. A provider that
copies the OpenAI mapping onto an Anthropic-shaped API reports a 5k context
where the truth is 65k, and every number downstream is quietly wrong.

That knowledge belongs inside the provider crate. Nothing outside one is
allowed to know which convention a backend uses — that is the whole point of
translating at the boundary.

### The `reasoning` contract

**`reasoning` is the part of `output` the model spent thinking, as the provider
counted it.** Every backend we talk to reports one, and no two put it in the
same place:

| | thinking tokens live in | and arrive |
|---|---|---|
| OpenAI Responses | `output_tokens_details.reasoning_tokens` | with the rest of the usage, on `response.completed` |
| Anthropic Messages | `output_tokens_details.thinking_tokens` | on the final `message_delta` only — `message_start` carries no details object |
| Gemini | `thoughtsTokenCount` | beside `candidatesTokenCount`, which **excludes** it; `output` is the two added |

`reasoning` is a subset of `output` everywhere, which for Gemini means adding
thoughts back in rather than reporting the visible half.

Anthropic went unread for as long as it did because the omission is invisible.
An unset `reasoning` is 0, and 0 is also what a model that did not think
reports, so a provider that never looks at the field is indistinguishable from
one that looked and found nothing — the same shape of bug as the `input`
mismatch above, one field lower.

So: **zero means the model did not think.** A provider that cannot obtain the
number does not get to quietly say zero. It says so in this table, and the gap
becomes a documented one instead of a number that reads as a measurement.

### Conformance

**implemented.** `bruh_core::item::assert_usage_contract` is one assertion
helper, `#[doc(hidden)]`, that every provider crate runs over its own recorded
streams. It checks `input > 0`, `input >= cached_input + cache_write`, and
`reasoning <= output`.

One implementation, not one per crate: the point is that all providers are
measured against the same statement of the contract, so a second copy that
drifts defeats it.

A new provider adds a `recorded_usage_satisfies_the_input_contract` test over
its fixtures. It is not a strong check — it cannot catch a provider that halves
every number — but it does catch the specific failure that has happened, which
is mapping the fresh remainder into the total.

A provider whose models think adds a second test, over a stream that did think,
asserting `reasoning` is non-zero. The contract helper cannot catch that one:
zero is a legal value, so only a fixture known to contain thinking can tell an
unread field from an honest nothing.

## `Cost` — accumulated

**implemented.** `bruh_core::item::Cost`. The only place in the codebase where
the level/flow question is decided, so that nothing downstream gets to decide
it again.

```rust
pub struct Cost {
    pub steps: u32,
    pub fresh_input: u64,    // Σ
    pub cached_input: u64,   // Σ
    pub cache_write: u64,    // Σ
    pub output: u64,         // Σ
    pub context: u64,        // LAST, not Σ
}
```

`record(&mut self, u: Usage)` records a conversation request and assigns
`context`; everything else adds. `record_auxiliary` records the spend of an
interceptor-owned request but preserves the conversation context level. A 35k
compaction prompt must not replace a 218k conversation level and thereby disable
the next automatic compaction attempt.

Reasoning tokens are not accumulated separately — they are a subset of
`output`, and nobody has yet needed them apart from it.

## Who holds one

- **`Agent`** keeps a session-scoped `Cost` and calls `record` once per round
  trip. `Agent::cost()` reads it. **implemented**
- **A frontend** keeps its own, over whatever window it is drawing. The stdout
  renderer's is turn-scoped, because it is built fresh per turn. The TUI, a
  client of the host (RFC 0037), keeps none of its own: the session's `Cost`
  is the host's, as `AgentStatus.cost` and `TurnEnded.cost` send it (restored
  usage included), and a turn's footer is what that cost grew by while the turn
  ran (`crates/tui/src/tokens.rs`). **implemented**

The agent emits raw per-step `Event::Usage` for conversation requests and
`Event::AuxiliaryUsage` for interceptor-owned requests. Frontends use
`Cost::record_auxiliary` for the latter: it updates spend without replacing the
conversation context or ending the visible main response. Frontends need the
sample and its kind, not this agent's idea of a total: a status line wants the
current context, a cost display wants the running sum, and a debug view wants the
series. All three are derivable from the samples; none is derivable from
somebody else's aggregate.

## Session file

**implemented.** One logical `usage` record per measured main-provider round
trip, including attempts retried or discarded by middleware. Auxiliary calls use
`auxiliary_usage`, so their spend cannot replace the main context level on replay.
Records may share an atomic batch with accepted items. Per step rather than
pre-summed, the log preserves each measurement. A committed history replacement
invalidates the automatic trigger's last-input sample, live and on replay, until
the next main request measures the replacement. It does not reset `Cost::context`
or any spend: the old measurement remains the last measured level, but no longer
describes the active prompt. Auxiliary usage alone never invalidates that sample.

Each usage record also carries the request's client-observed timing, when it
was measured: `elapsed_ms`, the same request scope as `Event::Usage::elapsed`
(setup, queueing, prior retries and streaming included), and `ttft_ms`, the
time to first nonempty generated output, as defined under Rendering, and
`thinking_ms`, one entry per reasoning item the step produced, in item order.
Each stretch of reasoning text in the successful attempt is timed from the
output before it (the same start as `elapsed` for the first, prior attempts
included) to its last nonempty reasoning text; a model that writes and then
thinks again before a tool call has two. Core measures the stretches in the
retry layer from the `ReasoningDelta`/`TextDelta` events every provider
forwards, so no provider measures them, and then matches them to the step's
reasoning items by text: an item whose text no stretch streamed (redacted or
hidden reasoning) gets `null`, so every later item keeps its own time rather
than a neighbour's, and one item that gathers several stretches (a
chat-completions response that reasons around its text) takes their summed
time. The field is absent when no item has a time.
A single number or a plain list of numbers, both written briefly before items
were matched, read as the times of the step's first items. It also rides
on `Event::Usage::thinking`, and the web transcript shows each on its reasoning
block ("Thought for 2.4s"). All three sit
beside the provider's counts in the record's `data` rather than inside
`Usage`, which holds only what the provider measured; in core the logical record
is a `UsageSample`. They are optional fields: journals written before they were
recorded load with no timing, which is not zero, and readers that predate them
ignore them. Replay restores accounting from the counts alone; timing is for
analysis (`bench/` splits a run's wall time into model and tool time with it).

The storage backend returns all samples in `Loaded::usage` and their ordered,
typed records in `Loaded::records`. The agent restores accounting from the latter.
Historical journals require explicit migration; it preserves existing samples
rather than inventing measurements for calls that never recorded them.

## Rendering

**implemented** for the stdout renderer:

```
26 steps · 62k ctx · 15k new + 697k cached · 9.6k out
```

- The per-step line appends `(2.6k thinking)` after `out` when `reasoning` is
  non-zero, and prints nothing when it is not — which is why an unread
  `reasoning` looks exactly like a model that answered without thinking.
- `ctx` is `Cost::context`, the current prompt size. Never a sum.
- `new` is `fresh_input`; the `cached` and `written` terms are omitted when
  zero, which is the common case on a provider without prompt caching.
- Counts above 1000 abbreviate to `k` / `M`, one decimal below ten units.
- The inline TUI appends a muted `step · …` line after each main-provider response,
  using `fmt::step`: whole prompt and cache counts, output and thinking tokens,
  request elapsed time, TTFT when available, and overall request throughput,
  labelled `tok/s overall`: total output (including reasoning) divided by the
  full measured request elapsed time, without subtracting TTFT. Unknown TTFT
  omits only TTFT; zero output or zero elapsed time omits throughput. This is
  not model generation speed: elapsed includes setup, queueing, hidden thinking,
  transport and any preceding retry time. This uses the
  [request-throughput convention](https://openrouter.ai/docs/guides/best-practices/latency-and-performance#the-latency--dx-optimization-cookbook)
  `output / (TTFT + streaming time)`, not decode-only speed.
  TTFT is measured from the request's start to first nonempty generated output
  (text, reasoning or tool-call content), not response headers, role/usage metadata
  or empty deltas. It uses the same request scope as elapsed time, including setup
  and prior retries; it is client-observed, not a claim about server-only timing.
  A first received delta cannot establish
  a generation window, because reasoning can precede it and delivery can be
  buffered. Generation speed requires separate provider-qualified measurements.
  The line follows all text/reasoning from that response, precedes its tools,
  and shares the turn's Bruh background.
- The inline TUI also aggregates usage over the work answering a human input, including
  auxiliary usage. One muted footer shows completion/interruption, tool count,
  wall-clock elapsed time and `fmt::turn`'s accumulated spend. Queued human input
  closes the preceding work segment before starting a new one; a runtime
  notification does not. Auxiliary work outside a run retains its own usage line.
  The display ledger retains step lines across resize/redraw. Reopening a session
  does not invent timing measurements absent from the journal. Raw usage events,
  journal samples and the stdout renderer's per-step reporting are unchanged.
- Fullscreen shows one footer per observed turn, not per response. A green
  diamond marks success without a label; interruptions and failures are named.
  Elapsed time, steps, tools, whole-prompt input (including cache reads and
  writes), cached input and output always appear in that order, including zeros.
  Counts are for the turn, not the session. Attaching mid-turn starts measurement
  at attachment. The footer wraps to the transcript width.
- The TUI status bar shows cumulative whole-prompt input and output immediately
  right of the working directory: `53M↑|5M↓` (input up, output down). Input is the
  sum of every `Usage::input`, including cached and cache-write portions; it is spend, not
  the current context level. Both counters include usage loaded from a restored
  session and update after every usage event. The context level follows as
  `167k/272k 61%`, without `ctx` or parentheses. If the window is unknown or zero,
  show only the level, without a denominator or percentage. These compact labels
  apply only to the TUI status bar; transcript usage summaries keep their words.
  On narrow full-screen bars the provider prefix and then the cumulative counters
  give way to the model and effort. The context readout is separate.

The frontend does no accounting arithmetic beyond asking `Cost` for its
cumulative whole-prompt input (a terminal reading the protocol's `pb::Cost`
adds the same three classes `Cost::input` does), and a terminal's turn being
a difference of two session costs. If a renderer finds itself adding token classes
together, that operation belongs on `Cost`.

## Not yet

- **Money.** Prices are per model and per token class, and we do not have the
  first. `Cost` already separates the classes that are billed differently, so
  the multiplication is all that is missing.
