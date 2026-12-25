> Working notes of a sub-auditor (cross-session messaging and generation fencing), written from reading origin/main 05f323f7. Nothing was built or run.
> Kept as supporting material for audit/lean/REPORT.md; not reviewed line by line by the auditor.

# msg — cross-session messaging & generation fencing (audit notes)

Checkout: `<checkout>` @ 05f323f7 (audit/lean-loop). All paths are relative to it.
Read-only audit: nothing was built or run; every claim below is from reading code. "ms" = `Inner.message_settlement`, "q" = `Inner.queue`.

## 0. Coverage

Read completely: `docs/specs/session-messaging.md`, `docs/specs/input.md`, `docs/specs/scheduling.md`,
`crates/core/src/messaging.rs`, `crates/core/src/inbox.rs` (incl. its tests), `crates/core/src/delivery.rs`,
`crates/core/src/driver.rs`, `crates/web/src/session_messaging.rs`, `crates/web/src/session_messaging_rpc.rs`,
`crates/web/src/sender.rs`, `crates/cli/src/session.rs`, `crates/web/src/schedules/worker.rs`.

Read in part (only the cited ranges): `crates/core/src/agent.rs` 255-300, 500-530, 590-800, 860-1060, 1140-1200,
1380-1475, 1600-2090, 2480-2520, 2660-2760, 2780-3010, 3076-3400; `crates/core/src/state.rs` 130-470;
`crates/core/src/session.rs` 180-305; `crates/core/src/messaging/tests.rs` 1-380, 543-610, 765-860, 896-960, 1375-1788
(other tests by name only); `crates/web/src/conversation.rs` 1870-2010, 2150-2290, 3520-3640, 4260-4300;
`crates/web/src/runtime.rs` 1-60; `crates/web/src/socket.rs` 70-300; `crates/web/src/rpc.rs` 355-378;
`crates/script/src/harness.rs` 60-135, 325-392, 470-572, 660-700, 810-850; `crates/cli/src/lib.rs` 1836-1870, 2030-2065;
`crates/cli/src/switching.rs` 120-190, 285-310; `crates/agents/src/lib.rs` 2490-2590; `crates/web/src/schedules/host.rs` 1-80.

Not read: `task.rs` (what happens to task markers/results at session replacement), the plugin runtime
(`preflight`/`apply`), `DurableInbox` implementations, providers' `is_final_message`, web `lib.rs`
(`execution_host`, `DaemonSwitcher`), proto files, most test bodies.

`crates/web/src/sender.rs` holds no messaging state: it only parses the text header
(`[session request #ID from AGENT@OWNER (sID)]` …) for display, and only for items whose origin is Agent
(test `a_message_from_an_agent_reaches_the_browser_with_its_sender`, sender.rs:273-313).

## 1. STATE

### 1a. Core, volatile (gone when the process dies)

`Inner` (crates/core/src/inbox.rs:348-356): `queue: Mutex<Queue>`, `message_settlement: Mutex<()>`, `wake: Notify`,
`changes: watch::Sender<u64>`. Lock order is always ms → q. q is never held while an observer runs or while ms is
being acquired. `admit_message` and `drain_tracked` take q only.

`Queue` (inbox.rs:117-140), all guarded by q:

| field | type | notes |
|---|---|---|
| `entries` | `VecDeque<Envelope{input_id, entry, stored}>` | a session message is `Entry::Plugin{input, generation}` with `stored: None` |
| `generation` | `u64` | `+= 1` only at inbox.rs:1101 (`replace_session_identity`) |
| `session_path` | `Option<PathBuf>` | written at 1092-1094 (replacement) and 1417 (`set_session_path`, no generation change) |
| `delivery.owner` | `String` | random UUID per `Inbox` (delivery.rs:135); never changes |
| `delivery.next_input` / `inputs` | `u64` / `VecDeque<Input{id, generation, state, record, …}>` | ids monotonic, never reused; `state ∈ Queued/Accepted/Submitted/Discarded` |
| `messages.live` | `bool` | init true (messaging.rs:178); false at inbox.rs:598; true again at 1102 |
| `messages.pending` | `BTreeMap<u64 /*input id*/, Pending{receipt, observer, accepted}>` | messaging.rs:148-152, 170 |
| `messages.last` | `Option<String>` | text of the last assistant message of any main response committed this turn |
| `messages.final_text` | `Option<String>` | text of the last *final* response this turn |
| `revision`, `sealed_for_switch`, `pending_switch`, `running` | | producer stamp / switch seal / command barrier |

Identity = `(owner, generation, session)` (messaging.rs:20-24), captured under q when a handle is minted
(inbox.rs:411-418) and compared by:

```rust
// crates/core/src/inbox.rs:328-337
    if !queue.messages.live {
        return Err("session owner has ended".into());
    }
    if queue.delivery.owner != identity.owner
        || queue.generation != identity.generation
        || queue.session_path != identity.session
    {
        return Err("session incarnation changed".into());
    }
```

Handles: `Recipient{inbox, identity}` (messaging.rs:95-98), `Sender{inbox, source{identity, agent}}` (126-129); both frozen.
`live` is one flag for the whole inbox: revoking the recipient authority also kills every `Sender` of that inbox until
the next replacement.

Agent-side (not behind a lock, `&mut Agent`): `session`, `session_detached`, `suspended`, `working`,
`state.phase`, `state.owed` (state.rs:372-394). Driver locals: `turn`, `unchanged`, stop/shutdown watches (driver.rs:229-243).

### 1b. Core, durable

Only the recipient's journal: the accepted input item (`Item::Message{role: User, origin: Agent, text: "[session request #ID from …]\n…"}`)
and `TurnStarted`/`TurnEnded` facts (agent.rs:3139-3170). Nothing of `messages` is journaled. Session messages are never
put in the RFC-0035 durable inbox: `admit_message` calls `Queue::enqueue` (`stored: None`, inbox.rs:493-495), not `persist` (782-797).

### 1c. Adapter, durable — `<sessions>/.messaging/` (crates/web/src/session_messaging.rs)

| file | content | guard |
|---|---|---|
| `owners/<id>.json` | `Owner{id, identity, socket, token}` (119-124) | written while holding the lease |
| `owners/<id>.lock` | flock lease, held by `Registration.lease` for the registration's life (680-683, 1416) | `try_lock` |
| `ledger/<request_id>.json` | `Entry{target, envelope, receipt, queued, acceptance, outcome, external_token, storage_failed}` (149-159) | `ledger/<request_id>.lock` flock (`transaction`, 392-408) |
| `grants/<grant>.json` | `GrantLocation{socket, owner, agent}` (142-146) | removed by `Grant::drop` (1072-1078) |
| `external/<request_id>.json` | `ExternalReceipt{token}` (196-198) | created under the ledger flock (850-878) |

Every write is `atomic_with_sync`: temp file + fsync + rename + directory fsync (293-323). Socket:
`/tmp/bruh-session-messaging-<euid>/<uuid>.sock` (684-688).

### 1d. Adapter, volatile

`ENDPOINTS: Mutex<HashMap<PathBuf, Weak<Endpoint>>>` (process-global, 50-54);
`Endpoint{recipient, owner, grants: Mutex<HashMap<String, IssuedGrant>>, errors: Arc<Mutex<HashSet<String>>>, changed: Arc<Notify>, closed}` (1472-1490);
`ScopeState{inbox, admission: Mutex<()>, closed}` (936-945); `IssuedGrant{sender, scope}` (1009-1012); `Grant` (1066-1071);
`SnapshotClient{sender, scope}` (1359-1363); `Registration{endpoint, lease, task}` (1414-1418).
Hosts: CLI `Owner{scope, messenger, registration, monitor}` (crates/cli/src/session.rs:410-415); web
`Conversation.messaging` / `messaging_scope` (crates/web/src/conversation.rs:90-91).
Scheduler: an in-memory oneshot observer, no ledger (crates/web/src/schedules/worker.rs:142-150, 283-304).

Lock orders seen: ledger flock(X) → q (`send_message` → `admit`); ms → ledger flock(X) (observer `Sink::update`, q already
released); `Endpoint.grants` → `ScopeState.admission` → source inbox ms → q (`authorize_message`). I found no cycle.

### 1e. Per-request abstract machines (what the code implements)

Core, key = input id (request id is unique among *pending* only):

```text
absent --admit--> U
U --accept, note-----> absent        + Accepted
U --accept, request--> A             + Accepted ; final_text := None
U --discard(ids)-----> absent        + Finished(Discarded, reason)
A --settle(Completed)-> absent       + Finished(Completed, final_text or "(no reply)")
A --settle(S != Completed)--> absent + Finished(S, reason [+ "Its last message before that:" last])
U(request) --settle(Stopped|Failed)--> absent + Finished(S, reason), queue entry withdrawn
U(note)    --settle(Stopped|Failed)--> U (stays queued)
U --settle(Interrupted, close) | replace--> absent + Finished(Interrupted | Discarded, reason)
```

Durable ledger, key = request id:

```text
none -> {queued:false} -> {queued:true} -> {+acceptance} -> {+outcome}
{queued:false} -> {queued:false, outcome: Discarded(admit error)}
any without outcome --owner loss / endpoint closed--> {+outcome: Interrupted(synthesized)}
storage_failed: sticky (Endpoint.errors in memory + marker on disk); checked_entry refuses the record
```

## 2. TRANSITIONS

### 2a. Core

**T1 `admit_message`** (inbox.rs:444-502; `Recipient::admit`, messaging.rs:115-121).
Guard: non-empty id, non-blank message (451-453); under q: identity valid, source identity ≠ recipient identity,
id not among pending (`Ledger::contains`, messaging.rs:187-191 — ids of settled requests and accepted notes are forgotten).
Effect: enqueue with the *current* generation, `pending[input_id] = {accepted: false}`, `revision += 1`.
Order: lock q → validate → enqueue + insert → unlock q → `notify_changed()` → `wake.notify_one()`. No ms.

```rust
// inbox.rs:492-500
        let generation = queue.generation;
        let input_id = queue
            .enqueue(Entry::Plugin { input, generation })
            .expect("session messages carry text");
        queue.messages.insert(input_id, receipt.clone(), observer);
        queue.revision += 1;
        drop(queue);
        self.notify_changed();
        self.inner.wake.notify_one();
```

**T2 `drain_tracked`** (inbox.rs:1671-1721). q only. Removes ≤ 32 entries / 64 KiB in queue order; session messages are
feedback (`is_feedback`, 32-44) and never blocked by a command; stale-generation `Plugin` entries are drained too (1689-1697).
Returns a `delivery::Acceptance{ids}` guard whose `Drop` runs `discard_unaccepted(ids, "acceptance failed or was interrupted")`
(delivery.rs:207-216). Between T2 and T3 the request is out of `entries` but still `pending` with `accepted == false`.

**T3 acceptance** — `Agent::accept_inbox` (agent.rs:2825-2934), per drained entry, in order.
Guard: `generation == inbox.generation()` (2863) and `plugins.preflight` (2891); otherwise T4.
Order: durable `commit_state` (journal append, `TurnStarted` in the same batch when leaving rest, 3139-3170) →
`accepted_delivery` (inbox.rs:657-673): lock ms → lock q → delivery `Queued → Accepted` → `Ledger::accept` → unlock q →
publish `Accepted` (observer called under ms).

```rust
// agent.rs:2903-2907
                    let record = self.records().len();
                    self.commit_state(next, &records, tx)?;
                    crate::inbox::Stored::forget(envelope.stored);
                    let record = self.input_record(record);
                    self.inbox.accepted_delivery(&ids, record);
```
```rust
// messaging.rs:222-226  (inside Ledger::accept, after `pending.accepted = true` and the Accepted notice)
            if pending.receipt.kind == Kind::Note {
                self.pending.remove(id);
            } else {
                self.final_text = None;
            }
```

**T4 `discard_unaccepted`** (inbox.rs:675-694): ms → q → delivery `Queued → Discarded` → `Ledger::discard` (messaging.rs:252-272:
only entries with `accepted == false`) → unlock q → publish `Finished(Discarded, reason)`. Callers: stale generation
(agent.rs:2863-2866, plus an `Event::Notice`), plugin rejection (2891-2896), the `Acceptance` guard on any early return.

```rust
// agent.rs:2863-2866
                    if generation != self.inbox.generation() {
                        crate::inbox::Stored::forget(envelope.stored);
                        self.inbox
                            .discard_unaccepted(&ids, "conversation replaced; not delivered");
```

**T5 `commit_message_response`** (inbox.rs:504-518), called once per main provider response (agent.rs:2035-2041).
Order: lock ms → journal commit → lock q → `last := last assistant text in records` → if the response has no tool calls,
`final_text := its final-classified text (or None)`.

```rust
// inbox.rs:510-517
        let _settlement = self.inner.message_settlement.lock().unwrap();
        commit()?;
        let mut queue = self.inner.queue.lock().unwrap();
        queue.messages.record(records);
        if let Some(final_text) = final_text {
            queue.messages.response(final_text);
        }
        Ok(())
```

**T6 `silent_message_response`** (inbox.rs:520-522; agent.rs:1938): q only; `final_text := None`.

**T7 `settle_messages(status, reason, close, identity)`** (inbox.rs:582-625). `finish_message_turn` = `(status, reason, false, None)`.
Guard: if an identity is given and it is not valid (stale *or* already not live) → return, nothing changes (594-596).
Order: lock ms → lock q → [close: `live := false`] → `Ledger::settle(status, reason, queued = status != Completed, notes = close)` →
drop settled ids from `entries` → delivery `Queued → Discarded` for those ids → `publish_delivery` → unlock q →
publish `Finished` notices one by one (under ms) → [close: `notify_changed`].

```rust
// inbox.rs:593-599
        let mut queue = self.inner.queue.lock().unwrap();
        if identity.is_some_and(|identity| validate_message_identity(&queue, identity).is_err()) {
            return;
        }
        if close {
            queue.messages.live = false;
        }
```
```rust
// messaging.rs:284-286 (who is settled) and 293-298 (Completed text)
            .filter(|(_, pending)| {
                pending.accepted || (queued && (notes || pending.receipt.kind == Kind::Request))
            })
            let text = if status == OutcomeStatus::Completed {
                self.final_text
                    .as_deref()
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or("(no reply)")
                    .to_owned()
```
After every settle no accepted entry is left, so `last` and `final_text` are cleared (messaging.rs:316-319).

**T8 `revoke_messages(identity)`** = T7 `(Interrupted, "recipient messaging owner closed before answering", true, Some(identity))`
(inbox.rs:532-539); **`close_messages()`** = T7 `(Interrupted, "recipient ended with its session before answering", true, None)` (541-548).

**T9 `replace_session_identity(path)`** (inbox.rs:1086-1139; `new_session` = no path change, `new_session_at` = with path).
No guard. Order: lock ms → lock q → [set `session_path`] → settle *everything* as Discarded → `generation += 1` → `live := true` →
`revision += 1` → delivery `Accepted`/`Queued` → Discarded → clear switch seal, controls → keep only `TaskFinished` and `Plugin`
entries (the old session messages stay in `entries` as stale entries until the next drain) → unlock q → forget durable copies →
publish `Finished(Discarded)` (under ms, new generation already live) → `wake_observers`.

```rust
// inbox.rs:1095-1102
        let (_, notices) = queue.messages.settle(
            crate::messaging::OutcomeStatus::Discarded,
            "conversation replaced; not delivered to the replacement",
            true,
            true,
        );
        queue.generation += 1;
        queue.messages.live = true;
```

**T10 `set_session_path(path)`** (inbox.rs:1407-1422): changes `session_path` under ms + q. No settlement, no generation change,
`live` untouched. Called by `Agent::inbox()` on every call (agent.rs:2503-2508), by `with_session` on a first attach (651-652)
and by `take_session` after its revoke (1186).

**T11 `with_message_source`** (inbox.rs:428-442): lock ms → lock q, validate the frozen source, unlock q → run the closure under ms.
Replacement, revocation and `set_session_path` all need ms, so they cannot interleave with the closure.

**T12 `withdraw(ids)`** (938-969) and **`clear_users()`** (1617-1650): ms + q; remove entries; `Ledger::discard` →
`Finished(Discarded)`. `withdraw` runs `Stored::forget` (file IO) while holding q (951). Production callers: `withdraw` only from
crates/agents/src/lib.rs:2546 (in-session requests); `clear_users` none (grep over crates, tests excluded).

**T13 `push_plugin_for(generation, input)`** (931-933) tags the entry with the producer's generation; `Entry::is_stale` (46-48) is
true only for `Plugin` entries whose generation differs. `User` entries are dropped at replacement, `TaskFinished` entries are
not generation-tagged.

**Who settles when** (agent.rs / driver.rs):

| event | code | call | settles |
|---|---|---|---|
| turn ends Ok | agent.rs:1689-1691 | `finish_message_turn(Completed, "")` | accepted requests only |
| turn ends Err | agent.rs:1692-1695 | `(Failed, model_error)` | accepted + unread requests |
| turn future dropped (stop, handle dropped) | driver.rs:309-311, 370 → agent.rs:1440-1442 | `(Stopped, why)` | accepted + unread requests |
| …and the repair fails | agent.rs:1443-1446 | `(Failed, "interruption repair failed: …")` | same |
| driver repair after a failed turn, phase ≠ Idle | driver.rs:345 → agent.rs:1440-1442 | `(Stopped, "the turn failed")` | requests that arrived since |
| in-place switch (`Action::Resume`, `switch_session`) | agent.rs:1037-1040 | `(Completed, "")` then T9 | accepted → Completed; everything queued → Discarded |
| `resume` / `recover` / `with_session` over a writer | agent.rs:784, 649 | T9 | everything → Discarded |
| `take_session` (no non-test caller found) | agent.rs:1179-1181, 1186 | T8 revoke, then T10(None) | everything → Interrupted |
| `suspend` (host shutdown) | agent.rs:906; driver.rs:365; conversation.rs:2189-2191; cli lib.rs:2053 | T8 revoke | everything → Interrupted |
| runner poisoned | driver.rs:383, 472 | T8 revoke | everything → Interrupted |
| `Agent` dropped | agent.rs:287-292 | `close_messages` | everything → Interrupted |
| web conversation closed | crates/web/src/runtime.rs:35-37 | `interrupt("Conversation closed")` | accepted + unread requests → Stopped |
| adapter registration revoked/dropped | session_messaging.rs:1428 | `Recipient::revoke` | everything, only if that identity is still current and live |

```rust
// agent.rs:1438-1447
        let result = self.repair_interrupt(why, outcome);
        match &result {
            Ok(_) => self
                .inbox
                .finish_message_turn(crate::messaging::OutcomeStatus::Stopped, why),
            Err(error) => self.inbox.finish_message_turn(
                crate::messaging::OutcomeStatus::Failed,
                &format!("interruption repair failed: {}", model_error(error)),
            ),
        }
```

### 2b. Adapter (crates/web/src/session_messaging.rs unless noted)

**A1 `Directory::register`** (668-739). Guard: `recipient.validate()`, journal inside the canonical sessions directory (571-576),
`try_lock` on `owners/<id>.lock`. Order: lease → bind a fresh random socket → sweep stale sockets → write `owners/<id>.json` →
insert into `ENDPOINTS` → spawn the serve task. No await before the spawn.

**A2 `Registration::revoke`** (1427-1454; from `close` 1420-1425 and `Drop` 1456-1463). Order: `recipient.revoke()` (T8 for the
*registered* identity; no-op when stale) → `closed.cancel()` → remove own `ENDPOINTS` entry → clear grants → delete
`owners/<id>.json` only if it still names this identity, release the lease → remove the socket.

**A3 `Endpoint::send_message`** (1551-1658). Guards: `authority(owner_token)` (not closed, token equal, `recipient.validate()`, in
scope; 1492-1503) at entry and again after the awaited source authorization (1594); exactly one capability; `target == owner.id`.
Native sends first fetch a one-message authorization from the source endpoint and compare the whole binding (768-808).
Then one synchronous closure under the per-request flock (1596-1657):
1. refuse when the id is in `errors`;
2. ledger file exists → `checked_entry` (fsync barrier) → `authorized` → same target and envelope → `ensure!(entry.queued)` →
   return the stored receipt; `admit` is not called again;
3. else durable write #1 `{queued: false}` → `recipient.admit` (T1) → Ok: durable write #2 `{queued: true}`; Err: durable
   `outcome: Discarded(error)` and an error to the caller.
The flock is held from before write #1 until after write #2, so the observer's first write (A4) queues behind it.

```rust
// session_messaging.rs:1638-1644
            match self.recipient.admit(envelope, observer) {
                Ok(admitted) => {
                    entry.queued = true;
                    entry.receipt = admitted;
                    self.directory
                        .write_entry(path, &mut entry, Some(self.errors.as_ref()))?;
                    Ok(entry.receipt)
```
```rust
// session_messaging.rs:1607-1612
                ensure!(
                    entry.target == self.owner.id && entry.envelope == envelope,
                    "request id was already used with different input"
                );
                ensure!(entry.queued, "prior admission is uncertain; do not replay");
                return Ok(entry.receipt);
```

**A4 `Sink::update`** (1731-1756) — the observer core calls while holding ms. Order: flock → read → only if `outcome.is_none()`:
apply (acceptance, or the outcome bounded to 256 KiB) and write with fsync → unlock → on any error add the id to `errors` and
report → `changed.notify_waiters()` (always, after the write).

```rust
// session_messaging.rs:1735-1740
                let mut entry: Entry = read(path)?;
                if entry.outcome.is_none() {
                    update(&mut entry);
                    self.directory
                        .write_entry(path, &mut entry, Some(self.errors.as_ref()))?;
                }
```

**A5 `Endpoint::wait_message`** (1660-1722). Guard: `authority`, one capability, source lookup. Loop: arm the notification
*before* reading (1674-1676) → flocked `checked_entry` → `authorized` → `receipt.recipient == owner.identity` → kind is Request →
if an outcome exists: re-check the source, re-read under the flock, return it; else wait for `changed` or `closed`
(`closed` → A6).

**A6 `interrupted_at`** (912-929), under the flock: `checked_entry` (refuses a `storage_failed`/errored record) → an existing
outcome wins → otherwise write the synthesized outcome `Interrupted`, "The session owner ended; admission or execution may have
occurred. The request will not be replayed." Reached from A5 on `closed` and from the client (`interrupted`, 908-910).

**A7 `Client::send_fixed`** (1140-1234): source lookup → if a ledger entry exists: authorized, identical input, `entry.queued`
required (1174-1177), and if no live owner still has `entry.receipt.recipient` return the stored receipt after a barrier
(1179-1196) → else require a live owner (1199-1202), create the external credential for grant-less sends → admission RPC under
a 30 s deadline (33-48, 1210-1226). `Client::send` always mints a fresh UUID (1254); so does the CLI (crates/cli/src/session.rs:387).

**A8 `Client::wait`** (1269-1355): credential / source checks → notes refused (1295-1298) → no live owner with the receipt's
identity → A6 (1299-1303) → else long-poll RPC with no deadline (1304-1313) → re-check authority and source → on RPC error:
still the same live owner → error, else A6 (1333-1343).

**A9 source authorization**: `Endpoint::authorize_message` (1505-1549) → `IssuedGrant::authorize` (1015-1052): take
`ScopeState.admission`, refuse if the scope is closed, then build the envelope inside `Sender::with_source` (T11).
`Scope::revoke` takes `admission` and cancels (997-1000). `Grant::drop` removes the grant (1072-1078), so a sender that gave up
before the recipient asked for authorization blocks the admission (1537).

**A10 CLI owner monitor** (crates/cli/src/session.rs:446-516): on each inbox change (or retry timer) compare the registered
identity with `inbox.recipient()`; on a difference or invalidity drop the old `Registration` (A2), then register the new
identity, re-check it afterwards, retry with backoff 100 ms … 5 s on failure. It reacts *after* the core replacement.

**A11 web host**: registration once at open (crates/web/src/conversation.rs:1964-1991). A watcher closes scope and registration
only when `inbox.recipient().validate()` fails, i.e. when `live` is false (2199-2227); it does not compare identities. In-place
journal replacement is refused for web conversations (crates/web/src/rpc.rs:368-372). Close order: stop agents → cancel →
join the root task (driver ends; `SessionAgent::close` interrupts and drops the agent) → revoke scope → close registration
(conversation.rs:3561-3601; runtime.rs:29-44).

**A12 scheduler** (crates/web/src/schedules/worker.rs:241-306): for a conversation hosted in this daemon it calls
`Recipient::admit` directly with `request_id = run.id`, source `Identity{owner: "scheduler", generation: 0, session: None}` and an
in-memory observer; `rx.await.unwrap_or(Interrupted)` (304). No ledger record. For a session owned by another process it uses
the external client with the same id (252-272).

**A13 script host** (crates/script/src/harness.rs:330-387): `sessions.send`/`ask` → `messenger.send` (fresh id) and, for `ask`,
`messenger.wait`; `sessions.wait` → `messenger.wait`. The messenger is re-captured per invocation (`Host::snapshot`, 676-691 →
`Client::snapshot`, session_messaging.rs:1239-1246), freezing the sender identity. A wait is authorized by exact source equality
(`entry.envelope.source == *source`, 897-902), generation included.

## 3. CRASH / CANCELLATION WINDOWS

All core transitions (T1-T13) are synchronous: no await inside, so a dropped future cannot leave them half done. The only
cancellable unit in core is the turn future. The adapter's ledger transactions are synchronous closures under a flock.

| # | window | state left behind | recovery (code) |
|---|---|---|---|
| W1 | process dies after T1, before T3 | message only in the volatile queue; ledger `{queued: true}`, no outcome (or `{queued: false}` if before write #2) | waiter: no live owner with the receipt's identity → A6 synthesizes `Interrupted` (session_messaging.rs:1299-1303, 912-929). Never re-admitted: 1601-1613, 1174-1177 |
| W2 | dies after the journal append of the input (agent.rs:2904), before `accepted_delivery` / the acceptance write | journal holds the request item and `TurnStarted`; ledger has no acceptance | waiter gets synthesized `Interrupted`. The next executor continues the turn (`recover`, agent.rs:716-775) and answers; that answer has no pending entry (new `Inbox`) and goes nowhere. Spec calls this uncertain (session-messaging.md:155) |
| W3 | dies after the final response commit (agent.rs:2039-2041), before T7 and the outcome write | answer and possibly `TurnEnded` are in the journal; `last`/`final_text` were volatile; ledger has acceptance, no outcome | synthesized `Interrupted`; the durable reply is never produced. The window is not short: it spans `end_turn`, the stop-policy check (agent.rs:1751-1757) and any idle command run inside the same drive loop (1733-1748) before 1689-1691 |
| W4 | dies inside T7's notice loop (inbox.rs:619-621), one fsynced ledger write per request | some requests carry the real outcome, the rest none | the rest get synthesized `Interrupted` |
| W5 | turn future dropped (driver.rs:309-311) | accepted requests still pending, phase possibly mid-step | driver calls `agent.interrupt` (370) or `agent.suspend` (365), both settle. A caller that drops the future and calls neither leaves them pending until the next settle; `Agent::drop` is the backstop (agent.rs:287-292) |
| W6 | dies after write #1 `{queued: false}`, before `admit` | intent record only | resend refused ("prior admission is uncertain…", 1174-1177 / 1611); wait → synthesized `Interrupted` |
| W7 | dies after `admit` Ok, before write #2 | same disk state as W6, but the message may already be in the journal | same as W6 |
| W8 | reply to the admission RPC lost or 30 s deadline (33-48) | ledger `{queued: true}`; external credential kept | client error "acknowledgement was lost or refused; do not automatically replay" (1226); `session wait <id>` works |
| W9 | rename done, directory fsync not | record visible but not proven durable | readers re-sync before trusting (`checked_entry` 439-461, `synced_record` 432-437); on failure error + `storage_failed` |
| W10 | observer write fails (A4) | core already removed the pending entry; id in `Endpoint.errors` (volatile), marker write attempted | live waits fail with "durable session message storage failed; the outcome is uncertain" (444-453); after owner loss with no surviving marker: barrier, then synthesized `Interrupted` (tests in session_messaging_durability_tests.rs) |
| W11 | dies between lease, bind and owner-file write (A1), or mid A2 | owner file with a dead socket, or none | `live_owner` probes the socket; only ECONNREFUSED/ENOENT mean dead (516-538; crates/web/src/socket.rs:128-154). The OS releases the flock lease |
| W12 | `send_message` future dropped (client gone) | nothing: its only awaits precede the transaction (1574-1594) | — |
| W13 | sender's `send_fixed` future dropped or timed out | `Grant` dropped → grant removed (1072-1078) | a recipient that has not asked for authorization yet fails with "source grant is no longer live" (1537); one that has, finishes the admission (uncertain to the sender, by spec:141) |
| W14 | waiter dropped / timed out | nothing on the recipient | — (tests `dropping_waiters_does_not_withdraw_work_or_lose_results`, session_messaging_tests.rs:161; `waiter_timeout_detaches_and_later_wait_receives_the_same_request`, crates/cli/tests/session_messaging.rs:894) |
| W15 | CLI: between core replacement and the monitor's re-registration (A10) | old endpoint still advertised but refusing (`authority`, 1492-1503); new one not published | sends fail or wait for publication (`SnapshotClient::client`, 100 × 10 ms, 1366-1394); waits on old receipts error until the old registration is dropped, then A6 returns the recorded `Discarded` |

## 4. CANDIDATE VIOLATIONS

Invariants I could confirm from the code (useful as model lemmas):
- I1: `generation` is monotone; `owner` is fixed; `(owner, generation)` never repeats.
- I2: after a closing settle, `live == false` and `pending` is empty until the next T9 (T1 refuses while `!live`).
- I3: each pending entry leaves `pending` exactly once; a request gets exactly one `Finished`; `Accepted` at most once and,
  if published, before `Finished` (both under ms; `Ledger::accept` needs the entry present).
- I4: `Completed` is only ever published for an entry with `accepted == true` (T7 with `queued == false`).
- I5: an entry tagged with generation g is appended to the journal only while `queue.generation == g` (agent.rs:2863;
  replacement needs `&mut Agent`, so it cannot interleave with `accept_inbox`).
- I6: through the adapter, `recipient.admit` is called at most once per request id per sessions directory (ledger existence
  under the flock). The scheduler's direct path (A12) has no such record and relies on its own run claim.

Verdict per property (details below):

| property | verdict from the code |
|---|---|
| P4 stale owner / sender / recipient cannot deliver or consume | holds (I1, I2, I5 and the refuted list). Caveats: V5 (notes), V8 (latent core API), V7 (availability), and one path not read (task results across an in-place switch) |
| P4 messages to a replaced session not lost silently, not delivered twice | requests: hold (`Discarded`, once). Notes: outcome recorded but unreadable (V5) |
| P2' exactly one terminal outcome, never pending forever | one outcome: holds (I3, first writer wins on disk). Never pending: holds if the recipient's driver makes progress and the ledger flock is obtainable (V9); under storage failure the waiter gets an error, not an outcome (W10). Outcome *labels* are off in V2, outcome *text* in V1, crash window V4 |
| P1' accepted at most once, in enqueue order | holds (I5, I6, T2). V3/V10: the journal has the input while the sender is told `Interrupted`/`Discarded` |
| acceptance published before the terminal outcome | holds whenever acceptance is published at all (I3); an outcome without acceptance is normal (unread, V3) |
| settle twice for one request | no (I3); two settle *calls* per failed turn exist and hit different requests (V2a) |
| reply attributed to a turn that did not consume the request | `Completed`: no (I4). `Failed`/`Stopped`: yes for unread requests, by spec line 14, plus V2. Content: V1, V6 |

### V1 — A later silent (or final-less) step in the same turn erases the answer: `Completed` / "(no reply)"

Status: **CONFIRMED** by tracing every step (not executed). No test covers it; the nearest ones are single-step:
`blank_final_never_promotes_commentary` and `provider_classification_excludes_commentary_through_named_instances`
(crates/core/src/messaging/tests.rs:189, 916). Property: reply attribution / spec line 12.

1. Request R is admitted (T1) and accepted (T3): `final_text := None` (messaging.rs:225).
2. The model answers with a final response F1, no tool calls: `final_text := F1` (agent.rs:2035-2041; inbox.rs:514-516).
3. During step 2 an answer-optional input was queued (a session note, an in-session agent's reply or note, the "agent paused"
   runtime note). The turn does not end: `continue` (agent.rs:2056-2066), inbox not empty (1750), `accept_inbox` accepts it via
   `accept_unowed_input` (agent.rs:2878-2879; state.rs:329-344: phase → AwaitingProvider, `owed` stays false). `Ledger::accept`
   leaves `final_text` alone for a note and for non-session input (messaging.rs:207-226).
4. The model says nothing and nothing is owed:

```rust
// agent.rs:1935-1941
                        if silent && !self.state.answer_owed() {
                            step_retry = None;
                            self.state.provider_silent()?;
                            self.inbox.silent_message_response();
                            let _ = tx.send(Event::FinalResponse { text: None });
                            self.announce(tx);
                            continue;
```
   `silent_message_response` → `final_text := None` (inbox.rs:520-522; messaging.rs:248-250).
   Variant: a response with no tool calls and no final-classified message does the same through `response(None)`
   (agent.rs:2035-2037, 508-519; inbox.rs:514-516).
5. Idle and inbox empty → `end_turn(Done)` (agent.rs:1750-1763) → `finish_message_turn(Completed, "")` (1689-1691) →
   R's outcome is `Completed` with text "(no reply)" (messaging.rs:293-298).

The waiter sees a successful empty reply although F1, the final assistant message of the turn that consumed R, was
committed. F1 survives only in `last`, which non-Completed outcomes use. The silent step on its own is a supported and
tested path (`silence_answers_a_reply_while_others_are_due`, crates/core/src/agent/tests/silence.rs:85; input.md:299-303); that
file has no session request in it, and crates/core/src/messaging/tests.rs has no silent step.

### V2 — `Stopped` for requests no turn stopped

Status: **CONFIRMED** by reading (not executed), low severity; no test seen for either case.

(a) second settle after a failed turn:
1. `drive_inner` returns Err with phase ≠ Idle (any `?` after input was accepted other than the provider-failure branch that
   repairs itself at agent.rs:1983-1988, e.g. `run_calls(..).await?`, 2077). `Agent::drive` settles `Failed` (1692-1695).
2. Another thread admits R' (T1): the inbox is still live.
3. Driver: `agent.interrupt_with("the turn failed", failed)` (driver.rs:338-345). The status is hard-wired:
   `finish_message_turn(Stopped, why)` (agent.rs:1440-1442), whatever `outcome` was passed.
4. R', never read and admitted after the failure, is withdrawn with `Stopped` / "the turn failed".

(b) web conversation closed while idle:
1. A request is admitted while the conversation closes; the registration is still open until the very end
   (conversation.rs:3587-3598) and the driver loop has returned (driver.rs:245-247), so no turn will read it.
2. `SessionAgent::close` calls `agent.interrupt("Conversation closed")` unconditionally (crates/web/src/runtime.rs:35-37) →
   `Stopped` / "Conversation closed".
3. `Agent::drop` → `close_messages` (agent.rs:289) then only finds notes. The scheduler reports such a run as
   "The conversation turn was stopped" (schedules/worker.rs:126) instead of "The conversation closed before the request finished".

### V3 — Revocation between journal commit and acceptance publication

Status: **CONFIRMED**, and asserted as intended by
`revocation_before_acceptance_publication_cannot_emit_late_accepted_or_resurrect_input`
(crates/core/src/messaging/tests.rs:1469-1630; assertions 1588-1619). P1' and P2' hold; the delivery ledger does not (see D2).

1. Agent thread: T2 drains R; `commit_state` appends R's item to the journal (agent.rs:2904).
2. Another thread: `Recipient::revoke()` (registration closing, CLI `Owner` dropped). T7 finds R pending and unaccepted →
   `Finished(Interrupted)`, delivery `Queued → Discarded`, `live := false` (inbox.rs:598-614).
3. Agent thread: `accepted_delivery` finds neither a pending entry nor a `Queued` input; publishes nothing (inbox.rs:660-667).
4. The turn continues with R in the conversation and the model answers it; `finish_message_turn(Completed)` finds nothing.

One terminal outcome, no acceptance, journaled once. The sender is told "recipient messaging owner closed before answering"
while the recipient does the work. In production a cross-thread revoke of a *current* identity mid-turn is rare: web closes
the registration after the agent is gone (conversation.rs:3587-3598); the CLI monitor only drops registrations whose identity
is already stale or dead (crates/cli/src/session.rs:457-465).

### V4 — Answer journaled, reply lost (crash window W3)

Status: **CONFIRMED** by reading; allowed by spec line 155, but the window is wider than "between two writes".

1. R accepted; final response F committed to the journal (agent.rs:2039-2041). `final_text` exists only in memory.
2. Before `finish_message_turn` (1689-1691) the drive loop may still run the stop-policy check (1751-1757), idle commands
   (1733-1748, including a compaction or a session load) and `end_turn` (1759).
3. Crash, SIGKILL or power loss here: the ledger has acceptance and no outcome → the waiter gets the synthesized `Interrupted`
   text (session_messaging.rs:921-925) and never F. A stop in the same window yields `Stopped` with F as
   "Its last message before that"; a graceful host shutdown yields `Interrupted` with F appended (revoke, agent.rs:906).

### V5 — A dropped note is invisible to its sender

Status: **CONFIRMED** by reading; consistent with the spec's "Notes have delivery acceptance but no automatic answer", but it
bounds P4's "not lost silently" to requests.

1. A note is admitted; the sender gets a `queued` receipt.
2. The recipient is replaced, revoked, suspended for a host restart or dropped before reading it: T9/T8 publish
   `Finished(Discarded | Interrupted)` and A4 writes it to the ledger. The note is not stored in the durable inbox, so a
   restarted recipient never sees it.
3. No interface returns that outcome: `Client::wait` refuses notes (session_messaging.rs:1295-1298), so does the owner
   (1687-1690). The only traces are the ledger file and, for a stale entry, a recipient-side `Event::Notice` (agent.rs:2867-2870).

### V6 — Joined requests share the turn's final and its earlier output (by design)

Status: **CONFIRMED**; it is what spec lines 12-13 ask for. Listed because it is an information-flow fact a model of
"reply attribution" must not assume away.

- `Ledger::record` stores the last assistant text of *every* main response, whether or not a request is pending
  (messaging.rs:231-242; inbox.rs:513). A request that joins later and then fails, is stopped or interrupted receives that
  text ("Its last message before that:", messaging.rs:299-303), even if it was written for the human before the request arrived.
- Two requests from different sources accepted in one turn both receive the same final text (T7 gives every accepted entry
  `final_text`); if R1 was answered by F1 and R2 joins, R1 receives R2's answer F2, not F1 (`final_text := None` on each
  request acceptance, messaging.rs:225). Test: `a_midturn_request_joins_the_consuming_turn_not_the_previous_final` (tests.rs:1665).
- Human input joining after F1 has the same effect: the remote requester receives the reply to the human's follow-up.

### V7 — CLI owner monitor can end for good on a transient condition

Status: **SUSPECTED** (availability only; I did not run it, and it needs the agent and the monitor on different threads — the
CLI runtime is multi-threaded, crates/cli/src/lib.rs:1259).

1. Monitor iteration reads `inbox.recipient()`: identity I1, valid and in scope (crates/cli/src/session.rs:457-466).
2. Before line 479 (or between 482 and 494) the agent replaces its session with one outside messaging scope, or its runner
   revokes (`live := false`).
3. `authority.snapshot()` evaluates the *current* inbox: `ScopeState::validate` fails on `supports` or on a dead source
   (session_messaging.rs:972-984) → `None` →

```rust
// crates/cli/src/session.rs:479-481 (again at 494-497)
                if authority.snapshot().is_none() {
                    return;
                }
```
4. The monitor task is gone while the `Owner` lives. A later replacement by a supported session is never registered: inbound
   sends see "target session is offline", native sends fail in `SnapshotClient::client` (1366-1394).

The non-racy path keeps the monitor alive (466-471; test `registration_retries_follow_replacement_and_stop_when_owner_drops`
asserts `!owner.monitor.is_finished()`, crates/cli/src/session.rs:800-803). `snapshot() == None` is used as "the owner scope was revoked",
but it is also `None` for an unsupported or dead current identity.

### V8 — `set_session_path` changes the identity without settling or bumping the generation

Status: **REFUTED-BY-CODE for the production callers I traced**; latent in the core API.

- T10 changes `session_path` only. Messages pending under `(o, g, p)` stay pending under `(o, g, p')` and are accepted there;
  a `Recipient` minted for `(o, g, p)` is now stale, so its `revoke()` is a no-op (inbox.rs:594-596) and the endpoint's `closed`
  branch would synthesize `Interrupted` (A6) while core still answers later (that later outcome is dropped by A4's
  `outcome.is_none()` guard).
- What prevents it: the only path changes reaching T10 are a first attach `None → Some(p)` (agent.rs:651-652), before which no
  adapter registers (no session path: session_messaging.rs:571-576, 674-678; crates/cli/src/session.rs:422-424), and the detach
  `Some(p) → None` that follows a revoke (agent.rs:1179-1186). `Agent::inbox()` re-syncs the same path (2503-2508); a writer's
  `path()` is `&Path` on an immutable borrow (crates/core/src/session.rs:263). Any other writer swap goes through T9 (649, 1039-1040).
- Test: `guarded_source_fences_path_changes_and_allows_unchanged_agent_inbox_reads` (tests.rs:543) covers the sender side only.

### V9 — Observer I/O under ms: a stuck ledger flock stalls the recipient

Status: structure **CONFIRMED**, impact **SUSPECTED** (needs a holder that does not release).

- Notices are published while ms is held (inbox.rs:619-621, 670-672); the adapter's observer takes a blocking flock and fsyncs
  (session_messaging.rs:1733-1747, 392-408, 293-323). `commit_message_response` holds the same mutex across the journal commit
  (inbox.rs:510-511) and `accepted_delivery` takes it for every accepted input, session message or not (658).
- Any same-UID process holding `ledger/<id>.lock` (a stopped CLI client inside `transaction`, a hung filesystem) therefore
  blocks the recipient's turn end, and after that every response commit of that agent. There is no timeout. Process death
  releases a flock, so this needs a live, stuck holder.

### V10 — `Discarded` "acceptance failed" although the input is in the journal

Status: **SUSPECTED**; I did not read the plugin runtime.

`commit_records` appends first and applies to the plugin projection afterwards (agent.rs:3349-3361). If `plugins.apply` fails
after a successful append, `commit_state` returns Err, the `Acceptance` guard publishes `Finished(Discarded, "acceptance failed
or was interrupted")` (delivery.rs:211-215) and the turn fails, while the request item is durable. `preflight` (agent.rs:2891) is
meant to make `apply` infallible, but it runs on the records without the `TurnStarted` and task facts `commit_state` adds
(3158-3169). A `PostCommitError` is handled as committed (3352-3353).

### Looked possible, refuted

- **Double admission of one request id** — REFUTED: one `admit` per ledger file, decided under the per-request flock
  (session_messaging.rs:1596-1613); a `{queued: false}` record is never retried (1611, 1174-1177). Tests:
  `socket_notes_requests_durable_outcomes_and_idempotency`, `persisted_admission_without_queue_ack_is_uncertain_not_reenqueued`
  (session_messaging_tests.rs:82, 229), `queued_rename_without_parent_sync_rejects_duplicate_receipts_without_reenqueue`
  (session_messaging_durability_tests.rs:281). Core alone only rejects ids still pending (messaging.rs:187-191).
- **Stale owner closes or settles a replacement incarnation** — REFUTED: T7 returns before touching anything when the given
  identity is not current (inbox.rs:594-596). Test `stale_revocation_cannot_close_a_replacement_incarnation` (tests.rs:360).
- **Old-generation message accepted into the replacement conversation** — REFUTED: T9 settles everything and bumps the
  generation under ms + q; leftovers are discarded at agent.rs:2863-2866. Tests `replacement_and_owner_drop_revoke_both_authorities`
  (tests.rs:281), `replacing_a_writer_fences_and_discards_its_queued_messages` (807),
  `generation_replacement_fences_routing_and_refreshes_only_new_grants` (session_messaging_tests.rs:465).
- **Stale sender authorizes after replacement/revocation** — REFUTED: T11 under ms; scope `admission` mutex. Tests
  `guarded_source_authorization_winner_fences_real_resume_and_revocation` (tests.rs:383),
  `scope_revocation_waits_for_message_bound_authorization` (session_messaging_admission_tests.rs:19), the three
  `cross_process_*` tests (session_messaging_admission_process_tests.rs:472-490).
- **Old answer read by a replacement sender** — REFUTED for the wait path: authorization is exact source equality, generation
  included (session_messaging.rs:897-902), re-checked after the RPC returns (1314-1322). Tests
  `revoked_sources_cannot_read_a_durable_final_after_rpc_reply` (session_messaging_lifecycle_tests.rs:482),
  `source_revocation_during_wait_does_not_disclose_the_result` (session_messaging_tests.rs:796). Not checked: an answer held in
  a background script's task result that outlives an in-place session switch (`TaskFinished` entries are not generation-tagged,
  inbox.rs:46-48, 1123-1129; `task.rs` not read).
- **Acceptance published after the terminal outcome** — REFUTED: both under ms; `Ledger::accept` skips missing entries
  (messaging.rs:207-209); the durable observer ignores updates once an outcome exists (session_messaging.rs:1736). Tests
  `acceptance_publication_blocks_revocation_until_the_observer_returns` (tests.rs:1623),
  `failed_acceptance_stays_sticky_after_a_successful_outcome_write` (session_messaging_durability_tests.rs:94).
- **Two terminal outcomes for one request** — REFUTED: map removal in core; first writer wins on disk (1736, 918-920). A waiter can
  get an error first and an outcome later, never two different outcomes.
- **`Completed` for a request the turn did not consume** — REFUTED: I4; a request queued after the last `inbox.is_empty()`
  check stays queued for the next turn (agent.rs:1750-1763, 1689-1691). Unread requests do get `Failed`/`Stopped` (by spec line 14).
- **Waiter misses the wakeup** — REFUTED: the notification is armed before the read (1674-1676) and fired after the write (1754).
- **Live owner mistaken for a dead one** — REFUTED as far as read: the probe treats only ECONNREFUSED/ENOENT as dead, anything
  else is an error (crates/web/src/socket.rs:144-152); the owner file is removed only after the revoke settled (1428, 1441-1450).
  Tests `stale_discovery_probes_never_claim_ownership_or_fail_on_unlink` (session_messaging_lifecycle_tests.rs:625),
  `sweep_stale_sockets_reclaims_dead_sockets_and_preserves_live_and_recent_ones` (session_messaging_tests.rs:851).
- **Request pending forever with a live owner** — REFUTED given the agent is eventually dropped: every removal of a request
  from `pending` publishes `Finished`; `Agent::drop` settles the rest; a failed durable write turns waits into errors, not
  hangs (W10). Remaining liveness assumptions: the recipient's driver runs (a turn that never ends, or an inbox sealed for a
  switch that never completes, keeps a request pending), and V9.

## 5. SPEC/CODE DIVERGENCES

**D1 (V1).** session-messaging.md:12: "Its successful answer is the final assistant message of the turn that actually consumes
it, not commentary, a previous turn's final, or the session becoming idle." Code: a later silent or final-less step of the same
turn clears the stored final (agent.rs:1938 and 2035-2041 → inbox.rs:514-522 → messaging.rs:244-250), and the outcome becomes
"(no reply)" (messaging.rs:293-298). Line 16 ("Empty final output remains empty/no-reply according to the request outcome") may
be read as covering it; then line 12 needs "of the turn's last model step".

**D2 (V3).** scheduling.md:303-308: "The ledger distinguishes queued, durably accepted, submitted and discarded. Acceptance is
published only after the corresponding journal commit succeeds. […] An input removed for acceptance is still queued until it
commits; a failed commit must not leave it falsely labelled accepted." Code labels an input whose commit *succeeded* as
discarded when a revoke wins the window (inbox.rs:609-613), and the test asserts it:

```rust
// crates/core/src/messaging/tests.rs:1605-1611
    assert_eq!(
        input.state,
        if acceptance_first {
            crate::delivery::State::Submitted
        } else {
            crate::delivery::State::Discarded
        }
```

**D3 (V2).** session-messaging.md:91: "Terminal outcomes distinguish completed, stopped, failed, discarded and interrupted
work." and line 14: "a failed or stopped turn settles every request the recipient holds". Code uses `Stopped` where no turn
was stopped: the repair after a *failed* turn (driver.rs:345 → agent.rs:1440-1442) and the close of an idle web conversation
(crates/web/src/runtime.rs:35-37), which pre-empts core's own `Interrupted` ("recipient ended with its session before
answering", inbox.rs:541-548).

**D4 (V7).** session-messaging.md:135: "Transient replacement-registration failures are retried with bounded backoff until
registration succeeds or ownership ends". Code: the monitor returns on `authority.snapshot().is_none()`
(crates/cli/src/session.rs:479-481, 494-497), which is also true for an unsupported or dead *current* identity while ownership continues.

**D5.** session-messaging.md:143: "The adapter durably records admission intent/envelope and recipient identity before enqueue,
then durably records the queued receipt before returning success." The scheduler's dispatch to a conversation in its own
daemon admits through `Recipient::admit` with no ledger record and a fabricated source identity
(crates/web/src/schedules/worker.rs:283-304). In-process and trusted, and the schedule database records the run; but it is a
second admission path with none of the adapter's guarantees (no dedup beyond core's pending check, nothing for
`bruh session wait`).

**D6.** session-messaging.md:143: "A repeated ID with identical immutable contents returns the existing receipt/outcome". Code:
when the first attempt was definitively refused (`{queued: false, outcome: Discarded}`) a repeat fails with "prior admission is
uncertain" (session_messaging.rs:1611; client 1174-1177) although the record holds a definite outcome; and a repeat for a
`{queued: true}` record whose owner is gone returns the old `queued` receipt (1179-1196) with no hint that the message died,
which for a note is the only answer there is (V5).

**D7.** session-messaging.md:17: "Reattaching or directly replacing a writer establishes a fresh recipient generation; outgoing
messages cannot carry over." A first attach changes the identity with no new generation and no settlement (agent.rs:651-652 →
inbox.rs:1407-1422). Not reachable through the adapters (V8); the sentence and the core API disagree only for a caller that
admits before a session is attached.

**D8 (wording).** At replacement an *accepted* request would be settled `Discarded` with the reason "conversation replaced; not
delivered to the replacement" (inbox.rs:1095-1100; messaging.rs:299-303). Unreachable through `install_session`, which
completes accepted requests first (agent.rs:1037-1040); reachable only if `resume`/`with_session` were called with an accepted
request pending, which needs a turn that was neither finished nor interrupted.

No divergence found for: one critical section for generation check + enqueue (spec:89; inbox.rs:463-498); acceptance only
after the input commit (agent.rs:2904-2907); response commit and reply-state transfer serialized with settlement
(inbox.rs:510-517; test `revocation_waits_for_committed_response_transfer_and_retains_its_text`, tests.rs:1003); failed response
commit publishes nothing (`commit()?` before the transfer; test `rejected_response_commit_never_transfers_proposed_text`, 1091);
failed/stopped turns keep notes and human input queued (messaging.rs:284-286; test
`failed_turn_settles_held_unread_requests_but_keeps_notes_and_human_input`, 1150); outcome persisted before waiters wake
(session_messaging.rs:1733-1754).
