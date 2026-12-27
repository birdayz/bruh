# Session messaging

A live session has one owner and one journal writer. Other sessions and CLI clients can send it messages without attaching a terminal, resuming its journal or constructing another agent. The owner delivers messages through the ordinary core inbox and safe model-step boundaries. Core never knows about sockets, CLI output or filesystem discovery.

This extends [agent messaging](agents.md), [input](input.md) and [agent scheduling](scheduling.md). It does not replace the agent tree with a remote RPC call stack.

## Notes and explicit requests

`agents.send` still chooses requests for descendants and notes for everyone else. Sessions have no implicit parent/descendant relationship. A cross-session send therefore defaults to a note; asking for an answer is explicit.

- A note is agent-origin input and asks for no reply.
- An explicit request is agent-origin input with a typed request identity. Its successful answer is the final assistant message of the turn that actually consumes it, not commentary, a previous turn's final, or the session becoming idle. As for an [in-session request](agents.md#requests-notes-and-replies), a later step in which the model answers other input with silence does not erase it ([`Bruh.Loop.Reply.answer_is_final`](../../proofs/Bruh/Loop/Reply.lean)).
- A request is not held for a background task as an [in-session request](agents.md#a-request-waits-for-the-task-its-turn-waits-on) is: a turn that ends waiting for its own background work answers with its waiting message.
- A request consumed during a running turn joins that turn. Multiple requests can receive the same final answer, each under its own identity. A joining request retains partial output already committed in that turn, including a turn started by human input or a note before any request was accepted. Partial-output state resets at the turn's terminal outcome, interruption or conversation replacement, never merely because a request joins.
- Unlike [in-session Stop](agents.md#requests-notes-and-replies), cross-session Stop has no request cutoff. A failed or stopped turn settles every request the recipient holds, including unread requests, and withdraws unread requests from its inbox. This reports the turn's failure or stop, not successful execution or model delivery of unread input. Queued notes and human input remain queued.
- Replies are results, never new requests; they do not cause automatic reply loops. Session messaging does not implicitly establish an agent-tree relationship or change `agents.ask`'s descendant restriction.
- Empty final output remains empty/no-reply according to the request outcome; commentary is never promoted to a final answer. Core uses the provider's neutral final-message classification, not provider-specific opaque fields.
- Detaching a journal writer settles and withdraws queued session messages under the outgoing identity before clearing its path. Reattaching or directly replacing a writer establishes a fresh recipient generation; outgoing messages cannot carry over. A failed interruption repair reports failure with a model-safe diagnostic and any committed partial output, never a clean stopped outcome.

The recipient reads a message as `[session note #ID from AGENT@OWNER (sID)]` or
`[session request #ID from AGENT@OWNER (sID)]`, then the body: the receipt's id,
the sending agent, the sending owner's incarnation and, when the sender has a
journal, its session id as `sessions` names it, so the recipient can read it or
answer with `sessions.send`. A source without a journal (an external client, a
schedule) has no id; its `AGENT@OWNER` names it. A switch's handoff is
`[session handoff from TITLE (sID)]`. Frontends may read these headers to show
who sent a message ([web](web.md#agents)); the text, not a side channel, is what
the model reads.

External input does not impersonate the user. It must not increment human-turn accounting, invoke colon/plugin commands, bypass a human pause or acquire human-only tool authority. The source is fixed by the application grant, not a sender name supplied by the model. CLI messages have explicit external provenance.

## Interfaces

The CLI is a noninteractive client of the same delivery service used by native script operations:

```text
bruh session list [--json]
bruh session send <id-or-exact-name> <message> [--request | --wait] [--json]
bruh session wait <request-id> [--json]
```

A send normally queues a note and exits with a receipt. `--request` queues a request without waiting. `--wait` implies a request and waits only for its correlated result. A separate wait reconnects to a note or request receipt without resending the message. Waiting may have a client-side deadline; timeout, cancellation, terminal closure or dropping the waiter never stops accepted recipient work. Remote stopping is not a side effect of messaging.

Both `bruh session wait` and `bruh session send --wait` may print one `waiting <request-id>` status line on stderr while confirming authority and durable storage, including when a terminal result is already locally visible. A standalone `session wait` prints no new queued receipt. `session send --wait` first prints its initial `queued <receipt JSON>` on stderr for reconnection, including with `--json`; JSON stdout contains only the correlated outcome. Request sends also print `request_id <request-id>` on stderr before admission, so uncertain admission can be looked up without resending.

Targets must resolve uniquely. Ambiguous names, absent owners and stale incarnations are errors; the client must not guess the first match, start an offline journal, silently select another session, or resume a journal already leased by another writer.

The script capability is an explicit messaging grant, separate from the read-only session catalog grant:

```ts
const page = await sessions.search({ project: "/my/project" });
const target = page.sessions.find((session) => session.name === "Teams review");
if (!target) throw new Error("Target session not found");

const note = await sessions.send({ id: target.id, message: "FYI: queue lint failed." });
const delivery = await sessions.wait({ requestId: note.requestId });
const request = await sessions.send({
  id: target.id,
  message: "Check the two lint violations and report back.",
  request: true,
});
const answer = await sessions.wait({ requestId: request.requestId });

// Send an explicit request and await the same correlated result.
const reply = await sessions.ask({ id: target.id, message: "What remains blocked?" });
```

Native targets use authorized opaque catalog handles, not arbitrary paths supplied by the model. A catalog read grant does not imply message authority. Waiting is limited to receipts authorized for the issuing source; a guessed receipt ID grants no access. External CLI sends validate local input and resolve a live recipient before persisting a random per-receipt bearer in the owner-only `.messaging/external/` credential store before admission. Definitive local refusals, including offline discovery, create no credential or ledger lock. Once the send RPC starts, its credential is retained even if the acknowledgement fails, because admission may be uncertain. `bruh session wait <request-id>` loads that credential for reconnecting waits; the bearer is never printed or included in receipts. Native messages have no external credential and cannot be read through the generic CLI/external wait path, even after the native source is revoked. Missing or mismatched credentials are refused before outcome recovery or owner-loss synthesis. External messages retain explicit non-human provenance; a receipt bearer is not human input authority. Model-facing receipts/results do not expose host journal paths or private diagnostics. Native methods are async typed operations generated from their declared schemas, not shell commands or handwritten RPC requests inside a script.

Awaiting a remote request follows ordinary foreground tool semantics: the caller's current model step waits for the correlated result, even when notes, requests, human input or other runtime feedback are queued. Use an explicitly backgrounded script when the caller must remain free for independent work or clarification. The recipient runs independently and accepts input at its own safe boundaries. A task receipt comes only from explicit background execution or from the documented [foreground handoff](scheduling.md#foreground-background-and-wait-deadlines); queued input never releases the caller's foreground wait. A send never waits for an answer unless the caller explicitly asks or waits.

## What a call sent

A script's `sessions.send` and `sessions.ask` report what they sent as a
`MessageSent` host effect (`Host::call_with_effects`), kept in the execution's
presentation like an agent message ([agents](agents.md#messages-a-script-sent)):
the target session's id and the title the catalog listed it with when the host has
it at hand (from `sessions.search` or an id lookup; empty otherwise), the kind the
receipt confirmed, the receipt's id for a request, and the body. An ask also
carries the answer, or the reason there is none when its request failed, stopped,
was interrupted or its wait failed; the call's error still reports that failure.
A send refused before admission reports nothing. Limits: a message is recorded
when its call settles, so an ask still waiting when its script ends (a timeout)
or is cancelled has no card; its call stays uncertain in the audit, and a
cancelled script has no presentation at all.

## Shared core boundary

The core exposes typed message kind, source/recipient identity, envelope, receipt, acceptance and terminal outcome, plus a scoped `SessionMessenger` interface. Its recipient handle is bound to the actual inbox owner and generation. Its sender handle validates the issuing inbox incarnation on every call.

Admission checks the generation and enqueues through the existing inbox in one critical section. It associates the input ID with the typed message envelope and observer; displayed text is not the correlation database. The core emits acceptance only after the input commit succeeds and serializes its publication before terminal outcome publication. Each main provider response's journal commit and transfer into current-turn partial/final reply state are serialized with terminal settlement, so revocation cannot publish between those operations. A failed response commit does not publish its proposed text as committed output. Accepted request identities survive compaction independently of display/history scans. Successful replies settle only on the consuming turn's terminal outcome; failure and stop also settle held unread requests under the rule above. A detached waiter is not the owner of the turn.

Terminal outcomes distinguish completed, stopped, failed, discarded and interrupted work. A failed turn reports the requests it withdraws as failed. An ordinary web-hosted close before a turn has started, including during request preparation, leaves unread requests for close-time repair: they are interrupted if it succeeds and failed otherwise. A standalone quit can revoke the endpoint directly and reports interrupted. Interrupted and discarded say what the sender can know, not what the recipient's journal holds: a message whose owner handle is revoked between the recipient's drain and its commit is reported interrupted and is in the recipient's conversation ([`Bruh.Loop.Fencing.revoked_yet_delivered`](../../proofs/Bruh/Loop/Fencing.lean)). Generation replacement, quit, deletion and failed admission cannot leave indefinitely pending requests or deliver old answers into a replacement conversation. Notes have no automatic answer. Waiting on a note ends at durable delivery acceptance (`completed`, empty text), or at an earlier terminal outcome such as `discarded` when the queue drops it. The wire outcome retains the note receipt; `sessions.wait` returns its status and a fixed public explanation as data. Note outcomes do not expose stored diagnostic text, including records from older owners. An owner loss before a durable acceptance or outcome reports `interrupted`, not proof of nondelivery. Accepted notes never acquire a reply or the status of the consuming turn. Failures use the existing model-safe diagnostic boundary.

**Proved** for core's side ([`proofs/Bruh/Loop/Fencing.lean`](../../proofs/Bruh/Loop/Fencing.lean)): a recipient or owner handle of another generation, or of an incarnation that is no longer live, can neither admit nor revoke ([`Bruh.Loop.Fencing.stale_admit_is_refused`](../../proofs/Bruh/Loop/Fencing.lean), [`Bruh.Loop.Fencing.stale_revoke_is_refused`](../../proofs/Bruh/Loop/Fencing.lean)); a queued message of another generation is discarded, never committed, and a message is accepted only in the generation that admitted it ([`Bruh.Loop.Fencing.stale_entry_is_never_committed`](../../proofs/Bruh/Loop/Fencing.lean), [`Bruh.Loop.Fencing.accepted_in_own_generation`](../../proofs/Bruh/Loop/Fencing.lean)); each message gets at most one terminal outcome, and a request is pending with its owner live or has exactly one ([`Bruh.Loop.Fencing.one_terminal_outcome`](../../proofs/Bruh/Loop/Fencing.lean), [`Bruh.Loop.Fencing.request_pending_or_settled`](../../proofs/Bruh/Loop/Fencing.lean)); and nothing stays pending past the end or the replacement of its incarnation ([`Bruh.Loop.Fencing.nothing_pending_after_close`](../../proofs/Bruh/Loop/Fencing.lean), [`Bruh.Loop.Fencing.nothing_pending_after_replace`](../../proofs/Bruh/Loop/Fencing.lean)). The model is one inbox owner with its generation, each step one critical section of the queue's lock. It hides the transport and its durable ledger, and takes from the adapter that a request id is admitted once.

Sessions have no order, so two sessions can await each other. Admission does not
reject a cycle and keeps no wait-for graph. If the cycle blocks progress, the
ordinary execution limits bound the wait
([`Bruh.Loop.Deadlock.cross_session_ask_cycle_deadlocks`](../../proofs/Bruh/Loop/Deadlock.lean),
[`Bruh.Loop.Deadlock.no_deadlock_with_deadlines`](../../proofs/Bruh/Loop/Deadlock.lean)):

- Without an explicit script `timeout_ms`, a still-running foreground script
  is [handed off](scheduling.md#foreground-background-and-wait-deadlines)
  after 120 s unless its wall-time limit expires first. Handoff releases that
  call's foreground wait, not the script's own wait. Once other foreground
  calls in the step settle or hand off, the turn can consume the peer's request
  at the next safe boundary and settle it normally when the turn ends.
- With `timeout_ms` on the script call, the shorter of that timeout and the
  script's wall-time limit bounds the script's execution.
- A background script does not hold a turn unless the agent separately blocks
  on collecting it. The script's wall-time limit (24 h by default) bounds the
  script's wait even if a blocking collection has no timeout of its own. A
  bounded collection can release the turn earlier without stopping the script.

The same limits apply to longer cycles. Finish the turn that consumed the
peer's request before blocking on a reciprocal request; sending a note does
not settle the inbound request. To queue a reciprocal request without waiting,
use `sessions.send` with `request: true` and save its request ID for
`sessions.wait`. Do not block on that wait while your turn still owes the
peer an answer. You can also wait in a background script without blocking on
its collection.

## Initial supported ownership

This implementation grants native send/wait authority to session roots, not
subagents. Targets are live roots with saved/deferred journals inside the configured
session directory. Persistent plain/interactive CLI roots, their independent root
forks and daemon/web roots register owners; in-process root resume republishes the
new identity. Finite one-shot prompt invocations, `--no-session` and journals outside that
directory are not advertised as online. Unsupported owners are refused, not
silently treated as another root. Conversations or sessions whose journal
identity is unsupported for messaging (for example, resumed stems that are not
valid messaging identifiers) still open without session messaging: no owner is
registered and no native messaging grant is installed. Child hosts do not inherit a root's sender
identity or gain messaging merely because they can read the catalog.

Web/daemon options resolve a relative session directory once at construction,
against the process working directory, not the session's configured cwd. Journals,
catalogs and messaging use that same absolute path; the directory need not exist
yet. Session identities on disk and on the wire require UTF-8 journal paths.
Web/daemon options reject a non-UTF-8 directory, or one whose nearest existing
ancestor resolves through a symlink to a non-UTF-8 path, before creating journals or opening
conversations. Standalone roots with non-UTF-8 journal identities are unsupported
by messaging and are not advertised; lossy path spellings never establish scope.

Scope and absolute-target checks resolve the journal's parent directory against
the canonical configured sessions directory, including before a deferred journal
exists. Symlinked home/session-directory aliases are supported; journal-file
symlinks and paths resolving outside that directory are refused. Routing
normalization never rewrites the inbox identity, source capability, or receipt:
those retain the exact captured owner, generation and session path for fencing.

A root owner holds one explicit messaging scope across supported in-process
session switches. Fresh invocation snapshots capture the current sender under
that still-live scope; already captured invocations retain their exact sender
generation. Scope revocation or owner drop removes messaging from subsequent
snapshots and prevents new authorizations through its bearer capabilities on the source endpoint too.
Unsupported generations have no grant. A supported scope may await endpoint
publication before admission, but never refresh or replay an in-flight message.

## Delivery transport, persistence and ownership

The application adapter owns owner discovery, Unix transport and durable receipt/outcome storage. It reuses the existing daemon socket/service machinery with explicit session-message operations, not the web `Send` operation whose semantics are human input and browser activity. Core and script do not depend on the web frontend.

Standalone terminal owners register a small messaging-only endpoint over their existing inbox. Daemon-owned conversations register the same recipient capability. Registration follows the real session identity across in-process resume/fork lifecycle; old handles are fenced and a replacement identity becomes discoverable. Transient replacement-registration failures are retried with bounded backoff until registration succeeds or ownership ends; retries revalidate the current identity and never revive revoked or unsupported generations. Initial messaging setup or first-registration failures are not retried; the host logs or notifies that session messaging is unavailable and opens the session or conversation without messaging. Registration cannot create another journal writer. Fork frontends must use the same lifecycle hooks or explicitly report unsupported messaging rather than advertise a dead endpoint.

Durable discovery, grants and ledger files live under the authorized session directory's `.messaging/` directory. Ephemeral owner sockets instead use `/tmp/bruh-session-messaging-<effective-uid>/<random-uuid>.sock`, so a long home or session directory cannot exceed the Unix socket address limit. The shared per-UID socket directory is checked/restricted to `0700`, rejects symlinks and foreign ownership, and may remain empty after owners exit; each owner removes its own random socket on shutdown, and on registration sweeps only other same-UID `.sock` files in that directory older than 5 seconds that return `ConnectionRefused` on a nonblocking connect probe. Sockets are `0600` and retain the existing peer-UID checks on both ends.

Endpoints and discovery/ledger files are owner-only. Preserve the existing Unix peer-UID authorization. Session-origin provenance must be validated by an owner-bound capability; arbitrary RPC fields are not proof that a caller represents another session. Do not expose these control operations on unauthenticated HTTP or broaden the browser's filesystem/catalog authority as a side effect.

Native sends first obtain a one-message authorization from the issuing source endpoint. The authorization binds the request ID, exact recipient incarnation, kind and complete body to the frozen source. Its synchronous construction is serialized with scope revocation and the sender's generation replacement; no filesystem operation or await occurs under those guards. Revocation that wins prevents authorization. Authorization that wins permits only that immutable in-flight message to finish delivery after source teardown; it does not grant continuing reply-read authority or guarantee enqueue. A failed or lost authorization response is not retried or refreshed. The recipient verifies the complete returned binding and uses that exact authorized envelope, never a newly resolved source or caller-reconstructed body. This works across separate source and recipient processes without holding a distributed lease during delivery.

The adapter durably records admission intent/envelope and recipient identity before enqueue, then durably records the queued receipt before returning success. A [schedule](project-schedules.md)'s run in a conversation the daemon itself hosts does not pass through the adapter: the scheduler admits its request through the recipient handle directly and awaits the outcome in process, with no ledger record, so no later wait can reconnect to it. Request IDs are client-generated for uncertain-result lookup and idempotency. A repeated ID with identical immutable contents returns the existing receipt/outcome; a repeated ID with different contents is refused. Persist terminal outcomes before waking successful waiters. For a note, the adapter can derive `completed` from the existing durable acceptance record without writing a second fact; a stored terminal outcome takes precedence. During the core settlement critical section, transport observers only hand off
ordered facts to the recipient owner’s ledger writer. The writer takes ledger
locks and synchronizes storage outside the core settlement lock. It preserves
acceptance-before-outcome order and makes a write failure sticky before notifying
waiters. Revocation fences further admission in core, then normal owner teardown
drains the handed-off facts before removing the endpoint and its receipt-read
authority. An abrupt owner loss still uses the recovery barrier below; a fact
that did not reach durable storage is not a successful outcome.

A renamed, readable record is not proof that its directory sync succeeded. While the matching recipient owner is live, waits consult that owner's storage status rather than returning a locally visible outcome. An explicit duplicate send may contact that owner to validate the existing receipt; it never enqueues the message again. Ledger reads, observer writes and storage-error publication are serialized per request, including owner-close recovery and duplicate receipt returns. A storage failure remains sticky for that owner; later observer writes cannot conceal a failed acceptance or outcome write. Record that failure in the ledger where storage permits, without claiming that failed storage can always preserve its own error marker. A marked record cannot yield a successful receipt or reply.

When no matching live owner remains, recovery synchronizes the surviving ledger file and its parent directory under the same per-request lock before preserving a visible terminal result. A failed recovery barrier returns uncertainty, not a successful reply. If a storage failure prevented its marker from surviving owner loss, a successful recovery barrier establishes durability now; it does not assert that the earlier write succeeded. Recovery never replays the message.

Messaging records have the same 8 MiB serialized JSON limit on read and write; an oversized write is refused before replacing an existing readable record. Before enqueue, the adapter reserves space for acceptance and outcome metadata using the actual identities and receipts, maximum-width counters, and worst-case JSON escaping. Transport input is limited to 1 MiB. Persisted outcome text is limited to 256 KiB including an explicit `[session reply truncated to 256 KiB]` marker when shortened, cutting only at a UTF-8 boundary. This bounds the durable reply, not the recipient's full journal or terminal status; active and reconnecting waiters read the same durable outcome. A maximum escaped input uses at most 6 MiB, the bounded outcome at most 1.5 MiB, with the remaining space checked against the actual metadata before admission.

Native script operations apply tighter interface limits: `sessions.send` and `sessions.ask` accept at most 65,536 Unicode characters in `message`. `sessions.ask` and `sessions.wait` return at most 8 KiB of UTF-8 reply text, cutting at a character boundary without appending a marker and setting `truncated: true` when shortened. This extra truncation keeps the script JSON response within its 64 KiB bound; it does not change the stored outcome. CLI waits can read the full durable reply.

Source lookup, one-message authorization and recipient admission RPCs each have a 30-second deadline covering connection establishment and the complete response. A connectable but stalled owner cannot suspend a send indefinitely. Timeout reports failure or uncertainty under the existing request ID, without retrying, refreshing source authority or canceling recipient work. Once recipient admission has started, its external credential remains available for reconnecting even if the deadline expires. These deadlines do not limit the correlated reply wait itself.

A crash between durable admission and enqueue/commit can be uncertain. Do not promise exactly-once execution across that gap or replay the envelope automatically. Owner loss converts unresolved receipts into an explicit interrupted/uncertain outcome while preserving any known durable final result. Reconnecting waiters can read the result after the original connection or owner is gone. Recovery never requires opening the recipient journal for writing behind its live owner.

Directory entries are routing hints, not liveness proof. Validate the owner/incarnation on connection and before effects; stale entries and delayed callbacks cannot mutate a new owner or silently route to a different session. Cleanup and fencing must not delete a live or concurrently binding incarnation's socket, registration, or receipt state. Waiting uses notifications/bounded reads, not a model-driven polling loop.

Already-running older standalone binaries do not acquire an endpoint when a new binary is installed. They remain unsupported until explicitly restarted/resumed through the new owner implementation. Installation must not forcibly stop them or manufacture a second writer.

## Verification

Offline scripted-provider, core and local Unix-socket tests cover:

- note/request distinction, non-human provenance and no command execution;
- idle wakeup, mid-turn delivery, no reply from unrelated turns, final-only answer correlation, multiple requests and no reply loops;
- stop/failure/unread discard, compaction, session generation replacement and source revocation;
- waiter drop/timeout without recipient cancellation, foreground queueing through completion, and explicit-background input responsiveness;
- durable queue receipts, identical-ID replay, conflicting-ID rejection, lost acknowledgment, owner loss and reconnecting waits without re-enqueue;
- source/receipt authority, stale discovery, socket permissions/peer UID, ambiguous/offline/self targets and no second writer;
- standalone, daemon and session-switch/fork registration lifetimes;
- CLI noninteractive/JSON output and native script schemas/grants without raw path or private-error leakage.

Tests use recorded/scripted providers and local control sockets, not real inference or external network services. Existing agent request/note semantics and journal lease tests remain unchanged unless a deliberate documented correction is needed.
