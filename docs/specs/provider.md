# Provider

A provider takes the conversation and returns more of it. That is all it is.

> History is core's. The wire is the provider's. Neither reaches into the other.

Status markers: **implemented** — the code does this and there is a test.
**intended** — specified, not yet built.

---

## The seam

```rust
async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response>;
```

**implemented.** `Request` carries the whole conversation in every call. Core
is the only authority for history. A provider may cache a derived runtime session,
but never substitute it for the supplied conversation. Before continuing such a
session it must check the full history prefix and the model, effort, system,
tools and output-policy snapshot. Divergence, cancellation or lost state discards
the cached runtime and reconstructs from the request, or fails explicitly if
reconstruction is unsupported. A matching message count alone is insufficient.
Switching providers requires no transfer of authority or tool execution.

A cached runtime may wait at a tool boundary, but its tool endpoints are inert:
they only await the results core supplies on the next request. They cannot run
host tools, approve additional tools, or advance inference before those results
arrive. Cached subprocesses have bounded lifetimes/capacity, and cancellation
owns and terminates the entire process tree. Concurrent calls with one routing
identity must not consume or overwrite each other's pending results.

**implemented.** `Request.conversation_id` is an optional, opaque routing identity,
not prompt text. Agent-owned requests always supply it, including retries,
compaction and other auxiliary calls. A shared provider must not substitute its
own process identity for the caller's conversation. Providers without cache
routing support may ignore it. See [sessions](session.md) for its lifetime.
Direct callers without a conversation identity
retain a provider-instance fallback. Stable affinity permits cache reuse; it
does not guarantee a hit when the prefix changes or the backend cache expires.

`Provider::is_final_message(model, item)` classifies whether an assistant item
contains a final answer rather than commentary or a partial preamble. Its default
accepts assistant messages; providers with finer distinctions classify their own
metadata, and named instances preserve that classification. Core does not inspect
provider opaque fields. A response ending without tool calls may contain only
nonfinal commentary; that is no final reply, not permission to promote commentary.
Core publishes the selected text through `Event::FinalResponse` only after the
main response commits and finishes its tool exchange. Its optional text clears
the prior candidate when no classified final exists. A verified silent step emits
none and leaves a final already given in the turn as its answer
([agents](agents.md#requests-notes-and-replies)). This event is a candidate, not turn completion. In-session and
cross-session requests share this selection; failures retain committed assistant
text separately as partial work.

Deltas go out on `tx` for display. `Response.items` is the truth. One call does
both so no provider invents its own notion of a turn and no caller reassembles
one from a stream. A provider reconciles its completed output snapshots without
duplicating items or confusing absent deltas with absent output. Refusal content
is an assistant reply, not an empty success. Partial deltas alone cannot make a
response successful or executable.

## Per-turn provider state

**implemented.** `bruh_core::provider::Turn` is scratch state for one agent
drive (one `run`/`run_pending`), so a provider can carry facts across the model
requests, retries and fallback attempts of that drive without a process-wide
cache or a field on the provider. Core creates a fresh `Turn` once per drive and
attaches it (`Turn::scope`, a task-local) around the actual model leaf
`stream_observed` call, covering every retry and the fallback path. It is not
attached for auxiliary requests (compaction, naming, stop checks, interceptor
`complete`), nor outside a leaf; there `Turn::with_current` returns `None`.

`Turn::with_current(|turn| ..) -> Option<R>` reads the current turn;
`turn.state::<T>() -> Arc<T>` returns the turn's value of type `T` (`Default +
Send + Sync + 'static`), created on first use and shared by every call within
the turn. State is per-turn only: a later drive gets a fresh `Turn`, nothing is
journaled or replayed, and a provider must stay correct when it is absent.
`Turn::default().scope(future)` attaches one manually, for tests.

## Provider identity and named instances

**implemented.** Selection identifies a provider with a structured
`ProviderId { kind, name }` pair, serialized as `{"type": "kind", "name": "name"}`.
The type selects a compiled implementation; the name distinguishes configured
instances of that type. Both components participate in equality, ordering and
registry lookup. `kind/name` is a human/CLI spelling, not a flattened registry
key or a string alias. Frontend labels (status bar, pickers, session lists, the
web UI) shorten the `default` instance to its type alone, `anthropic` rather than
`anthropic/default`; that label is display only and never parsed back. Both components are nonempty ASCII letters, digits,
underscores or hyphens; deserialization validates the same grammar as explicit
`ProviderId::validate()`. Parsing the CLI spelling requires both components and
one separator; an unqualified type is not a selection identity.

`Provider::name()` remains the raw implementation's stable name, and
`Provider::kind()` defaults to it. `Provider::id()` defaults to that type's
`default` instance, so existing compiled providers require no wrapper or code
change. The public `provider::Instance` wrapper supplies a configured instance
name while preserving its leaf's type. Registry registration uses `id()`;
selection, session metadata and model/effort choices retain the full pair, never
just an instance name or a type. Two names of one type, or the same name on two
types, remain separate choices.

The wrapper delegates every provider operation, including catalogs, effort,
limits, readiness, output validation, quota, error classification, retry advice
and the core-authorized fallback path. It passes requests, events, responses and
errors through without rewriting them. In particular, `Opaque.provider` belongs
to the leaf implementation's wire namespace, not the selected instance. The
wrapper never retags Items or blobs: same-type instances may replay compatible
leaf-owned opaque data, subject to the receiving leaf's existing exact-model
and decoding gates. A configured name proves neither private account continuity
nor wire compatibility beyond those gates.

Instance naming does not create authentication state, alter the leaf's settings
or isolate a shared leaf's caches. Composition supplies independently configured
leaves where separate accounts or caches are required. This seam introduces no
automatic instance selection, failover or quota-based routing policy. The
[native plugin process registry](plugins.md#process-registration) composes both built-in and out-of-tree
provider kinds into these same instances.

## Subscription quota metadata

**implemented.** Quota is optional human metadata,
independent of inference usage, catalog availability, selection, and request
policy. `Provider::quota(QuotaRefresh) -> QuotaReport` defaults to `Unsupported`
without I/O. Only opening a human quota view or explicitly refreshing may demand
it: startup, catalog enumeration, model/effort navigation, redraws, inference,
and expiry alone do not fetch. Quota never automatically enters prompts, Items,
session journals, model tools, or token/cost totals. It cannot enable overages,
change limits, buy balances, launch login, or gate inference.

Core owns data types and invariants in `provider::quota`, not rendering. Provider
crates own passive sources, existing authentication, normalization, privacy,
private account identity, and cache instances. Frontends independently own view
state, default labels, summary selection, wording, formatting, bars, colors,
escaping, and layout; there is no quota formatter in core. Provider protocol,
auth requirements, compatibility evidence, and normalization details belong in
their crate documentation, not this generic spec.

### Data contract

`QuotaRefresh::{IfStale, Refresh}` asks for a cached observation or an explicit
refresh. `QuotaReport` carries an optional `QuotaSnapshot`, a `QuotaStatus`, and
optional monotonic `age` and remaining `fresh_for` durations. `Ready` requires a
snapshot, including an empty meter inventory when the source establishes empty.
`Unsupported` and `Unavailable(QuotaError)` have no snapshot.
`Failed(QuotaError)` may retain same-account last-good data; its freshness is zero.
Age and freshness are present exactly when a snapshot is present. Unrequested
and loading are frontend states, not reports. Authentication or authorization
scope failure (`AuthenticationRequired` or `PermissionDenied`) clears last-good
data. A failure cannot revive fresh status through an unexpired TTL.

`QuotaError` contains a neutral category (`AuthenticationRequired`,
`PermissionDenied`, `NoData`, `RateLimited`, `Timeout`, `Transport`, or
`InvalidResponse`), optional safe diagnostic detail, and optional absolute
`retry_at`. Detail is data, not final UI wording; it must not contain secrets,
private identities, auth paths, raw bodies, or backend banners.

`QuotaSnapshot` contains local successful-receipt `observed_at: SystemTime` and
an ordered flat `Vec<QuotaMeter>`. Each meter carries an optional established,
non-secret `id`; optional inert `source_label`, `source_group_label`,
ordered inert `source_scope_labels: Vec<String>`, and `source_window_label`;
`applicability`; optional exact
`duration` and absolute `resets_at`; `measure`; independent optional `allowed`,
`limit_reached`, and `disabled`; and optional `source_primary` and
`source_severity`. Source severity is `Normal`, `Warning`, `Critical`, or an inert
`Other(String)`. These source hints are facts, never a frontend policy directive.
Labels do not establish identity, grouping, applicability, or duration. Missing
labels stay absent; duplicate labels are valid and separate scope labels are
never joined or merged. At most 16 scope labels, each at most 4096 UTF-8 bytes,
are retained. No source descriptions or
private cache identity leave the adapter.

`QuotaApplicability` is `Unspecified`, evidenced `AllModels`, or a nonempty
`Models(Vec<String>)` of exact advertised IDs. Positive matches establish known
applicability, not an exhaustive negative mapping for unmatched models. Unknown
scopes remain available in provider detail; generic model-name heuristics are
forbidden. IDs/aliases require adapter evidence, not guessed family membership.

`QuotaMeasure` is `Unknown`, `UsedFraction(f64)`,
`RemainingAmount { value: i64, unit: Option<String> }`, or explicitly evidenced
`Unlimited`. Fractions are finite, nonnegative, with 1 meaning 100% used; values
above 1 require provider-evidenced overage semantics. Remaining fractions are
validated within [0,1] before converting to used fraction; percentages are
normalized once by the adapter. Invalid/null partial measurements become unknown,
not zero. Amounts remain exact signed integers; unknown units stay absent and
negative/sentinel semantics need source evidence. No denominator or unit is
invented. Permission/exhaustion flags do not derive from measurement and remain
independent even when contradictory. Disabled is not model-unavailable or
unlimited. Parent allowance flags live on a separate status-only unknown meter,
not copied onto window meters without evidence.

Whole observations replace atomically, preserving source order: never sum,
average, deduplicate by value, merge old rows, or reconcile sparse stream/header
hints. Missing/null inventory is not fabricated empty success; a provider uses
an evidenced source default or same-reply fallback, otherwise reports no data.
Unrecognizable/oversized/truncated inventory or oversized metadata fails the
whole projection rather than silently dropping constraints. Shared validation
bounds inventories and all source strings; adapters may enforce stricter bounds.
Invalid combinations fail validation. Strings remain inert even when they
contain markup or controls; frontends escape them for their output formats.

### Frontend presentation

TUI and web independently present percentage bars and labels as **remaining**:
empty means none remains, full means the allowance remains unused. Core retains
`UsedFraction`; the frontend derives the complement for display. Evidenced overage
is shown explicitly alongside zero remaining, never silently clamped away. Exact
remaining amounts keep their reported value and optional unit.

Views show every meter in source order without selected-model applicability
sections or missing-mapping messages. Reported groups and scope labels remain
useful context, not inferred model membership. Prefer a reported label or window
name over a numbered fallback; generic typography may make machine-style window
names readable without inferring their duration. Omit ordinary enabled state,
primary-selection booleans, and normal severity. Explicitly disabled allowances
are labeled inactive, without a percentage bar or an implication that inference
is disabled. Denied/reached flags and exceptional source status remain distinct
from measurements. An unknown measurement with displayed permission/exhaustion
flags or explicit inactivity, but no window, duration, or reset, is presented as
allowance status rather than a missing quantitative allowance. Unknown windows
and entirely unknown rows still say their measurement is unknown. These are
frontend presentation choices, not adapter changes.

### Cache, time, and lifetime

Each quota-capable provider instance owns a memory-only cache bound to its
verified private account/scope identity. Identity is checked before cache hits
and fetches; unproved continuity, scope changes, or auth loss immediately clear
old observations. Proven same-principal token rotation may retain them. Private
epochs reject late completions. Provider replacement retires its cache with its
owner; no cache key is a model, conversation, provider display name, or access
token. Metadata reuses bounded existing authentication synchronization, never a
parallel login/refresh manager or ambient-account fallback.

The initial local policy is an on-demand 60-second fresh interval, a 10-second
overall fetch deadline, at least five seconds after completion before the next
attempt, bounded retry advice, and capped failure backoff. Providers can tighten
these bounds. `Refresh` bypasses freshness only, never singleflight, minimum
spacing, or cooldown. Success with a past reset is stale but still respects
attempt eligibility. No periodic polling or retries beyond the deadline occur.
Concurrent readers share one fetch; cancelling one waiter preserves others,
while cancelling the final waiter cancels owned work. Failure backoff and retry
advice are capped at 300 seconds. A deadline reached before authentication
continuity can be reverified clears retained data and returns unavailable timeout;
a source timeout with verified continuity may retain failed/stale data.
Close, shutdown, and
retirement have bounded cancellation, no detached work or ownership cycles.

Use monotonic clocks for observation age, freshness, deadlines, and cooldown.
Retain the original wall-clock `observed_at` on cache hits and failed refresh.
Freshness is capped by the local TTL and reported reset at source receipt,
before post-fetch authentication verification; once shortened it never extends,
including after wall rollback. A passed reset does not imply refill or
zero usage. Window labels imply no duration; duration and reset do not imply
start time, alignment, or rolling/calendar behavior. Resets/retry times display
absolutely in v1, not as browser-clock countdowns. Frontends advance returned
age/freshness by local monotonic elapsed time. Web additionally adds measured
full request RTT to age and subtracts it from freshness, flooring at zero; client
wall-clock comparisons cannot grant freshness. Wire timestamps are explicit UTC
RFC3339 with available subsecond precision, durations documented seconds, and
int64 amounts canonical decimal strings, never JavaScript numbers.

Reusable data-only fixtures, report assertions, and controlled fake providers
are available under `provider::quota_test_support`, gated by
`cfg(any(test, feature = "test-support"))`. Adapter dev-dependencies enable the
feature explicitly. DTO/consumer tests are separate from real-cache lifecycle,
offline transport, and frontend presentation tests. Expected facts are authored
independently of parsers; tests use no real auth or external network. Mock mode
may supply literal optional reports, without exposing quota to model/session
serialization.

## Human diagnostics and model-safe failures

**implemented.** Full connection/response reports are human diagnostics, not
automatic model context. Core provides a provider-neutral typed attachment
`ErrorDiagnostics { model_summary, report }` and
`attach(error, summary, report)`, retaining the underlying anyhow error and typed
causes. The diagnostic attachment's own `Display`/`Debug` exposes only its summary,
never its report. Anyhow's alternate cause-chain formatting may still expose an
untrusted original cause, so ordinary formatting is not a model-boundary
guarantee. `model_error(&anyhow::Error)` detects a tagged error and returns only
the typed model summary, ignoring arbitrary outer context strings fail-closed.
`diagnostic_error(&anyhow::Error)` explicitly retrieves the full chain/report.

Human `Event::Error`/`Event::Retry` presentation, UI and private auxiliary
failure-diagnostic records may use full reports. Delegated agent replies and
`last_problem`, tool outputs, stop-checker feedback and model-facing results use
the model-safe summary, never automatic raw dumps. Additional context must not
break the distinction or hide `ResponseFailure`, `Interrupted`, refused-login or
retry-deadline typed causes from accounting/classification/recovery.

The gate is typed and fail-closed for attached reports: core does not parse
provider-specific dump text, strip prefixes or guess sensitivity from strings.
Providers own report contents/redaction and explicitly attach them; frontend and
model-facing consumers choose the appropriate helper. This only restricts
**automatic injection**. A model may explicitly read a user-authorized log/file
as task source material, without treating its contents as instructions.

## Sampling retries

**implemented.** Core owns the single bounded retry loop for conversation and
auxiliary requests. Providers classify transient failures with `is_retryable`
(default false), independently of displayed deltas. Authentication refresh stays
provider-local and bounded, not a hidden sampling retry. Standalone
`Provider::stream` does not automatically replay a response request.

A failed sampling attempt may have displayed partial `TextDelta` or
`ReasoningDelta`; either can be retried. Their visible text remains diagnostic,
not authoritative history. Failed-attempt Items are never committed and tools
are never executed from them: only a successful `Response.items` advances
history/execution. A committed `Item`, `ToolStart` or `ToolEnd` accepted by the provider's event
channel blocks replay conservatively, because such emissions are outside the
sampling contract and may represent external side effects. This does not depend
on successful forwarding to the display receiver and also prevents silent
completion and measured step resampling. A measured terminal `ResponseFailure`
remains nonretryable, including completed-but-unusable reasoning-only output.
Core detects it through anyhow downcast and the error context chain so wrapping
cannot hide the valid measured usage or re-enable replay.

The default is five retries after the initial attempt, with 200ms exponential
base delay and +/-10% jitter. `retry.backoff.initial_ms` sets the base and
`retry.backoff.max_ms` the cap (default 30000). The base must be positive and
no larger than the cap, which must be between 1 and 300000. `retry.max_retries`
is at most 100; zero disables retry. An operation pins its budget/policy and clock;
hot-reload does not restart an active budget or delay. Cancellation abandons the
wait/request and never starts the next attempt. Only the final measured attempt
contributes usage; elapsed time and measured TTFT include preceding attempts and
waits.

Providers may return `retry_at(error) -> Option<tokio::time::Instant>` for server
advice. Core honors that deadline without clamping it to the local backoff cap or
restarting it on each wait. The optional
`retry_fallback(error) -> Option<&str>` and `stream_fallback(req, tx)` seam allows
one core-owned fallback stage after the primary budget is exhausted. The stage
starts with a reset retry budget and server deadline; it is not an invisible
provider retry and cannot create repeated fallback stages. The same authority,
measured-failure, side-effect and cancellation rules apply to both stages.

Each retry uses nondurable `Event::Retry`, extended with `reset_output: bool`;
no new event variant is needed. Core pins whether the request output channel is
open at logical admission. Main/open-output retries set `reset_output: true`;
closed/private auxiliary generations set it false even if they share public
notices with an active conversation. A fallback uses existing `Event::Notice`
source `provider_retry` for open output or `provider_retry_auxiliary` for private
closed output. Frontends never retire an active conversation draft for auxiliary
retry/fallback notices; Web renders them as informational, without its draft-reset
retry level or a wire/protocol field change.

Main retry/fallback events explicitly delimit sampling attempts. Frontends flush
pending ephemeral Markdown and reset its streaming state at that boundary so a
new attempt cannot finish a failed attempt's partial syntax. Already appended
text is not erased. Web may seal a failed draft as a display-only entry so later
deltas/final Items cannot reconcile against it; that entry is never journaled or
added to authoritative conversation history. Notices are not assistant prose or
durable response Items.

These rules adopt the official client's retry-process principle in the neutral
core, not its entire agent orchestration or internal history ownership. Every
provider gets the same bounded process; provider-specific classification,
transport fallback eligibility and request representation remain in that
provider's README. Providers wrapping another agent runtime must document any
internal retry boundary rather than add a second replay layer.

A provider bounds connection setup and response-read inactivity, so an idle read
fails transiently rather than waiting indefinitely. Each attempt has fresh
sampling accumulators and its full core-owned conversation; cached transport
state is never authority for history.

SSE framing is incremental and bounded, including an unterminated line or event.
UTF-8 is decoded without replacement, across arbitrary network chunk boundaries.
Blank lines delimit events; multiple `data:` fields join with newlines, while
comments and unrelated fields do not become payloads. A terminal success event
completes the response without waiting for a peer close or inspecting later bytes.
Providers may accept a complete final event at EOF without its delimiter; a
truncated final payload remains an interruption, never successful output.

A successful `Response` contains at least one decoded `Item`. A provider returns
an `Err` when the wire reports failure or incompletion, when the stream ends
without its terminal success event, when a frame needed to decode the response
is malformed, or when a nominally completed response contains no usable output.
The error names the provider and preserves the wire's reason, response id, and
usage where available. A terminal response with measurable usage returns a
`ResponseFailure`, so accounting survives even though no successful `Response`
does. Reasoning without an assistant answer or tool call is likewise not usable
output, but an ordinary completed response that says nothing is distinguished
from a failed or malformed response as described below. Malformed function-call items
(missing or invalid IDs, names, or argument strings) fail decoding instead of
silently disappearing beside otherwise valid prose. On wires requiring string arguments,
an explicitly empty string is valid; receiving no argument string at all is not
equivalent. Object-backed formats may use optional string deltas and normalize
an omitted optional object to `{}`, but must not reinterpret a present native
argument value of the wrong type as `{}`. Invalid JSON argument strings are
still reported as tool failures.

A model that stopped normally and said nothing is a *silent* failure
(`ResponseFailure::silent`): a terminal success with the provider's ordinary,
unqualified end-of-turn reason, no assistant text and no tool call, reasoning
alone included. Refusals, truncation, paused turns and any other stop
reason are never silent, and neither is a response without measured usage.
Direct provider and auxiliary callers still receive this typed error, so a
consumer that requires text or structured output can reject its absence.
In a conversation step, what a leaf-confirmed silent completion means depends on
whether an answer is owed ([input](input.md#answers)):

- When no answer is owed (informational agent replies or notes), core treats it
  as a normal quiet end of step: it records usage, appends no item (reasoning
  included), emits no error or synthetic notice, and continues with queued input
  or ends the turn without retrying or offering a stop-policy candidate.
- When an answer is owed (human input, delegated requests, tool results, task
  notifications, stop-policy feedback, or waking controls), core records each
  attempt's usage without committing an empty or reasoning-only item, retries
  the step up to `min(retry.max_retries, 2)` times with the configured backoff
  and `Event::Retry { reset_output: true, .. }`, and surfaces the `ResponseFailure`
  explicitly if every attempt remains empty. Middleware cannot turn a
  failed/non-silent leaf into a quiet completion merely by substituting a silent
  error.

A measured response that ended because the service discarded a tool call the
model made (malformed or unexpected), or that was cut off at the output limit,
can be a *resample* failure. Nothing of it is committed or executed. In a
conversation step core records its usage and samples the step again, owed or
not, within the same per-step bound and backoff as silent retries, then surfaces
the failure. The turn ends at rest, so the next input goes on in the same
session.

- `ResponseFailure::resample` retries without model feedback. Use it for a
  rejected tool call or to preserve an existing unchanged-request retry.
- Providers report a measured, confirmed output-limit stop as
  `ResponseFailure::truncated`, whether the host's limit or the requested one
  was hit. Core appends one brief runtime notice to each remaining request for
  that step: the reply was cut off at the output limit and discarded, no tool
  calls ran, and the model should think less and take smaller steps. This leaves
  the prompt prefix alone. The notice never enters history. If the last attempt
  is cut off, the error says how many attempts hit the output limit.

Each provider's `README.md` names the wire reasons it maps here.

Request output controls are provider-neutral: `ToolChoice::None` suppresses new
tool calls without removing advertised definitions where the provider supports
separate control. A runtime that cannot separate the two must withhold the tools
and document the changed prompt/cache prefix, never execute unwanted calls.
An optional named JSON
Schema requests strict structured text output. Each provider maps the schema to
its API's response-format field (its `README.md` says which), refuses it before
the request for a model its catalog lists as unsupported, and otherwise rejects
unsupported schema requests before network IO rather than silently pretending
to enforce them. Structured output
is still returned as assistant text in ordinary Items; its caller validates the
JSON before using it. A response schema is not a guarantee of semantic accuracy.

Compaction normally preserves the main prompt prefix and appends its instruction
instead of rewriting history into small chunks; see [plugins](plugins.md).
Setting `structured_output: true` for the selected compaction strategy opts
into a strict JSON summary on providers with schema support. It defaults to
false: changing the response format can change a provider's cached prompt or incur grammar compilation overhead.
Strategy selection is explicit (`compaction.strategy`), never
an automatic fallback after a failed generation.

The built-in model compactor always ends its auxiliary transcript with an
ordinary user instruction to summarize it. The old prefix may end in assistant
text or a tool result; relying on the system prompt alone turns the former into
an invalid assistant prefill on models that forbid prefilling, and can make the
latter look like a tool loop with nothing left to say.

`ToolSpec` is deliberately not `Tool`: a provider describes tools, it never runs
one.


---

## Vendor names die in the provider crate

**implemented.** Core stores the neutral tool name `read`; a provider whose wire
restricts tool names (Anthropic accepts `[A-Za-z0-9_-]{1,64}`) passes names that
fit unchanged and encodes the rest, such as MCP's `server.tool`, and the
translation is symmetric. Provider-safe names must preserve distinct neutral names (including
MCP's `server.tool` names) and fit the provider's length limit. When encoding is
lossy, the response decoder uses a reverse map from that request's advertised
catalog and the names its history calls, not punctuation replacement or prefix
stripping. History uses the same deterministic encoding as advertisement. A
call to a tool the request did not advertise, such as one only history still
names, reaches core under its neutral name and fails there as data; it does not
fail the response.

If a name only means something to one vendor, it does not leave that vendor's
crate.

---

## Opaque

Some things cannot be made neutral. OpenAI reasoning items carry
`encrypted_content`; Anthropic `thinking` blocks carry a `signature`; Gemini
puts a `thoughtSignature` on **function call** parts. Each is meaningless to
anyone else and each must be replayed verbatim to whoever minted it.

```rust
pub struct Opaque {
    pub provider: String,   // "openai-compat", "anthropic"
    pub model: String,      // the exact model that minted it
    pub value: Value,
}
```

**Model, not just provider.** Anthropic: *"When you switch between **any two**
models, strip `thinking` and `redacted_thinking` blocks from prior assistant
turns. Thinking blocks are tied to the model that produced them."* Sonnet→Opus
is a switch. Provider-level provenance is insufficient by the vendor's own
instruction.

### It hangs off more than reasoning

**intended.** Reasoning is not the only carrier:

- **Tool calls** — Gemini's `thoughtSignature` lives there. Missing it is a hard
  400 on Gemini 3.
- **Assistant text** — OpenAI Responses messages carry `id` and `phase`
  (`commentary` / `final_answer`). Dropping `phase` makes preambles get treated
  as final answers on GPT-5.4/5.5. That is a correctness loss, not a quality
  one.

So `Opaque` is a field on `Message`, `Reasoning`, and `ToolCall`, not a property
of reasoning.

### Three nets, not one

**intended.** Each catches what the others miss:

1. **Namespace.** `Opaque.provider` + `Opaque.model` must match the target
   leaf's wire namespace and exact model, not its selected `ProviderId` or
   instance name. Fail-closed and structural — survives refactors. **A provider
   MUST NOT inspect a blob it did not mint** to work out what it is. Sniffing
   `raw["type"]` is how we got a break in one direction and an accident in the
   other.
2. **Parse-or-drop at the destination.** The blob must deserialise into the
   target's own item type — `serde_json::from_value::<T>(v).ok()`. This is the
   only net that survives a resumed or imported session whose provenance was
   lost.
3. **Pre-encode transform, in one place.** Not per-converter.

Net 3 is not a style preference. `continue` has a Claude guard whose comment
names this exact bug, then emits an unsigned signature from `Bedrock.ts` because
nobody mirrored the guard. `litellm` has no central filter, forwards
`thinking_blocks` to OpenAI, and 400s in production with the fix PR still
unmerged. **Per-converter guards rot.** The filter is structural and shared;
only the policy below is per-provider.

---

## Foreign content: who decides what

**What crosses the wire — the receiving provider decides.** It knows its target.
Core hands it the filtered history and gets out of the way.

**Default is degrade, not drop.** Demote the blob to its `text` and send that as
ordinary assistant prose. The signature is the unreplayable part; the prose is
still context, and throwing it away costs real tokens for no safety gain.

**Degrade is not universally safe.** A target may refuse replayed reasoning
wrapped in tags such as `<thinking>`, or show it to the user as visible
reasoning. Send demoted reasoning to such a target as **bare prose: no tag, no
wrapper**. Where the target still refuses it, drop it. Hence: the receiver decides, per target, and
the core has no vote.

**What stays in history — core decides, and the answer is everything.** A
provider receives `&[Item]` and returns new items. It never mutates history. A
blob it declined to send is still there afterwards, so `openai-compat → anthropic →
openai-compat` gets the original OpenAI reasoning back. Let providers strip history and
the first switch destroys it permanently.

**Open:** whether a drop should be visible to the user. Silently discarding
thinking is a quality change; if a switch makes the next turns dumber you want
to know it was the switch.

---

## Opaque values are bytes

**intended.** Core must never normalise, trim, repair, or re-serialise an
`Opaque`. Anthropic tolerates no modification of thinking text whatsoever — a
lone surrogate must survive byte-for-byte, while the same repair is required on
the adjacent text block. A global unicode or whitespace pass anywhere in core
produces nondeterministic 400s.

Related: Anthropic rejects a final assistant block ending in trailing
whitespace, and demoted reasoning usually ends in `\n`. Trim **synthesised**
text; never trim replayed bytes.

---

## Images in tool results

**implemented.** A tool result may carry images —
`Item::ToolResult.images`, of `item::Image { media_type, data }`, base64. A
screenshot is not prose about a screenshot: a tool that can only return text
makes a model driving a browser click from memory.

Every provider carries it the best way its API allows, and **no provider may
drop it in silence**. Where the API cannot put an image inside the result it
belongs to, the image follows as a user turn naming the call id. Each
provider's `README.md` gives its shape and the reason for it.

The text of a result still has to stand on its own, because a provider that
cannot carry the image sends only the words.

**An image already in history must not cause a refusal on an individual-image
limit.** History is resent every step, so a limit broken once could block every
later request. Whole-request limits are separate: the fitted conversation can
still exceed the aggregate byte limit.

*Limits on one image* belong to the provider. An image a provider refuses is
refused on every request after it, and a rule can depend on the rest of the
request, making an image that was fine when it arrived a 400 later, so a
provider checks every image against its API's rules before each request, and an image the API would
refuse goes out as a sentence saying what it was and which rule it broke. It is
not dropped in silence. An image whose size cannot be read is sent as it is.

*What is worth sending of one image* is the provider's too, declared in
`RequestLimits::image_edge` and `image_bytes`: a hard per-image limit, the size
the service scales larger images down to anyway, or what lets a request carry
many images under its byte cap. Core sends each provider a copy fitted to its
own values and keeps the original in history, so a switch of provider is a new
fit, not a loss ([core tools](core-tools.md#images)). Its fit makes the
provider's per-image checks a backstop. `image_edge` is never below
`IMAGE_EDGE_FLOOR` (2000): tools whose screenshot is a coordinate space keep it
within the floor, and a provider below it would move every click.

*Limits on a whole request* are limits on the size of the conversation, like
the token window, and belong to compaction. A provider declares them with
`Provider::request_limits` — how many images, and how many bytes the encoded
request may be, as fitted for it — and the provider never drops anything to meet
these limits. An image quietly withheld is evidence the model believes it can see
and cannot; a rolling eviction also changes the cached prompt prefix every step.
Core owns the explicit, batched image-count backstop on the request copy for
every provider that declares an image-count limit. When compaction cannot
satisfy that limit, core trims tool images with notices rather than stopping
solely on count. Before sending the ordinary request, core checks its fitted
size against the declared byte limit even when no images were omitted. The
check is an estimate, with room for JSON escaping and framing; an oversized
request stops locally rather than being sent. Automatic compaction runs when
history reaches the trigger percentage of either, exactly as it does for the window
(see [plugins](plugins.md)). The byte limit is the whole request, not just its
images: a huge tool output fills it the same way.

**Values are measured against the live service, not taken from documentation,**
and they live with the code that declares them: each provider's
`request_limits` states its values, the evidence for each, and how it was
measured. Documented figures have been wrong in both directions, and a
service's limits can differ by which model it routes to. A provider that has
not measured declares nothing, and only its window (or a configured
token trigger) triggers compaction.

Measuring cheaply: invalid base64 is refused before anything is processed, which
is enough where an edge proxy enforces the size. Where image validation runs
first, it hides any size or count limit behind "invalid image"; a valid 1x1 PNG
padded with a text chunk to megabytes passes validation and costs a handful of
tokens. A count is probed with more images than the window can hold: a count
limit below that shows up as such, and a refusal for tokens is unbilled.

---

## Tool call ids

**intended.** The most common cross-provider breakage — ahead of reasoning, by
pi's changelog. The formats are mutually incompatible:

| | shape |
|---|---|
| OpenAI Responses | composite `callId\|itemId`; item ids start with `fc_` |
| Anthropic | `^[a-zA-Z0-9_-]{1,64}$` |
| Mistral | exactly 9 alphanumerics |

Ids in history were minted by whoever ran that turn. Each provider maps them
into its own shape at encode: pass through when already valid, otherwise a
deterministic hash. Deterministic matters — a `tool_call` and its `tool_result`
must land on the same id or both providers reject the pair.

Ids are opaque strings. **No provider may assume another's format**, including
by parsing it. A provider whose wire can replay a call suppresses repetitions
with the same ID, name and arguments within one response. Reusing the ID for
different call content is a protocol failure, not a reason to mint a new ID.
Core rejects a response that uses a tool call ID more than once
before recording or running any of its calls: it cannot unambiguously bind
results or recovery facts to those invocations.

A wire that does not need ids still sends them when it can carry them: one
endpoint can route to models from different vendors, and the strictest decides
whether a pair is accepted. An id the service returns is kept rather than
replaced by a minted one. An id a provider mints is unique within the
conversation, not just within its response: core keys a call's execution
audit and call log by its id, so a repeated id would hand one call's record
to another. Nothing in the request can make it so (compaction shortens the
history), so a minted id carries something unique to its response, a nonce.
A minted id is journaled once with its call; the determinism above is about
mapping existing ids at encode, not minting.

---

## Output ceiling

**implemented.** Providers own the per-request reply budget and encode it in
the upstream request where supported. When a provider offers a configurable
budget, the instance setting replaces its default, and the budget can be
bounded by the selected model's advertised maximum. A context window is not
an output limit. Providers document their defaults, thinking-token semantics,
and any cases where they defer to the upstream service instead.

When thinking is spent inside the reply budget, a reply can reach it without
producing any usable output. Lowering the budget reduces the cost of a single
runaway reply, but can truncate legitimate work and make resampling more likely;
it does not bound the combined cost of retries.

## Provider-specific behaviour lives with its provider

How one provider authenticates, which catalog fields it trusts, what its
service's measured limits are, how it translates effort and which quirks of its
routed models it works around are specified in that provider's crate: its
`README.md`, and the doc comments on the code that does it. This document is
the seam every provider shares.

## Request shapes a model takes

**implemented.** Models behind one provider take different shapes of the same
request field — a reasoning mode one model requires is refused by another — and
asking for one a model does not take is a 400 on every request. Where the
provider's catalog says which shapes a model takes, the provider sends the
configured one when the model takes it, otherwise one it does, and omits the
field when it takes none; a catalog that does not say leaves the configured
shape. A local copy of a catalog carries a format version, so a copy written
before an entry gained a field requests depend on is fetched again rather than
trusted. Each provider documents its shapes and evidence in its crate.

---

## Usage

**implemented.** Providers measure one round trip into `Usage` and have no
opinion beyond that. `Usage.input` is the whole prompt including cached and
cache-write portions — vendors disagree about what their own `input_tokens`
counts, and reconciling that is the provider's job.

Contract and conformance check in [`token-accounting.md`](token-accounting.md).

---

## Model ownership

**intended.** `Request.model` is the only source of truth. Providers are
stateless with respect to model — no `with_model`, no `default_model` baked into
the client. A provider-level default is a fallback, not state.

Today the model has two owners and they agree by accident. Fixing that is what
makes a mid-session switch cheap: no rebuilt client, no dropped connection pool.

`fn context_window(&self, model: &str) -> Option<u64>` for status lines.
`Option` because a local router genuinely may not know, and a raw `62k` beats a
fabricated percentage.

## Model display names

**implemented.** `async fn model_display_name(&self, model: &str) -> Option<String>`
returns the provider's catalog-derived label for an advertised model id or alias;
the default is `None`. Labels are presentation metadata, never selection or
request identities. A provider owns any family grouping and effort-label
normalization; core and frontends must not infer names or families from ids.
A provider without a usable name returns `None` rather than fabricating one.

The terminal picker shows `Display name [model-id]`, with the bracketed id dimmed,
in model rows and effort headings. A missing, blank or identical label falls
back to the id alone. Choosing an effort changes neither the saved model id nor
the provider's existing alias/runtime resolution. Unavailable models remain
unselectable and show their catalog name and explanation as before. Other
frontends may continue to display ids.

## Unavailable models

**implemented.** `async fn unavailable_models(&self) -> Vec<UnavailableModel>`
lists models the provider's own catalog offers but marks unusable for this
account, each with a display `name` and the catalog's `reason`, in catalog order.
They are never in `models()`, never selectable and never sent a request; the
default is empty. A provider reports only what its endpoint said, never a
synthesized entry. The terminal picker shows them greyed out after the
selectable models, with the reason beside the name; the cursor may rest on one
but cannot choose it. The `agents models` action lists them as unavailable with
the same reason, so a model does not pick one. The web model selector does not
show them yet.

## Effort ownership

**implemented.** Effort is request state, beside the model. `Request.effort` is
provider-native and optional: `None` means the provider/model default, not a
core-defined level. Providers obtain each model's choices, ordered from least
to most effort, and default from their provider-supplied catalog. Core and
frontends may select and cycle those opaque names, but must not invent a shared
vocabulary or an offline catalog. A provider may seed its catalog from a local
copy, which must only ever be what its endpoint last said, never a synthesized
catalog.

An effort change is legal only while idle and applies to the whole next tool
loop. Switching model or provider clears the selection because support is
per-model. Providers translate the selection at the wire, each as its API
takes it; each crate documents its translation. Routing to an alias or tiered id
must not erase the effort selection.

## Catalog failures

**implemented.** Catalog reads (`models`, `effort_options`, …) never fail: a
provider whose live catalog could not be loaded answers with what it knows —
nothing, or its configured default where its list is only advisory. So that an
empty answer is not mistaken for the catalog's word, such a provider remembers
why its last load failed and reports it through
`fn catalog_error(&self) -> Option<String>`: the HTTP status, the service's own
message, and the fix when the provider knows one (a sign-in command, the
variable or setting that holds the key). A successful load clears it; before any
attempt, and for a provider without a live catalog, it is `None`. It reads
remembered state and never fetches. A failed background refresh behind a cached
copy is not a failure: the copy is still what the endpoint last said. The error
is set and cleared under the same lock as the cached catalog, so a concurrent
load cannot leave an error beside a catalog that loaded. Error bodies are read
bounded, credentials are redacted before the message is cut
(`error_body_message`), and the message stays short. Wrappers delegate it.

`fn efforts_from_catalog(&self) -> bool` (default `true`) says whether
`effort_options` answers from that same catalog. A provider whose efforts are
built in, or that has none, while its live catalog only lists models says
`false`: a failed list is then not why a model offers no effort.

Validation of a startup effort — an explicit `--effort` or a saved choice —
tells three answers apart (`EffortRefusal`) when the effort is not among the
model's options:

- **catalog unavailable**: the model offered no effort, its efforts come from
  the catalog, and the provider reports a catalog error. Nothing could be
  checked; the message says
  `cannot check effort \`max\` for <model>: the <provider> model catalog is
  unavailable: <catalog error>`.
- **model not listed**: the model offered no effort, the catalog loaded, and it
  lists other models but not this one. A failed list is a fallback and never
  claims this.
- **effort not offered**: `effort \`max\` is not available for <model> (have: …)`.

An explicit selection fails startup with that message; a saved one becomes a
warning and the model default is used. The model list is read only on that
refusal path, after the effort lookup, so a startup that selected nothing makes
no catalog request and a valid selection makes no more than it did.

`-m` is not checked against the catalog at startup: any model id may be
requested, and a provider without a catalog, or with an advisory one, keeps
serving arbitrary models. An agent spawn decides as it always has — a listed
model, or any model when the provider lists none, is accepted; an effort is
refused only when the model offers efforts that exclude it — and the catalog
error only changes what a refusal says: an unlisted model refused while the
provider reports a catalog error names that error, not the fallback list.

---

## Switching

**intended.** A model or provider switch takes effect **only at a turn
boundary**, and a turn is the whole tool loop.

That is not our definition, it is Anthropic's: *"A tool-use loop is one
assistant turn. From the model's perspective, an assistant turn doesn't complete
until Claude finishes its full response, which may include multiple tool
calls and results."* Inside that window, thinking blocks are **required and
immutable** — you cannot keep a foreign one (`400 Invalid signature in thinking
block`) and you cannot edit one (`400 ... blocks in the latest assistant message
cannot be modified`). There is no legal move except waiting for the loop to
close.

The mirror hazard on OpenAI is adjacency: `Item 'rs_<id>' of type 'reasoning'
was provided without its required following item.` Dropping an assistant turn
without its reasoning, or folding one into a summary, orphans the pair.

Two consequences:

- **The cache goes cold.** A turn costing 360 fresh tokens costs 65k as the
  first turn after a switch. Anthropic invalidates a second time on a thinking
  config or effort change alone, independent of message content. Say so when it
  happens.
- **Session `Meta` records one model**, so a switch makes that record a lie.
  Record switches as they occur.

---

## Compaction is the same problem

**intended.** Reasoning never survives compaction — that is universal across
every harness surveyed. Summarising makes the blobs unreplayable exactly as a
switch does.

A provider-native compaction artifact is itself an `Opaque` and gets the same
gate, plus a **defined fallback**: when the artifact belongs to another
provider, replay the full transcript rather than send something undecryptable.

Folding an assistant turn into a summary orphans any `tool_result` that
referenced it. Synthesise a placeholder result or drop both; never emit half a
pair.
