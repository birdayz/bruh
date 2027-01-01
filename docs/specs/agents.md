# Agents

A session can run several agents at once. The agent the user talks to is the
**root**; every other agent is an ordinary `Agent` with its own model, tools,
working directory, conversation and journal, kept in the session's table rather
than dropped after one answer. It is idle between turns and costs nothing then;
a message in its inbox starts a turn. The design and its alternatives are
argued in [RFC 0016](../rfcs/0016-agents.md). Agent communication is asynchronous
inbox messaging: sending never waits for a reply. Native code and scripts may
await an answer instead ([Awaiting an answer](#awaiting-an-answer), RFC 0022).
Foreground awaiting normally holds the current model step until completion; explicit
background execution does not. Input follows the [scheduling contract](scheduling.md):
a timer or eligible human input can hand off a foreground script; agent messages cannot.
Core-owned delivery diagnostics distinguish per-input state and active blockers
in the TUI and web.

Status markers: **implemented** — the code does this and there is a test.
**intended** — specified, not yet built.

## Script operations

**implemented.** Every agent with a script coordinator, the root included, has its
own nested `agents.*` operations knowing whose they are (`crates/agents`). The
standalone `agents` tool is retired. Operations:

| operation | does |
|---|---|
| `spawn` | `name` (lowercase letters, digits, `-`, `_`), optional `task`, `wait`, `provider`, `model`, `effort`, `computer`, `cwd`, `tools`. Creates the agent and queues the first request like `send`, then settles: `await agents.spawn(...)` returns the creation summary and `Request #N queued for NAME. Its final reply will arrive in your inbox.`, and the answer arrives in the inbox. It never waits for the task, so a long task cannot hold a script past its wall time. `wait: true` (with a task, in a script) instead awaits the answer, as `ask` does. This is the only creation operation; there is no `agents.create` alias. |
| `ask` | `name`, `message`. Sends a request to a descendant and resolves to its answer. |
| `send` | `to`, `message`. A request or a note, by direction (below). |
| `list` | every live agent in tree order: state, model, turns, who it is answering (and the task a held request waits for, [below](#a-request-waits-for-the-task-its-turn-waits-on)), the first line of its last reply; then names still being created and saved agents that could not be reopened, with why. |
| `models` | what agents can run on: every provider (ready, or why not), its default model, and each model's context window and effort levels, marking the caller's own; optional `provider` narrows it to one and lists all its models (otherwise 40 per provider). |
| `stop` | cancels the current turn and attached calls, or settles idle held replies as stopped. It keeps the conversation and independent background tasks. |
| `delete` | unless it fails before [committing the tombstones](#durable-agents), removes the agent and every agent below it at once, then ends them gracefully: their turns are stopped first, so none takes another step once `delete` has returned, their processes get `SIGTERM` and a grace, then `SIGKILL`, then their drivers stop ([lifecycle](lifecycle.md)); their journals stay. |

Every selectable provider is the structured pair `{type, name}`. `spawn` inputs,
`models` filters/results, manifests, journal metadata and restored agent specs
retain both components. A bare type or slash-separated string is not an API
provider reference; `type/name` is only display/CLI syntax. Two instances of the
same type remain independently selectable and inherit no other account's
credentials, metadata or availability. A missing saved instance is an error,
never permission to choose another account.

`spawn` defaults to the creator's current effective provider instance, model, effort
and working directory, or to a named provider's default model. `computer` attaches
the new agent to a computer connected in this session, including `local`, and pins
it there ([computers](computers.md#attachment)); omission inherits a creator's pinned
target, or starts the agent on `local` whatever its creator attached.
A `cwd` on the same target resolves against the creator's directory; selecting a
different target resolves it against that target's working directory (and
omission uses that directory). Remote paths are resolved lexically, never checked
against or mounted into the controller's filesystem. Local paths retain local
directory validation. A computer not connected in this session refuses creation rather than
connecting or choosing another computer.

A pinned agent's shell and file tools always use that computer and its own
resolved directory when `computer` is omitted. An explicit different computer on
those calls is refused, and the agent cannot detach or attach another computer;
changing a target is an explicit `agents.spawn` choice, not a side effect of
inventory changes or a forgotten argument. The same scope
applies to Node filesystem and child-process operations: unsupported remote
operations fail with guidance to the selected target's shell/file tools, never
run on the controller or an SSHFS path. Deactivation, replacement and removal
revoke future calls through old snapshots without changing their target.
Children inherit the pin and directory unless explicitly overridden; tool
filters and each agent's process/operation ownership still apply. The scope
routes tools, not provider credentials, controller-side skills, session storage,
or management services. Remote agents load only controller-global startup
instructions automatically, labelled as controller context; project instructions
must be read explicitly on the selected computer. A remote path is never used
for controller-side project context discovery.

Which models exist is for `models` to say, not the tool description: it is always current (a provider signed in mid-session shows up)
and costs nothing on requests that do not ask. A model that is not in the
provider's catalog is refused with the catalog in the error and a pointer to
`models`, so a model that guesses a name corrects itself on the next call (seen
live). The host offers its providers through the factory; one that offers none
refuses `models` and agents stay on their creator's. `tools` is
optional and can only narrow: left out, the agent gets all of its creator's
tools; given, it is a deliberate subset by exact name, and an agent never has a
tool its creator lacks. A name no agent could have is refused with the
available names in the error, so `Bash` for `bash` fails instead of building an
agent with no shell (seen live). Children get the root's
tools as they were when created, except MCP tools, less `tasks` and
`skills`, which every agent installs for itself, and with `sudo` removed from
`bash`: an authentication prompt for work the user did not start is the wrong
thing to answer. MCP tools are never copied: each child mounts the
host's MCP servers itself ([mcp.md](mcp.md)), so it follows a reconnect, a
revocation, tools added later and exposure changes as the root does, rather
than keeping executors of a connection that no longer exists. Stateful tools may supply a fresh executor through the
[tool inheritance hook](tools.md#exposure). In particular, every agent gets its
own [lazy browser](browser.md#the-session-outlives-the-call): startup settings
are shared, but tabs, live logins and browser state are not. An unused browser
starts no process or task and creates no profile copy. Each agent's system
prompt is the ordinary one, its own
working-directory line and context files, and a preamble naming it, its
creator, and how its messages work.

A `tools` list that leaves out `skills` removes the capability and its catalog;
name `skills` to keep them. When directly exposed, the skill catalog is one of
the largest tool descriptions sent with each request. Minimal exposure keeps
skills callable through script without advertising that catalog. Reviewers and
other narrow workers rarely load skills.

## Requests, notes and replies

**implemented.** Direction decides the kind:

- To one of the sender's **descendants**: a **request**. The target's inbox gets
  `[request #N from SENDER]` and the body; the final assistant message of the
  turn that consumes it is the answer, unless that turn ends waiting on a
  background task ([below](#a-request-waits-for-the-task-its-turn-waits-on)). Outside
  a held-work release, a blank final answers `(no reply)`; earlier commentary in
  the answering turn is never promoted to the answer.
  For a new request, the answer is the last final message the turn gave after
  reading it: a later step in which the model answers a note or a reply with
  silence does not erase it
  ([`Bruh.Loop.Reply.answer_is_final`](../../proofs/Bruh/Loop/Reply.lean)).
  A request held for a task or carried across a restart is already served from
  the start of the turn. A reply joining after its final does not erase it
  ([`Bruh.Loop.Reply.watcher_inherited_answer_is_answer`](../../proofs/Bruh/Loop/Reply.lean)).
  Request numbers are unique within a
  session and continue past every restored journal's highest.
- To **anyone else** — the creator, a sibling, the root: a **note**,
  `[note from SENDER]`. Nothing comes back.

Requests point down the tree, but sending does not wait for a recipient's turn.
`spawn` starts work immediately and settles once the request is queued; only `wait: true` or `ask` waits for an answer.
`send` returns a queue acknowledgement immediately. A child can ask its parent
for clarification while working. A parent that sends without awaiting and goes
idle, or explicitly backgrounds an awaiting script, can receive and answer
without first waiting for the child to finish. A foreground await instead keeps
that clarification queued until the script settles. The messages are user-role items
with `origin: agent`, never human input: they start no human turn, and tool gates
and compaction look past them for the human's request. If a child's base history
has no human input, compaction preserves its latest non-checkpoint user-role
input instead, allowing agent-only conversations to checkpoint long tool loops.

Local `send` and `ask` serialize preparation and enqueue per target inbox. A
durable put prepares the message without holding the agents table or waking the
recipient. Admission rechecks the sender and target incarnations and pause state
under the table lock, then publishes the input and its request obligation
together. Stop cutoffs use admitted requests, not numbers reserved by puts still
in flight. A refused admission withdraws its prepared durable copy outside the
table; if that cleanup fails, the caller gets an uncertain admission error, not
a definitive refusal, because reopening may recover the copy. A target handoff
that may have exposed a prepared file to a fresh executor is also uncertain,
even when unlink succeeds. Within one inbox, restore and rollback exclude each
other so a stale directory snapshot cannot publish a cancelled preparation. If
final admission succeeds, an earlier put failure retains best-effort queue semantics.

Delivery uses the target's inbox ([input](input.md)): at its next safe step
boundary if running, as a new turn if idle. Queue acceptance is not model
delivery; acknowledgements say queued. Foreground tools and blocking collection
postpone that boundary until they settle, regardless of incoming notes, requests
or replies. Every call in the current response receives one committed result
before queued input enters the next provider request; explicit
background receipts count as results. See [scheduling](scheduling.md).
Agent sends themselves never establish a wait. At turn end the child drains the
turn's buffered events before routing the answer. It must not wait for detached
work to finish or for that work to drop a clone of the turn's event sender.

A message that arrives while its target is mid-turn joins that turn. The turn's
final message is delivered as `[reply from NAME to #N]` once per requester
and outcome. A [held-work release](#a-request-waits-for-the-task-its-turn-waits-on)
can give held and fresh requests from one requester different outcomes. The
header names that requester's requests it answers, in order
(`[reply from NAME to #3, #4]`), so a reader can link it to what was asked. A
reply that answers no request of the receiver's (a descendant's result passed
uphill, below) is headed `[reply from NAME]`.
It enters the requester's inbox directly with agent origin. Replies are not
requests and are never automatically answered back to the replying child. If a
turn consumes a descendant's reply after its original request was already answered,
its final goes to its creator when there are no current requesters. Only a final
written after the turn consumed its first descendant reply is eligible to go
uphill; silence to another reply that joins later does not erase it. This lets
nested agents delegate, go idle, and report the eventual result upward without
a polling turn or an explicit forwarding send. Ordinary notes or human messages
cannot create a forward, but their turn can release one already held
([below](#a-request-waits-for-the-task-its-turn-waits-on)). Routing moves up the tree.

Within a live executor, every accepted request gets exactly one reply, and a request that has been
answered never runs. A failed turn answers every request the agent holds,
subject to the durable discard and transfer rules below. A
Stop answers requests already owed when the driver published the turn as
Running, plus later requests the turn accepted. If Stop precedes publication,
the cutoff is the Stop signal instead. Unread requests after the cutoff stay
queued for the next turn; unread requests answered as stopped or failed are
withdrawn. See [held replies](#a-request-waits-for-the-task-its-turn-waits-on)
for a Stop during successful settlement. The answer carries the turn's
last assistant message, if it said anything, so partial work is not lost. Notes
and human input stay queued. Deleting an agent refuses everything queued for it. Requests to a paused
agent must report the pause immediately rather than promise an eventual answer. Consumed
request identities are tracked from committed input events independently of
compacted history. Old-generation replies cannot enter a replacement conversation.
A child's `agents` tool acts only while that agent is live: once it is deleted
or its session replaced, every action through it is refused, even if a new agent
has taken the same name. The check and the action share one critical section.

**Proved** for one agent’s requests within one process lifetime, assuming
successful discard fences, rejection transfers and deletion settlement,
excluding core drops of unaccepted requests, provisional script observations
and their inbox fallback: a request is answered at most once and in one place,
an inbox reply to its requester or its `Answer`
([`Bruh.Loop.Requests.at_most_once`](../../proofs/Bruh/Loop/Requests.lean));
at every moment it is still owed, answered, resolved in its `Answer`, or dropped
because its requester has no inbox any more or the session ended
([`Bruh.Loop.Requests.never_silently_lost`](../../proofs/Bruh/Loop/Requests.lean));
an answered request never runs
([`Bruh.Loop.Requests.answered_never_runs`](../../proofs/Bruh/Loop/Requests.lean));
a failed turn, a pause and a deletion answer everything the agent holds and
leave no `Answer` waiting
([`Bruh.Loop.Requests.failure_answers_everything`](../../proofs/Bruh/Loop/Requests.lean),
[`Bruh.Loop.Requests.dead_slot_resolved`](../../proofs/Bruh/Loop/Requests.lean));
an interrupted execution answers the requests it accepted even past the Stop
cutoff; both that Stop and the idle driver's Stop keep later unread requests
queued ([`Bruh.Loop.Requests.stop_answers_consumed`](../../proofs/Bruh/Loop/Requests.lean),
[`Bruh.Loop.Requests.stop_unread`](../../proofs/Bruh/Loop/Requests.lean),
[`Bruh.Loop.Requests.idle_stop_preserves_later_request`](../../proofs/Bruh/Loop/Requests.lean));
and an owed request is held for a task, carried by a continued turn, still
queued, or being served by the running turn
([`Bruh.Loop.Requests.owed_request_reachable`](../../proofs/Bruh/Loop/Requests.lean)).
The model is the agent's slot in the table, each step one critical section of
the table's lock. It counts admissions to that slot, not global request numbers.
A send enters the model at enqueue, not reservation: per-inbox serialization
keeps later sends from overtaking it. Gaps from other slots or failed sends
therefore do not affect the Stop comparison. The proof does not cover recovery
of an uncertain admission. It hides message text and what a turn does.
If plugin preflight refuses a
durable request in the current conversation, commit its exact input identity
and rejection before removing it. The requester is owed the rejection, not the
turn’s final. The slot proof excludes this path and requests parked after a
failed fence. Its stranding counterexample concerns a discard that never informs
the slot, such as a plugin refusal without a stored request
([`Bruh.Loop.Requests.discarded_request_is_stranded`](../../proofs/Bruh/Loop/Requests.lean)).
Across a restart, see
[Durable agents](#durable-agents).

### A request waits for the task its turn waits on

**implemented.** Ending a turn is how a child answers, so a turn that ends to
wait for its own background work must not answer with its waiting message
(seen live: "I'll wait for the completion notice." answered a request while the
work sat unfinished, and the real result, in a later turn with no requester,
reached nobody).

A background task is **waited on** when a collect of it came back not ready
(`ready: false`: still pending, or a foreground handoff) and nothing has
collected it since, whoever collected: the turn itself, or a script of the
agent's that runs in the background. It is
**outstanding** while it runs, and after it ends until its completion notice is
delivered. A turn that ends normally while a task it waits on is outstanding
keeps the requests it served **held** for that task. The task's completion notice wakes the agent,
and the turn it starts
serves the same held requests, with the same requesters and reply header. The
answer normally uses the final message of the first turn that ends without a
waited-on task outstanding, subject to the quiet release below. A turn may
wait on further tasks the same way.

Only an attempted collect counts, not a task merely started in the turn: a
service (`bash.bg` dev server, a watcher) started while serving a request must
not hold it forever. A turn that starts with neither a held request nor a held forward forgets
earlier waits, so an unrelated collect does not hold a later reply.
Cancelling the task ends the wait (a cancelled task is not outstanding), and an
agent whose task table is gone was deleted, which answers anyway. Cancellation
outside a turn wakes the agent to release held work.
The task model takes the waited bit at cancellation as input: a successful
cancel with that bit set owes a marker after unlocking, not a result notice
([`Bruh.Lifecycle.Tasks.cancellation_wake`](../../proofs/Bruh/Lifecycle/TasksResults.lean),
[`Bruh.Lifecycle.Tasks.cancellation_marker_is_stale`](../../proofs/Bruh/Lifecycle/TasksResults.lean)).
A completion already queued for a task a background script collects still
wakes the agent. A quiet release uses the saved eligible final if it is still in
memory; a restore keeps the wait but not this fallback text. Only requests covered by that eligible final use it. A request that joins a
silent re-hold never inherits the saved answer to an older request.

**Proved** for a single successful settlement: an eligible final for an inherited
request takes precedence over saved text, and a quiet re-hold does not extend
that text to another request
([`Bruh.Loop.Settlement.inherited_release`](../../proofs/Bruh/Loop/Settlement.lean),
[`Bruh.Loop.Settlement.joined_not_covered`](../../proofs/Bruh/Loop/Settlement.lean)).

The hold covers a result passed uphill too. A turn that would pass a
descendant's reply on to its creator (it answers no request) and ends waiting
on a task it waits on sends nothing and holds the forward with what it said.
While the task remains outstanding, unrelated turns do not replace that text.
A successful turn that ends without such a wait sends its own final to the
creator, or the held text if it says nothing (the task was cancelled, or a
script collected it). A failed or stopped turn sends the failure/stop reason
instead. Pause or deletion also settles the held forward for a surviving
creator. Explicit stop or dropping armed ownership also settles an idle held
forward without cancelling its independent task. If the creator already gets the same outcome as a request
answer, it does not get a duplicate forward. A non-paused held forward counts
as pending work for one-shot or EOF draining. The forward lives only in memory.

Held requests are pending like any other and are answered at once by a stop
(`NAME was stopped` with the held turn's last assistant message), a failure (as
above), a deletion (`NAME was deleted`) or a pause (`NAME paused after …`).
If Stop arrives after successful execution but before settlement of work held
from this or an earlier turn, it stops those held replies but leaves unread
requests queued for the next turn.

**Proved** for the release decision, not transport: late Stop preserves the
unread queue. When no task is outstanding it stops old holds but lets newly
served requests succeed; otherwise it stops the new holds too. An idle Stop of
just a forward leaves no permit for the next turn. A quiet release does not
forward the same text twice to the creator. On a quiet interrupted turn, a bare
numbered Stop answer does not suppress a different saved diagnostic
([`Bruh.Loop.Settlement.late_stop_keeps_unread`](../../proofs/Bruh/Loop/Settlement.lean),
[`Bruh.Loop.Settlement.late_stop_releasing`](../../proofs/Bruh/Loop/Settlement.lean),
[`Bruh.Loop.Settlement.late_stop_waiting`](../../proofs/Bruh/Loop/Settlement.lean),
[`Bruh.Loop.Settlement.idle_forward_only`](../../proofs/Bruh/Loop/Settlement.lean),
[`Bruh.Loop.Settlement.quiet_forward_not_duplicated`](../../proofs/Bruh/Loop/Settlement.lean),
[`Bruh.Loop.Settlement.bare_stop_keeps_forward`](../../proofs/Bruh/Loop/Settlement.lean)).

A request, reply or note arriving while requests are held starts a turn as it
would for an idle agent; that turn serves the held requests too, and holds
them all again if the task is still outstanding when it ends. Replies group by
requester and outcome as above.

`list` says `waiting on task <future_id> for request #N`, and the terminal's
agents panel and the web's agents pane show the same, so a parent sees what
the child waits for and can stop it. In an agent holding requests, the
background receipt and a not-ready collect say what ending the turn means
([core tools](core-tools.md#completion-delivery)); the root keeps the ordinary
wording.

Tests cover the live scenario (a pending collect, a filler final, no reply,
the notice's turn answering once under the original header), a background task
never collected not holding a request, stop of a held agent answering once and
its wait not holding a later request, a
second request joining held ones, and a restart keeping a held request.

The table is owned by the frontend's `Agents` handle, not by the drivers and
tools that reference it: when the last owning handle drops, every agent is
stopped and dropped with its operations and processes, and `Agents::shutdown`
does the same gracefully and admits no new agent ([lifecycle](lifecycle.md)).

## Messages a script sent

**implemented.** What a script's `agents.send` and `agents.ask` sent is a fact of
its call, as a commit is (core-tools.md § Presentation): a `MessageSent` effect
carried on the nested call's result and kept in the execution's presentation
(`CodeExecution.messages`, in the audit's call order, at most 16, the rest counted
in `messages_omitted`). Each names its receiver (the agent), its kind (request or
note, as delivery decided), the request number, the body (at most 8 KiB, with its
full size) and whether the call awaited the answer. An awaited request also says
what came back if the script took it before it ended: the answer (at most 8 KiB,
with its full size) or the reason there is none. The execution watches the
handoff ticket of each request it keeps, remembers its outcome (bounded) when the
script takes it, and reads it when it finishes; the ticket is not part of the
message. A failure cut short ends saying how much is missing. An answer the
script did not take goes to the inbox as a reply, and the request shows as
queued. An answer taken before failure, timeout or cancellation also goes to
the inbox; the captured outcome can still appear in the execution's card.
`agents.spawn` keeps its own card ([web](web.md#agents)), which a reply
to its task links to. `sessions.send` and `sessions.ask` report the
same effect through the host ([session messaging](session-messaging.md#what-a-call-sent)).

## Other sessions

A different session is not an agent-tree descendant. Cross-session messaging uses
an explicit [session-messaging grant](session-messaging.md), with the same inbox,
agent-origin input, safe delivery boundaries and final-only request answers.
Ordinary `sessions.send` sends a note; `sessions.ask` or an explicit request opts
into a correlated answer. This does not broaden `agents.ask`, assign ancestry,
turn replies into requests or impersonate human input.

## Failure diagnostics

**implemented.** Runtime-generated failure replies and model-facing `last_problem`
use core's model-safe error summary, not private connection/response reports.
A failed child does not automatically send raw diagnostic bodies to its parent
or requester, including when human UI/retry notices show those details. Private
auxiliary diagnostic records may retain full reports for human inspection. Typed
cause/accounting information survives context wrapping; presentation is not a
string-prefix redaction scheme. See [provider.md](provider.md#human-diagnostics-and-model-safe-failures)
for the typed summary/report boundary. Explicit user-authorized reading of a log
as source material remains allowed.

## Idle and reply delivery

The `agents` namespace has no `background`, `timeout_ms`, `future_id`, `collect`,
or reply-observer cancellation. The `tasks` tool manages background tool work,
not agents. `stop` cancels a child's turn or settles its idle held replies;
`delete` removes it. The one
exception to inbox delivery is an answer something holds an `Answer` for
([below](#awaiting-an-answer)); everything else in this section is unchanged by it.

After sending work, the root can finish its turn and go idle. The child's reply
queues an ordinary agent-origin inbox message, waking the idle root's loop. If
the root is running, it accepts the reply at the next safe boundary instead.
There is no separate task-completed event or notification to collect, and no
requirement to poll, sleep, or keep a model turn alive until a child finishes.
The same contract applies to nested agents and to every frontend. One-shot CLI
runs and piped-stdin EOF drain accepted agent work and resulting root inbox turns
before exiting. Neither waits for unfinished root background tool work. The
root should collect any results it needs before its final answer; remaining
work stops at exit ([lifecycle](lifecycle.md#what-each-frontend-guarantees)).
Idle child agents alone do not keep those runs alive; explicit quit/cancellation
remains an exit, not an instruction to await replies.

Replies and notes ask for no answer ([input](input.md#answers)). A parent may
say nothing in response to one, for instance while other replies are still due;
that turn ends quietly and a one-shot run keeps draining. Silence adds no new
forward and keeps the agent's last reply, but can release a saved forward or
answer a previously held request with saved text
([held work](#a-request-waits-for-the-task-its-turn-waits-on)). A fresh request
still needs an answer: a child that answers one with nothing sends `(no reply)`.

Tests cover idle-root wakeup, clarification exchanges, multiple follow-ups
producing one final reply per recipient, failure/stop/deletion, stale-generation
rejection, and presentation of a single named reply rather than duplicate task
completion payloads.

## Awaiting an answer

**implemented.** `crates/agents` offers the await as a Rust API; its doc comments
(`Answer`, `Agents::ask`, `Agents::create_with_task`, `Owned`) are the contract.
The script SDK ([scripting](scripting.md#awaiting-agents)) and native tools such as
review are built on it. `agents.spawn({..., wait: true})` and `agents.ask(...)` use this
answer contract; an unobserved waiting spawn releases its answer to the inbox.

- `ask(from, to, message)` sends a request to one of `from`'s descendants, as
  `send` does, and returns an `Answer`: a future for the same text an inbox
  reply would carry, including the [held-work fallback](#a-request-waits-for-the-task-its-turn-waits-on). `create_with_task` creates the agent and asks
  it its first request in one step. A note has no answer, so `ask` refuses a
  recipient that is not a descendant; a paused recipient is refused as `send`
  refuses it.
- **Live delivery.** A native take or a successful script keeps its answer
  instead of queuing an inbox reply. A script's observation is provisional
  until the whole execution succeeds, including work after its module settles. While its `Answer` is held and unresolved, the answer resolves it and is
  not queued to the requester's inbox. Dropping an unresolved `Answer` releases
  it: an answer that arrives afterwards — or arrived but was never taken — enters
  the requester's inbox as an ordinary `[reply from NAME to #N]`, as if nothing had
  awaited it. Arrival and release are serialized on the answer, so there is no
  window in which an answer reaches both places or neither. Unawaited requests
  with the same requester and outcome are grouped into one ordinary inbox reply.
  Durable rejections are staged separately under each request’s key.
  This is live routing, not [durable acceptance](#durable-agents). A release
  concurrent with a successful stage can enqueue that keyed reply separately.
- **Provisional script take.** Failure, timeout or cancellation does not make
  a script's take final, even if its logs, error or presentation show the answer.
  The answer goes to the same live requester's inbox as if its `Answer` had been released,
  never to another incarnation with that name. The request proof models taking
  as final, not provisional script takes or this fallback. This does not change
  the durable reply acknowledgement ([Durable agents](#durable-agents)).
- **Failure rejects.** A failed turn, a Stop covering the request as described
  above, a deletion of the agent
  or one above it, a pause, or the end of the session resolves the `Answer` to an
  error whose reason is what the inbox reply would have said, partial work
  included (`lead was stopped`, `lead failed: …`, `lead was deleted`).
- **Parked waiter exception.** After a failed discard fence or a failed transfer
  of a durable rejection, retiring the parked waiter rejects the local `Answer`
  for recovery on reopen. When suspension closes the table, it marks pending
  waiters of journalled agents for local-only retirement under the same lock
  that removes their slots, even before a committed discard is settled. If
  deletion took a slot first, suspension does not mark its waiters. Deletion
  itself retires the waiter locally if it cannot confirm the tombstone sync
  or transfer the saved reply. A local retirement error is not a reply. Neither
  dropping the `Answer` nor losing a provisional script take routes it to the inbox.
- **Ownership.** `Owned` (from `create_with_task`, or `own` for an agent created
  otherwise) holds one incarnation of an agent for its creator: dropping it stops
  that agent's current turn or settles its idle held replies as stopped;
  `release` lets the agent go. It never deletes. The agents limits apply
  unchanged.
- **Acting as an agent.** `Agents::caller(name)` is that agent's authority as calls —
  create, create with a task, ask, delete, its model selection, an agent's spend — refused
  once that incarnation is gone, exactly like its `agents` tool. Native tools that act as
  an agent (review) are given per agent through `Agents::add_agent_tools`: registered
  nested beside its `agents` tool when its catalog has a coordinator, built from its own
  `Caller`, never copied from its creator.
- **Foreground and background.** Awaiting from a foreground script or tool holds
  the current model step until completion or handoff; a child's note reaches the creator's inbox but remains
  queued until the response's calls settle. An explicitly backgrounded script or
  tool holds no turn, allowing the creator to handle clarification while it
  awaits the child. Sending without awaiting and going idle also permits that
  handshake ([scripting](scripting.md#awaiting-agents)).

**Proved:** an agent awaits only agents below it, so the agents that wait for
each other never form a cycle, every chain of waits ends at an agent that awaits
nobody, and the waits end within a bounded number of steps
([`Bruh.Loop.Deadlock.no_deadlock`](../../proofs/Bruh/Loop/Deadlock.lean),
[`Bruh.Loop.Deadlock.waits_end`](../../proofs/Bruh/Loop/Deadlock.lean),
[`Bruh.Loop.Deadlock.run_bounded`](../../proofs/Bruh/Loop/Deadlock.lean)).
The model is the tree and who awaits whom. A hold leaves that graph unchanged;
release counts as finishing once no child blocks the agent
([`Bruh.Loop.Deadlock.hold_or_finish`](../../proofs/Bruh/Loop/Deadlock.lean)).
The bound counts graph transitions, not elapsed time or repeated holds. It
assumes finitely many requests, that turns awaiting no agent can end, and that
any task holding a reply eventually settles and the agent wakes to release it.
It does not prove that wakeup or a bound on the task itself.

Tests cover an answer resolving its `Answer` and never the inbox, a released
`Answer` (before and after arrival) delivering to the inbox once, unawaited
requests in the same turn, stop/failure/deletion/session end rejecting, and
`Owned` stopping a turn on drop but not after `release`.

## Limits

**implemented.** By default, at most 50 live child agents per session, excluding
the root. Idle agents count too. `agents.max_live` in
[`config.yaml`](config.md#agents) sets a positive integer limit and applies to
subsequent creation without restarting. Raising it permits more agents;
lowering it preserves existing and restored agents, but blocks new ones until
the live count is below the limit.

Depth is 2 (the root's children may create agents, theirs may not). There is no
budget of turns: an agent runs whenever its inbox has input and goes idle after
its final message, however long it has been since the user last spoke. A message
from its creator, a descendant's reply or any other agent's note wakes it again.
`stop` and `delete` end runaway work.

An agent pauses instead of running only when running again could only repeat a
failure: its session cannot accept input (a failed repair or poisoned journal),
or a turn failed before reading any of its queued input. It never retries in a
loop. A paused agent refuses its pending requests with a reply to each requester,
withdrawing them from its queue; its creator gets a runtime message if not
already notified by that reply. It runs again when the user next submits input; a
poisoned journal stays paused until the session is reopened. All limits are
reported as tool errors a model can read.

## Persistence

**implemented.** An agent's journal is created with it at
`~/.bruh/sessions/agents/<root journal stem>/<name>-<created>.jsonl`, outside
the directory any session catalog lists, and written like any session's. Beside
the journals, `agents.json` lists every agent the root has had — provider,
model, effort, optional pinned computer, working directory, tools, parent,
journal, and whether it was deleted — replaced atomically on every create,
delete and successful model or effort selection unless the existing manifest on
disk was unreadable. If `agents.json` exists but cannot be read or parsed on
restore, that error is returned in `restore`'s failure list (surfaced as a
startup notice in the CLI and logged to `stderr` in web) and the manifest is
marked unreadable for the rest of that session attachment: `agents.json` is
preserved and never rewritten (including on create, delete, selection changes,
reattach, or close). Agents can still be created, deleted, and updated in
memory during that window, but those changes (including newly created agents)
are not persisted to `agents.json`; each refused save — like any write
failure — emits `Event::Error` on the agents event stream (`Agents::events()`,
which web surfaces as an error notice). The live agent's effective inbox settings are authoritative for
its provider, model and effort: entries, delegation defaults and manifest saves
project that one selection, rather than retaining creation-time settings or
applying a possibly stale turn-event payload. Queued or failed selections do not
change it. An event from a deleted incarnation or an older session cannot rewrite
the current manifest. Reattaching or closing the table flushes its current
selection before retiring the live agents (unless the manifest is unreadable).

A command an agent's tools start finds that agent's own journal in
`BRUH_SESSION` ([bash](core-tools.md#bash)): a created agent's names its file
beside `agents.json`, the root's names the root journal, whose agents directory
is `agents/<root journal stem>/` next to it. That is how a tool reports what a
tree of agents has used without being told where the session lives.

Each persisted child session has a distinct [scratchpad](scratchpad.md); reusing
a display name does not reuse an earlier incarnation's root. Actor deletion does
not remove its scratch files. Agents share explicit paths, not implicit ownership,
and same-user agents are not filesystem-isolated.

Starting or resuming a session (including an in-process session-picker resume)
attaches the agents table to that root's journal and reopens every live agent
from its journal, parents first, continuing any turn it was in the middle of
([durable execution](#durable-agents)), using the exact provider instance,
model, effort, pinned computer and directory saved in its manifest, with its usage
replayed and its last reply and message count recovered. Last-reply recovery uses
the durable main-response records, not compacted conversation text: a response
ends at its usage record, and any response containing tool calls is ineligible.
The effective provider and model classify its final assistant messages; the last
classified message in a response wins, including a blank one. A response with no
classified final, or with a blank final, leaves the preceding nonblank reply
intact. Unfinished record tails and compaction replacements do not supply replies.
This recovers committed response text, not an unrecorded whole-turn success or
failure outcome; live request completion and failure handling remain turn-based.
Creation-time journal headers and current startup
defaults do not override that effective saved selection. An unavailable saved
instance or computer is reported without replacing it or dropping its spec from
the manifest.

An agent that could not be reopened keeps its name. `list` shows it with the
reason, `stop` of it succeeds (it has no turn), `delete` removes it, and `spawn`
of its name is refused with that reason. `send` and `ask` to it first retry
reopening it (a computer that was down may be back) and queue the message once
it reopens, or fail with why it still cannot.

One table decides whether a name exists, for every operation. A name is
reserved from the moment `spawn` admits it until its agent is installed or the
build fails or is abandoned; meanwhile `spawn`, `send`, `stop` and `delete` of
it report that it is still being created, and `list` shows it.

**Proved:** once deletion reaches slot removal, neither the agent nor any
agent below it is in the table
([`Bruh.Lifecycle.Tree.delete_removes_subtree`](../../proofs/Bruh/Lifecycle/Tree.lean));
a closed table holds no agent and admits none
([`Bruh.Lifecycle.Tree.closed_table_is_empty`](../../proofs/Bruh/Lifecycle/Tree.lean));
a creation started before a session switch cannot install after it
([`Bruh.Lifecycle.Tree.stale_build_cannot_install`](../../proofs/Bruh/Lifecycle/Tree.lean));
and a creation whose creator was retired never installs, even after another
agent took the creator's name
([`Bruh.Lifecycle.Tree.dead_creator_cannot_install`](../../proofs/Bruh/Lifecycle/Tree.lean)).
The model records each agent's chain of ancestors where the code walks
parent names, which
[`Bruh.Lifecycle.Tree.tree_is_closed`](../../proofs/Bruh/Lifecycle/Tree.lean)
justifies; what an agent runs is not in it.

An [attached terminal's session picker](daemon.md#the-attached-terminal) joins an
already hosted root without reopening its agents. Switching away leaves that
root's agents, queued input and running work unchanged; selecting the current
session is a no-op.

Old manifests without `computer` remain unpinned and keep their local behavior.
A pin is reauthorized on resume: the agent reopens once its computer is connected
in the session again. A saved pin never connects a target by itself or permits
fallback to another target.
A session with no journal (`--no-session`) runs agents in memory only.

### Durable agents

**implemented** ([RFC 0035](../rfcs/0035-durable-execution.md)). A child's journal
says whether it is working and which requests it still owes: accepting a
request records `RequestAccepted{from, id}` in the same batch as the input
(requests are queued with `Inbox::push_request`, so they also wait in the
child's durable inbox until accepted). The request `id` is the number in
`[request #N from X]`. Before exposing an awaited terminal outcome, stage its exact
reply in the original requester's durable inbox without waking the requester.
Ordinary notes and replies are kept in the recipient’s durable inbox as before.
An ordinary reply can repeat after restart if the host exits between queuing it
and recording `Replied`.

The staging write must succeed before the awaited reply can be observed. This durable
transfer acknowledges the replying agent's obligation; it can record `Replied{id}`
without waiting for a script result. The in-memory take itself does not consume
the requester-owned copy. A successful requester result accepts the staged
reply's key in the same journal batch as the result; accepting the inbox reply
itself does the same. A restart before either acceptance queues the staged
payload, not a reconstruction from a later turn. A native take without a
journaled acceptance can therefore be replayed after restart.
If plugin preflight rejects a queued staged reply, journal an identified,
visible refusal instead, together with `InputAccepted` for that reply’s key.
Preflight both the original and the refusal against their complete batches
before appending either. If the refusal itself is vetoed, report the veto and
continue draining other input; keep the original durable copy for recovery.
A failed commit also leaves the copy for recovery.

**Proved for one successfully staged key:** on a fresh restore the requester
queues the original body until the journal accepts the key, then nothing, even
if the inbox file remains. The worker does not need its last-turn fallback,
even if it did not commit `Replied`. A live take alone can replay
([`Bruh.Durable.Awaited.recovery_exact`](../../proofs/Bruh/Durable/Awaited.lean),
[`Bruh.Durable.Awaited.no_last_turn_fallback`](../../proofs/Bruh/Durable/Awaited.lean),
[`Bruh.Durable.Awaited.take_can_replay`](../../proofs/Bruh/Durable/Awaited.lean)).
The proof assumes a unique key, the same two journals, a complete inventory
and no input discard (including plugin preflight rejection). The model checks
committed batches, not transport of the key through a script, concurrent
reloads, or recovery before the stage succeeds.

With a readable manifest, deletion commits the subtree's tombstones and the
replies that its live slots owe to surviving requesters with durable inboxes
in one replacement. This includes numbered requests without live waiters and
held forwards. Deleting an unopened agent does not reopen it or reconstruct
its queued or owed requests. Before that replacement, a failed delete leaves
the agents and their requests in place and publishes no deletion outcome. If the
rename succeeds but syncing its directory fails, report that retirement was
not confirmed durable; do not offer the saved replies in this case.
Once the tombstones are durable, transfer each saved reply to its original
requester's inbox under the normal stable reply key, before offering it to a
live waiter. Reopening never runs a tombstoned child, and retries any
outstanding transfer when its requester opens. An inbox copy or journal
acceptance of the key suppresses a repeat transfer. If the transfer fails,
keep it owed on disk; a retired waiter may fail locally without publishing a
substitute reply. A waiter open when deletion is planned gets its own key; if
it is released during deletion, that reply may arrive separately. Previously
released and unawaited requests to the same requester stay grouped. Without a
durable inbox, live routing still works. When there is no writable manifest
because the session is in memory or its manifest was unreadable on restore,
deletion still works in memory as described above.

**Proved for one fresh awaited deletion key:** a failed replacement before rename
changes nothing. A live deletion offer requires a synced tombstone and a
requester copy or acceptance. After sync, replay needs a transfer exactly
when the requester lacks both, with at most one durable transfer
([`Bruh.Durable.Deletion.before_rename`](../../proofs/Bruh/Durable/Deletion.lean),
[`Bruh.Durable.Deletion.offer_is_durable`](../../proofs/Bruh/Durable/Deletion.lean),
[`Bruh.Durable.Deletion.retry_exact`](../../proofs/Bruh/Durable/Deletion.lean),
[`Bruh.Durable.Deletion.transfer_once`](../../proofs/Bruh/Durable/Deletion.lean)). This assumes
a readable manifest, serialized atomic replacement, durable synced writes, the same
surviving requester journal, a complete inventory and no discard. It does
not prove eventual delivery or live routing.

- **Restore** uses `Agent::recover`, not `resume`: a child that was mid-turn
  continues on its own (its driver starts on the runtime note recovery queues),
  rerunning safe calls and answering effectful ones as lost.
  The requests it
  had accepted are answered when that continued turn ends, whatever the
  outcome, even though this process never read them. Requests still queued in its
  durable inbox run as usual. New request numbers continue past the restored
  request watermark, including numeric `Replied` IDs.
- **Owed after the turn ended.** A child that is not working but still owes
  replies uses the legacy last-turn fallback only when no staged reply or
  acceptance exists in the requester journal. A requester
  that could not be reopened keeps the reply owed for the next executor. An
  unreadable ancestor inbox defers worker reopening, including continued turns
  and the request-number allocator, until the inventory can be reconciled.
- **Suspension.** `Agents::suspend(grace)` is the shutdown for a host whose
  agents another executor continues. It ends every child's driver with
  `Agent::suspend`: a running turn is dropped, only `Suspended` is recorded (a
  hand-off, not a crash attempt), its journal still says "running", pending requests are not answered and nobody hears
  "was stopped". Processes then end as in `shutdown`. `stop`, `delete`,
  `shutdown` and closing keep their behaviour: requesters are answered, and a
  stop or pause records `Replied` for what it answered.
- `RequestDiscarded{input, from, id, reason}` records the exact durable inbox
  identity of a rejected or withdrawn request before removing it or publishing
  the reply. Restore suppresses that input even if unlinking failed and delivers
  the saved rejection if it is still owed. A numeric `Replied` ID alone never
  suppresses queued input: older versions could reuse that number for a different
  request. If the discard cannot be confirmed, this executor parks the request
  outside its pending list and queue without unlinking or answering it. A fresh
  executor retries a stored request only if the fence is absent on reopen.
  A committed discard whose rejection could not be transferred stays owed.
  **Proved for the journal fold:** the discard records the destination and reason
  without accepting input; acknowledgement clears the obligation but leaves the
  exact input fence intact
  ([`Bruh.Durable.discard_exact`](../../proofs/Bruh/Durable/Fold.lean),
  [`Bruh.Durable.discard_persists`](../../proofs/Bruh/Durable/Fold.lean),
  [`Bruh.Durable.replied_keeps_fences`](../../proofs/Bruh/Durable/Fold.lean)).
- Awaiting an `Answer` is in-process only. After a restart an owed reply goes to
  the requester's inbox, as if its `Answer` had been released.
- **Held requests** ([above](#a-request-waits-for-the-task-its-turn-waits-on))
  record `RequestHeld{id, task}` after the turn that holds them ends. On
  restore, a child that is not working keeps an owed request held for a task
  its journal still has open with no delivered notice, rather than answering it
  from its last turn; that task is restored as waited on, and its notice (lost
  in the restart, or a reattached task's completion) starts the turn that
  answers. A host exit between the turn's end and the fact answers from the
  last turn, like any owed request (**Owed after the turn ended**, above).


## Terminal

**implemented.** Everything below follows the [panel](panels.md) language and
the configured palette: each agent's colour comes from `palette.agents`
([config](config.md#agent-colours)) by its name, so an agent has the same colour
in every view and after every restart, and the root has its own.

- **Status bar:** with room, every agent with its state glyph (spinner running,
  `·` idle, `‼` paused); otherwise `3 agents (1 running)`; absent without agents.
  Full screen shows the same as far as the state, the model and the token counts
  leave room, and not while the bar shows a message.
- **Live strip:** above the prompt, one row per running agent showing what it
  is doing now: the active tool call (described as the transcript would, with
  `(+N)` when additional parallel calls are running) or its current step
  (`awaiting provider`, `retry N/M in …`, `reasoning`, `responding`, auxiliary
  progress such as compaction, or `checking stop`), with the current step's age
  and (when earlier steps have already run) the turn's total age, tool count,
  and any running background tasks. At most three rows, then `… N more agents
  running · Ctrl-T`. Never in scrollback.
- **Transcript:** an `agents` call is headed by who it reaches, in that agent's
  colour (`⇄ new lead · bash, read  task…`, `⇄ → lead  message…`), and its
  result acknowledges queue acceptance, not completion. The eventual answer
  appears once as a separate `── tests · REPLY` message, never as a task result.
  A message from another agent is headed `── tests · NOTE`, `── tests · REPLY`,
  or `── root · REQUEST #4`. The sender is bold and accented; separators, kind
  labels and the inset body gutter are muted. Notes and replies share the same
  Markdown layout, with at most 100 content columns and a repeated four-column
  `  │ ` gutter. Narrow terminals reduce the gutter before sacrificing content;
  Markdown indentation is preserved. These are display-only choices, shared by
  live delivery, resume and resize replay. Queued messages distinguish `note`,
  `reply` and `request #N` in their preview. A child's own tool calls never
  appear in the root's transcript. A resumed session lists its restored agents
  once.
- **Panel:** `Ctrl-T` or `:agents`. The root first, as the tree's top row
  (its activity is what the root is doing, or "your conversation"), then the
  tree with guides, state, model, tokens
  spent, and activity (the current tool call or live step with its age, the
  last error if its last turn failed, or the last reply quoted and flattened);
  the selection's creator, directory, tools, live step/turn summary or last
  error, pending answers and last reply below. `r` jumps to the next running
  agent; `s` stops the selected agent's turn; `d` asks first, naming
  how many agents go with it; neither applies to the root. Every row is live
  while the panel is open, the root's included: its state, spend and current
  call keep coming from its turn running behind the panel (see the TUI's
  `panel_wake`: what is on screen never decides what the UI knows). Enter views the
  selected agent, the root included; the panel opens on whichever is shown.
- **Viewing an agent:** Enter in the panel, or `:agent NAME`, replaces the main
  view with that agent's conversation: scrollback is rebuilt from its journal,
  headed by its name, model, directory and creator, with its replies headed by
  its name rather than `BRUH`, and it grows as the journal does — whole items,
  not streamed text; the call it is making shows live above the prompt. A row
  above the prompt says whose conversation it is, the computer it is attached
  to unless that is `local` ([computers](computers.md#indicator)), its own
  current state (running step, paused reason, or last failure), and what the
  root is doing.
  What is typed there goes to that agent's queue, exactly as the prompt's
  input goes to the root's: plain, without a header (its preamble says a
  headerless message is the user), answering nobody, and counting as the human
  speaking, so paused agents resume. Esc or `:root`
  returns, rebuilding the root's scrollback from its ledger with whatever it
  did meanwhile; Esc here never cancels the root's turn, which is not on
  screen. A deleted agent, a session switch, or quitting returns to the root.
  In full screen, losing a child view disarms a pending dictated send; if a
  draft remains, Enter asks before sending it to the root. Forking requires
  returning to the root first.
  What is shown is the frontend's alone; the agents crate offers only
  `from_human`, which any frontend uses the same way.

## Web

**implemented.** Web conversations have agents too ([web](web.md#agents)): each
agent's status, transcript and live output are on the conversation's `Watch`
stream, the browser lists them as a tree and shows any one's conversation, and
the human can type to and stop any agent and delete any but the root. Agents
publish every event of their turns, named (`Agents::events`), for a frontend
that shows them live; a frontend that falls behind rebuilds from the journals.

**intended.** `fork` and `worktree` on `create`.
