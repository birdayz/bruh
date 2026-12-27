# Agent scheduling

**Status: implemented foreground-completion contract.** Queued input never releases
foreground work or blocking collection. Core-owned delivery diagnostics identify
queued, durably accepted, submitted and discarded input, with active blockers and
original operation IDs. TUI, web and plain event consumers share that authority;
submission is never a read receipt.

This is the contract for tool waiting, input delivery and operation ownership.
Agent communication follows [agents](agents.md): sends return queue acknowledgements
and replies arrive directly through inboxes, waking idle recipients. Agents never
become tasks or reply observers. This contract preserves scoped input ordering in
[input](input.md). It does not change the provider seam or authorize a second
model request to run concurrently for the same agent.

## The decision

**Foreground means wait for the result. Background is explicit.** Queued human
messages, agent notes/requests/replies, runtime input, task completion markers and
plugin-control next-step requests never turn foreground work into background work.
There is no automatic input-driven handoff or conditional foreground receipt.

A foreground call and a blocking collection remain attached to the current step
until they finish or explicit interruption/cancellation applies. An explicit
background invocation returns an operation receipt once ownership is secured,
leaving later model steps free for useful independent work. Queued inputs enter
the next provider request only after every call in the current response batch has
one committed result. Input arriving during a provider request
likewise waits; it does not invalidate streamed output.

A parent that needs to answer a child's clarification while awaiting that child's
answer must send without awaiting and go idle, or explicitly background its
coordinator. Foreground awaiting does not promise such responsiveness. The same
contract applies to the root and every child, in every frontend.

## Terms and invariants

- **Operation:** accepted tool work with one owner, identity, execution state and
  eventual result. Agent requests are messages, not task operations.
- **Invocation:** one model-issued tool call, identified by its tool-call ID.
  It receives exactly one tool result: a completed result, or a background
  receipt when background execution was requested or the
  [foreground handoff](#foreground-background-and-wait-deadlines) came due.
- **Wait:** observation of an operation, not execution of that operation.
  Cancelling an observer of an existing task does not cancel that task.
  Proved: an observation that ends leaves the operation's state, worker and
  handle as they were, and a collect that finds the work still queued or
  running changes nothing
  ([`Bruh.Lifecycle.Tasks.dropping_an_observer_cancels_nothing`](../../proofs/Bruh/Lifecycle/TasksResults.lean),
  [`Bruh.Lifecycle.Tasks.collecting_open_work_changes_nothing`](../../proofs/Bruh/Lifecycle/TasksResults.lean)).
  In the model an observer is only a count on its operation.
- **Eligible input:** unaccepted conversation input that can legally be delivered
  to this agent in its current session at the next model boundary. An accepted
  immediate control's outstanding next-step request can schedule that boundary
  without inventing an input Item. Stale markers, withdrawn control wakeups,
  old-generation messages, display events and blocked human input are not eligible.
- **Safe boundary:** all tool calls returned by the preceding provider response
  have exactly one committed result. Explicit background receipts count as
  results; unanswered foreground calls and blocking collections do not.

At most one provider request runs for an agent. No ordinary message is inserted
between a tool call and its result. Queuing input is neither cancellation nor a
reason to synthesize a failure, a pending receipt, or a `NeverRan`/`MayHaveRun`
result. No operation is executed again merely to resume observation.

## Work admission and ownership

The tool/runtime seam distinguishes accepted work from observing its result.
Background eligibility is a semantic capability, not a guess based on a tool
name, elapsed time, pending future, or incoming message text.

| Work or call | Required behaviour |
|---|---|
| `agents.spawn` called without observing its result, or `agents.send` | Create/enqueue exactly once without awaiting the child's turn. A script still settles creation/admission before ending and releases an unobserved spawn's answer to the inbox, except for [local-only retirement errors](agents.md#awaiting-an-answer); `send` immediately acknowledges queue acceptance. |
| A `script` that awaits agents (`agents.spawn` with a task, `agents.ask`) | Foreground waits for the script under its normal deadline or handoff policy. With explicit `background: true`, return a receipt immediately. Only success of the whole script execution keeps the answer it took; on failure, timeout or cancellation, the answer reaches the still-current requester’s inbox, except for [local-only retirement errors](agents.md#awaiting-an-answer) ([scripting](scripting.md#awaiting-agents)). |
| `tasks collect`, blocking form | Observe the named existing operation until its result is ready or the observer is explicitly cancelled. Queued input does not release it. |
| `tasks collect` with `wait_ms` (or `now:true` for an immediate check) | Observe at most for that interval. If still pending, return the existing task ID and state without collecting a result or stopping the work. |
| Work whose registered/admitted contract permits background ownership, such as `bash` | Foreground waits for completion or follows the tool's documented handoff policy. Explicit background execution returns a receipt immediately after admission. |
| Calls whose contract requires inline completion, such as an edit | Finish or explicitly cancel under their existing policy; input cannot detach them. |
| Provider request, including streaming output | Finish or explicitly cancel under the provider policy; queued input does not restart or fork it. |

Registration and any per-invocation admission must make background capability
explicit. `Async` metadata alone does not provide operation ownership.
`ToolOut::Deferred(Pending)` carries typed admission: foreground work, explicit
background work, or collection of an existing operation. `Pending::map` preserves
that contract through result wrappers. Core owns batch admission and observation
in `scheduling.rs`, and owned work in `task.rs`. A `Never` tool does not gain
background capability because it is slow. Waiting on an existing operation is not
a second background execution of the `tasks` tool.

An operation retains its original tool/catalog generation, arguments, permissions,
working directory, execution target, leases and cleanup owner. Changing a model,
working directory or tool catalog while it runs cannot retarget it. Admission,
gating and resource acquisition must not run twice.

Execution capacity and observers are accounted separately. A parked observer
must not occupy a worker slot required by the operation it observes. Background
ownership cannot acquire a second execution permit, queue already-running work
behind another semaphore, or suspend supervision of its process. Foreground and
background work have separate execution pools so background work cannot starve
foreground calls, and that includes work handed off after its foreground wait:
the handoff gives its foreground permit back at once. Already running, it keeps
running uncounted by either pool; not yet started (every foreground slot was
busy), it leaves the foreground queue to wait for a background permit, and its
receipt says it had not started rather than that it was still running. The same
holds for the calls a script awaits (nested calls): a script holds no permit
itself, but when it is handed off, or runs in the background from the start,
the calls it awaits are background work too. Those running give their
foreground permits back at the handoff and keep running uncounted; those not
yet started, and every call it starts afterwards, wait for a background permit
and, like a direct background call, hold it while they run: long-lived calls of
background scripts can fill the background pool, and later background work then
queues until one ends.
A call that has obtained a foreground permit but is still queued at the handoff
returns it and waits for a background permit before it can run.
Handed-off servers and watchers, run directly or awaited by a script,
therefore never keep later foreground calls from starting.
There is no agent-wide tool-execution lock: owned background work cannot exclude later tool
calls merely because it is still running. Direct response batches retain their
declared ordering; nested and cross-agent I/O remain optimistic rather than
acquiring shared edit/file locks.

**Proved:** at most `MAX_RUNNING` (8) operations hold a permit of each pool
([`Bruh.Lifecycle.Tasks.slots_bounded`](../../proofs/Bruh/Lifecycle/TasksSlots.lean))
and a coordinator holds none
([`Bruh.Lifecycle.Tasks.coordinator_holds_no_permit`](../../proofs/Bruh/Lifecycle/TasksOwn.lean)).
Work admitted as background work draws on the background pool only: with
eight background commands that never end, a foreground call still starts at
once
([`Bruh.Lifecycle.Tasks.explicit_background_leaves_foreground_free`](../../proofs/Bruh/Lifecycle/TasksSlots.lean),
one checked execution of the model). For work that a direct call hands off,
including the calls a handed-off script awaits
([`Bruh.Lifecycle.Tasks.background_script_signals_nested`](../../proofs/Bruh/Lifecycle/TasksSlots.lean)),
the step by which its worker gives the foreground permit back is enabled
whatever its command does
([`Bruh.Lifecycle.Tasks.handed_off_work_gives_its_foreground_permit_back`](../../proofs/Bruh/Lifecycle/TasksSlots.lean)),
and when handed-off work holds every foreground permit, such steps alone let a
queued foreground call start: no command has to end for it
([`Bruh.Lifecycle.Tasks.handed_off_work_cannot_starve_foreground_calls`](../../proofs/Bruh/Lifecycle/TasksSlots.lean)).
Two more checked executions: work handed off while it runs keeps running and
is counted by neither pool
([`Bruh.Lifecycle.Tasks.handed_off_work_runs_in_neither_pool`](../../proofs/Bruh/Lifecycle/TasksSlots.lean)),
and work handed off before it started stays queued behind a full background
pool and starts on a background permit when one frees
([`Bruh.Lifecycle.Tasks.handed_off_queued_work_waits_for_a_background_permit`](../../proofs/Bruh/Lifecycle/TasksSlots.lean)).
Even when a foreground permit is free, a queued worker that sees the
handoff at the first poll (the watch) cannot take it
([`Bruh.Lifecycle.Tasks.queued_handoff_skips_foreground`](../../proofs/Bruh/Lifecycle/TasksSlots.lean)).
If the watch misses the handoff and the worker takes the permit, it checks
again under the same lock as promotion. A worker still queued at the handoff
returns the permit and waits in the background pool instead of starting
([`Bruh.Lifecycle.Tasks.late_handoff_returns_foreground`](../../proofs/Bruh/Lifecycle/TasksSlots.lean)).
Two traces check nested work: calls of a background script fill the background
pool while a foreground call runs, and a script handed off with eight running
calls frees the foreground pool without ending any of them
([`Bruh.Lifecycle.Tasks.nested_work_leaves_foreground_free`](../../proofs/Bruh/Lifecycle/TasksSlots.lean),
[`Bruh.Lifecycle.Tasks.nested_work_returns_foreground_permits`](../../proofs/Bruh/Lifecycle/TasksSlots.lean)).
The model reduces each semaphore to a count of permits held and has no clock.
The table counts permits held from the transition to running. A separate
worker step models the two polls and the locked recheck: a permit may become
available between polls, even from a sibling reacting to the same handoff.
The table omits the brief hold before the recheck and return. Polling a
worker after its handoff is left to the runtime.

## Foreground, background and wait deadlines

`background:false` is the default and observes the operation until completion
or its documented foreground handoff. This holds even when feedback was queued
before admission or arrives while waiting. Advertisements must not promise a
receipt triggered by incoming feedback.

`background:true` returns an operation receipt promptly after ownership is secured.
Its result is retrieved through the same operation ID even if it becomes ready
immediately. Work is not detached from the runtime or moved into an unmanaged
shell process. Some foreground calls (such as `bash` and `script` without an
explicit deadline) also hand off unfinished work to the background after a
foreground wait, returning the same kind of receipt. Collection never creates
a receipt of its own. A script that calls collection is still subject to the
script's own wait and handoff policy.

An operation execution deadline, such as `bash.timeout_ms`, remains an execution
deadline. Queued input and collection do not extend, reset or reinterpret it.
Agent messages have no wait timeout because sends never wait for an answer.

An explicitly bounded collection inside a coordinator with an automatic
foreground handoff uses the earlier of its requested wait and a cutoff just
before that handoff. Both use the same monotonic start and window; the cutoff
leaves time to deliver the observed state. Ending at the cutoff while work is
pending reports the original ID, the foreground-window reason and advice to
wait for the completion notice. It does not consume, restart or stop the work.
The cutoff applies only during the automatic foreground window, not to
unbounded collection, direct collection, explicit background work, or an
explicit coordinator execution deadline. The coordinator can still hand off
if it continues running after the cutoff.

A background receipt identifies the same operation throughout its life and
clearly says that it acknowledges ownership, not completed work. For the existing
tool vocabulary this means a `future_id` and a queued/running state. No
`input_pending` receipt is produced. The `future_id` is an opaque string qualified
by a fresh task-table UUID scope (`<uuid>:<local-id>`). Receipts, model completion
notices and task listings use the scoped handle. Collection and cancellation,
through direct tools or scripts, verify ownership before resolving the local
numeric ID. Fresh task owners for independent sessions and forks cannot act on
copied handles even when both tables allocate local task 1. A restart of the
same session keeps the handles its journal recorded: the tasks are re-registered
under them ([lifecycle](lifecycle.md#background-tasks-across-a-restart)). Legacy bare
numeric handles are explicitly rejected, not rebound to current work. Internal
scheduling and display events retain table-local numeric IDs. A receipt is a
successful kickoff (`is_error:false`), not successful work. The next
result-bearing interaction is a new `tasks collect` invocation. Each invocation
is settled once; later completion cannot overwrite its committed receipt.

Cancellation ownership follows the named subject. A process-backed task's
cancellation kills/reaps its owned process tree; how owners end their work —
graceful with a deadline, then hard — is specified in [lifecycle](lifecycle.md).
Agent turns are stopped through `agents stop`, not `tasks cancel`; no
reply-observation task exists. Public tool semantics must state which subject is
cancelled. Interrupting a blocking collection cancels its observer, not the named
background task. Foreground work attached to the cancelled turn remains subject
to the existing interruption and call-repair policy.

## The scheduling transition

For each model step:

1. Accept eligible input before constructing the request, as in [input](input.md).
2. Run one provider request with its immutable request/catalog snapshot. Input
   arriving during it queues normally; it does not invalidate streamed output.
3. Dispatch each call from an accepted response with existing gating and
   concurrency rules. [Malformed duplicate IDs](provider.md#tool-call-ids)
   cause rejection before dispatch.
   Consecutive parallel calls share a batch; exclusive calls retain their ordered
   boundaries. Do not skip, cancel or background calls to reach input sooner.
4. Wait for every foreground invocation and blocking collection to settle.
   Explicit background calls settle with receipts after admission. Input remains
   queued even if one parallel result is ready, another task completes, or a
   later call in the response has not yet been admitted. Continue servicing
   permitted immediate controls, plugin settlements and frontend events without
   creating an early model boundary. Explicit interruption/cancellation retains
   its existing semantics.
5. Commit each invocation's result as it returns, without waiting for its
   parallel siblings. After all calls have a result, invalidate completion
   markers whose results were collected, then accept an eligible input slice and
   construct the next provider request containing those results and messages.

No queued input source can release a foreground wait. There is no wall-clock
promise that a note interrupts a provider stream or tool operation. The liveness
guarantee is boundary-based: once the current response's calls have settled,
eligible input enters the next request rather than waiting for the whole tool
loop to end. A child clarification can wake an idle parent or a parent whose
awaiting coordinator was explicitly backgrounded; a foreground coordinator may
have to finish, time out or be explicitly cancelled first. The UI identifies the
actual active blocker rather than labelling queued input delivered.

**Proved** between reloads: an agent message, runtime input or task marker with
`n` entries queued ahead of it is accepted within `n + 1` boundaries unless it is withdrawn
first, whatever commands and blocked human input are among them
([`Bruh.Loop.Inbox.feedback_accepted_within`](../../proofs/Bruh/Loop/Inbox.lean)).
The model counts boundaries and has no clock.

## Ordering and commands

There is one core-owned input authority, not a frontend queue or a second root
model. It has two **logical ordering classes**; no particular queue data structure
is prescribed:

1. **User intents:** human messages, human-prepared plugin input and idle-only
   session commands retain their FIFO order. A model-selection command still
   precedes human text submitted after it. Such a command is not applied halfway
   through a provider request or tool step.
2. **Current-work feedback:** agent requests/notes, task completion markers and
   runtime conversation input are scoped to their owning conversation/lifetime.
   Idle-only user commands do not block this feedback from helping the current
   tool loop reach a safe end.

At a boundary, eligible user intents and current-work feedback are merged in
current queue order. It normally matches enqueue order; [same-journal replay](input.md#draining-and-waking)
can insert missing durable input among retained entries. Feedback may pass an
idle-only command; human input behind that command may not. This is a causal ownership rule, not a priority
inferred from message text, sender name or a special case for one tool. The
class and scope come from the typed, authenticated producer path; a human typing
`[note from X]` does not acquire feedback privileges.

At `Idle`, ready commands execute in user-intent order before starting another
model step. They are not postponed by a stream of feedback solely to prolong the
old turn. A pending command cannot promise delivery of a later human message to
the old settings while the UI shows the new settings as pending.

Cross-session input is not rescued by bypassing ordering. Old-generation child
notes cannot enter a replacement conversation. Session replacement retains or
invalidates runtime task markers according to the existing task-ownership policy;
this spec does not make every old completion eligible in a new session. Invalidated
queued inputs receive an explicit disposition for the frontend/sender rather than
being described as delivered. No running operation is implicitly reassigned.

The current bounded drain (32 entries / 64 KiB, with oversized-first-entry
progress) still applies to accepted slices, including feedback text. Each pass
must consume an eligible entry or wait for a real state change; ineligible
commands, stale task markers and duplicate wakeups cannot cause a provider-request
spin. During ordinary draining, later entries cannot overtake earlier entries
of their class. [Replay placement](input.md#draining-and-waking) can insert a
missing durable entry among retained feedback without reordering that feedback.
No content-based dropping or coalescing of explicit agent notes is allowed.

**Proved** for ordinary draining, not replay: within each class, entries are
accepted in enqueue order and none
is overtaken by a later entry of its class
([`Bruh.Loop.Inbox.taken_in_order`](../../proofs/Bruh/Loop/Inbox.lean),
[`Bruh.Loop.Inbox.no_overtaking`](../../proofs/Bruh/Loop/Inbox.lean));
human input queued behind a running command is not accepted before the command
finishes
([`Bruh.Loop.Inbox.running_command_blocks_human_input`](../../proofs/Bruh/Loop/Inbox.lean));
and a session message queued under another generation of the conversation is
discarded, never committed
([`Bruh.Loop.Fencing.stale_entry_is_never_committed`](../../proofs/Bruh/Loop/Fencing.lean)).
The models are the queue and one inbox owner with its generation; each step is
one critical section of the queue's lock. [Input](input.md#draining-and-waking)
has the rest.

## Races, completion and failure

Foreground and blocking collection observers settle only with their final result
or their explicit cancellation outcome, never because an inbox notification
arrived. Success and failure are treated identically for waiting and batch order.

- Explicit background admission commits one receipt even if completion follows
  immediately. Retain the final result and publish completion through the normal
  task mechanism; do not return it again under the original tool-call ID.
- Collecting a result atomically consumes it under existing collection semantics.
  Its unaccepted completion marker becomes stale. An unrelated note queued beside
  that marker remains eligible at the next boundary.
- A marker whose result was collected, or whose notification was already accepted,
  does not trigger an otherwise empty provider request.
- A marker reaching a boundary while its operation is observed (a foreground
  call or collector is waiting on it) is not delivered then, and not lost: the
  last observer to go queues it again if the notice is still owed.
  Proved for every interleaving, with no assumption on when markers are
  drained: the notice of a finished, uncollected, unnotified task is queued,
  about to be pushed, or owed by an observer still there
  ([`Bruh.Lifecycle.Tasks.notice_is_owed`](../../proofs/Bruh/Lifecycle/TasksResults.lean),
  [`Bruh.Lifecycle.Tasks.last_observer_queues_the_owed_marker`](../../proofs/Bruh/Lifecycle/TasksResults.lean)).
- Several waiters cannot consume the same final result twice. A losing collector
  receives the normal already-collected outcome, not a new operation.
  Proved for every interleaving of collectors, completion, cancellation and
  close: the stored result is handed out at most once
  ([`Bruh.Lifecycle.Tasks.result_delivered_once`](../../proofs/Bruh/Lifecycle/TasksResults.lean)).
  The model does not count the copy a repeated collect returns.
  [Only ordinary text copies carry a notice](core-tools.md#completion-delivery).
- Child failure, stop or deletion delivers a failure message to affected
  requesters through their inboxes, without creating a task.

Waiting, execution, notification and delivery clocks are distinct. Collection
does not reset the operation's start time or turn a lookup duration into execution
time. Agent turn activity is separate from task timing; there are no per-request
reply task durations. Usage and side effects are counted once. A background
receipt is not a completed-operation accounting record.

Explicit cancellation of a foreground turn keeps existing cancellation semantics
for calls still attached to it, including interruption repair for outstanding
calls. Ownership explicitly handed to the operation/task manager survives that
turn's end until its own cancellation, deadline, deletion or session/runtime
shutdown policy applies. Idle reclamation must not mistake a model turn ending
for its operations ending: running background work and uncollected results remain
owned. Read-only activity handles let frontends inspect that authority without
keeping its owner alive after explicit shutdown.

An implementation must linearize cancellation against background admission:
exactly one owner retains responsibility for every future, lease, process and
terminal outcome. A failed history commit after ownership transfer cannot drop
supervision, re-execute the operation, or make an uncommitted receipt look
delivered: the owner retains an inspectable outcome or performs explicit
cancellation under its policy. Cleanup cannot depend on another model call
eventually collecting a result.

## Receipt, delivery and presentation

These events are not interchangeable:

1. **Queued:** the target inbox accepted a message. The sender's acknowledgement
   must say queued/accepted, not imply the recipient model has seen it.
2. **Accepted into conversation:** core committed its durable Item and emits
   `Event::Item`. Only then is it part of the transcript, not a pending preview.
3. **Submitted to the model:** the next provider snapshot includes the input (or
   the normal explicit context transformation). This is not a read/understood
   acknowledgement from the model.
4. **Work completed:** the operation has a final result. A task display event can
   report this immediately, independently of its notification/collection.

The TUI and web may display queued agent messages and completed-task payloads
before model delivery, but must label that distinction. Seeing a child's reply
preview on screen does not mean the root has accepted it into conversation. Moving a preview into
the transcript must not render it as a second newly arrived message.

Core publishes enough state to correlate the input/operation ID, enqueue order,
owner/session, pending reason, acceptance and current wait target. It must be
possible to diagnose "queued behind a foreground call" versus "already in the
provider request" without guessing from a timestamped line in the UI. Preserve
the existing provenance of agent/runtime input; do not synthesize human messages.

### Delivery ledger and active blockers

Each inbox owns an ephemeral delivery ledger. Its owner UUID, conversation
generation and monotonic enqueue sequence identify an input without parsing its
text. Sequence numbers are never reused when the conversation changes. Human
messages, text-bearing plugin input and task markers receive identities; controls
and idle commands retain their existing typed identities rather than fabricating
conversation inputs. Task markers additionally name their original operation ID.

The ledger distinguishes queued, durably accepted, submitted and discarded.
Acceptance is published only after the corresponding journal commit succeeds.
Adjacent task markers may share one accepted Item but retain separate input IDs.
Rejected plugin input, stale generations and obsolete task markers receive an
explicit disposition. An input removed for acceptance is still queued until it
commits; a failed commit must not leave it falsely labelled accepted. After a
failed append the failed entry is discarded from the live queue; unattempted
entries return to the queue. A marker failure before any append also restores
the triggering entry ([input](input.md#draining-and-waking)). The label of a session
message records what its sender can know: one whose owner handle is revoked
between its drain and its commit is committed, and still gets no acceptance
and the outcome interrupted
([`Bruh.Loop.Fencing.revoked_yet_delivered`](../../proofs/Bruh/Loop/Fencing.lean)).
Queued
previews disappear on acceptance, not on provider submission, so they cannot
appear beside a second copy of their durable message.

Submission means handing the main request projection to the provider seam, not
network delivery or model acknowledgement. It is recorded at the actual leaf
call, after request preparation, never just because middleware was entered. A
short-circuiting interceptor does not submit input. Normal context transformations
may represent an accepted input rather than send its original bytes. Retries of
that snapshot do not create new input identities. Cancellation before dispatch
leaves accepted input explicitly awaiting submission.

Active waits are separately identified: request preparation, a provider request,
foreground tool admission/execution, or a blocking collection naming its original
operation. They are RAII-scoped to the work, so cancellation cannot leave a stale
blocker. Input behind an idle command additionally names that command as its
ordering blocker; feedback remains exempt under the ordering rules above.

`Inbox::delivery()` and `Event::Delivery` carry the same typed state for plain
event consumers, TUI and web. The ledger keeps all unresolved inputs and the
latest 128 submitted/discarded inputs; previews are limited to 240 characters
plus a truncation mark, independently of message size. The TUI's `:delivery`
panel follows the root or selected child; its live region links pending input
to this view. Web `Agent.delivery` snapshots and `AgentUpdate.delivery` changes
carry this state separately from transcript entries. Reconnect reads
the owning inbox even if display events are behind; revisions prevent an older
change from regressing that snapshot. The append-only plain CLI renderer leaves
these events to event consumers rather than repeating snapshots in its answer
stream.
It is not journaled, sent to models, or reconstructed as historical delivery after
restart. Frontends label the diagnostic history separately from the transcript,
including acceptance awaiting submission and submission without implying a read
receipt. Browser reconnects receive the current snapshot, not guessed states.

## Required verification

Tests use scripted providers, barriers and owned fake operations, not live models
or multi-minute sleeps. Timeouts are test watchdogs, never the delivery mechanism.
The implementation is incomplete until these pass:

1. **Foreground queueing:** human text, prepared human plugin input, child
   notes/requests/replies, runtime input, task completions and accepted control
   wakeups do not release a foreground tool or blocking collection. Cover input
   queued before admission, during waiting and racing completion. Queued input
   never turns the result into a pending receipt.
2. **Batches:** parallel A/B waits remain open until both settle. Completing A
   cannot release B, including through A's completion marker. Exclusive and later
   parallel batches still run in declared order despite queued input. Every call
   receives exactly one result, committed as it returns and before any input Item
   or next provider request. Errors do not bypass this rule.
3. **Next-request delivery:** after the batch settles, the next provider snapshot
   includes the completed results and eligible queued input in merge order. Input
   need not wait for the tool loop's final answer. Provider streams and edits are
   not replayed, cancelled or detached on input.
4. **Background and collection:** explicit background execution returns an
   immediate receipt even if feedback is queued or work completes immediately. A
   documented timed foreground handoff also returns a receipt without restarting
   or stopping unfinished work. The original operation ID reaches task listing,
   completion and collection. Blocking collection waits; `wait_ms` caps only the
   observation and `now:true` inspects immediately, without creating a task.
5. **Clarification cycle:** a parent sends without awaiting and goes idle, or
   explicitly backgrounds its awaiting script. A child clarification wakes the
   parent; its answer lets the child finish. Repeat through nested agents and
   every frontend. A foreground awaiting script instead keeps feedback queued.
6. **Command ordering:** an idle-only action followed by human input keeps that
   order, while current-session child feedback can pass it at a safe boundary.
   At idle the action applies before the subsequent human prompt. Session
   replacement rejects stale child input and respects the lifetime of surviving
   task markers.
7. **No spin or duplication:** stale markers/notifications and duplicate wakes
   cannot create empty provider requests; floods respect bounded drains and
   per-class order; collection suppresses redundant model notifications without
   dropping unrelated notes.
8. **Interruption and ownership:** stop/cancel/delete/shutdown racing foreground
   completion, blocking collection or explicit background admission leaves no
   orphan, second execution permit, duplicate request or lost result. Foreground
   interruption still repairs calls; cancelling collection leaves its task owned.
   Include history-commit failure after background admission but before receipt
   acceptance. Deadlines and captured cwd/catalog/target do not change.
9. **Frontend parity:** queued, accepted and submitted input remain distinguishable
   from task completion in TUI, web and plain event consumers. Active foreground
   blockers are reported honestly. Display scheduling cannot delay or accelerate
   model input acceptance; immediate controls and explicit stop remain responsive.

Tests requiring foreground completion before queued-note acceptance are mandatory.
They coexist with idle/background clarification tests and call/result pairing.

## Scope and non-goals

This specification defines tool scheduling and observation; direct agent replies
are specified in [agents](agents.md). It does not change native tool execution
permissions or the single-request provider interface. It does not introduce interrupting arbitrary provider streams,
retrying tools, wall-clock polling, automatic summarization of notes, or durable
cross-process operation recovery. Queued-input and task persistence remain as
specified elsewhere. Runtime state must tell the truth while bruh is alive;
restart recovery is a separate contract.
