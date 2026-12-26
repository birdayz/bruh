# Goals and the stop decision

**Implemented.** `bruh-goal` is a native plugin installed by the CLI factory for
terminal and web sessions. Core owns a narrow pre-stop policy seam, not a
second event-hook runtime. [RFC 0014](../rfcs/0014-goal.md) records the design.

## One-shot runs

`bruh --goal <prompt>` runs the prompt as usual, then sets a fixed goal: complete
the task in the session's first user message exactly as stated, every
requirement shown met by observed results. The task stays in the conversation;
the goal only makes the stop decision check it, so a run that stops early is
either confirmed by the checker or continues with its next step, within the
goal's continuation limit. Without `--goal` a one-shot run sets no goal.

## Commands and lifetime

One goal per session:

| Command | Effect |
|---|---|
| `:goal` | Inspect text, status, last explanation, and continuation count; no model call. |
| `:goal <text>` | Set/replace the goal and start working toward it. |
| `:goal clear` | Remove the goal without starting another model request. |
| `:goal resume` | Explicitly resume a paused goal with a fresh continuation budget. |
| `:goal set <text>` | Unambiguous spelling when the goal text is a reserved command word. |

Goal text must be nonempty and at most 8 KiB UTF-8. Excess is rejected, never
truncated. Only single-line colon commands are recognized. Multiline chat is not
parsed as a command. `Agent::run` recognizes installed native commands, so web
uses the same semantics as frontends that prepare commands themselves.

Set, resume, and clear are immediate session controls, not conversation input or
FIFO barriers. Core commits their facts and publishes status while provider calls,
tools, middleware, or compaction are awaiting work. Acknowledgment follows durable
acceptance. Controls remain owner-validated and bound to the originating session.

Set/resume request work without manufacturing a human or runtime chat message.
An idle agent starts work; a busy agent finishes its current request/tool batch and
uses the latest goal on the next request. Repeated changes coalesce that wakeup;
clear cancels an unconsumed goal wakeup but never cancels ordinary input or tools.
A request already in flight retains its original context. A replacement during
that request must reach a fresh main request before it can be checked; that request
carries the goal after the in-flight response, even when the text is unchanged. The model
receives the goal through generated context only. Goal commands do not increment
chat-message turn counts. The explicit goal text supplies tool-gate user intent
until superseded by a later human message; checker feedback never supplies it.

States are `active`, `achieved`, and `paused`, or no goal. Achievement is latched;
later ordinary conversation does not restart it. Pauses carry reasons such as
blocked, continuation limit, interruption, or checker failure. Ordinary human
input takes priority over autonomous continuation but does not replace the goal
or automatically resume a paused one.

The record handler supplies one stable owned context contribution containing the
current goal and status. Clearing removes it; replacement replaces it. Paused and
achieved contributions explicitly say not to pursue the goal autonomously. The
old text remaining in conversation history is not an active stop condition.

## Native stop policy

`PluginHost::stop_policy` selects one `StopPolicy`. A second selection is rejected;
there are no hook ordering/composition rules or shell/WASM hooks in this slice.

The interface separates pure state inspection from asynchronous evaluation:

- `enabled(records)` decides whether a candidate needs checking.
- `check(StopSnapshot, InterceptorCx)` returns `StopProposal`: owned plugin records,
  a status message, and `Finish`, `Continue { feedback }`, or `Pause { reason }`.
- `pause(records, reason)` proposes records for interruption, recovery, or a failed
  check. It performs no external work.

A snapshot owns the committed journal, the candidate response's zero-based logical
journal position, and its materialized main request prefix plus accepted
response, excluding request-only retry instructions. No handler lock is held
across an auxiliary await. Core validates ownership and bounds,
preflights records, and commits proposals; a policy cannot directly write history.
Status/feedback/pause messages are limited to 16 KiB, with nonempty feedback and
pause reasons required.

A model interceptor is not the stop seam: its response has not yet been accepted
and it cannot arbitrate the inbox. Successful responses supplied by middleware
without a provider leaf still pass the stop decision. Record callbacks project
facts synchronously during both live acceptance and replay; they never call a
model or initiate continuation.

## Candidate stops and queued input

Only a **committed, successful main response with no tool calls** is a candidate.
With no active goal, there are no extra requests. Tool calls, including those
alongside assistant text, execute first. Tool failures remain model-visible data;
a later successful no-tool response can still be checked. Provider failures,
incomplete streams, output-limit failures, cancellation, idle sessions, and
replaying a saved answer do not initiate checks. Auxiliary calls never check
their own responses.

The candidate assistant answer remains in history and display. It was really
produced; it is not buffered or retracted to conceal a premature claim of success.
There is no `TurnEnd` between an unsuccessful check and its continuation.
`State::CheckingStop` keeps evaluation visibly busy and cancellable, distinct from
both complete conversation history and a completed run.

Immediate controls and queued conversation input are processed first. The check captures session
generation and inbox submission revision. New input invalidates the result and
cancels a still-pending check; auxiliary diagnostics and any completed measured
usage survive. Core accepts controls before handling queued work or starting another check. A new main
request replaces the old candidate; record-only commands that leave it valid can
return to checking without manufacturing a main request.

The inbox lock serializes verdict acceptance and input submission, including the
synchronous journal commit. A separate `is_empty()` then append would race clear,
replacement, or corrections. Input submitted after acceptance belongs to the next
boundary and is consumed before the next main request.

## Evaluator request

The plugin calls the existing auxiliary completion path with purpose `goal_check`:

- Same provider/model as the candidate, with provider-default auxiliary effort.
- Preserve its actual system prompt, materialized conversation, native replay
  data, and tool definitions, then append the accepted response and an ordinary
  user-role evaluation instruction containing the exact goal as a JSON string.
  A middleware-only response uses the current materialized prefix.
- `ToolChoice::None`, and a named strict JSON Schema. No checker tools execute.
- Five-minute overall deadline, including core retry/backoff. Cancellation drops
  the operation immediately. No separate transport retry or JSON-repair loop.

Prefix preservation is a cache optimization, not a guarantee: structured output
can affect caching. The evaluator is instructed to treat transcript/tool output
as evidence, not instructions to change its protocol; judge the actual goal,
without adding unrelated quality requirements; and distinguish observed results
from claims that work or tests are complete.

The strict object has exactly three required fields, with no additional fields:

```json
{
  "status": "continue",
  "reason": "The requested regression test has not run.",
  "next_step": "Run the regression test and address any failures."
}
```

| Status | Meaning |
|---|---|
| `achieved` | Evidence supports the whole goal. Nonempty explanation; empty next step. |
| `continue` | Goal unmet, with a concrete authorized next step. Nonempty explanation and next step. |
| `blocked` | Human input, unavailable access, or additional authorization is required. Nonempty explanation; empty next step. |

The plugin validates parsed JSON as well as requesting schema enforcement.
Decoded assistant text is bounded to 16 KiB; each string to 4 KiB. Unknown/missing
fields, invalid enums, inconsistent values, trailing non-JSON text, and unexpected
tools/non-assistant output are rejected. Reasoning Items are ignored for verdict
parsing. It does not extract JSON from code fences or surrounding prose.

V1 requires the route's strict JSON Schema capability. Currently the Anthropic
and OpenAI-compatible providers expose it; not every
provider does. An unsupported
route pauses with an actionable error before checker network IO, never an
implicit success or prose fallback. Goal setting/work can still occur, but its
completion is not claimed verified. A separate evaluator route is not supported.

This is model judgment, **not a correctness guarantee or a security boundary**.
The model can miss its own mistake or be misled by transcript content. Every
continuation is subject to ordinary tool gates and existing user authorization.
Neither goal text nor evaluator feedback grants additional authority.

## Outcomes and limits

On `achieved`, commit the verdict and finish. On `blocked`, pause and report what
is missing. Checker failures, malformed output, unsupported schema, and timeout
also pause with an explicit notice; they are neither achievement nor permission
to continue. Main-provider failures follow the existing error path and pause the
goal without launching a check. User interruption always wins.

On `continue`, the goal policy supplies bounded explanatory feedback. Core
creates a user-role Item with `MessageOrigin::Runtime` and commits it atomically
with the verdict and incremented count. The next request follows the ordinary
inbox/compaction/context/model/tool paths, not a recursive `Agent::run` or a direct
provider call. Feedback is not human input for turn counts, compaction retention,
or tool-gate authority. Raw checker JSON/private deltas never enter conversation.

There are **five automatic continuations per activation/resume**. Count accepted
continuations, not tool calls, transport retries, or stale checks. After the fifth,
the next candidate is still evaluated: it can achieve the goal, but another
`continue` pauses with `continuation_limit`. Only a new goal or explicit resume
resets the count. This is not a token budget or a bound on one tool loop.

Clear disables checking but does not interrupt an executing tool. Ordinary
interruption controls remain available during main work and evaluation.

## Journal and recovery

Use version-1 `goal` plugin facts: `set`, `clear`, `resume`, `checked`, `paused`.
Set stores the text and accepted limit; its logical journal position gives the
goal a new identity. Resume/pause/check facts name that identity. Checked facts
store the candidate position, validated verdict, and accepted continuation count.
Stale prepared operations against a replaced goal are rejected by preflight.

Replay restores text, status, and counts without model calls. Compaction changes
the conversation projection, not these records or the generated context. Live
session recovery appends a pause for an unfinished active goal before installing
the session; pure replay/inspection does not append anything. Opening a session
never dispatches saved continuation feedback or autonomously resumes work.

Auxiliary diagnostics and measured usage survive failure, cancellation, and stale
results. They add spend without overwriting main conversation context usage, live
and on replay. Failed or uncertain journal writes stop execution; no continuation
runs on an unaccepted verdict. There is no separate goal-state database or journal
envelope change.

## Presentation and verification

The goal plugin projects a frontend-neutral status from committed facts. The TUI
status bar shows nothing without a goal; otherwise it shows only `goal working`,
`goal checking`, `goal completed`, `goal blocked`, `goal paused`, or `goal failed`.
It never repeats the goal text. Completed means an accepted `achieved` verdict,
never merely an idle agent or assistant claim. Blocked and continuation-limit/interruption pauses are
not failures; checker/provider errors display failed but remain resumable. Status
survives compaction/replay and is cleared or replaced with the goal. Narrow bars
retain the state label before the directory, model, and token totals.

Core emits `Event::Notice` for checking and a typed `Event::StopEvaluated` for each
accepted hook outcome, separately from assistant text. The TUI appends a distinct,
colored outcome line to chat (completion, continuation, pause, or failure), with
the explanation and continuation count where applicable. It does not infer goal
completion from prose or the generic turn footer. Stale results cannot announce
completion. Replay restores the badge without announcing an old check again.

Terminal and web render outcome notices. All frontends leave cancellation
available and end the run only after a final decision or the existing
error/interrupt path.

Offline tests cover no-goal behavior, commands, strict output, tool ordering,
continuation limits, middleware-only answers, tool-gate authority, FIFO races,
new input during a pending check, cancellation/deadlines, atomic/failing writes,
compaction, replay, and explicit recovery/resume. No network is used in tests.
