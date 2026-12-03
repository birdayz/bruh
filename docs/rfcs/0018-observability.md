# RFC 0018 — Trace a turn, retain the evidence

**Status:** draft. Not implemented. This proposes OpenTelemetry instrumentation
and opt-in provider body capture; it does not enable recording or export data.

## Why

We cannot reliably diagnose a failed turn from its final error string. Two recent
symptoms expose different gaps:

1. A Codex response reported `response.completed`, one message item, one
   reasoning item, usage, and no text deltas. The decoder retained only reasoning
   and rejected the result as having no usable output. Counts do not tell us
   whether the message was an explicit blank final, an unsupported content shape,
   a partial item, or whether the decoder discarded something it should keep.
   A narrow blank-final decoder change can address a known shape, but the original
   response body is needed to establish what actually happened.
2. An `edit` spinner ran for over three minutes without changing the file. The
   implementation takes an agent-wide read/write execution lock: background
   `bash` retains the shared permit until its deferred work ends; `edit` waits
   for the exclusive permit. The UI's elapsed time obscured admission waiting
   behind execution time. This is an overbroad scheduling constraint, not slow
   file I/O. Child agents have different locks, so this is not even a shared-file
   safety boundary.

We need an end-to-end causal record: which input caused a turn, what bytes the
provider returned, how those bytes became Items, what blocked a tool, what was
committed, and which requester received the outcome. Telemetry is evidence, not a
substitute for fixing the state machine or deleting unnecessary locks.

Relevant contracts: [input](../specs/input.md),
[scheduling](../specs/scheduling.md), [agents](../specs/agents.md),
[provider](../specs/provider.md), and [configuration](../specs/configuration.md).
An earlier correctness assessment of message delivery reproduced the failures
these contracts now prevent, and decided against generic or per-file
tool-execution locks.

## Goals and non-goals

Goals:

- Instrument turns, provider attempts, input delivery, tools, tasks, and replies
  with OpenTelemetry-compatible traces and useful aggregate metrics.
- Support **complete provider request and response body capture**, including
  streamed response bytes before decoding, under an explicit local capture policy.
- Correlate raw evidence with decoder decisions, journal commits, and delivery
  transitions without copying sensitive bodies into spans.
- Distinguish queued, admitted, executing, waiting, yielded, completed, cancelled,
  committed, and delivered states. Name the blocker, not just the elapsed time.
- Make failures reproducible offline and test races deterministically.
- Work across CLI/TUI, ACP, web, child agents, and supported remote transports.
- Keep disabled overhead small and make recording/export failure nonfatal.

Non-goals for this RFC:

- Implementing instrumentation now or choosing a hosted telemetry vendor.
- Automatically uploading transcripts, tool output, screenshots, or credentials.
- Changing provider completion rules, retrying ambiguous effects, or treating an
  HTTP success as proof that the user's task was completed.
- Preserving today's generic tool lock by decorating it with more diagnostics.
- Moving provider wire formats into core or making telemetry the durable journal.

## Proposed architecture

Three separate pieces:

1. **Semantic instrumentation.** Core emits typed lifecycle observations at the
   state transition that owns them. Provider adapters instrument transport and
   decoding in their own crates. Application wiring installs a tracing subscriber
   and OpenTelemetry bridge. Core never prints, opens capture files, or knows an
   export endpoint. Existing frontend `Event`s remain frontend events, not a wire
   format for telemetry. A shared transition can feed both without inventing a
   second owner of delivery state.
2. **Sensitive local capture.** An application-owned bounded recorder receives
   explicitly authorized provider request/response data and writes private local
   artifacts. Spans contain capture IDs and completeness metadata, not bodies.
   Provider-specific manifests and decoder fixtures stay in provider crates.
3. **Export.** A bounded asynchronous OTLP exporter sends approved metadata to an
   explicitly configured collector. Local capture works without a collector.
   Raw artifact export is a separate, explicit action, never implicit in OTLP.

Use Rust `tracing` spans plus the OpenTelemetry SDK/bridge unless a spike shows a
concrete reason not to. Pin the supported semantic-convention version; unstable
GenAI attribute names must not become an accidental persistence contract. Keep
bruh lifecycle attributes in a versioned `bruh.*` namespace.

### Identity and causality

Use stable, opaque IDs for session, agent, generation, turn, input envelope,
agent request/reply, provider logical request and attempt, tool invocation, task
operation, and journal commit. Keep the provider's response/request ID separately
inside its adapter metadata. Avoid names, paths, prompt excerpts, and raw tool
arguments in default attributes.

A single parent-child span tree is insufficient:

- One turn can consume several requests and notes.
- A task may outlive the provider step or turn which started it.
- Several invocations may observe one task without starting it again.
- An agent send acknowledges enqueueing, not completion of the requested work.

Use span links and explicit correlation fields for these relationships. A new
observation links to the original operation ID; it does not get a fabricated new
execution. Only propagate trace context across trusted bruh transports. Do not
inject trace headers into arbitrary provider/MCP endpoints by default, and do
not let untrusted message content supply internal correlation IDs.

## What to instrument

| Boundary | Required evidence |
|---|---|
| Input enqueue | Envelope ID, kind, sender/recipient IDs, generation, enqueue result, queue depth |
| Input delivery | Eligible/blocked state and reason, accepted input IDs, journal commit, provider attempt that includes them |
| Agent request | Request ID, enqueue receipt, pending ownership, consumed-in-turn association, final outcome and recipient |
| Turn | Trigger IDs/kinds, active requesters, step IDs, termination reason; no-visible-text is distinct from absent response |
| Provider logical request | Effective public model/options, encoded item counts, catalog revision, retry policy generation |
| Provider attempt | Attempt number, transport phases, status, provider response ID, first byte, first meaningful output, terminal event, usage, cancellation source |
| Provider decoding | Ordered event/item kinds and IDs, content-part kinds, completion/phase fields, accepted/dropped/rejected decisions and reason codes |
| Tool invocation | Original call ID, operation ID if any, gate outcome, admission start/end, execution start/end, target ID |
| Waiting | Wait category, stable resource/blocker IDs, current owners, queued-since time; distinguish admission from observing owned work |
| Task | Creation, execution, promotion, observation, cancellation, result retention, consumption, notification disposition |
| Reply routing | Request IDs settled, reply outcome, destination, enqueue/commit result; never imply that enqueue means model consumption |
| Persistence | Commit start/result and associated input/output IDs; failed commits cannot be reported as successful consumption |

Recording a transition after an awaited operation is insufficient if cancellation
can skip it. Guards must close spans with truthful cancellation/abandonment
outcomes. Telemetry must not claim an uncertain external effect was rolled back.

### Provider-body capture

Capture modes proposed: `off` (default), `errors`, and `all`. Each is an explicit
recording policy, independent of trace sampling and metadata export.

- Capture the exact application request body submitted to the transport, before
  sending, and the response body bytes **before SSE/JSON/provider decoding**.
- For streaming responses retain byte order, chunk sequence, monotonic arrival
  times, and terminal transport disposition. Also record parsed event boundaries
  and decoding decisions separately. Raw chunks are not interchangeable with SSE
  events, and a reconstructed `response.completed` object is not the full stream.
- Define "raw" precisely: application-visible HTTP entity bytes. Record whether
  the HTTP client decompressed them and the content encoding. This is not TLS
  packet capture and must not be labelled byte-identical network traffic.
- Include non-2xx bodies, incomplete streams, malformed events, transport failures,
  explicit empty final messages, and all retry attempts, not just successes or the
  final attempt. Never retry to obtain a better recording.
- SDK-backed providers record what their SDK actually exposes. Mark missing
  transport-body visibility as unsupported; do not claim a full capture.
- Do not record OAuth/login traffic or Authorization/Cookie headers. Use a small
  allowlist of useful response headers, such as content type and provider request
  ID. Raw inference bodies may themselves contain secrets or personal data;
  stripping auth headers does **not** make a recording safe to share.

`errors` cannot begin recording after an error and still recover the full body.
It must explicitly authorize a bounded temporary spool from request start,
promote it on relevant failure, and remove it on success. This includes semantic
failures after a terminal transport event. The mode's UI/docs must explain that
successful bodies are temporarily recorded too. A ring holding only the last
chunks is a different, honestly named partial-capture mode.

Each artifact gets a versioned manifest containing correlation IDs, timestamps,
byte counts, digest, sanitized transport metadata, effective capture policy,
decoder/build version, and one of `complete`, `partial`, `unsupported`, or `failed`.
Explain why it is partial: cancellation, quota, queue overflow, process crash,
transport truncation, or disabled capture. "Capture complete" only means all
observed transport bytes were retained, not that the provider response completed
successfully. Do not infer an absent event from a partial recording.

### Storage, privacy, and backpressure

- Off by default. Enabling a collector is not consent to record content.
- Private directory/file permissions (0700/0600 where supported), atomic manifest
  publication, no following attacker-controlled symlinks, and no provider content
  in filenames. Artifacts must not silently become chat attachments or tracked
  files in the working repository.
- Bound per-attempt bytes, total disk use, pending recorder memory, and retention
  age. Values are configurable; a spike should choose defaults from actual sizes.
  Always record truncation/drop counts. Full means full **within configured
  recording capacity**, never silent clipping presented as complete.
- The recorder cannot block the inference stream indefinitely. A full queue marks
  capture incomplete and emits a bounded diagnostic rather than growing without
  bound or holding a scheduler/tool lock. Slow or failed export cannot stall a
  turn. No mutex is held over network or disk awaits merely for telemetry.
- Retention cleanup and shutdown flushing have bounded deadlines. Interrupted
  spools remain identifiable as incomplete and recoverable/deletable. Closing a
  capture must not race cleanup into deleting evidence being finalized.
- Disabling body capture stops new recording promptly, including active captures;
  their manifests say partial/disabled. In-flight semantic spans retain the
  metadata-policy generation they began with. Changing a collector must not send
  previously local raw bodies anywhere.
- No credentials or body text in metrics labels, span names, or default error
  attributes. Use low-cardinality reason codes and local artifact references.
  Full raw artifacts are sensitive even if a sanitized view can be exported.

Capture/import tooling must treat bodies as data, never instructions or code to
execute. Offline replay runs the decoder/state-machine fixture only; it must not
reissue provider requests, tools, agent sends, or external effects.

## Queueing and lock visibility — without cementing bad locks

The current execution permit is an instrumentation target, not an endorsed
architecture. The design direction is to remove the generic tool-execution lock,
not replace it with another global permit or a per-file lock scheduler. Concurrent
edits are allowed: tool preconditions and results make observed changes
inspectable; they do not promise transactional isolation from other agents or
external writers. The cross-agent edit example demonstrates that the current
permit is not an isolation boundary, not a requirement to add file locking.

Audit internal synchronization separately against concrete shared-state
invariants. Prefer single-owner state machines and short critical sections for
queue/registry/result transitions; do not hold them for arbitrary tool execution.
Preserving explicit dependency order within one response or an authored `await`
is different from reserving execution capacity while background work runs.

While waiting exists, expose at least:

- `tool.admission.duration`, `tool.execution.duration`, and
  `tool.observation.duration` separately.
- Wait reason and owner operation IDs, including a background task as blocker.
- Input age and eligibility, batch-admission barriers, and whether cancellation
  or an agent control is itself blocked behind the work it must control.
- Queue depth and notification/reply transitions by outcome, not a free-form
  message per polling iteration.

The frontend should be able to say `edit queued — blocked by task 16 (bash)`
rather than imply a file edit has been executing for three minutes. If the broad
lock is removed, the same lifecycle model still explains real resource waits.
Telemetry must report state changes, not add another global scheduling barrier.

## Configuration and rollout

Add an application-owned `observability` section only when implemented. Use the
managed/reconciled configuration contracts: validated updates, last-known-good
state, bounded preparation/retirement, and explicit ownership in every frontend.
Do not read copied startup settings throughout core. Document content-recording
consent separately from endpoint/export configuration.

Proposed stages:

1. Assess message ownership, queueing, wakeups, reply routing, and actual lock
   invariants. Add deterministic regression reproductions before semantic fixes.
2. Establish IDs and lifecycle instrumentation with an in-memory/no-op sink;
   instrument the actual state transitions, not inferred UI timers.
3. Instrument provider attempts and decoder decisions. Add opt-in local capture
   at the transport boundary, initially for a single provider with offline tests.
4. Add OTLP metadata export, bounded retention, privacy controls, and capture-to-
   fixture tooling. Expand provider coverage with honest visibility declarations.
5. Add frontend blocker explanations and operational dashboards after the data
   model can establish causality reliably.

Do not wait for telemetry implementation to fix a reproduced correctness bug.
Conversely, a reassuring trace must not excuse an unproven state-machine fix.

## Verification and acceptance

All automated tests are offline, with fake clocks, controlled barriers, synthetic
byte streams, and a test recorder/exporter. At minimum:

- Explicit empty final vs absent/unknown message parts vs reasoning-only output;
  retain the original response bytes and show the exact decoder decision.
- Completed/incomplete/failed terminal events, EOF, malformed events, duplicate
  IDs, chunk splits inside UTF-8/SSE boundaries, and a failure after visible text.
- Distinct attempts under retries, stable logical-request identity, and correct
  token accounting even when semantic validation rejects the response.
- Input arriving before dispatch, during streaming, during tool admission, during
  observation, at journal commit, and during cancellation/session replacement.
- Multiple requests consumed in one turn; notes with no requester; late replies;
  cancellation before vs after consumption; no duplicate settlement or orphaned
  queued work. Prove delivery by transitions, not by the existence of a span.
- A background service and an unrelated edit, queued writer/readers, observers,
  and control operations. Identify each blocker; test eventual progress without
  sleeps as synchronization. A caller must not need its blocked tool to unblock
  the operation holding that tool's admission lock.
- Recorder queue/disk exhaustion, failed collector, capture disable mid-stream,
  cancellation and shutdown. No lost execution result, unbounded allocation, or
  privacy regression when instrumentation fails.
- Disabled and enabled overhead measurements; body bytes never appear in default
  exported attributes, metrics, or model-visible diagnostics.

A successful incident recording should answer: **which input was consumed, which
provider bytes were received, how they were interpreted, what blocked progress,
what was committed, and who received the outcome?** If any link is unavailable,
the tooling must show that gap rather than invent a causal explanation.

## Open questions

- Which OpenTelemetry/GenAI convention versions and exporter support fit the
  current toolchain without pulling exporter concerns into core?
- Should failed-response capture promote on decoder rejection only, or also on
  higher-level turn failures discovered after the provider span ends? How long
  can successful spools remain pending that decision?
- What per-attempt/disk/retention defaults fit long multimodal sessions? Should
  images use separate deduplicated blobs while preserving exact serialized bytes?
- Is an encrypted local store required for the first implementation, or private
  filesystem storage with explicit warnings and short retention?
- What minimum causal context should survive process restart in the journal,
  without turning traces into authoritative session history?
- What transport evidence is available from each SDK-backed provider?
- After removing the generic execution permit, which brief internal state
  transitions still need synchronization, and which can become single-owner
  operations? This is not a proposal for per-file edit locks or another generic
  tool-lock scheduler; answer from the correctness audit, not from the
  `Parallel`/`Exclusive` flags.
