# Agent loop and messaging: formal audit (Lean 4)

Advisory audit of origin/main `05f323f7`. Nothing under `crates/` or `docs/specs/` was changed.
Branch `audit/lean-loop`, worktree `.worktrees/lean-audit`. Tracking issue #95.

- Lean models and proofs: `proofs/Bruh/Loop.lean`, `proofs/Bruh/Loop/*.lean` (namespace `Bruh.Loop`).
  Toolchain `leanprover/lean4:v4.37.1`, no Mathlib, no dependencies. The scaffold files
  (`lakefile.toml`, `lean-toolchain`, `lake-manifest.json`, `.gitignore`) are byte-identical with
  the other three auditors' branches, so the four branches merge without conflicts.
- Build: `cd proofs && lake build`. No `sorry`. `proofs/Bruh/Loop.lean` prints the axioms of every
  headline theorem: only Lean's `propext`, `Classical.choice`, `Quot.sound`.
- Reproductions of the two filed findings: `audit/lean/repro/`.

## 1. Verdicts

| # | Property | Verdict |
|---|---|---|
| 1 | Every queued input is consumed exactly once, in order, at a step boundary | **Proved** for a running process with working journal commits. **Refuted** when a commit fails: the rest of the drained slice is dropped (finding 7). Across a restart the queue is restored exactly for a fresh process (taken from audit-durable), with one hole found here and reproduced: agent input addressed to the root is never stored (finding 1). |
| 2 | Every request gets exactly one reply or an explicit failure; synchronous waits end | **Proved** per process lifetime: at most one delivery, never silently lost, a failed or stopped turn answers everything, teardown resolves every wait. **Refuted** for the reply's content (a silent step erases the answer, finding 2) and across a restart (findings 1 and 3). |
| 3 | No deadlock, no starvation of queued input | **Proved** inside one session under stated assumptions: no wait cycle can form, every execution is finite and ends with nothing awaited; queued feedback is accepted within a bounded number of boundaries. **Refuted** across sessions without deadlines: two roots can await each other (finding 4); proved again once every wait has a deadline. |
| 4 | Generation fencing | **Proved** for core: a stale handle can neither admit nor revoke, a stale entry is never committed, a message is committed only in its own generation, each message gets one terminal outcome. The transport adapter was read, not modelled; no violation found. |
| 5 | Teardown resolves every pending wait | **Proved** for the part in scope: after a deletion or the end of the table no `Answer` is left waiting, and after close/replace no cross-session message is pending. Process and driver teardown is audit-lifecycle's. |

## 2. Models

Every definition cites the code it abstracts as `crates/...:LINE` at `05f323f7`; every file starts
with what it models and what it hides.

| Module | Code modelled | What the model hides |
|---|---|---|
| `Bruh.Loop.Inbox` | `Entry` and `drain_tracked` (core/src/inbox.rs:24-49, 1671-1721), enqueue, command claim and finish, withdraw; `accept_inbox`'s early return (core/src/agent.rs:2825-2934) as `FStep.drainFail` | text, delivery ledger, wake-ups, session replacement; each transition is one critical section of the queue lock |
| `Bruh.Loop.Turn` | `State` and `Phase` (core/src/state.rs) | payloads, `owed`, compaction, recovery mid-turn |
| `Bruh.Loop.Requests` | one slot of the agents table: `queue`, the driver's answer block, `cancel_requests`, pause, stop while held, `delete_as`, `Shared::close`, `reply_to` (agents/src/lib.rs); `Cell`, `Waiter`, `Answer` (agents/src/answer.rs) | one slot at a time, message text, grouping per requester, the turn itself |
| `Bruh.Loop.Reply` | `TurnReply` (agents/src/lib.rs:2881-2943), `Ledger::final_text` (core/src/messaging.rs) | text is a number; failure outcomes |
| `Bruh.Loop.Deadlock` | awaited requests as wait edges; the descendant guard of `Agents::queue` (agents/src/lib.rs:1893-1899); deadlines of scripts | finite `fuel` stands for "models send finitely many requests"; a turn that awaits nothing can end |
| `Bruh.Loop.Fencing` | `admit_message`, `settle_messages`, `revoke_messages`, `close_messages`, `replace_session_identity` (core/src/inbox.rs), `messaging::Ledger` (core/src/messaging.rs), acceptance in two steps as in `accept_inbox` | the transport and its durable ledger; allows more interleavings than the code |

## 3. Properties in detail

### Property 1: queued input, exactly once, in order, at a boundary

Proved (`Bruh.Loop.Inbox`, `Bruh.Loop.Turn`):

- `exactly_once`, `taken_once`, `no_loss`: every enqueued entry is, at every moment, in exactly one
  place: taken by the agent, still queued, or withdrawn by its producer. It is never taken twice.
- `taken_in_order`, `no_overtaking`: within each ordering class (current-work feedback; human input
  together with commands) entries are taken in enqueue order, and exactly as a prefix while nothing
  was withdrawn. The one exception is a compaction requested by `context.compact`, which
  `start_context_compaction` (inbox.rs:1450-1464) may claim ahead of earlier user intents; the
  model has it as a separate kind outside the strict class.
- `running_command_blocks_human_input`: while a command runs, a boundary takes no human input.
- `feedback_accepted_within`: a queued agent message, runtime input or task marker with `n` entries
  ahead of it is accepted within `n + 1` boundaries, whatever commands and blocked human input are
  ahead of it and whatever is enqueued behind it. Commands never strand feedback.
- `request_history_complete`, `no_input_between_call_and_result`, `accept_requires_boundary`: input
  is appended only when every returned tool call has its result; a provider request never sees an
  open call; no user item sits between a call and its result.

Refuted: `commit_failure_discards_slice_tail` (finding 7). Trace: two human messages queued; the
boundary drains both; the commit of the second fails; it is then neither accepted nor queued.

Not proved here: restart. From audit-durable (`Bruh.Durable.Inbox`, by its report): for a fresh
process `restore_durable` re-queues exactly the stored entries the journal did not accept, each
once, in `(seq, id)` order. Their two caveats apply: `seq` is wall-clock nanoseconds, monotone only
inside one process; and a reload of a live agent can delete a durable entry whose fresh copy is
still only in memory. What is never stored cannot be restored: finding 1.

Liveness is boundary-based: the theorems count boundaries. A foreground tool or a blocking
`tasks collect` postpones the boundary by design (scheduling.md).

### Property 2: one reply per request

Proved (`Bruh.Loop.Requests`), per process lifetime:

- `at_most_once`: for every request, inbox replies delivered plus times its `Answer` was taken is
  at most one. An answer never reaches both places.
- `never_silently_lost`: every request ever sent is still owed, or answered exactly once, or
  resolved in its `Answer` waiting to be taken or dropped, or dropped for a stated reason (its
  requester has no inbox any more, or the session ended). `lost_not_delivered`: the last case never
  coincides with a delivery.
- `answered_never_runs`: a request still queued is still owed; once answered it is no longer
  queued, so no later turn reads it.
- `owed_request_reachable`: an owed request is held for a task, carried by a continued turn, still
  queued, or consumed by the turn now running.
- `failure_answers_everything`: after a failed or stopped turn, a pause, a stop of an agent holding
  requests, and a deletion, nothing is owed, nothing is queued, no `Answer` is waiting.
- `ok_turn_answers_served`, `waiting_turn_holds_served`: a turn that ends normally answers exactly
  what it served, or, when it waits on a task, holds all of it and answers nothing.
- `dead_slot_resolved`, `waiting_answer_is_owed`: a slot that left the table has no `Answer` left
  waiting; a waiting `Answer` always belongs to an owed request.

Refuted:

- Content (`Bruh.Loop.Reply.silent_step_erases_the_answer`, finding 2, reproduced).
- "An owed request is never stranded" if core discards a drained request without accepting it
  (`discarded_request_is_stranded`, finding 8).
- Across a restart, for root requesters and for answers that resolved an `Answer` (findings 1, 3).

Synchronous waits (`agents.ask`, `agents.spawn` with `wait: true`): an `Answer` resolves at every
event that ends its request (theorems above). What can keep it unresolved is the target not
ending its turn (property 3) or holding the request for a task that never ends (assumption L3).
At the script level the wait also ends at the script's deadline; what the script does with a taken
answer is outside the table (finding 9).

### Property 3: deadlock and starvation

Proved (`Bruh.Loop.Deadlock`):

- `no_deadlock`: when an agent may only await agents strictly deeper in the tree, every reachable
  state in which something runs or is awaited has a next step. The code's guard is exactly that:
  an `Answer` exists only for a request, and a request goes only to a descendant, checked in the
  queueing critical section (agents/src/lib.rs:1893-1899); depth grows by one per level
  (lib.rs:1476). A child cannot await its creator, a sibling or the root; `sessions.ask` is granted
  to session roots only (session-messaging.md, "Initial supported ownership").
- `step_decreases`, `run_bounded`: every step decreases a measure, so every execution is finite.
- `waits_end`: an execution that cannot be extended ends with nothing running and nothing awaited.
- `no_deadlock_with_deadlines`: with any guard, if every blocking wait can time out, no deadlock.

Refuted: `cross_session_ask_cycle_deadlocks` (finding 4). Trace: roots A and B both run a turn; A
awaits B (`sessions.ask`), B accepts A's request and awaits A; A accepts B's request; both requests
are consumed, both turns block, no step is possible. Only a deadline ends it.

Assumptions: L1-L4 in section 7. No mutex-order inversion was found by reading (table lock, then
inbox settlement lock, then inbox queue lock; table lock, then task table or answer cell; handoffs
lock, then answer cell; `Answer::drop` releases the cell before `late_reply` takes the table
lock). That review is not a proof.

### Property 4: generation fencing

Proved (`Bruh.Loop.Fencing`):

- `stale_admit_is_refused`, `stale_revoke_is_refused`: a handle captured in another generation, or
  of an incarnation no longer live, changes nothing.
- `stale_entry_is_never_committed`, `accepted_in_own_generation`: an entry of another generation is
  discarded, never committed; a message is committed only to the conversation of the generation
  that admitted it, and acceptance is published only after the commit.
- `one_terminal_outcome`, `request_pending_or_settled`: `Observer::finished` at most once and
  `Observer::accepted` at most once per message; a request is pending with its owner live, or has
  exactly one outcome.
- `nothing_pending_after_close`, `nothing_pending_after_replace`, `closed_inbox_admits_nothing`.

A trace worth knowing (`revoked_yet_delivered`): a request is drained, its owner handle is revoked
from another thread, then the agent commits it. The sender gets one outcome, `Interrupted`, and no
acceptance, while the message is in the recipient's conversation and will be answered to nobody.
The code's own test asserts this (core/src/messaging/tests.rs:1469-1630). `Interrupted` means
uncertain, not undelivered.

In-session fencing is the same mechanism: replies and notes to the root carry the root generation
the table was attached with (agents/src/lib.rs:2504, 985) and are discarded at the boundary when it
is stale (core/src/agent.rs:2863-2872); a child's tool acts only while its incarnation is live
(`check_life`, lib.rs:577-592), in the same critical section as the action.

### Property 5: teardown

`dead_slot_resolved` and `failure_answers_everything` cover stop, delete and the end of the table:
stop and delete answer every held request once, in the critical section that removes them; the end
of the table (`Shared::close`, `attach_root`) answers nobody and rejects every waiting `Answer`
through `Waiter::drop` (agents/src/answer.rs:101-108). audit-lifecycle confirmed both by reading
and owns the rest (drivers, processes, task table). Note the timing: `Waiter::drop` runs when the
retired slots are dropped, after the grace (agents/src/lib.rs:481-505), not when the table closes.

## 4. Findings

Severity is the auditor's estimate. "Status" says how each was established.

| # | Severity | Finding | Status |
|---|---|---|---|
| 1 | high | Replies and notes to the root are not durable; lost when the host exits before the root accepts them | reproduced; issue #107 |
| 2 | medium | A silent step erases the answer to a request consumed earlier in the turn | reproduced in both paths; Lean trace; issue #108 |
| 3 | medium | `Replied` is recorded for an answer that only resolved an in-memory `Answer` | read |
| 4 | medium | Cross-session ask cycles are not prevented; they last until a deadline | Lean trace; read |
| 5 | low to medium | The hold for a waited-on task does not cover a reply passed uphill | read (sub-auditor, checked) |
| 6 | low | A held request whose task ends outside a turn is never woken, or is answered `(no reply)` | read (sub-auditor, checked) |
| 7 | low | A failed commit drops the rest of the drained slice | Lean trace; read |
| 8 | low | A request core discards without accepting stays owed with nothing queued | Lean trace; not reachable for children today |
| 9 | low | An answer the script already took is lost when the script then times out or is cancelled | read (sub-auditor, checked) |
| 10 | low | Outcome labels: `Stopped` where nothing was stopped; `Interrupted`/`Discarded` for journaled input | Lean trace for the second; read |
| 11 | low | A cross-session note dropped before acceptance is invisible to its sender | read (sub-auditor) |
| 12 | low | File I/O inside the loop's critical sections | read |
| 13 | low | Stop and ownership races around a turn's end | read (sub-auditor, checked) |
| 14 | low | The CLI's messaging owner monitor can exit for good (suspected) | read (sub-auditor), not confirmed |

### 1. Replies and notes to the root are not durable (high)

`reply_to_one` delivers to the root with the root's generation (agents/src/lib.rs:2497-2509), which
takes the `push_plugin_for` arm of `deliver` (lib.rs:2530-2534). `Inbox::push_plugin_for`
(core/src/inbox.rs:931-933) calls `push` (1656-1664), which stores nothing. Every other requester
goes through `push_plugin` (inbox.rs:899-927), which persists agent-origin input. The child then
records `Replied` (lib.rs:3577, 2590-2594). The same path carries notes to the root (lib.rs:1936-1942),
pause notes (lib.rs:2574-2582) and late replies (answer.rs:271-278).

Trace: the root is mid-turn; a child ends its turn; its reply waits in the root's memory for the
next boundary; the child's journal says `Replied`; the host exits (a crash, or the daemon's
graceful suspend); the next executor restores nothing for the root and finds nothing owed. The
reply is in no inbox and no journal.

Reproduced: `repro_finding1_a_reply_to_the_root_is_lost_across_a_restart`. The existing durable
tests cannot see it: they reuse the root's in-memory `Inbox` across the simulated restart and give
the root no journal (agents/src/tests/durable.rs:59-98).

It contradicts agents.md "Durable agents" ("kept in the recipient's durable inbox", "at least
once"), the doc comment of `Fact::Replied` (core/src/durable.rs:55-56) and RFC 0035's
`Ack` guard. audit-durable cites it from here.

Advice: persist root-bound agent input as `push_plugin` does while keeping its generation tag (set
`input.generation` and use the persisting path), and add a test with a fresh root inbox and a
journaled root. Code is wrong, spec is right.

### 2. A silent step erases the answer (medium)

Core reports a silent, unowed step as `Event::FinalResponse { text: None }` and calls
`silent_message_response` (core/src/agent.rs:1935-1941). The turn's watcher overwrites its
candidate with it (agents/src/lib.rs:3208); `Ledger::silent` clears `final_text`
(core/src/messaging.rs:248-250). A joined descendant reply clears the candidate even earlier
(lib.rs:2913-2916).

Trace: a request is consumed; the model answers with final F; a note (or a descendant's reply)
arrives during that provider request and joins the turn; the model says nothing to it, which the
specs allow. The requester receives `(no reply)` in one session, and `Completed` with `(no reply)`
across sessions. `Entry::last_reply` stays empty.

Reproduced in both paths (`audit/lean/repro`). Lean: `silent_step_erases_the_answer`,
`joined_reply_then_silence_erases_the_answer`; `answer_is_final_without_silence` shows code and
spec agree on every turn without a silent step and without a joined reply.

Advice: a silent step must not clear a final already given in the turn; clear the candidate only
when a request is read (and for a joined reply only once the model speaks again). Same change in
`TurnReply` and in the messaging ledger. Code is wrong; the specs should say "the last final
message given after the request was read".

### 3. `Replied` recorded for an answer that only resolved an `Answer` (medium)

The answer block records `Replied` for every answered id (agents/src/lib.rs:3550, 3577), including
those `reply_to` handed to a waiting `Answer` (lib.rs:2464-2470). The answer then exists only in
the requester's memory until its script's tool result is committed, possibly much later.

Trace: the root's script awaits a child; the child answers; `Replied` is journaled; the host exits
before the script's call result is committed. After the restart the script call is answered as
lost (scripts are effectful) and the child owes nothing.

agents.md says: "After a restart an owed reply goes to the requester's inbox, as if its `Answer`
had been released." Advice: do not record `Replied` when the answer went to an `Answer`; record it
when the holder's call result is committed, or accept a second delivery to the inbox after a
restart, which is the documented at-least-once. Code is wrong.

### 4. Cross-session ask cycles (medium)

`Inbox::admit_message` refuses only a message to itself (core/src/inbox.rs:465-467), and
`sessions.ask` is available to every session root. Lean: `cross_session_ask_cycle_deadlocks`.

How long the mutual wait lasts: 120 s when both scripts are foreground without `timeout_ms`
(`FOREGROUND_WAIT`, core/src/tool.rs:1133; core/src/execution.rs:737-741;
core/src/scheduling.rs:107-118); `min(timeout_ms, wall time)` with `timeout_ms`; up to the 24 h
script wall time (script/src/lib.rs:71-72, 312-325) when the scripts run in the background and
the turns wait for them with a blocking `tasks collect`, which has no deadline of its own
(core/src/tool.rs:1449-1467, scheduling.rs:105). After the handoff the cycle resolves with a
degraded answer: the turn that ends "waiting" answers the other side's request with its waiting
message, because cross-session requests are not held for tasks.

Advice: at admission, refuse `sessions.ask` (not `send`) from B to A while B's running turn holds
an accepted request from A, with a message saying to answer first or use `send`; state in
session-messaging.md that longer cycles are bounded only by script deadlines; decide whether a
cross-session request should be held for a waited-on task as in-session requests are. Design
gap: spec first.

### 5. The hold does not cover a reply passed uphill (low to medium)

A turn that answers no request but consumed a descendant's reply forwards its final to its creator
(agents/src/lib.rs:3551-3560). `waited_on()` is consulted only when there are requests to answer
(lib.rs:3492-3495). Trace: a lead that delegated earlier gets its digger's reply, starts a
background build, collects it not ready, and ends the turn with "waiting for the build". That
sentence goes uphill; the notice's turn has no reply source, so the real result reaches nobody.
This is the failure the hold was introduced for (agents.md, "seen live"), on the other path.
Advice: remember an owed uphill forward while a waited-on task is outstanding and send the final
of the first turn that ends without one. Spec and code both.

### 6. Held requests whose task ends outside a turn (low)

(a) `Tasks::cancel` queues no marker (core/src/task.rs:1480-1505) and the idle driver never
re-examines held requests (agents/src/lib.rs:3087-3128): a request held for a task that the
agent's own background script cancels stays held until other input arrives. (b) A task collected
by the agent's own background script leaves a stale marker; the empty turn it starts returns
`Ok(false)`, which the answer block treats as a finished turn, answering the held requests
`(no reply)` (lib.rs:3455, 3488-3513). Only the `tasks` tool cancels (core/src/tools/tasks.rs:137),
so both need the agent's own script. Advice: when a held request's task is no longer outstanding
and no turn spoke, answer with the held turn's last message (`held_said`), and wake the driver on
a cancel of a waited-on task.

### 7. A failed commit drops the rest of the drained slice (low)

`accept_inbox` drains up to 32 entries, then commits them one by one and returns on the first error
(the `?` at core/src/agent.rs:2834, 2844, 2862, 2904, 2932). The slice was already removed from
the queue (inbox.rs:1704); `Acceptance::drop` marks the uncommitted ones `Discarded` "acceptance
failed or was interrupted" (core/src/delivery.rs:211-216). A task notification already claimed
(`take_notification`, core/src/task.rs:1450-1472) is dropped with it. The failure poisons the
session (agent.rs:3349-3357), so the owner must reopen it; entries with a durable copy come back
then, the others (no journal, runtime notes, root-bound agent input) do not. The ledger calls
`Discarded` entries that will in fact be delivered after the reopen. input.md says "Already
queued and subsequently submitted input remains queued". Advice: put the unprocessed tail back at
the front of the queue on error, or drain one entry at a time; otherwise change the sentence.

### 8. A request core discards without accepting stays owed (low)

`accept_inbox` discards an entry of another generation (agent.rs:2863-2872) and input a plugin's
preflight rejects (2891-2902) without telling the request's owner: `Slot::pending` keeps the
request, nothing is queued, a normal turn end leaves it (Lean: `discarded_request_is_stranded`).
A stop of the idle agent does not answer it either (lib.rs:3107-3112). I found no path that
changes a child's generation after it is installed and no plugin that rejects a plain request, so
this is a gap in defence, not a live bug. Advice: let the answer block answer pending requests
that were neither consumed nor are still queued.

### 9. A taken answer dies with the script (low)

`Handoffs::poll` removes a ready value (core/src/execution/handoffs.rs:98-116); the interpreter
then resolves the JS promise (script/src/lib.rs:1444-1469). If the script afterwards hits its wall
time, is cancelled or throws, the answer is neither in the inbox nor in the tool result; only the
UI card keeps it (`Handoffs::watched`). The cancel and wall-time checks at the loop top
(lib.rs:1368-1373) run before the continuation. Advice: for a script that does not return
normally, deliver taken answers to the inbox or append them to the failure result.

### 10. Outcome labels (low)

`interrupt_with` settles with `Stopped` whatever outcome it was given (core/src/agent.rs:1433-1449),
so requests that arrive after a failed turn are withdrawn as `Stopped "the turn failed"`
(core/src/driver.rs:345); closing an idle web conversation interrupts unconditionally
(web/src/runtime.rs:35-37), so unread requests get `Stopped` instead of core's `Interrupted`.
And `revoked_yet_delivered` above. Advice: pass the status through; say in the spec that
`Interrupted` and `Discarded` describe the sender's knowledge, not the recipient's journal.

### 11. A dropped note is invisible to its sender (low)

A note's `Discarded`/`Interrupted` outcome is written to the ledger, but both wait paths refuse
notes (web/src/session_messaging.rs:1295-1298, 1687-1690), and notes are not in the durable inbox.
A recipient restart loses queued notes without the sender learning. Advice: say so in the spec, or
let `wait` return a note's outcome.

### 12. File I/O inside critical sections (low)

(a) Notices are published while `message_settlement` is held (core/src/inbox.rs:619-621, 670-672),
and the adapter's observer takes a blocking per-request flock and syncs
(web/src/session_messaging.rs:1731-1755). `commit_message_response` holds the same mutex across
every response commit (inbox.rs:510-511). A live process stuck holding one ledger lock stalls the
recipient's turn end and every later response commit, with no timeout. (b) `Agents::queue` writes
and syncs the request's durable copy while holding the session-wide table lock
(agents/src/lib.rs:1888-1933, core/src/inbox.rs:817-835, 782-797). Advice: publish after releasing
the mutex; persist before taking the table lock.

### 13. Stop and ownership races (low)

A stop that lands after `run_pending` returned and before the state is set to `Idle` uses
`notify_waiters`, which stores no permit, so a queued next turn starts unstopped
(agents/src/lib.rs:1988-1989, 3428-3436, 3541-3543). `agents.spawn` without `wait` holds the
`Owned` before queuing the task (agents/src/script.rs:351-362): a script cancelled in between
drops it as a no-op and the task still runs. Cancelling a parent's script stops the grandchild,
whose "was stopped" reply re-wakes the middle agent, which runs a new turn and replies uphill.

### 14. CLI owner monitor (low, suspected)

The monitor returns when `authority.snapshot()` is `None` (cli/src/session.rs:479-481, 494-497),
which is also the case for an unsupported or dead current identity while ownership continues;
later supported sessions would then never be registered. Not confirmed.

## 5. Spec and code divergences

| Spec says | Code does | Which should change |
|---|---|---|
| agents.md, Durable agents: notes and replies are "kept in the recipient's durable inbox"; delivery is at least once | not for the root (finding 1) | code |
| agents.md, session-messaging.md: the answer is "the final assistant message of the turn that consumes" the request | a later silent step makes it `(no reply)` (finding 2) | code; spec states "the last final given after the request was read" |
| agents.md: "After a restart an owed reply goes to the requester's inbox, as if its `Answer` had been released" | `Replied` is recorded when the `Answer` resolves (finding 3) | code |
| input.md: after a poisoned session "Already queued ... input remains queued"; scheduling.md: "An input removed for acceptance is still queued until it commits" | the rest of the slice is dropped and labelled `Discarded` (finding 7) | code, or the two sentences |
| scheduling.md: acceptance published after the commit; "a failed commit must not leave it falsely labelled accepted" | a committed input can be labelled `Discarded` when a revoke wins (test asserts it) | spec: the label is the sender's outcome |
| input.md, scripting.md: only explicit background execution returns a receipt | a foreground script or bash without a deadline is handed off after 120 s; scheduling.md describes it | spec (input.md, scripting.md) |
| agents.md: a task is waited on when "during the turns serving the agent's requests" a collect came back not ready | any not-ready collect, whenever and by whomever (core/src/task.rs:1276-1281) | spec, or narrow the code |
| agents.md: the hold rule, for requests | a reply passed uphill is not held (finding 5) | spec and code |
| session-messaging.md: outcomes "distinguish completed, stopped, failed, discarded and interrupted work" | `Stopped` for requests no turn stopped (finding 10) | code |
| session-messaging.md: the adapter "durably records admission intent ... before enqueue" | the scheduler admits through `Recipient::admit` with no ledger record (web/src/schedules/worker.rs:283-304) | spec: name the second path |
| session-messaging.md: a repeated id with identical contents "returns the existing receipt/outcome" | a definitely refused first attempt answers "prior admission is uncertain" (web/src/session_messaging.rs:1611) | code |
| session-messaging.md is silent on held requests | a cross-session request is answered by the waiting message of a turn that ends waiting on a task | spec: decide and state |
| session-messaging.md is silent on ask cycles | possible, bounded by deadlines (finding 4) | spec, then code |

## 6. RFC 0035's TLA+ model against the code (messaging part)

audit-durable owns this; these are the points met while modelling the loop.

- `Deliver`/`Ack` assume every message is inserted in the recipient's durable inbox before it is
  acknowledged. The code acknowledges (`Replied`) after an in-memory delivery, which is durable
  for children and not for the root (finding 1), and also when the reply only resolved an
  `Answer` (finding 3).
- `Accept` of the reply completes the `ask` call, and `Waiting` is a boundary state that survives a
  restart. In the code no call waits for a reply across a restart: `agents.send` settles at once,
  `ask` and `spawn` with `wait` are script awaits that live in one process, and the reply is inbox
  input.
- `EndTurn` puts the reply in the outbox in the batch that ends the turn. In the code core commits
  `TurnEnded`, the agents driver delivers afterwards and records `Replied` after that
  (agents/src/lib.rs:3466-3577); the reply text is not journaled, recovery recomputes it from the
  last final response (lib.rs:1343-1359).
- `NeedsWork` counts an unacknowledged outbox. The code's working index lists a journal for a
  running turn or an owed task notice (core/src/agent.rs:3097-3099) and for queued durable input,
  not for an owed reply; a child's owed reply is delivered when its root is next opened. Not
  verified further here.
- Not in the model: several requests in one turn and one reply per requester, held and carried
  requests, pause, deletion, stop while held, replies passed uphill, tasks, the bounded drain and
  its ordering classes, compaction, session replacement and generations, cross-session messaging.
- There is no `StepStarted` (the RFC says so).

## 7. Assumptions

From the other auditors (their theorems, their branches):

- D1 (audit-durable): a fresh process restores exactly the stored, unaccepted inbox entries, each
  once, in `(seq, id)` order. Stated above with its two caveats.
- D2 (audit-durable, `Bruh.Durable.fold_owed`, `fold_held_owed`): the fold of `RequestAccepted` and
  `Replied` is exactly the owed set. Whether `Replied` implies the reply is durable at the
  requester is not a property of the code (findings 1, 3).
- L1 (audit-lifecycle): a foreground call or blocking collect settles with a result or a failure
  on cancel, shutdown or owner drop. Not when the work never ends and nobody cancels: a nested
  foreground call behind an exhausted foreground pool waits until the script's 24 h wall time
  (their finding).
- L2 (audit-lifecycle): stop and delete reach `reply_to` exactly once per held request; the end
  of the table replies to nobody and rejects waiting `Answer`s.
- C (audit-config, confirmed by their reading): a configuration reload neither drops nor
  re-delivers queued input. Nothing in `crates/config`, the tool registry, `core/src/managed.rs`
  or the MCP reconciler references the inbox; a publication only changes what the next snapshot
  holds. Per model step the loop takes one tool catalog snapshot (core/src/agent.rs:1827; their
  `Bruh.Config.Tools.calls_resolve_against_advertised`), copies the retry policy
  (agent.rs:1841), and the compaction interceptor holds the compactor generation through the
  provider request (core/src/compaction.rs:556-577, their reference). None of these touch the
  queue.

Of the models:

- Atomicity: each transition is one critical section of the lock that guards its state (inbox
  queue lock, agents table lock, answer cell). Interleaving is the choice of the next step.
- L3: a waited-on task ends. A model that collects a never-ending server not ready holds its
  answer until someone stops the agent (agents.md says so).
- L4: models send finitely many requests, and a turn that awaits nothing ends (providers answer or
  fail, tools terminate under L1).
- The transport admits a request id at most once (read, not modelled).
- A boundary takes a prefix of the queued requests (from `no_overtaking`).

## 8. Proposed spec changes

Draft text. Each block names the theorem that proves it and what the model hides. No edits to
`docs/specs/` were made.

### input.md, after "Draining and waking"

> **Guarantees.** Proved in `proofs/Bruh/Loop/Inbox.lean` and `proofs/Bruh/Loop/Turn.lean`.
>
> - *Exactly once.* An entry the inbox accepted from a producer is taken by the agent at most
>   once. Until then it stays queued unless its producer withdraws it or the conversation is
>   replaced; both give it a disposition (`exactly_once`, `taken_once`, `no_loss`).
> - *In order.* Within each ordering class, feedback on the one hand and human input with
>   commands on the other, entries are taken in the order they were queued, with no gaps while
>   nothing is withdrawn (`taken_in_order`, `no_overtaking`). A compaction requested with
>   `context.compact` is the exception: it may be claimed ahead of earlier user intents.
> - *Bounded waiting.* A queued agent message, runtime input or task marker with `n` entries
>   ahead of it is accepted within `n + 1` boundaries, whatever commands or blocked human input
>   are ahead of it (`feedback_accepted_within`).
> - *Only at a boundary.* No input is appended between a tool call and its result, and every
>   provider request is built from a history in which each call has its result
>   (`no_input_between_call_and_result`, `request_history_complete`).
>
> The model is the queue and `drain_tracked` as written, with enqueue, claim, finish and withdraw
> as atomic steps; it hides text, the delivery ledger, wake-ups and session replacement. The
> guarantees count boundaries: a foreground tool or a blocking collection postpones the next one.
>
> *When a commit fails.* [Decide with finding 7. As the code is: the entries of the drained slice
> after the failing one are dropped from the queue and marked discarded; the session must be
> reopened; entries kept in the durable inbox are queued again then (`commit_failure_discards_slice_tail`).]

### agents.md, in "Requests, notes and replies"

> **Guarantees.** Proved in `proofs/Bruh/Loop/Requests.lean`, for one process lifetime.
>
> - *One delivery.* A request is answered at most once and in one place: one inbox reply to its
>   requester, or its `Answer` taken once (`at_most_once`).
> - *Never silently lost.* A request is at every moment still owed, answered, resolved in its
>   `Answer`, or dropped because its requester has no inbox any more or the session ended
>   (`never_silently_lost`).
> - *An answered request never runs* (`answered_never_runs`).
> - *A failed or stopped turn, a pause, a stop of an agent holding requests and a deletion answer
>   everything the agent holds* and leave no `Answer` waiting (`failure_answers_everything`,
>   `dead_slot_resolved`).
> - *An owed request is held for a task, carried by a continued turn, still queued, or being
>   served by the running turn* (`owed_request_reachable`).
>
> The model is one agent's slot with the table lock as the unit of atomicity; it hides message
> text and the turn itself. Across a restart delivery is at least once; see "Durable agents".
>
> **The answer's text** is the last final message the turn gave after it read the request. A
> later step in which the model says nothing to a note or a reply does not change it. [After
> issue #108; today's code answers `(no reply)` in that case, `proofs/Bruh/Loop/Reply.lean`,
> `silent_step_erases_the_answer`.]

### agents.md, in "Awaiting an answer"

> **No deadlock inside a session.** An agent can await only agents below it, so the agents that
> wait for each other never form a cycle; every chain of waits ends at an agent that awaits
> nobody, and its turn can end. Proved in `proofs/Bruh/Loop/Deadlock.lean` (`no_deadlock`,
> `run_bounded`, `waits_end`), assuming that models send finitely many requests and that a turn
> which awaits nothing ends. A request held for a task lasts as long as the task.

### agents.md, in "Durable agents"

> [After issue #107.] Replies and notes are kept in the recipient's durable inbox, the root's
> included, before the sender records `Replied`. [After finding 3.] `Replied` is recorded for a
> reply delivered to an inbox; an answer that resolved an `Answer` is recorded once its holder's
> call result is committed.

### session-messaging.md, in "Shared core boundary"

> **Guarantees.** Proved in `proofs/Bruh/Loop/Fencing.lean` for core's side.
>
> - *Fencing.* A recipient or owner handle of another generation, or of an incarnation that is no
>   longer live, can neither admit nor revoke (`stale_admit_is_refused`, `stale_revoke_is_refused`).
>   A queued message of another generation is discarded, never committed; a message is committed
>   only to the conversation that admitted it, and acceptance is published only after that commit
>   (`stale_entry_is_never_committed`, `accepted_in_own_generation`).
> - *One outcome.* Each message gets at most one terminal outcome and at most one acceptance; a
>   request is pending with its owner live or has exactly one outcome; nothing stays pending past
>   the end or replacement of its incarnation (`one_terminal_outcome`, `request_pending_or_settled`,
>   `nothing_pending_after_close`, `nothing_pending_after_replace`).
>
> The model hides the transport and its durable ledger and takes from it that a request id is
> admitted once.
>
> `Interrupted` and `Discarded` say what the sender can know. A message whose owner handle was
> revoked between the recipient's drain and its commit is reported `Interrupted` and is still in
> the recipient's conversation (`revoked_yet_delivered`).
>
> **Cycles.** Sessions have no order, so two sessions can await each other. Such a wait ends only
> at a deadline: the foreground handoff after 120 s, a script's `timeout_ms`, or its wall time
> (`proofs/Bruh/Loop/Deadlock.lean`, `cross_session_ask_cycle_deadlocks`,
> `no_deadlock_with_deadlines`). [Decide with finding 4 whether admission refuses the two-cycle.]

### scheduling.md, in "The scheduling transition"

> The boundary-based liveness guarantee is proved as `Bruh.Loop.Inbox.feedback_accepted_within`.

## 9. How the findings were established

- Reproduced with throwaway tests in a scratch clone (never in a checkout): findings 1 and 2
  (`audit/lean/repro/README.md` has the commands, the test sources and the output).
- Machine-checked traces in the models: findings 2, 4, 7, 8, and `revoked_yet_delivered`.
- Read by the auditor: 1, 2, 3, 4, 7, 8, 10 (first part), 12.
- Read by two sub-auditors (cross-session messaging; tasks and script awaits), then checked
  against the cited lines by the auditor: 5, 6, 9, 10, 11, 13. Finding 14 is theirs and unconfirmed.
  Their working notes, with every transition they traced and further small divergences, are in
  `audit/lean/notes/`; they are reading notes, not reviewed line by line.

Nothing in the proofs says the code matches the models. That correspondence is by reading, and
the file and line references are there so that drift can be reviewed.
