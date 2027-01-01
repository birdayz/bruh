# Agent input

The agent has one core-owned input authority. A frontend submitting text while a
run is active, an agent's note, a background task finishing, and future external
channels all enter through it. Frontends project pending input for display, but
do not own a second delivery queue.

**Scheduling contract:** [agent scheduling](scheduling.md) separates ordered user
intents from scoped current-work feedback. User intents retain FIFO order across
commands; feedback must not be stranded behind a command waiting for the current
loop to end. A foreground script can hand off for eligible human input
([scheduling](scheduling.md#foreground-background-and-wait-deadlines));
this never cancels the work. Input enters the
next provider request after the current response's tool results are committed.
One queue normally follows enqueue order. Eligibility and bounded draining
distinguish the two logical classes; [same-journal replay](#draining-and-waking)
can insert missing durable input among retained entries. Core's
per-input delivery ledger distinguishes queued, durably accepted, submitted and
discarded input, independently of display latency; see the scheduling spec.

Native plugin commands use this same inbox with structured facts, not embedded
JSON instructions. Prepared input is tied to a session generation; its text and
facts are committed together after the current tool batch. Switching sessions
invalidates pending input. Record-only input commits facts without creating a
message or starting a request. See [plugins](plugins.md).

Durable user-role messages may carry an optional `origin`: `runtime` for
core-authored task notifications and [goal](goal.md) feedback/resume,
`compaction` for generated checkpoints, or `agent` for explicitly non-human
messaging: in-session agent messages ([agents](agents.md)) and cross-session
messages, including external CLI sends ([session messaging](session-messaging.md)).
Agent provenance implies neither tree ancestry nor an obligation to answer;
the producer separately marks requests versus informational notes and replies.
An absent origin means human input, including legacy journal items and accepted
human-invoked plugin commands. This is neutral provenance, not provider wire
metadata: providers still send the message's ordinary role and text. Frontends
must not infer authorship from a textual prefix. Compacted records do not count
as new human input in the journal. Goal feedback/resume likewise does not count
as human input or replace the latest human instruction for compaction/tool gates.
When base history has no human instruction, compaction instead preserves its
latest non-checkpoint user-role input, including agent or runtime input. This
fallback does not make that input human or change tool-gate intent selection.

## One-shot CLI input

A `-p` prompt (`bruh -p <prompt...>`) or `--prompt-stdin` selects one-shot
mode; positional words without `-p` are never a prompt. The stdin
option reads UTF-8 through EOF before opening a session; blank lines, line
endings and trailing whitespace are kept, including a nonempty prompt consisting
only of whitespace. Zero-length input and invalid UTF-8 are errors. This option
cannot be combined with a `-p` prompt, a subcommand, or `--attach`
(`bruh -p --prompt-stdin` is allowed and is the same as `--prompt-stdin`).
The resulting prompt follows the same turn, goal and teardown path as a
`-p` prompt. Without either source, the existing interactive or
line-oriented stdin modes are unchanged.

Use a file redirection or pipe when the prompt should not appear in the bruh
process's arguments. This also keeps prompt words from accidentally matching
process-selection tools that inspect command lines. Launchers must keep the
prompt out of their own persistent command lines as well. This is not a
secrecy or signal-isolation boundary: normal model delivery and journaling still
apply where enabled, and a process that can signal bruh can still stop it.

## Full-screen clipboard output

Full-screen copy sends text to a local helper on its standard input:
`wl-copy` on Wayland, `xclip` on X11, `pbcopy` on macOS. A successful exit after
writing all the text counts as copied. Over SSH, without a helper, or if it
fails or times out, the terminal gets an OSC 52 request instead. The terminal
need not honour it: the status line reports a request, never a successful copy.
A failed terminal write is an error. Clipboard helpers never run on an agent's
attached computer.

## Terminal clipboard input

Bracketed paste inserts one editable draft; embedded line breaks never submit.
The TUI normalizes CRLF and lone CR to LF at this boundary (terminals may convert
clipboard LF to CR). LF, blank lines, tabs and other text otherwise remain in the
buffer. Only explicit Enter submits. A whitespace-only draft is discarded, but
nonblank chat input is submitted and recalled byte-for-byte after newline
normalization: leading indentation, trailing spaces and boundary blank lines are
content, not cleanup. Command parsing may trim its arguments; chat submission
must not. In particular, recalling `:quit\n` must not turn a previously submitted
chat message into a local quit command.

The editor and durable user echo, including session replay, display tabs at
four-column stops measured from the start of each logical body line. Other C0
controls and DEL are shown as control pictures, and remaining control characters
as replacement glyphs, never terminal commands. A standalone zero-width
cluster is displayed on a dotted circle, rather than disappearing or attaching
to the prompt marker or an expanded tab. This is presentation only: tabs
and controls in the message sent to the model and stored in history are unchanged.
Caret measurement uses the same presentation as the text. A line filled to its
last column gets a continuation row for an end-of-line insertion caret rather
than clamping that caret onto the last character. Wrapping the draft and its
submitted echo is linear in the text length: discovering each row examines at
most that row plus the next grapheme, not the entire remaining paste.

Only a single-line draft beginning with `:` is a local command. A multiline
paste beginning with `:` is ordinary chat input, rendered in the multiline
editor and submitted as one message, retaining its last newline.
A pending human message remains a bounded one-row preview, but a multiline
preview explicitly says how many additional lines are hidden. Clipping is in
terminal columns, not characters; the complete message is delivered unchanged.

Editing moves and deletes whole extended grapheme clusters, including combining
accents, flags and joined emoji. Insertion or deletion can merge neighbouring
clusters; the caret then snaps to the end of the merged cluster rather than
remaining inside it. Word wrapping must also break on grapheme boundaries, even
when a combining mark belongs to a space.

Up/Down move between logical lines using the same tab stops and display columns
as the editor. A target inside a wide glyph or tab lands before it, never inside
it. The desired column survives short or blank lines until another edit or
horizontal movement chooses a new one. Returning from history restores both the
unsent draft and its original caret. Durable echoes use the editor's body-width
wrapping and two-column continuation indent, rather than rewrapping submitted
text flush against the left edge. They retain every logical line, including the
final empty line after a newline.

Clipboard regressions cover the crossterm/PTY path for LF, CRLF and CR; tab,
control and Unicode projection; exact-width carets; and a 256 KB wrapping guard.
A journal-backed PTY scenario follows a cropped paste through editing, resize,
panel restoration, queued delivery, streamed output, a later turn, history
recall and replay, checking exact durable user items and every presented frame
while a draft coexists with streaming output. Ignored Kitty/Foot tests use the
real Wayland clipboard on an isolated compositor, not synthetic paste bytes.
They also edit combining accents, joined emoji, flags, skin tones and keycaps,
and verify that first-line indentation and trailing whitespace reach the journal.
A seeded adversarial test mixes 32,000 pastes, edits, submissions and history
moves at six widths, checking grapheme boundaries, prompt widths and caret
placement. PTY regressions fragment a paste across resize and follow an 8,000-token
paste through parsing, transcript insertion, another turn and history recall.

## Queued commands

The ordered user-intent queue accepts typed session actions: inspect/set/cycle reasoning
effort, compact history, generate a session name, select a provider/model/effort combination, and resume a
session. Actions have
monotonic IDs and belong to the current session generation. They are not chat
input, are not journal items, and never start a main provider request by themselves.
A resume (the plain line reader's, or a switch the embedded host runs)
replaces the session and discards pending actions along with pending human
input. An [attached terminal](daemon.md) instead selects another hosted
conversation: its previous conversation and queue keep running.

User-issued actions execute only at `Idle`, preserving the existing effort and
compaction restrictions. Script's [`context.compact`](scripting.md#context-compaction)
is an explicit context-management request: it makes the coalesced compaction
eligible at the next complete-history boundary, including within a tool loop,
without making any other command boundary-eligible. It uses the same action ID
and completion events, never splits an open tool exchange, and does not start a
main provider request by itself. A command is a FIFO barrier for later **user
intents**: preceding human messages can enter the next model step, but later human
messages cannot
run against the settings the command is meant to replace. Scoped
current-work feedback, including child notes and usable task completions, remains
eligible while that command waits. Otherwise a parent's queued model selection
could prevent the child feedback needed to finish its current turn. See
[scheduling](scheduling.md#ordering-and-commands) for merge order and lifetime rules.
No returned tool call is skipped or cancelled merely to deliver input. Actions
execute in order, so repeated effort cycles use the preceding selection.
Failure reports an action result, leaves the effective setting unchanged, and
does not discard later input. Duplicate queued/running compaction requests share
one action instead of launching multiple compactions.

The inbox exposes a snapshot of pending/running actions and effective settings.
Core emits action-started/completed events and settings-changed events. A frontend
uses the snapshot for pending indicators; events trigger redraws and report results.
Core exposes effective settings separately from the desired selection, folding
running and queued settings actions in FIFO order. The TUI displays the desired
value with ` (pending)`, never the old value with an asterisk. Repeated effort
cycles are resolved by core against the preceding desired selection and known
per-instance, per-model effort catalogs. Provider selection is a structured
`{type, name}` identity, never just a provider type or a display string; two
instances of one provider type have independent catalog entries. An unknown catalog leaves a cycle explicitly unresolved
rather than inventing a target. Completing, failing or cancelling an action
recomputes desired state from effective settings and surviving actions; publishing
effective settings during a running cycle must not apply that cycle twice.
A pending session switch bounds this projection because it discards later input.
Submission is not application. Cancellation removes the
running action with a cancelled result; unstarted entries remain queued. A metadata
write already started on the blocking IO executor may still finish; cancellation
reports that uncertainty, and the write remains bound to its original session.

TUI command handlers enqueue these agent actions. The root's own loop (below)
runs them; the terminal keeps polling keyboard, paste, resize, task and palette
events while they await IO, including compaction and effort catalog lookup. Session metadata IO and saving
frontend preferences run off the UI executor. Compaction completion is displayed
once, in the transcript. Core contains no terminal presentation.

## Immediate plugin controls

Native commands may submit a `PluginControl` on a separate control mailbox. It is
not conversation input, a pending-chat row, or an idle-only action. Core services
it during asynchronous provider, tool, middleware, and compaction work, serializing
journal acceptance with its other commits. Status and acknowledgment follow
acceptance; failed admission leaves the previous state intact. Controls prepared
for another session are discarded, and session switches clear old control wakeups.

A control may request one next model step without appending a message. Wakeups
coalesce per owner and can be withdrawn by that owner's later control. Already
running requests and tools are not cancelled or released early. An accepted
control's outstanding next-step request runs only after the current response's
tool results are committed; it does not create an early model boundary. Withdrawn
or stale control wakeups do not schedule a request. Controls invalidate pending
stop checks at submission, so an obsolete verdict cannot win a race with
replacement or clear.
Human input and idle-only actions retain their user-intent FIFO.

## Immediate session names

`:name TEXT` and `:name -` are frontend metadata operations, not agent work or
FIFO barriers. Bare `:name` is the exception: generating a name needs the model,
so it queues core's idle-only `GenerateName` action (see [sessions](session.md)). A validated rename or
clear updates the status bar immediately, including during a provider request,
tool run, or compaction, without interrupting or waking the agent.

Storage writes run independently on the blocking IO executor, serialized in
submission order and bound to the session path captured at submission. Each write
uses fresh metadata and an optimistic revision check. Older completions cannot
replace a newer requested label; a completion for another session cannot change
the visible name. While a save is pending, returning to its session keeps the
requested label. Failed saves are reported and the latest failed rename restores
the last confirmed name (or the name observed at the failed revision check).
Shutdown waits for submitted writes. Core's legacy name actions remain available
to callers, but the TUI never queues them into the agent loop.

## Panels during activity

Ctrl-P (provider/model/effort), Ctrl-K (skills), Ctrl-M (MCP), and Ctrl-S
(sessions), including their colon-command equivalents, open immediately during
provider requests, tool batches and compaction. Opening/browsing/dismissing a
panel is frontend work, not an agent action and not an interruption. Escape
belongs to the open panel; Escape cancels activity only on the main transcript.
Explicit quit commands (including Ctrl-C/Ctrl-D on an empty draft) also work while
busy: they stop the running turn, wait for its end to be projected, then exit. The
draft survives opening, navigation, resizing and closing.

What is on screen never decides whether the root runs or what the frontend knows.
While an alternate-screen panel owns the keyboard and display, the root keeps
running — a turn in progress continues, and input that arrives (a background task
finishing, an agent's note) starts a new one — and the panel keeps folding the
root's news into the frontend's state: status, spend, current call, rows for
scrollback. It paints none of those rows onto the panel; closing restores/rebases
the primary screen with everything that happened meanwhile. The panel remains open
when a turn ends. A sign-in a failed turn calls for is offered once no panel is
open. MCP operations and
skill-catalog updates continue independently as they do while idle.

A provider/model/effort selection is one atomic queued action: core validates the
whole selection before replacing any effective settings, and applies it only at
`Idle`. The selected provider instance is retained in effective/desired settings
and status; selecting another instance of the same type is a provider change.
On an [embedded host](daemon.md#the-embedded-host), picking an unopened
journal queues `SwitchSession` for the next idle boundary, after the current
tool loop. The host prepares the new session before retiring the source; see
[session installation](plugins.md#session-installation). Failure leaves the
source in place, and the terminal shows the reason. On success, the old
pending input is discarded, and the unsent draft goes to the destination.
Runtime task markers follow the [task-ownership policy](scheduling.md#ordering-and-commands).

An embedded terminal joins an already hosted conversation without a host
switch. An [attached terminal](daemon.md#the-attached-terminal) likewise
changes only its own selection. These watch replacements keep work, queued
input, and drafts with their respective conversations. Selecting the current
session reloads it. A choice applies only to the generation in which the
panel was opened. Opening a panel never changes history
or causes a provider request by itself.

## Entries and conversation items

A submitted human message remains one entry and becomes one `Item::Message` with
role `user`. Several messages accepted at the same boundary remain several durable
items, in the eligible merge order defined by [scheduling](scheduling.md). Core does
not serialize them as JSON and does not join them with delimiter text: either
would erase message boundaries and make ordinary user
text depend on a private envelope format. Provider adapters may merge consecutive
user-role items when their wire protocol requires alternating roles.

A task completion enters as a structured task-id marker, not as process output and
not as preformatted prose. At delivery, core atomically claims the corresponding
uncollected result's notification state. Adjacent deliverable task markers become
one runtime-authored user message naming each task id, tool, and final state. A
message accepted between them is never crossed to make a larger task batch.
If `tasks collect` claimed the result first, its stale marker produces no
conversation item and cannot start an otherwise empty provider request.

## Answers

A model owes an answer to what it was given since it last spoke, unless none of
it asked for one. Only the producer knows which: `PluginInput::answer_optional`
marks informational notes and replies from in-session agents, cross-session
peers or external CLI message sources, and the runtime note telling a creator
that its agent paused ([agents](agents.md)). Explicit requests from any of these
messaging sources ask for an answer; their provenance does not imply a child or
other tree relationship. Everything else is owed: human input and human-invoked
plugin input, explicit messaging requests, tool results, task notifications,
stop-policy feedback, and any step a plugin control woke.
The state machine tracks it: owed input sets it, a provider response clears it,
and the tool results that response asked for set it again. Compaction does not
change it. A resumed history is owed unless it ends with an assistant message;
the mark itself is not journaled.

Owing decides what a leaf-confirmed [silent response](provider.md) means. A
parent that delegated to several agents may say nothing when the first reply
arrives: nothing owed an answer, so its step ends quietly without fabricated
output or retry. Silence when an answer *is* owed — after human input, a
delegated request, tool results mid-loop, task notifications, stop-policy
feedback, or a waking control — discards any uncommitted empty/reasoning turn,
retries up to twice (`min(retry.max_retries, 2)`), and fails explicitly if all
attempts still return nothing. Failed, incomplete, refused or malformed
responses are not silence and fail without silent-turn recovery; only a
[resample](provider.md) failure, a tool call the service rejected or a reply cut
off at the output limit, is retried within the same per-step bound, owed or not.

## Delivery boundary

One provider response and every tool-call/result pair it produces form a model
step. No next provider request may contain an unanswered call. The normal result is the completed value. Explicit
background execution and the documented [foreground handoffs](scheduling.md#foreground-background-and-wait-deadlines)
can settle an invocation with a receipt while its work continues. Eligible human
input, including prepared human messages, can hand off a foreground script;
agent notes, requests, replies, runtime input, task markers and plugin-control
wakeups cannot. All calls from the current response
still run under their declared batch ordering. Each result is committed as its
call returns, and input is accepted only after all results are committed. The scheduler never drops a tool call,
restarts work, or invents cancellation to deliver input. This
applies to every agent, not just the root; details and races are in
[scheduling](scheduling.md).

Core accepts eligible input immediately before constructing the next provider
request. Input arriving during a provider request waits for its safe boundary;
it does not interrupt streaming. After a response with no tool calls, ready
idle-only commands apply in user-intent order before another model step. Remaining
eligible input starts the next request rather than being stranded at idle.

Agent sends acknowledge queue acceptance immediately; parents never observe a
child's answer through a task wait. A child clarification or final reply wakes an
idle parent through the inbox, or enters its running turn at the next safe boundary.
Human input behind an idle-only command is deliberately not eligible until that
command is handled; current-work feedback is not subject to that barrier.

Appending input between a call and its result remains forbidden. An explicit
background receipt answers its invocation, not the eventual work. Skipping a
returned call would require a synthetic `NeverRan` result and remains explicit interruption
semantics, not ordinary inbox delivery.

## Draining and waking

One boundary accepts at most 32 eligible entries and 64 KiB of human/feedback
text. The first eligible entry is accepted even when it alone exceeds the byte
limit, so an oversized message cannot block its class forever. Remaining entries
retain per-class order for the next boundary.

Enqueueing wakes an idle agent; during an active step it leaves input queued for
the next safe boundary. In addition to its timer, eligible human input can hand
off an interactive script, even with a deadline. Feedback cannot. Direct Bash calls, inline-only
work and blocking collections keep waiting regardless of queued input.
The wake is only a scheduling signal: authoritative queue state, not a
notification edge, decides what input is eligible at that boundary.
Duplicate/stale wakes, consumed task markers and ineligible commands cannot create
empty provider requests.

**Proved** for the queue and its drain
([`proofs/Bruh/Loop/Inbox.lean`](../../proofs/Bruh/Loop/Inbox.lean),
[`Turn.lean`](../../proofs/Bruh/Loop/Turn.lean)):

- *Once.* An entry the inbox took from a producer is accepted at most once.
  Until then it stays queued unless its producer withdraws it or the
  conversation is replaced, and each of those gives it a disposition
  ([`Bruh.Loop.Inbox.exactly_once`](../../proofs/Bruh/Loop/Inbox.lean),
  [`Bruh.Loop.Inbox.taken_once`](../../proofs/Bruh/Loop/Inbox.lean),
  [`Bruh.Loop.Inbox.no_loss`](../../proofs/Bruh/Loop/Inbox.lean)).
- *In order.* Within each class, entries are accepted in the order they were
  queued, and none is overtaken by a later entry of its class during ordinary
  draining, which does not include same-journal replay
  ([`Bruh.Loop.Inbox.taken_in_order`](../../proofs/Bruh/Loop/Inbox.lean),
  [`Bruh.Loop.Inbox.no_overtaking`](../../proofs/Bruh/Loop/Inbox.lean)).
  Human input behind a running command waits for it
  ([`Bruh.Loop.Inbox.running_command_blocks_human_input`](../../proofs/Bruh/Loop/Inbox.lean)).
  A compaction a script requested with `context.compact` is outside this order:
  it may be claimed ahead of earlier user intents.
- *Bounded waiting.* Between reloads, an agent message, runtime input or task marker with `n`
  entries queued ahead of it is accepted within `n + 1` boundaries unless it is
  withdrawn first, whatever commands and blocked human input are among them
  ([`Bruh.Loop.Inbox.feedback_accepted_within`](../../proofs/Bruh/Loop/Inbox.lean)).
- *Only at a boundary.* Input is accepted only when every returned call has its
  result: nothing is appended between a call and its result, and every provider
  request is built from a history in which each call has one
  ([`Bruh.Loop.Turn.accept_requires_boundary`](../../proofs/Bruh/Loop/Turn.lean),
  [`Bruh.Loop.Turn.no_input_between_call_and_result`](../../proofs/Bruh/Loop/Turn.lean),
  [`Bruh.Loop.Turn.request_history_complete`](../../proofs/Bruh/Loop/Turn.lean)).

The model is the queue, with enqueue, drain, claim, finish and withdraw as
atomic steps, and the turn's phases. It hides text, the delivery ledger and
wake-ups, and it counts boundaries, not time: a foreground tool or a blocking
collection postpones the next one.

When committing an input fails, acceptance stops there. Unattempted entries
from the slice return to the queue in their original order; they are not
marked discarded. If publishing a required marker fails before append, the
triggering input is requeued too, without advancing the producer revision.
An uncertain journal append poisons the session until it is reopened. If the
append was a batch of already claimed task notices, those markers are discarded;
the text entry that was to follow the batch was not attempted and returns to
its place in the live queue with the rest of the tail.

Replay restores unaccepted entries from the [durable inbox](session.md). A
missing durable entry goes before the first live entry with a later durable
store rank, or at the end if none exists. Replay skips entries that a current
producer is putting. Ordinary pushes enqueue when their put returns; local
agent sends still need [final admission](agents.md#requests-notes-and-replies)
and may instead roll back their prepared copy.
Envelopes that remain deliverable on reload keep their relative order and
delivery IDs. Other envelopes, such as non-durable runtime notes of the
previous generation, may be discarded.
Plugin preflight may discard ordinary queued feedback. If it rejects a
[staged awaited reply](agents.md#durable-agents), accept a visible refusal and
the original reply key in one journal batch, or keep the original durable copy
if that batch cannot be admitted or committed. A preflight veto is reported
without stopping the rest of the drain; actual commit failures still stop it.
A retained task marker can precede a restored note with no later durable anchor.
The [failed-commit model](../../proofs/Bruh/Loop/Inbox.lean) preserves the
unattempted tail in its original queue order, excluding reload and batching.

## The root's loop

The root runs like every other [agent](agents.md): its own loop waits on its inbox
and runs a turn (`run_pending`) whenever anything is queued — human text, a plugin
command, an action, a task marker, an agent's message — then waits again. Input
that arrives during a turn joins it at the next boundary or starts the next turn;
a turn that consumed nothing leaves the loop waiting for a new submission rather
than retrying the same queue. Failed turns obey the same no-progress rule: stale
notification permits and delivery-status changes never authorize another attempt
at unchanged input. A normal provider failure which leaves a ready idle agent does
not discard pending input. If that turn durably accepted an input slice, its
remaining queued tail can run; otherwise a later submission, including one queued
during that request, can start another turn.

A turn error outside ordinary provider recovery gets one interruption/repair
attempt when its phase is not idle. Core exposes readiness for new input (idle
phase and an unpoisoned session projection) for root and child drivers. If repair
fails or the session is poisoned, the driver reports the failure once and parks
until its owner shuts it down. Already queued and subsequently submitted input
remains queued, without repeated failed turns or news amplification. This
includes the unattempted tail of a failed acceptance slice
([above](#draining-and-waking)). Neither
ordinary input nor cancellation retries a poisoned journal. Recovery requires
the owner to end that runner and reopen/replay the durable session into a fresh
agent; queuing a normal session command is not recovery from a poisoned runner.
The frontend remains responsive to quitting and other local UI work while parked.

The terminal is a client of that loop and never holds
the agent: it queues input in the inbox (a typed line passes through plugin
commands first, as `Agent::run` would), asks for the running turn to stop, and
reads the loop's news in order — a turn started, each event, and the turn's end
with its definitive phase and spend, any error, and, for a stopped turn, the
repairs that answered its interrupted calls. A stop names its turn, so one that
arrives late cannot stop the next. Escape stops the root's turn only while the
root's conversation is on screen. When the terminal exits, the loop ends,
stopping a turn still running. A task
marker can wake an idle agent; a stale marker whose result was already collected
cannot start a provider request.

Queued entries are not conversation history yet and are not persisted. Delivery
through the state machine appends each resulting user item once, emits it as an
`Event::Item`, and writes it to the session before the provider sees it.
