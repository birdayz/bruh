> Working notes of a sub-auditor (background tasks, completion markers and script awaits), written from reading origin/main 05f323f7. Nothing was built or run.
> Kept as supporting material for audit/lean/REPORT.md; not reviewed line by line by the auditor.

# tasks.md — script awaits on agents (T3), agent wait cycles (T4), held requests, and the agent loop's view of task completion markers (T1/T2)

Checkout: `<checkout>` @ 05f323f7 (audit/lean-loop == origin/main). All paths relative to it.
Method: static reading only (no build, no test run). "CONFIRMED" below means *every code path of the interleaving was read and allows it*; nothing was executed.

Scope (after request #488): deep on T3/T4 + "a request waits for the task its turn waits on"; for T1/T2 only what the agent LOOP sees. Task-table internals (admission, slots, cancel, shutdown, lost) belong to audit-lifecycle and are only cited where the loop depends on them.

Read completely: `crates/agents/src/answer.rs`, `caller.rs`, `script.rs`, `tool.rs`, `lib.rs` (1-3588, not its `tests` module); `crates/core/src/execution/handoffs.rs`, `scheduling.rs`, `execution.rs` (1-1897), `tools/tasks.rs` (1-330; rest is tests), `task.rs` 1-1643 (+ tests to 2330), `durable.rs` 30-200.
Read in part: `crates/core/src/inbox.rs` (1-392, 771-975, 1075-1142, 1481-1750), `agent.rs` (716-900, 925-955, 1630-2000, 2790-3010, 3120-3215), `tool.rs` (95-175, 1120-1136, 1290-1480), `state.rs` (290-406), `crates/script/src/lib.rs` (36-75, 150-165, 290-345, 600-860, 1008-1140, 1218-1268, 1325-1720, `over_limit`, `Cancel`), `bootstrap.js` 1105-1195. Specs: agents.md 20-217, 258-340, 364-483; scripting.md 715-754, 1073-1168; scheduling.md 1-300; input.md 265-399; lifecycle.md 118-170.
NOT read: the root's loop in the frontends (`crates/web`, `crates/cli`, `crates/tui`), `sessions.ask/wait` (cross-session messaging, `crates/core/src/messaging*`), `crates/review` (native `Answer` users), `delivery.rs`, provider retry/timeouts, most of `agent.rs`.

---

## 1. STATE

### 1.1 Awaited answer (volatile, per request)
| state | type | guard | durable? |
|---|---|---|---|
| `answer::Cell(Mutex<State>)` `Waiting \| WaitingOn(Waker) \| Ready(Result<String,String>) \| Closed` (answer.rs:43-54) | shared `Arc<Cell>` between `Answer` (requester side) and `Waiter` (request side) | the cell's own std `Mutex`; never held across another lock (offer: answer.rs:59-75; drop: 188) | volatile |
| `Waiter{cell: Option<Arc<Cell>>, agent}` (answer.rs:81-84) | lives in `Request.waiter` | agents table lock (it is inside `Slot.pending`) | volatile |
| `Answer{cell, agents, generation, agent, requester, request}` (answer.rs:128-135) | owned by `Handoffs.values` (as `AnswerValue`, script.rs:462) or native code | handoffs lock while in the table | volatile |
| `Owned{agents,name,life,armed}` (answer.rs:214-219) | in `Handoffs.holds` | handoffs lock | volatile |

### 1.2 Per-execution handoff table (volatile)
`Handoffs(Arc<Mutex<State>>)` (handoffs.rs:40-53): `next: u64`, `values: BTreeMap<u64, Handoff>` (un-taken answers by ticket), `holds: Vec<Box<dyn Release>>` (owned agents), `watched: BTreeMap<u64, Option<MessageOutcome>>` (UI trace of taken answers), `ended: bool`. One std mutex; values are *polled under it* (handoffs.rs:98-116), dropped *outside* it (154-163). Created per coordinator call (execution.rs:743), entered as task-local around each nested call (execution.rs:915-916, handoffs.rs:67-69), handed to the script engine by `Host::handoffs()` (execution.rs:1632-1634).

### 1.3 Script interpreter (volatile; one OS thread per script)
`awaiting: BTreeMap<u32,(ticket, Waker)>`, `fresh: Vec<u32>` (ids to poll), `settled: bool` (module promise settled), `cancel: Arc<AtomicBool>` (set by `Cancel::drop`, script lib.rs:383-388), `started: Instant` (lib.rs:1106), `limits.wall_time` (lib.rs:48-52, 71-72, 312-325), `admission.permit` (one of 4 process-wide interpreter admissions, lib.rs:642-648, 1027-1074). Thread-local to the interpreter thread except `cancel`.

### 1.4 Agents table (volatile unless noted) — `Shared.table: Mutex<Table>` (agents lib.rs:430, 521-552)
| field | meaning | durable? |
|---|---|---|
| `Table.generation` | bumped by `attach_root` (lib.rs:978); fences drivers, `Life`, `late_reply` | volatile |
| `Table.next_request` | request numbers (lib.rs:1908-1909); restored as max seen (1240-1246) | derived from journals |
| `Slot.pending: Vec<Request>` (lib.rs:646) | requests the agent owes | partly: see 1.5 |
| `Request{id, from, input: Option<u64>, waiter, carried, held: Option<String>}` (lib.rs:693-708) | `input` = queued inbox envelope id; `held` = future_id it waits for | `waiter` never survives a restart (lib.rs:1289, 1322, 1336) |
| `Slot.state: Idle\|Running\|Paused` (lib.rs:636) | written only under the table lock | volatile |
| `Slot.stop: Arc<Notify>` / `resume` (647-649) | stop: `notify_waiters` when Running, `notify_one` (permit) when idle with queued input or pending requests (lib.rs:1988-1995, 2022-2028) | volatile |
| `Slot.operations: task::Activity` (635) | weak view of the agent's `Tasks`: `waited_on()`, `forget_waits()`, `set_requests()` (task.rs:368-395) | volatile |
| `Slot.held_said` (659) | last assistant text of the turn that held | volatile |

Lock order observed: agents table -> inbox queue (push_request under table lock, lib.rs:1910-1923); agents table -> `Tasks.inner` (`waited_on`, lib.rs:3493); agents table -> answer cell (`reply_to` -> `Waiter::offer`, lib.rs:2461-2470); handoffs -> answer cell (handoffs.rs:106); answer cell is released before `late_reply` takes the table lock (answer.rs:188, 194, 267). No inversion found.

### 1.5 Durable request state (child's journal + durable inbox)
- Queued request: `StoredInput{Message{request: Some(StoredRequest{from,id})}}` in the *target's* durable inbox (`Inbox::push_request`, inbox.rs:817-835; best effort: `persist` returns `None` on a failed `put`, inbox.rs:782-797).
- `Fact::RequestAccepted{from,id}` in the same batch as the input item + `InputAccepted` (agent.rs:3197-3212, 2884-2904) => `Durable.owed` (durable.rs:153-155).
- `Fact::Replied{id}` after delivery, errors ignored (`let _ =`, lib.rs:2590-2594) => removes `owed` and `held` (durable.rs:156-159).
- `Fact::RequestHeld{id,task}` after the holding turn ended (lib.rs:2598-2605, 3578-3580) => `Durable.held` (durable.rs:160-164).
- Reply to a NON-root requester: persisted in its durable inbox (`push_plugin`, inbox.rs:899-927: agent-origin text only). Reply/note to ROOT: `push_plugin_for` -> `push` => **not persisted** (inbox.rs:931-933, 1656-1664; agents lib.rs:2530-2534).

### 1.6 Task state the loop reads (owner: audit-lifecycle; listed only for reference)
`Task.result: Option<Done>`, `notified`, `visible`, `observers`, `awaited` (task.rs:64-101) under `Tasks.inner` std mutex. Predicates the loop uses: `eligible = visible && result.is_some() && !notified && observers == 0` (task.rs:1431-1433); `outstanding = visible && (open || (result.is_some() && !notified))` (1412-1414); `waited_on() = oldest task with awaited && outstanding` (388-395). `awaited` is set only by a not-ready collect (task.rs:1276-1281) and `mark_waited_on` (1418-1429); cleared by any collect of a non-open task (1191, 1244) and `forget_waits` (376-382).

### 1.7 Inbox entries the loop sees (volatile queue)
`Entry::{User, Plugin{input,generation}, TaskFinished(u64), Action}` (inbox.rs:24-29) in `Queue.entries` under `Inner.queue` mutex; `Inner.wake: Notify`, `Inner.changes: watch` (inbox.rs:348-356). `TaskFinished` markers carry no `Stored` (never durable).

---

## 2. TRANSITIONS

### 2.1 Sending an awaited request — `Agents::ask_at` / `queue` (agents lib.rs:1860-1949)
Guard (all under the table lock): `from != to`; `check_life(from)` (1889); target has an inbox (1890); `awaited.is_some() => is_descendant(to, from)` (1893-1899); target not `Paused` (1901-1907).
Effect, in order: table lock -> `next_request += 1` -> `deliver(.., push_request)` = durable `put` of the stored request, then enqueue + `wake.notify_one()` (inbox.rs:799-807, 817-835) -> `slot.pending.push(Request{waiter: Some(Waiter::new(cell))})` (1924-1932) -> `publish_requests` -> unlock -> `touch()`.
```rust
// lib.rs:1910-1912
// Under the table lock: a turn cannot settle between these two.
// Kept in the target's durable inbox as a request: its acceptance
// records that the reply is owed, whoever executes the agent then.
```
`create_with_task_as` (1443-1458): `build_agent().await` (install + manifest save are synchronous after its last await, 1596-1598) -> `Owned::new` -> `ask_at`. If `ask_at` fails the `Owned` is dropped (no-op for an idle agent).

### 2.2 Script operations (crates/agents/src/script.rs), all `Async::Never` nested tools (292-298)
- `agents.ask` (400-421): needs `Handoffs::current()`; `revive(name).await`; `ask_at`; `hand_over(handoffs, answer)` => ticket. No `Owned` hold: cancelling the script does not stop an asked agent.
- `agents.spawn` wait:true (380-395): `create_with_task_as` (request already queued) -> `let _ = handoffs.hold(Box::new(started.owned))` -> `hand_over(answer)`.
- `agents.spawn` with task, no wait (345-378): `build_agent().await` -> `let _ = handoffs.hold(Owned)` -> **then** `send_at` (request queued after the hold).
- `hand_over` (454-458): `handoffs.put(Box::pin(AnswerValue(answer)))`; if the execution has ended the `Answer` comes back in `Err` and is dropped there (=> inbox).

### 2.3 Handoff table (crates/core/src/execution/handoffs.rs)
- `put`/`hold` (73-92): refuse once `ended` (value/hold returned to caller).
- `poll(ticket)` (98-116): under the lock; `ended` or unknown ticket => `Ready(None)`; else polls the value; `Ready` => removed from `values`, outcome copied to `watched`, returned.
- `finish()` (136-142): `end()` (set `ended`, take values+holds under lock) -> drop values -> `release()` each hold. `cancel()` (145-147): `drop(self.end())` = drop values, then drop holds (tuple field order) => `Owned::drop` => `stop_incarnation`.
- `Ending` guard (167-187): created inside the coordinator future (execution.rs:771); `ending.finish()` after `execute().await` returned, whatever it returned (execution.rs:781-786); dropped without that (future dropped) => `cancel`.

### 2.4 The interpreter taking an answer (crates/script/src/lib.rs:1359-1595)
Per loop iteration, in order: exit/fatal check; `cancel` => `Err("script cancelled")` (1368-1370); wall time => `Err(wall_time_exceeded)` (1371-1373); run pending JS jobs (1390/1418) and nextTicks; timers; **only `if !settled`** poll fresh handoffs (1435-1475):
```rust
// lib.rs:1444-1451, 1466-1469
let outcome = match &handoffs {
    Some(handoffs) => handoffs.poll(ticket, &mut context),
    None => std::task::Poll::Ready(None),
};
let std::task::Poll::Ready(outcome) = outcome else { continue; };
awaiting.borrow_mut().remove(&id);
...
admission.reacquire(&cancel, started, limits.wall_time)?;
settle_handoff.call::<_, ()>((id, ok, text)).map_err(|e| js_error(&ctx, e))?;
```
then `continue` => back to the cancel / wall-time checks *before* the JS continuation runs. Between: an answer over `limits.output_bytes` (1 MiB) fails the script with `over_limit`, which saves the text to a scratch file (1457-1465, 1814-1832). While only waiting it gives up its admission (1509) and blocks in `recv_timeout(<=50 ms)` (1512-1514); a `Woken` reacquires admission first (1528-1530) and then pushes the id to `fresh` (1592), so `reacquire` at 1466 is a no-op in every path I traced.
JS side (bootstrap.js:1112-1188): `agents.ask` awaits its ticket at once; `agents.spawn` returns a lazy `Spawn` promise that calls `handoff(ticket)` only when first observed (`then`), once.

### 2.5 Coordinator call admission, foreground window, handoff (execution.rs:726-882; scheduling.rs:43-124)
```rust
// execution.rs:737-741
// Without a deadline of its own, a foreground execution that is
// still running after the foreground wait becomes a task, as a
// direct bash call does, rather than holding the turn for hours.
let yield_after = (!background && parsed.get("timeout_ms").is_none())
    .then_some(crate::tool::FOREGROUND_WAIT);
```
`FOREGROUND_WAIT` = 120 s (core tool.rs:1133). `Batch::resolve_observed`: `Coordinate{background:true}` => `spawn_coordinator` + `promote` => receipt at once (scheduling.rs:68-74); foreground => observe:
```rust
// scheduling.rs:104-118
let done = match (collection, yield_after) {
    (Some(wait), _) => wait.await,                 // blocking `tasks collect`
    (None, None) => tasks.wait_result(id).await,   // foreground work, no handoff
    (None, Some(after)) => { ... tokio::select! {
        done = tasks.wait_result(id) => done,
        _ = tokio::time::sleep(remaining) => {
            cancellation.armed = false; waiting.preparing();
            return moved_to_background(tasks.promote(id), after);
```
The handoff only makes the already-running coordinator task visible and returns a receipt; the script future, its `Handoffs` and its awaits are untouched. Dropping the observing future before that (turn stopped/interrupted) drops `Attached{armed:true}` => `tasks.cancel_attached(id)` (scheduling.rs:159-171) => coordinator future aborted => `Ending::drop` => `Handoffs::cancel`.
Script deadline (script lib.rs:308-325): `background:true` or no `timeout_ms` => `wall_time = max(wall_time, background_wall_time)` (both default 24 h, 71-72); `timeout_ms` => `min(wall_time, timeout_ms)`. The clock starts in `run()` (1106), i.e. after the admission wait at 642-648.
Nested collect inside a script (execution.rs:1539-1557): a *bounded* `tasks.collect` whose limit would cross the automatic handoff is cut at `handoff - 5 s` via `collect_before_handoff` (reason `foreground_window`, sets `awaited`); unbounded nested collect just awaits.

### 2.6 Resolving an answer — `reply_to` (agents lib.rs:2461-2479), always under the table lock
```rust
for mut request in requests {
    if request.waiter.as_mut().is_some_and(|waiter| waiter.offer(outcome)) { continue; }
    requesters.entry(request.from).or_default().push(request.id);
}
... for (requester, ids) in requesters { reply_to_one(table, name, &requester, &ids, text); }
```
`Cell::offer` (answer.rs:59-75): `Waiting|WaitingOn` -> `Ready` + wake, returns true; `Ready|Closed` -> unchanged, false => inbox reply. Callers: turn end (lib.rs:3562), idle stop of held requests (3117), `pause` (2573), `delete_as` (2099-2101, `Err("X was deleted")` for the agent and every doomed descendant). Session end / table close / root re-attach: slots dropped (`retire`, lib.rs:481-505; `Owner::drop`, 413-420; `attach_root` -> `retire_later`, 977) => `Request` dropped => `Waiter::drop` offers `Err("X ended with its session before answering")`, result ignored (answer.rs:101-108).

### 2.7 Letting an answer go — `Answer::drop` (answer.rs:186-203) and `late_reply` (264-280)
`state := Closed` under the cell lock (lock released at end of statement); if it was `Ready` => `late_reply`: table lock; `table.generation != generation` => dropped silently; requester has no inbox (deleted) => dropped silently; else `deliver(inbox, "[reply from A to #N]\n<text>", root_generation?, true, None)`. No `Fact` is written here.

### 2.8 Stopping — `Owned::drop` -> `stop_incarnation` (lib.rs:1976-1996); `stop_as` (2003-2030)
`state == Running` => `stop.notify_waiters()` (no permit stored); else if not paused and (`inbox` non-empty or `pending` non-empty) => `stop.notify_one()` (permit). Nothing otherwise.

### 2.9 The child driver — `drive` (agents lib.rs:3042-3585), one iteration
1. Suspension check; table look (generation / paused) (3057-3086).
2. `if inbox.is_empty()` (3087): `select!{ inbox.notified() | suspension | stop.notified() }`. The stop branch answers **held** requests now (`cancel_requests` + `reply_to(Err("X was stopped" + held_said))` + `record_replied`), or hands a permit back if input just arrived (3093-3125). Then `continue`. Nothing else re-examines held requests while idle.
3. Arm `stopped = stop.notified()`, `enable()` (3132-3134); `ensure_ready_for_input` (3137).
4. Under the table lock (3139-3173): not ready => `pause`; else `if no pending request is held { slot.operations.forget_waits() }` (3160-3162); `state = Running`.
5. Watcher task folds `Event::Item` (request ids via the `[request #N from X]` header of agent-origin user items, lib.rs:2902-2917, 3006-3010; one inbox entry = one item, state.rs:340-341) and `Event::FinalResponse` (3185-3424).
6. `select!{ biased; suspension => None(suspending) | stopped => None | agent.run_pending(&tx) => Some(r) }` (3428-3436). `end_turn.send`, await the watcher (3440-3444).
7. Reply text: `Some(Ok(_))` => `Ok(turn_reply.reply())` where a missing final is `"(no reply)"` (3455, 2940-2942) — **also when `run_pending` returned `Ok(false)` (nothing ran)**; `Some(Err)` => `interrupt` + `Err("X failed: ..")`; `None` => `interrupt` + `Err("X was stopped")` (3454-3465).
8. Under the table lock (3466-3573):
```rust
// lib.rs:3488-3513 (Ok turn)
let (answer, keep) = slot.pending.drain(..).partition(|request| {
    request.carried || request.held.is_some() || ids.contains(&request.id) });
match (!answer.is_empty()).then(|| slot.operations.waited_on()).flatten() {
    Some(task) => { /* every request in `answer` gets held = Some(task); nothing answered */ }
    None => { slot.pending = keep; answer }
}
// Err turn: cancel_requests(slot, text)  (all pending; queued inputs withdrawn)
```
then `state = Idle` (3541-3543), `reply_to(...)` or the uphill `reply_to_one(parent, [])` (3551-3563), optional `pause` (3566-3571).
9. After the lock: `record_replied(&mut agent, &answered)` (3577; `answered` includes requests resolved through an `Answer`, 3550), `record_held` (3578-3580), `sleep(1 ms)`.

### 2.10 Restart — `recovered_requests` (agents lib.rs:1270-1381)
Queued stored requests => pending again (1280-1293). Accepted-and-unreplied (`fold.owed`): agent working => `carried` (answered when the continued turn ends, 1316-1326); `held_for(id)` (journal has `RequestHeld` and the named task is open and un-notified in `fold.tasks`) => stays held and the task is `mark_waited_on` (1306-1315, 1328-1339); otherwise answered **now** from the last turn's outcome via `reply_to_one`, then `Replied` (1343-1380). `waiter` is always `None`.

### 2.11 Completion marker, as the loop sees it
- Enter: `Inbox::push_task_finished(id)` -> `push(Entry::TaskFinished(id))` (inbox.rs:1652-1664): queue lock, `revision += 1`, enqueue (+ delivery-ledger input "Task {id} completion", 154-159), unlock, `notify_changed()`, `wake.notify_one()`. Pushed by the task worker after it released the task lock if the task was visible at completion (task.rs:1122-1127), by `promote` when a hidden task had already finished (1376, 1404-1406), by `restore_lost` when the notice was not delivered before the restart (861-863). Exactly one of worker/promote pushes (both decide under the task lock).
- Wake: child driver `inbox.notified()` (lib.rs:3089); `Inbox::is_empty()` is false for any queued marker, stale or not (inbox.rs:1575-1581). `Tasks::changed()` also calls `inbox.wake_observers()` (task.rs:1149-1152; inbox.rs:1601-1604): a wake **without** an entry (collect, cancel, observer drop).
- Claim at a boundary: `accept_inbox` (agent.rs:2825-2934):
```rust
InboxEntry::TaskFinished(id) => {
    if let Some(notification) = self.tasks.take_notification(id) {
        notifications.push((envelope.input_id.expect(..), notification));
    } else {
        self.inbox.discard_unaccepted(&ids, "task result already collected or notification obsolete");
    }
}
```
`take_notification` (task.rs:1450-1472): `eligible` else `None`; sets `notified = true`; queues `TaskNotified` (or `TaskSettled` for a lost task) in the table's pending facts. Adjacent claimed markers become ONE runtime-origin user message (`append_task_notifications`, agent.rs:2937-2984) committed by `commit_state`, which takes the table's pending facts into the **same** batch (agent.rs:3139-3170). `accept_inbox` is synchronous (no await between claim and commit).
- Stale marker: `accepted == 0` => `continue` => inbox empty => `end_turn` (no-op when no turn is running, agent.rs:3128-3131) => `run_pending` returns `Ok(false)`; no provider request (agent.rs:1750-1764, 1789-1802).

### 2.12 What releases a wait inside a turn
| wait | released by |
|---|---|
| direct `tasks collect` (blocking) — `wait_result` via scheduling.rs:105, core tool.rs:1449-1467 (`yield_after: None`) | the result; `Tasks::cancel(id)` (result "task X was cancelled"); table close (shutdown/retire/delete: every open task -> Cancelled, task.rs:412-443); dropping the turn future (stop / interrupt / suspend). **No timer, no input** (tools/tasks.rs:5; scheduling.rs:97-105). |
| `tasks collect` with `wait_ms` | the above, or the timer => `{id,state,ready:false}` and `awaited = true` (task.rs:1306-1311, 1271-1302) |
| foreground coordinator/bash without own deadline | the above, or `FOREGROUND_WAIT` => promote + receipt (scheduling.rs:107-118) |
| foreground script with `timeout_ms` | result (the script ends by its own wall time), cancel, close, turn drop (scheduling.rs:106) |
| nested `await agents.ask/spawn(wait)` in a script | answer/rejection (2.6), script cancel flag, script wall time (2.4) |
`Tasks::wait_result`'s "owner was dropped" arm (task.rs:1333-1335) cannot fire while the waiter runs: the waiter borrows a `Tasks` that itself holds a `changes` sender.

---

## 3. CRASH / CANCELLATION WINDOWS

Notation: `|` = the process dies or the future is dropped here.

### 3.1 Queuing an awaited request (2.1)
`put(durable inbox of target)` | `enqueue` | `pending.push(Request{waiter})` | return `Answer`.
- Process dies after the `put`: the request is durable; restore re-queues it with `waiter: None` (lib.rs:1280-1293) and its reply goes to the requester's inbox. The requester's script is gone (a background script is re-registered as *lost*, lifecycle.md:150-157; not read: how a cut-off foreground script call is repaired). No loss, possibly a reply to a request the requester's history never mentions.
- No await inside `queue`; nothing to drop.

### 3.2 Turn end of the answering agent (2.9 steps 8-9)
`TurnEnded` (inside `run_pending`) | table lock: `reply_to` (cell -> Ready, or inbox deliver) | unlock | `Replied` per id | `RequestHeld` per id.
- Dies between `reply_to` and `Replied`: journal says owed and not working => restore answers again from the last turn (lib.rs:1343-1380). Inbox-delivered replies to a non-root requester were persisted, so the requester gets two (documented at-least-once, lib.rs:2587-2589; agents.md:451-452). An `Answer`-delivered one: the script's result (if it finished and was committed) plus an inbox reply = both places.
- Dies after `Replied` while the answer sits in a volatile place: see V2 (cell / script not committed) and V3 (root inbox, never persisted). Nothing re-delivers: `owed` is empty.
- Dies between the holding turn's `TurnEnded` and `RequestHeld`: restore answers from that turn, i.e. with its waiting message (spec'd, agents.md:480-481; lib.rs:1328-1380).
- `record_fact` errors are swallowed (`let _ =`, lib.rs:2592, 2600; refused while suspended, agent.rs:930-934): same as dying before the fact.
- Driver aborted between unlock and `Replied` (close/shutdown aborts drivers, lib.rs:491-496): same as dying there.

### 3.3 Script ends or is cancelled (2.3)
- Normal end / error / limit: `execute()` returns | `ending.finish()`: Answers dropped (Ready => `late_reply`), holds released. If the coordinator future is dropped in the gap, `Ending::drop` runs `cancel` instead (holds dropped => agents stopped). No answer is lost in either case; no durable write is involved on this side.
- `late_reply` writes no fact; the child recorded `Replied` when it offered (3.2). Process death while a `Ready` answer waits in the cell for the script to end = V2.
- Cancel while the interpreter thread is inside `handoffs.poll`: serialized by the handoffs mutex (handoffs.rs:98-116 vs 154-163); either the interpreter took it (then it dies with the cancelled script, V1) or `cancel` took it (=> inbox).
- Nested op future aborted (script cancelled) inside `create_with_task_as`: abort points are only the awaits inside `build_agent` before `install` (lib.rs:1566-1598), where the `Reservation` guard releases the name (2742-2763). After the last await the tail (install, manifest fsync, `Owned::new`, `ask_at`/`send_at`, `hold`, `put`) is synchronous: see V5 for the one ordering that matters.

### 3.4 Foreground -> background handoff (2.5)
No durable write and no agents-side state: the observing future returns a receipt; the coordinator task keeps running. If the turn is dropped before the timer fires the coordinator is cancelled (`Attached`), after it the task is owned by the table. (Receipt / `TaskStarted` atomicity: audit-lifecycle.)

### 3.5 Completion marker (2.11)
- Marker is volatile. Process dies after the task finished and before the notice is committed: journal unchanged (task open, un-notified) => re-registered on replay (`reattach_tasks`, agent.rs:800-878) and notified then. One notice in history.
- Claim -> commit: `take_notification` sets `notified` (memory) and queues `TaskNotified`; `commit_state` drains the pending facts (agent.rs:3157) **before** `commit_records` (3170). No await in between, so no cancellation window. If `commit_records` fails, the drained facts and the notice are gone while `notified` stays true in memory: no notice for that task in this process (SUSPECTED; what the caller does with a failed commit — poisoning, repair — not traced).
- A claimed marker is never re-queued. A marker found ineligible is discarded (agent.rs:2923-2928) even when the only reason is `observers > 0`; see R1 for why I could not reach that state.

### 3.6 Suspend / shutdown / delete
- `Agents::suspend` (lib.rs:832-854): drivers park (`park_suspended`, 733-737), nothing recorded; slots dropped after `retire` => every `Waiter` rejects its `Answer` ("ended with its session"); journals keep requests owed => replies go to inboxes after restore (agents.md:472-473).
- `shutdown`/`Owner::drop`/`attach_root`: same rejection, bounded by about 2 x grace (lib.rs:481-505).
- `delete_as`: answered under the lock before the slots retire (lib.rs:2079-2101).

---

## 4. CANDIDATE VIOLATIONS

Index: V1-V3 (T3 "never neither"), V4-V5 (held requests), V6-V8 (script ownership / stop), T4 summary, T1/T2 loop summary, R1-R3 refuted.

### V1 — T3: an answer taken by the interpreter is lost when the script ends before using it — CONFIRMED (static)
1. A's script: `await agents.ask('b', ..)`; nested op queues request #N with a `Waiter`, puts the `Answer` in `Handoffs` (script.rs:400-421), SDK calls `__await(ticket)` (bootstrap.js:1115-1118, 1143).
2. B's turn ends: `reply_to` -> `Cell::offer` -> `Ready`, returns true => no inbox reply (lib.rs:2463-2470); B records `Replied{N}` (lib.rs:3577).
3. Interpreter loop passes its cancel / wall-time checks (script lib.rs:1368-1373), then `handoffs.poll(ticket)` returns `Ready(Some(Ok))`: value removed from the table, cell `Closed` (handoffs.rs:106-112; answer.rs:172-173); `settle_handoff.call` only resolves the JS promise (lib.rs:1467-1469).
4. `continue` -> top of loop: `cancel` set (turn interrupted / `tasks cancel` / agent deleted => `Cancel::drop`) or `started.elapsed() >= wall_time` => `return Err(..)` (1368-1373) before `ctx.execute_pending_job()` (1390/1418) ever runs the continuation.
5. Coordinator: `ending.finish()` or `Ending::drop`: nothing left for that ticket. Result: not in A's inbox, never seen by A's script code, not in the tool result (error text only).
The window in 3-4 is one loop iteration. The wider, ordinary form needs no race: the script takes B's answer, then awaits something else and hits `timeout_ms` (or throws, or is cancelled): B's answer is consumed and gone; only a later-arriving answer reaches the inbox. The only trace is the UI presentation (`Handoffs.watched` -> `MessageSent.outcome`, <= 8 KiB; handoffs.rs:109-111; execution.rs:418-429, 833), which exists only when the coordinator future completes (not on cancel).
Spec: agents.md:310-311 "there is no window in which an answer reaches both places or neither"; scripting.md:1155-1159 defines "taken" as the boundary, so the code meets the letter at the table level and not the property "the requester's model gets every answer once".
Tests: `a_script_that_ends_first_leaves_the_answer_in_the_inbox` (agents tests/script_awaits.rs:296), `a_script_that_ends_first_takes_nothing`, `a_value_ready_after_the_module_settled_is_not_taken_while_calls_drain` (script handoff_tests.rs:430, 447) cover the not-taken side. `a_real_scripts_presentation_lists_and_counts_and_survives_a_timeout` (script_awaits.rs:1082) times a script out after one taken *session* answer and asserts only the presentation. Nothing asserts where a taken agent answer goes when the script then fails.

### V2 — T3 across a restart: `Replied` is recorded for an answer delivered only into a volatile `Answer` — CONFIRMED (static)
1. As V1 steps 1-2: offer returns true; `answered` includes N (lib.rs:3550); `record_replied` appends `Replied{N}` to B's journal (3577) => `owed` no longer has N (durable.rs:156-159).
2. The host exits (crash, or a daemon restart with `suspend`) before A's script finishes and its result is committed to A's journal (a background script awaiting several agents can sit on a `Ready` or taken answer for hours).
3. Restore: B owes nothing (`recovered_requests` finds no `owed`), A's background script is re-registered as lost (lifecycle.md:150-157). The answer is in neither A's inbox nor A's history.
Spec: agents.md:472-473 "Awaiting an `Answer` is in-process only. After a restart an owed reply goes to the requester's inbox, as if its `Answer` had been released." — true only while the turn has not answered yet.
Tests: `a_suspended_child_continues_after_restart_and_replies_once`, `a_child_that_finished_but_owes_its_reply_delivers_it_on_restore` (agents tests/durable.rs:55, 129) use plain `send`, never an `Answer`.

### V3 — T3 / "every accepted request gets exactly one reply": a reply (or note) to the ROOT is not kept durably, yet `Replied` is recorded — CONFIRMED (static; frontend-side compensation not read)
1. Child ends its turn; `reply_to_one(.., requester = ROOT)` -> `deliver(.., Some(table.root_generation), ..)` (lib.rs:2497-2508) -> `inbox.push_plugin_for(generation, input)` (2532) -> `self.push(Entry::Plugin{..})` (inbox.rs:931-933) -> `queue.enqueue(entry)` with no `Stored` (1656-1664). Compare `push_plugin` (899-927), which persists agent-origin text and is used for every non-root requester.
2. `record_replied` writes `Replied` to the child's journal (lib.rs:3577).
3. The root is mid-turn (a long foreground call or provider stream), so the reply waits for the next boundary. The host exits / suspends.
4. Restore: the root's durable inbox never had the entry (`restore_durable`, inbox.rs:856-895); the child owes nothing. The reply is lost. Same for `late_reply` to root (answer.rs:271-278) and child->root notes (lib.rs:1936-1942).
Spec: agents.md:450-452 "Notes and replies are ordinary agent-origin input, kept in the recipient's durable inbox. Delivery is at least once"; durable.rs:55 "The reply to request `id` is in the requester's durable inbox."
Tests: durable.rs:55 keeps the same in-memory root `Inbox` across "lives" (and its third life, with a fresh root inbox, asserts nothing is delivered again), so it cannot see this.

### V4 — held request: the waited-on task stops being outstanding outside a model turn — CONFIRMED (static); needs an actor other than a turn, i.e. the agent's own background script (nested `tasks.cancel` / `tasks.collect`; no frontend cancels tasks: grep of `crates/` found test callers only)
(a) cancelled => held with nothing left to wake it:
1. B serves request #7, starts task X, a collect returns not ready (`awaited = true`, task.rs:1276-1281), ends its turn: #7 held for X (lib.rs:3496-3508), `RequestHeld` journaled.
2. B's background script calls `tasks.cancel(X)`: `Tasks::cancel` => Cancelled, result None, no marker; `changed()` => `inbox.wake_observers()` (task.rs:1480-1505, 1149-1152).
3. B's driver wakes from `inbox.notified()`, loops, `inbox.is_empty()` is true, waits again (lib.rs:3087-3128). Nothing re-evaluates `pending[..].held`.
4. #7 stays held (and the requester's `Answer` pending) until some unrelated input reaches B, or a stop/delete.
(b) collected => answered "(no reply)":
1. As (a)1. X finishes: worker stores the result, `changes.send_replace`, then pushes the marker (task.rs:1112-1127).
2. B's background script, blocked in a nested `tasks.collect(X)` (no `Observation` for nested collects, execution.rs:1539-1557), wins the race: `result_or_state` takes the result and clears `awaited` (task.rs:1244-1252).
3. B's driver: inbox non-empty (the marker) => `state = Running`; held request exists so no `forget_waits`; `run_pending`: marker stale => discarded => `Ok(false)` (agent.rs:2923-2928, 1798-1802).
4. lib.rs:3455: `Some(Ok(_)) => (Ok(turn_reply.reply()), None)` = `"(no reply)"`; 3488-3513: #7 is in `answer` (held), `waited_on()` is None => answered. Requester gets `[reply from B to #7]\n(no reply)` (or its `Answer` resolves to that); `slot.turns += 1`.
If the driver wins the race in step 2 the notice is delivered and the turn is a real one. Same `Ok(false)` path for any wake that runs no provider request (record-only plugin input, controls) once the task is no longer outstanding.
Spec: agents.md:189 "Cancelling the task ends the wait"; 180-183 "The answer is the final message of the first turn that ends with no waited-on task outstanding".
Tests: held.rs:101, 170, 202, 247, 292, 338 cover collect-in-turn, never-collected, stop, second request, restart; none cancels or collects from outside a turn.
(c) SUSPECTED, restart: `held_for` keeps a request held when `fold.tasks` (every open task in the folded journal, lib.rs:1306-1312) has the task un-notified, but replay re-registers only `fold.tasks_of(path)` (string-equal journal path, durable.rs:229-236; agent.rs:819). If those ever differ (a moved/aliased sessions directory, a copied journal) the request is restored held for a task the live table does not have: no notice, no wake. Not reproduced; I did not check whether a child journal's recorded path can differ from its current one.

### V5 — the hold covers requests only: an uphill result is forwarded as the waiting message — CONFIRMED (static); consistent with the spec's wording, same failure the hold was added for
1. C answered request r1 earlier ("delegated to G"). G's reply arrives; C's turn T consumes it (`sources = {G}`), starts task X, a collect is not ready, final message "I'll wait for the completion notice."
2. Turn end: `answer` is empty, so `waited_on()` is not even consulted (lib.rs:3492-3495) and `held` is None; `sources` has a descendant => `reply_to_one(parent, [], text)` (3551-3560): the parent gets `[reply from C]\nI'll wait for the completion notice.`
3. X finishes; its notice starts turn T'. `TurnReply` is per turn: `sources` empty, no requests => `reply_to(.., [], ..)` delivers to nobody (3561-3563). The real result reaches nobody.
Spec: agents.md:168-172 describes exactly this outcome as the bug ("the real result, in a later turn with no requester, reached nobody") but specifies the remedy for requests only (178-183); 147-151 for the uphill rule.
Tests: none found for an uphill turn that ends waiting on a task.

### V6 — script cancel vs non-wait `agents.spawn({task})`: the hold is taken before the task is queued — CONFIRMED (static), ms-wide race
1. Script calls `agents.spawn({name, task})` (no wait). The nested op is past `build_agent`'s last await and in its synchronous tail (install, fsync'd manifest save, lib.rs:1596-1598).
2. The script is cancelled: coordinator future dropped => `Ending::drop` => `ended = true` (handoffs.rs:181-187, 156-163). The nested task's abort has not taken effect (it is mid-poll on another worker).
3. script.rs:351-357: `let _ = handoffs.hold(Box::new(Owned::new(..)))` => `Err(hold)` dropped at once => `stop_incarnation`: agent idle, inbox empty, no pending => nothing (lib.rs:1988-1995).
4. script.rs:360-362: `send_at` queues the task. The child runs it to completion; its reply reaches the inbox as an ordinary reply.
The wait:true path queues first (`create_with_task_as`, lib.rs:1450-1452) and holds after (script.rs:393), so the dropped `Owned` finds queued input and leaves a stop permit: correct.
Spec: scripting.md:1137-1139 "Cancelling the script ... stops their current turns".
Tests: `cancelling_the_script_stops_the_agents_it_created` (script_awaits.rs:459) cancels after both agents are in their turns.

### V7 — a stop that lands after `run_pending` returned and before `state = Idle` is lost — CONFIRMED (static), low
1. Child's turn finishes; driver is between the `select!` (lib.rs:3428-3436) and the table block that sets `Idle` (3541-3543); `state` is still `Running`; a second request is queued for the next turn.
2. `Owned::drop` / `agents.stop`: `state == Running` => `stop.notify_waiters()` (1988-1989, 2022-2023). The only waiter is the already-abandoned `stopped` future; no permit is stored.
3. The finished turn answers normally; the next turn (the queued request) starts unstopped.
Doc: answer.rs:209-210 "Input already queued for a turn that has not started yet is stopped with it." Test `stopping_as_soon_as_running_is_visible_never_loses_the_signal` (tests/scheduling.rs:310) covers the start edge only.

### V8 — nested cancel cascade re-wakes the stopped middle agent — CONFIRMED (static); arguably by design
1. P's script awaits C (`spawn wait:true`); C's foreground script awaits G.
2. P's script is cancelled: `Handoffs::cancel` drops Answer1 (Closed), then `Owned(C)` => C's turn stopped.
3. C's turn future dropped => `Attached` => C's coordinator aborted (scheduling.rs:159-171) => its `Handoffs::cancel`: Answer2 Closed, `Owned(G)` dropped => G stopped.
4. G's driver: `reply_to(Err("G was stopped"))`; waiter refused (Closed) => `[reply from G to #r2]` lands in **C's inbox** (lib.rs:2471-2478). C's `cancel_requests` withdraws only request inputs (2539-2548).
5. C's driver loops: inbox non-empty => a new turn with a provider request (reply is unowed input, state.rs:329-344); if C says anything, `[reply from C]` goes uphill to P (lib.rs:3551-3560) and wakes P.
Test script_awaits.rs:459 has one level only.

### T4 — deadlock between agents: REFUTED for one session's tree (crates read); unbounded waits exist
Why no cycle: an `Answer` exists only for a request, and a request goes only to a descendant of the sender, checked in the same critical section as the queueing (lib.rs:1893-1899); depth is bounded (1476-1479). A child has no primitive that blocks on its ancestor: a message uphill is a note (1936-1943), and ending its turn answers. Awaiting holds no execution slot (the nested ops are `Async::Never` and return at once, script.rs:292-298; the coordinator takes no slot, task.rs:941-957) and no interpreter admission while it only waits (script lib.rs:1509).
The clarification scenario (A's foreground script awaits B; B notes A and keeps its request open):
1. B can keep the request open only by ending its turn with a waited-on task outstanding (held, 2.9 step 8); otherwise ending the turn answers and A's script resumes.
2. A's turn is released by: the script's answer; **120 s** after the call if it gave no `timeout_ms` (handoff, execution.rs:737-741; scheduling.rs:107-118) — then A's model sees the receipt and, at the next boundary, B's note; `min(timeout_ms, script.wall_time)` if it gave one (script lib.rs:320-325; default cap 24 h, 71-72), after which the script errors, `finish()` releases B and B's eventual answer goes to the inbox; stop/interrupt.
3. After the handoff the script keeps awaiting up to the background wall time (24 h default, lib.rs:312-319).
Unbounded / deadline-free waits found:
- direct blocking `tasks collect`: no deadline and no handoff (core tool.rs:1449-1467 `yield_after: None`; scheduling.rs:105). A turn doing it on a task that never ends (a server, or the agent's own background script that itself awaits a held child) is released only by stop/interrupt or cancelling the task. By design (scheduling.md:69).
- a held request: no deadline; lasts as long as the waited-on task, or forever in V4(a). The requester's `Answer` waits with it (bounded only by the requester script's wall time).
- `timeout_ms` does not cover the wait for one of the 4 interpreter admissions: `ADMISSION.acquire_owned().await` (script lib.rs:642-648) precedes `started` (1106). Minor.
- model-dependent: after a 120 s handoff a child's receipt tells it to collect before answering (task.rs:1339-1349); if its model ends the turn without a not-ready collect, its request is answered with whatever it said and the parent's `Answer` resolves early. Not a wait problem, noted for T3 nested.
Not read: `sessions.ask` / `sessions.wait` (two sessions can ask each other; whether two blocking collects on such scripts can deadlock was not examined), native `Answer` users (review).

### T1 / T2, loop view — summary
- One marker per completion: worker pushes iff visible at completion, `promote` pushes iff hidden-and-finished, both decided under the task lock (task.rs:1095-1127, 1366-1406); a second marker would be stale anyway (`notified`). HOLDS as read.
- One runtime message per adjacent group of claimed markers; `TaskNotified` in the same journal batch (agent.rs:2937-2984, 3139-3170). HOLDS as read.
- Stale marker never starts a provider request (agent.rs:1798-1802; doc 1658-1663). HOLDS. Side effect in the child driver: the no-op wake is booked as a turn (`state` Running->Idle, `turns += 1`, `last_error` cleared, lib.rs:3165, 3530, 3536-3537) and feeds V4(b).
- A queued marker wakes an idle child: `notify_one` stores a permit when nobody waits (inbox.rs:1662), the driver re-checks `is_empty()` each loop (lib.rs:3087). A paused child is not woken until the human speaks (3080-3085); the marker stays queued. HOLDS as read. Root loop: not read.
- Blocking collect / foreground wait release conditions: table in 2.12. Nothing but result, cancel, close, a timer the call asked for (or the 120 s handoff), or dropping the turn.
- SUSPECTED: failed `commit_records` after the claim loses the notice for this process (3.5).

### Refuted
- R1 (T1 "zero notices" via discard while `observers > 0`): `Observation`s are created only by `resolve_observed` for the calls of the current direct batch (scheduling.rs:95) — `accept_inbox` does not run during a batch — and for nested foreground work, which is hidden and never produces a marker (execution.rs:1523-1538). Nested collects create none. So an eligible-but-observed marker cannot be at a boundary in the paths read. Test: `active_observers_suppress_markers_and_last_drop_wakes_inbox` (task.rs:2307).
- R2 (answer to both the `Answer` and the inbox / to neither while both sides are alive): `offer`, `poll` and `drop` each swap the cell state under its mutex (answer.rs:59-75, 170-183, 188); `poll`/`finish`/`cancel` are serialized by the handoffs mutex. In-process, table-level exactly-once holds. Tests: `a_released_answer_reaches_the_inbox_once_whether_it_came_before_or_after` (tests/awaits.rs:133), `a_ready_value_is_taken_once_and_an_ended_table_refuses_everything` (handoffs.rs:224).
- R3 (a request whose id the watcher never sees, pending forever): every inbox entry becomes its own user item (state.rs:340-341; agent.rs:2877-2904), emitted as `Event::Item` by `commit_state` (agent.rs:3186-3190) before the turn ends; the watcher drains buffered events after `end_turn` (lib.rs:3194-3205). An unread request of a stopped/failed turn is answered and withdrawn (2539-2548).
- Lock-order deadlock around `Answer::drop` -> `late_reply` (table lock): the cell lock is released first; drops of handoff values happen outside the handoffs lock; tokio `abort()` does not drop futures inline. None found.

---

## 5. SPEC / CODE DIVERGENCES

1. agents.md:450-452 — "Notes and replies are ordinary agent-origin input, kept in the recipient's durable inbox. Delivery is at least once". Code: to the root they go through `push_plugin_for` -> `push`, never persisted (agents lib.rs:2504, 2530-2534, 1939; inbox.rs:931-933, 1656-1664). (V3)
2. agents.md:472-473 — "After a restart an owed reply goes to the requester's inbox, as if its `Answer` had been released." Code: an answer that resolved its `Answer` is recorded `Replied` like any delivered reply (lib.rs:3550, 3577), so it is no longer owed. (V2)
3. agents.md:310-311 — "there is no window in which an answer reaches both places or neither." Code: holds for the cell; not for the requester's model (V1), nor across a restart (V2; and both places in 3.2).
4. input.md:314-317 — "Each foreground invocation and blocking collection waits for its final result unless explicitly interrupted or cancelled. Only explicit background execution can settle an invocation with a receipt"; scripting.md:734-737 — "The coordinator's foreground observation waits for its final result ... Only an explicit background invocation returns a task receipt". Code: a foreground coordinator without `timeout_ms` is handed off after 120 s with a receipt (execution.rs:737-741; scheduling.rs:107-118). scheduling.md:108-112 and scripting.md:1129-1133 describe the handoff, so the specs disagree with each other.
5. agents.md:174-176 — "A background task is **waited on** when, during the turns serving the agent's requests, a collect of it came back not ready". Code: any not-ready collect, by any caller at any time, sets `awaited` (task.rs:1276-1281), including nested collects of a background script while the agent is idle or after the turn-start `forget_waits` (lib.rs:3160-3162).
6. agents.md:189 — "Cancelling the task ends the wait (a cancelled task is not outstanding)". Code: only when a turn ends afterwards; a cancel outside a turn queues nothing and the idle driver does not re-examine held requests (lib.rs:3087-3128). (V4a)
7. agents.md:180-183 — "The task's completion notice wakes the agent, and the turn it starts serves the same held requests ... The answer is the final message of the first turn that ends with no waited-on task outstanding". Code: a wake in which `run_pending` returns `Ok(false)` counts as that turn and answers `(no reply)` (lib.rs:3455, 3488-3513). (V4b)
8. scripting.md:1137-1139 — "Cancelling the script ... stops their current turns; their answers then reach the inbox as stopped." Code: V6 (non-wait spawn ordering, script.rs:351-362) and V7 (lost `notify_waiters`).
9. answer.rs:16-17 (declared the contract by agents.md:292-293) — "Awaiting holds no turn: whoever awaits is a script running as background tool work, or native tool code, never a model turn." Code and agents.md:328-330: a foreground script's await holds the model step (up to 120 s or `timeout_ms`).
10. scripting.md:1129-1131 — "A foreground script with `timeout_ms` may await within it". Code: the clock starts after interpreter admission (script lib.rs:642-648 vs 1106).
11. agents lib.rs:3060-3062 comment "Arm the wake before looking": `Inbox::notified` is an `async fn` (inbox.rs:1611-1613), so creating it arms nothing; correctness comes from the stored `notify_one` permit. Comment only.
12. durable.rs:55 — "The reply to request `id` is in the requester's durable inbox." False for a root requester (item 1) and for an awaited one (item 2).
