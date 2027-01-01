# Embedded web frontend

`bruh web --listen 127.0.0.1:7777 --cwd /host/folder` serves a self-contained,
ChatGPT-style browser client and its private API. The browser needs no editor
extension, SSH, Node runtime or external CDN. The web frontend lives outside
core, in `bruh-web`, with application/provider/MCP wiring in the CLI. Live
forks consume core's neutral read-only committed snapshot seam, not a
frontend-specific inference API.

## Client and build

React, Tailwind and current Vercel AI Elements registry sources (including Context,
Conversation, Message, Reasoning, Tool, PromptInput, ModelSelector, Commit,
TestResults and Agent). Sources and lockfile are
versioned; registry provenance is recorded beside them. Production assets are
versioned and embedded at compile time. `cargo build` never invokes npm or downloads
frontend packages. After changing UI source, run `npm ci && npm run build` in
`crates/web/ui` before building Rust.

For visual iteration, `npm run demo` serves the same components with fictional
in-memory conversations and host data on loopback. It supports hot reload,
works without a running bruh host or access key, and never forwards requests to
a real host. The demo's `/preview.html` opens the real app in a resizable frame
with phone, tablet and desktop presets and links to the sample states. Neither
the fixtures nor the preview page ship in the embedded client.

Responsive light/dark UI: searchable saved chats, new chat, rename, Markdown/code
rendering and copy, streaming text and reasoning (AI Elements' Reasoning: brain
icon, a "Thinking…" shimmer while it streams, then "Thought for 2.4s" in the
tool durations' format. Each reasoning block has its own time: from the output
before it (the request's start for a step's first) to its last streamed text, so
a model that thinks again after writing shows two times, not one twice. Core
records a step's times beside its usage, one per reasoning item (none for a
redacted one), so they survive reload. The server stamps them one-for-one on the
reasoning entries that settled since the step before; each reasoning entry
carries its transcript index, and the step's usage names each entry by it.
Stamping enriches settled entries, so the transcript revision moves and the
status carrying that usage carries the new revision: the browser's transcript
cache stamps its copies by index and keeps matching, and a cache that missed the
status no longer matches and is sent a fresh window. The live view stamps only
the blocks the usage names, so a block left without a time is never handed a
later step's, and a tab that joined mid-step, or whose window starts mid-step,
stamps the right ones. Journals from before the measurement read "Thought". Always closed until the reader opens it,
so streaming never moves the transcript), tool status/results (with a card for
each commit a command or script made, AI Elements' Commit, see
[core tools § Commits](core-tools.md#commits); each merge, with a graph of where
the two lines forked and met, the commits each side brought, its conflicts and
their resolutions, a stopped merge open on its conflicts, see
[§ Merges](core-tools.md#merges); each test run, AI Elements'
TestResults, see [§ Test results](core-tools.md#test-results); each project
schedule a script created, changed or deleted, see
[project schedules § What a call shows](project-schedules.md#what-a-call-shows);
each skill a call loaded, see [plugins § Skills reference plugin](plugins.md#skills-reference-plugin);
and each agent an
`agents` create call or a script's `agents.spawn` tried to start, AI Elements' Agent:
name in its colour, provider and model, effort, computer and directory,
instructions and restricted tools, read from the call's arguments. Mark the
creator's model as inherited when no model or provider was requested. Group
multiple starts in one compact list. A failed start shows the reason under
that agent, from the tool's error output or the nested call's own error result,
not the script's overall result. Long errors and tasks expand in place), stop,
explicit retry, model/effort settings, context usage, upload previews, downloads,
and visible network/error states. Do not fabricate token counts, costs or models.
Switch themes in the sidebar's **Workspace menu**, not in the home or
conversation header. The saved theme applies to the whole client, including
sign-in and standalone widget previews. A preview uses it without opening a
conversation, contacting the chat service or changing the widget's own styles.

Keep the main content on a common inset: 12 CSS pixels on phones (up to
540px wide), 16 on larger screens, before centering a capped column. If
system scrollbars take more room, use their width as the inset on both sides.
The project composer, conversation, agent list and reply box share their left
and right edges. Neither a scrollable transcript nor sending the first message
should add another gutter. Leave space between the header, content and
composer even in compact layouts. When a keyboard reduces the available
height, the agent list should scroll before a draft pushes Send offscreen.
Long agent names give way to the row controls and a queued model change
must not push the picker into its neighbours. The drawer, popovers and
sheets must keep their controls clear of the screen edges on short and
narrow displays.

On phones the sidebar is a drawer over the page. Keyboard focus stays out of
the page behind the open drawer and out of the drawer when it is closed.
When the browser or phone pane becomes a full-screen sheet, the drawer
closes so dismissing the sheet returns to the chat. A
swipe to the right, started anywhere on the page (not only at the screen's edge,
which phones keep for their own Back), pulls it open under the finger; a swipe to
the left on the drawer or the dimmed page pushes it closed. Let go, it settles
the way it was flung, or else on the nearer side. A swipe gives way to vertical
scrolling, to content that can still scroll that way (wide code, tables), to a
long press, a second finger or a zoomed page, and to the browser's sheet.

The home page, at `/`, is the host at a glance, with no conversation open and
none created. **Providers** lists every configured instance (`ListProviders`)
and its default model, ready instances first. Only the host’s explicit
`ListProvidersResponse.first_run` permits [automatic setup](setup.md#when-it-opens);
an unavailable provider is not evidence that setup is needed. For each ready instance, show
what its subscription has left: one line per active quota meter with the
remaining fraction, scope labels and reset time. Label stale values. Opening Home
reads quota once per instance; **Refresh usage** reads again with `refresh`.
Nothing polls. **MCP servers** lists the host's servers, which every conversation shares,
with their state, transport and tool count, and how many are connected. They
come from `WatchHost`: the whole list first, then the whole list again whenever
any server or the MCP configuration changes, with the same heartbeats as
`Watch`. The browser holds it open only while the home page shows, reopens it
like the conversation list, and keeps the last list for the next visit.

The section is also where the host's MCP servers are managed
([MCP management](mcp.md#mcp-management)). Selecting a server opens its
details: state and why, transport, endpoint, config location, sign-in status,
the actions its state allows (Reconnect, Sign in, Cancel sign-in, Open the
sign-in page while authorizing, Enable/Disable), every configured option, and
the tools it offers with their descriptions and schemas. Its options can be
edited there and the server removed. **Add server** configures a new one;
**Settings** edits the section-wide options (`mcp.max_output_bytes`,
`mcp.catalog_ttl_seconds`, `featureflags.tools_mcp_only`). Every action and
edit names the server generation the browser was shown and fails, as a visible
error, if the server has changed since. Header and environment values are
never sent to the browser: it shows their names, keeps a value it is not given,
and replaces one it is. **Your projects** has a tile for every
project with its latest conversation. Put the projects before the host details,
so a large installation doesn't push starting or resuming work off screen.
For more than eight projects, show six initially and offer to show all;
starred projects come first and always show.
Keep both actions distinct: the project opens its start page, the conversation
continues that chat. When the sidebar is hidden, Home also offers **New
conversation**, with the same project selection as in the sidebar. Selecting
a project must not shift the sidebar controls or conversation list.

A project's page is a new conversation's start page there: the composer, then
the project's conversations, latest first (the first twelve, then all on
request). Picking a project anywhere opens it; **All**, or the bruh wordmark,
goes home.

The conversation header is one line: the project (and an attached computer),
then the chat's name; on a narrow header the pills keep only their icons; the agents panel, not the header, says which agent receives input.
Its actions are the task, browser and phone pills and Fork, an icon button at
every width; there is no export. These actions must remain reachable without
widening the chat.

Pending tool cards show an increasing elapsed time in their headings after one
second, using the same duration format as completed calls. Each call counts from
when it started: the host stamps `ToolCall.started_at_ms` with its own clock
when it sees the call live and again when a call that waited behind others
starts, so a browser that opens or reconnects while a call runs shows how long
it has really been running (from zero, if the host's clock is ahead). A call
without a stamp (one replayed from a journal) counts from when this browser
first observed it. The browser anchors either on a monotonic clock; switching
agents or receiving a replacement snapshot of the same transcript does not
reset it. A
result stops the live timer and replaces it with the reported duration, if any.
The timer ticks every 100 ms while it shows tenths of a second, and once a second
after the first minute, when it shows whole seconds.
The transcript scrolls vertically, not horizontally. Wide code, tables and tool
output stay within their message or card, with horizontal scrolling local to the
content that needs it; expanding script calls must not widen the transcript.
The layout has one app bar across the whole width, in the sidebar's colour,
with the brand and the sidebar's toggle at its left (where they stay when the
sidebar is hidden; on a phone the bar shows only the toggle, which opens the
drawer, and the brand is in the drawer's own row) and the page's heading after
them; the sidebar and the page sit below it.
The composer groups context usage immediately to the right of the reasoning/model
settings, with a separate action area on the far right: attach, dictate, then
Send. Send has a 44 × 44 CSS-pixel target in both desktop and mobile layouts.
While a turn is running it is Stop until something is typed, attached, recorded
in the browser or being dictated, and then Send again, adding the input to that
turn; Escape in the box stops the turn either way (while dictating, the first
Escape ends the dictation; one that closes an input method's candidates stops
nothing). Just after any send it stays Send for 1.5 s, so a second tap cannot
land on Stop.
Context uses core's latest measured prompt level, not cumulative input spend;
capacity comes from the provider. Unknown capacity/usage is labeled unknown.
Replay selects the latest main-request usage, never an auxiliary summarizer sample;
auxiliary-only spend does not turn unknown context into a measured zero.
The **Try again** action is offered when the last turn failed, as an explicit new
turn rather than a silent replay of possibly side-effecting tools. Automatic
transient request retries follow the core
[provider policy](provider.md): each emits a visible notice with the retry count,
delay and error while Stop remains available (the Send button with nothing
drafted, or Escape in the box). Retry notices clear when the response
finishes, fails, is stopped or disconnects; they are not conversation items.

## Protocol

The browser speaks [Connect](https://connectrpc.com) to one service,
`bruh.web.v1.BruhService` (`proto/bruh/web/v1/web.proto`), mounted at
`/rpc`. Terminals use the same typed Protobuf service and `Watch` stream with
binary gRPC framing over h2c: [attached](daemon.md) ones over the daemon's
owner-only Unix socket, and the default interactive terminal over an in-memory
pipe to the host in its own process ([the embedded host](daemon.md#the-embedded-host),
RFC 0037). The protocol is every interactive frontend's. There is no second daemon protocol or exact-build handshake. The proto
is the contract and its comments are the reference; `buf` generates the Rust
service/client and browser types (`just web-proto`: buffa and connect-rust for
Rust, protobuf-es for the browser), and the output is checked in so `cargo build`
needs neither. Login, logout and upload bodies stay plain HTTP under `/api/`.

Core types stay ordinary Rust values in the host; conversions at the web boundary,
one way (nothing converts a message back into core's value: the browser and the
terminal both render the messages), supply typed usage/timing, numbered turns, action outcomes, inbox/delivery state,
tasks and plugin catalogs alongside the transcript. The browser need not draw
every field the terminal uses. Existing JSON tool argument, presentation and
result-metadata payloads do not turn this into a core serde transport. What a
call did beyond its text (its commits, pushes, merges, test runs, schedule
changes, skill loads and messages sent, and what a script's calls amounted
to, `ScriptActivity`: [scripting § Presentation](scripting.md#presentation))
is typed:
each is a message of `proto/bruh/web/v1/effects.proto` in
`ToolResult.effects`, a `google.protobuf.Any`, and the presentation JSON beside
them does not repeat them (nor does a `TaskUpdate`'s). The set of kinds is open:
a client shows the ones it knows and skips the rest, so a new kind needs no
change to `ToolResult`. Proto3 JSON names an `Any`'s message by type. The
server installs the type registry where it makes the first effect, so none is
written without it. The browser's JSON transport resolves the known messages and
reads any other name as an empty message it then skips, rather than failing the
whole response; the terminal's binary gRPC needs neither. Core keeps them inside its presentation and
journals them there; the web boundary moves them out and, reading a result back,
in again. Provider
opaque state stays on the server. Schema compatibility, not executable identity,
governs whether a client can use a daemon; this is not a promise of arbitrary
cross-version feature parity.

Commands are unary and return no transcript state to apply; creation and fork
responses identify the new conversation and fork cutoff. Conversation state comes
from one server stream, `Watch`: a snapshot of the conversation first — every
agent's status, settled transcript (or a validated cached prefix plus its missing
entries) and output still being written — then each
change, in order, named by agent. A client replaces its state whenever a snapshot
arrives; the server sends a fresh one, rather than dropping updates, to a watcher
that fell behind. Watch starts streaming before conversation setup and replay
finish: if opening is pending, an immediate heartbeat and further heartbeats every
20 seconds keep the browser from mistaking a slow restore for a dead connection.
Heartbeats may precede the initial snapshot; they carry no conversation state and
do not enable commands. The same heartbeat interval keeps idle streams open through
proxies after opening. Every `Watch` stream, a browser's or a terminal's, gathers streamed text: a
text or reasoning delta waits up to 16 ms for the deltas of the same kind from
the same agent that follow it, and goes out as one delta with their text
joined, in order, under the last one's sequence number; the first other update
ends the wait and follows it. A provider can stream hundreds of deltas a second
while a browser or a terminal shows text at most once a frame, and every message
costs an encoding (and, to a browser, a compressor flush) on the server and a
decode on the client (RFC 0037 measured it at a quarter of a streamed turn's
CPU). Every other update goes out as published, with its own sequence number.
An attached terminal holds updates after the sequence a request returned until
its next frame; a gathered delta counts as its last part, so text gathered
across that sequence waits for the frame with the rest (16 ms later at most). An open failure still ends the stream with its original
Connect error. Opening remains owned by the stream: disconnect or server shutdown
cancels an unfinished open, rather than leaving an untracked setup job. Because a
command's effect only ever arrives on the stream, a command and the view cannot
disagree, and a second tab is simply a second watcher.

A script's calls past the itemized prefix its result carries come from the
journal's call log ([scripting § The call log](scripting.md#the-call-log)):
`ListExecutionCalls` returns a range of one execution's calls (the agent's, the
root's when unnamed; the outer `call_id`), every call or one activity group's
(`kind`, and with `KIND_TOOL` a tool `name`), `offset` counted within the
selection, at most 200 a page (100 when `limit` is 0), in ordinal order, with
the selection's `total`. Itemized calls are in the log too, so the log alone
pages everything in order; a group's itemized calls are its first, so a row
pages from `offset = itemized.length`. A call's `arguments_bytes` and
`result_bytes` give the full size when its text is clipped, `bare` that the
log was past its bound and kept neither, and the page's `unrecorded` how many
of the execution's calls the log only counted. The web sends
`expected_total`, the script's call count from its result (itemized calls
and the count of the rest); a log that knows of a different number of calls
under that call id holds another execution with the same id (or lost some of
this one's) and the answer is `FAILED_PRECONDITION`, shown like any other
failure to load. It reads the store, not the
live conversation, so a closed conversation answers too. A conversation,
agent, journal without a call log (one written before it existed, or whose log
is gone) or execution the log does not have is `NOT_FOUND` with a message the
web shows where the calls would have been (`Could not load the remaining
calls: …`), keeping the counts and the itemized calls. Its admission is
`GetTranscript`'s: the server's authentication and a valid conversation id.

The browser retries dropped or truncated read-only unary responses (`GetAccount`,
`ListProviders`, `GetModelInfo`, `ListConversations`, `GetTranscript`) at most twice, after
200 ms and 800 ms. Cancellation interrupts both backoff and the request; server
validation, authentication and response-decoding failures are not retried.
Commands, quota reads and Watch are excluded: commands are never silently
replayed, quota stays human-demand, and Watch owns its reconnect loop. The
sidebar follows `WatchConversations` (see [Projects](#projects)), which owns its
reconnect loop too; logout and unmount close it.

The browser reconnects `Watch` automatically after transport loss (the attached
terminal does not), but a permanent conversation open failure such as
`FAILED_PRECONDITION` stops automatic reconnection. The browser
keeps that conversation selected, shows the server's diagnostic, disables commands,
and offers an explicit retry. It does not replace the failed conversation with a
new empty one or describe a saved-session error as a network outage.

When a conversation enters `SessionSwitch` (`PREPARING` or `CLOSING`), the
interface disables sending on the outgoing conversation and — once teardown
exceeds 300 ms — displays a live reverse countdown (`10s → 0s`, then
`finishing…`) ticked from the local monotonic
clock off relative `remaining_ms`, along with remaining background job counts
and a **Switch now** button that escalates teardown to `SIGKILL`. On
`SessionSwitch(SWITCHED)`, the browser resets any open child-agent view,
replaces the URL to `/c/<target_id>` via `history.replaceState`, and opens
`Watch(target_id)`.

### Transcript windows

A snapshot carries every agent's whole state — status, cost, delivery, output
still being written — but only a window of its settled transcript: the latest
entries, so that opening a long conversation costs what is on screen, not what it
has ever done. `Agent.transcript_start` is the index, in that agent's full
transcript, of the first entry sent; zero means the window is the whole
transcript. The host retains tool-result bodies by reference to the underlying
core payload; it copies the body into a protocol entry only when publishing that
entry. Entries settled after the snapshot are appended to the window as
usual; a window only ever grows at its end by updates and at its start by asking.

A window is whole turns, latest first — a turn starting at a user-role message, of
any origin — added while the window stays within its byte budget (encoded entry
size), when those turns fill at least half of it. Otherwise — the latest turn
alone exceeds the budget, or the turns that fit are a few short replies before a
long one — the window is the latest entries within the budget. A window is cut only where no tool result after
the cut answers a call before it, and is never empty while the transcript is
not. The root's budget is 128 KiB; every other agent's is 16 KiB, enough for its
latest answer, since it is not on screen until the human opens it. What the
client needs from outside the window is sent beside it: `Agent.last_prompt`, the
latest message the human typed, which **Try again** sends again.

`GetTranscript(agent, before)` returns the window ending just before index
`before`, by the same rule with a 128 KiB budget, and its start. Each agent's view
carries a random `transcript_epoch`, sent in the snapshot; a request naming
another epoch — the conversation was reopened or the agent recreated since —
fails with `FAILED_PRECONDITION`, and the client drops the reply, as it does one
for a window that has moved since it asked. The client loads the whole history
before exporting a conversation.

Earlier entries load as the human scrolls toward them, with no button to press:
while the open agent's window does not start at zero and fewer than three
screens of transcript lie above the view, the client asks for the page before
it, one page at a time, and asks again once that page is shown if the view is
still that close. Scrolling up therefore meets entries already there; it reaches
a **Loading earlier messages…** row only by outrunning the pages. Nothing loads
for a transcript that is not on screen, or before the conversation's snapshot
has arrived. A page goes in above what is shown without moving it: the first
element not above the view keeps its place. Blocks off screen skip rendering,
except those within two screens of the view, which are laid out ahead so their
real heights replace placeholder ones out of sight; what is on screen keeps its
place while they do. A reply for a moved window is
dropped and the request repeated shortly after against the current one; any
other failure shows in place of the loading row, with **Try again**, and stops
loading until pressed or the stream reconnects.

### Browser transcript cache and resume

The browser keeps a best-effort, versioned IndexedDB cache of settled transcript
entries, scoped to this origin. It retains at most 20 recently used conversations,
1,000 entries and 2 MiB per conversation, and 20 MiB overall, evicting least
recently used conversations first. Each retained agent window is contiguous and
never splits a tool result from its call. An exchange too large to fit is not
cached. Cache writes are coalesced, not performed for every streamed token.
Storage being unavailable, full, corrupt, or evicted never prevents a conversation
from opening. Authentication must succeed before cached transcripts are displayed;
logout or authentication expiry clears the cache. The cache contains sensitive
conversation text on this browser profile, not credentials. It is a disposable
read optimization, never the journal or authority for conversation state.

`WatchRequest.transcript_cache` names each cached agent's transcript epoch,
revision, start and exclusive end. A request admits at most 256 cursors, with
unique agent names of at most 64 bytes; unknown agents are ignored. The server
accepts a cursor only for the same epoch and revision, with valid bounds, and when
the missing suffix fits that agent's normal snapshot byte budget. Every tool
result in that suffix must have its preceding call in the cached interval or the
suffix; an absent or trimmed call forces an ordinary replacement window. An accepted
agent has `transcript_resumed` set, `transcript_start` equal to the requested end,
and only its missing entries.
The client joins these to exactly the cached window it offered. No missing
entries means no transcript payload. Other agents independently receive normal
windows. A transcript revision changes whenever a settled entry is enriched in
place (a tool result, or reasoning stamped with its thinking time); snapshots,
entry updates and the status whose step's usage stamped reasoning carry it, so a
disconnect cannot hide an enrichment behind an unchanged entry count. Reopening a server-side
conversation changes its epoch and therefore falls back to a normal window.

Every snapshot still replaces the agent tree, status, delivery, last prompt and
unfinished output from the server; none of these are restored as live runtime
state from browser storage. Reconnect therefore cannot replay commands or leave
stale streaming text beside a completed answer. Unsolicited snapshots (including
lag recovery) remain ordinary replacement windows, never deltas against an old
request. Earlier pages may extend the cached window only when epoch, boundary and the
request-time transcript revision still match; an intervening enrichment discards
the page rather than labeling stale entries with a newer revision. Cached content may be shown while reconnecting, but commands remain
disabled until the server snapshot arrives.

While restoring a conversation, a visible **Loading messages…** status and spinner
remain through cache reads and the arrival of snapshot bytes, even when cached
messages are already visible. Send also shows a spinner and stays disabled, while
the draft remains editable. A fresh applied snapshot clears the loading state;
a connection failure or writer conflict replaces it with the offline or in-use
state instead. History not yet loaded is not presented as an empty conversation.
Once a live snapshot has shown a conversation, reconnecting keeps its layout — an
empty one stays on its welcome page — so the composer, its pending attachments
and an open file picker's input are not replaced. Returning to the tab, as from a
phone's file picker, may reconnect at any time. The loading layout and the
transcript share the composer's place, so a draft begun while messages load
survives their arrival.

### Compression

Unary responses use Connect's own HTTP compression. The `Watch` stream is
compressed at the HTTP layer instead (`Content-Encoding`), since browsers decode
that natively and cannot decode Connect's per-message compression: brotli, then
zstd, then gzip, the first the request's `Accept-Encoding` allows. The encoder
keeps its context for the life of the stream and flushes after every frame, so
compression never delays an update or a heartbeat. Browsers offer brotli and
zstd only to HTTPS origins; over plain HTTP the stream is gzip.

Embedded frontend files over 1 KiB (scripts, styles, HTML, SVG) are compressed
once per server process, on first request, with brotli quality 9 or gzip level
9, whichever the request accepts first, and the copy is kept for later
requests. Already-compressed formats are sent as they are.

### Rendering cost

The page's work must not grow with what is not changing. While a response
streams, only the streaming block re-renders:

- Streamed text alone is rendered at most every 32 ms; any other update is
  applied on the next frame and takes the waiting text with it. Waiting uses a
  timer, never an unused animation frame.
- The sidebar, composer and model picker are memoized with stable callbacks, so
  streamed updates do not re-render them. The conversation list renders its
  first 60 rows and 150 more each time its end comes within 600 px of view; a
  row's options menu is built when first opened.
- A growing message keeps its earlier Markdown blocks and re-lexes only its last
  few; incomplete Markdown is repaired in the last block only.
- Syntax highlighting uses Shiki's JavaScript engine, caches results, and
  highlights one block per task. A code fence that is still growing shows its
  earlier highlighting at once with only its new lines plain, and is highlighted
  again at most every 200 ms.
- Transcript blocks other than the last skip style, layout and paint while out of
  view (`content-visibility: auto`).
- A closed disclosure inside a script's card — an activity row, its list of
  calls, one call — builds nothing inside it until it is opened, so a card
  costs its heading and summary lines, not its calls' highlighted arguments and
  results or its diffs. Opening one builds it then, and it stays built when
  closed again, keeping the calls paged into it and what was opened inside.
- KaTeX loads when a message first contains `$$` math, Mermaid when a diagram is
  first drawn; until KaTeX arrives, math shows as its TeX source.

## Forking

**Fork** branches the currently hosted root without waiting for its provider,
tools, compaction, or turn to finish. `ForkConversation` accepts a source
conversation ID and a client-generated UUID idempotency key; it returns a new
conversation ID and the source incarnation, generation, publication and record
count that identify the captured cutoff. It never submits a message. The browser
opens the new conversation with its own empty composer; the source text draft is
retained, and pending attachments are not copied. A visible warning explains that streamed text,
queued input and later source results are excluded, and that both conversations
still share working files and external services.

Capture reads core's immutable committed snapshot, not the browser transcript or
an active journal. A host-owned job continues after an HTTP disconnect, persists
one fixed prefix and fork provenance, then constructs a fresh factory root with
its own registry, execution ownership, resources and agent tree. It attaches the
destination writer before replay and inherits the captured effective provider,
model, effort and cwd. Historical spend is retained; prompt measurement starts
unknown. The source may close after capture without cancelling the fork.

The key determines a destination identity. Retries reuse the same captured job or
durable provenance, including after server restart, and reject reuse for another
source. In-memory job associations are bounded to 128. Successful results expire
from memory after an hour because persisted provenance remains authoritative.
Failed keys retain lightweight source associations: retry may only recover an
already published matching destination, never capture again. Without a published
destination the key is terminal; after an hour it reports expired. In either case
a separate fork requires an explicit new key. Failed associations remain bounded
tombstones for the host lifetime; overload rejects new keys rather than evicting
an unpublished association and silently reviving it. Server shutdown stops admission and gives owned fork jobs one bounded graceful
interval, then aborts and joins unfinished construction futures before closing
all conversations. Async construction resources must revoke on emergency Drop.
Blocking journal staging competes with cancellation at a prepublication CAS gate:
if cancellation wins, no destination files are published; if publication wins,
the complete destination may remain for retry recovery, never deleted as a partial. An unhosted saved source is loaded read-only under a shared read lease, without
constructing a source agent, writer or replay repair. Its cutoff uses a `saved-`
incarnation and zero generation/publication, with the logical record count as the
durable position. Saved settings sidecars are replay metadata, not a coherent live
records-and-settings publication. This is not advertised as a published live
snapshot. A source
hosted by another process fails with `ABORTED` while its writer lease is held. Ordinary `Send` is used for the first thought in a fork; retries of
fork creation cannot duplicate human input or tool execution.

The terminal uses the same RPC (Ctrl-F, [panels](panels.md#forking)) and opens
one watch of the returned conversation, on a daemon or its embedded host.

## Ownership and persistence

Conversations live on the server, not in a connection. Watching or sending to one
opens it: setup, agent, tasks and MCP belong to the conversation. The root runs in
its own loop ([input](input.md#the-roots-loop)): `Send` queues input in its inbox,
where it joins a running turn at its next boundary or starts one; `Stop` stops the
running turn and its interrupted calls are answered. Closing every tab stops
nothing. A conversation nobody watches whose agents are all idle, with no queued
input or outstanding owned operations, is closed after ten minutes, its resources
released. Closing — idle reclamation, delete or session switch — ends the root's and
every agent's processes gracefully before stopping the root's loop
([lifecycle](lifecycle.md)); the journal is the record and opening it again resumes it.
Server shutdown instead *suspends* each conversation (RFC 0035): the root's
running turn is neither stopped nor recorded as ended, so its journal still says
it is running; its processes still get their grace. Opening such a journal
continues the turn (`Agent::recover`) whether or not a client is attached, and
the server adopts them itself at startup and every 30 s unless started with
`--no-resume` ([daemon](daemon.md#continuing-work-after-a-restart)). Explicit
background execution can continue after a model turn ends, so that ending does
not make the conversation idle for reclamation. Eligible human input can
[hand off an interactive script](scheduling.md#foreground-background-and-wait-deadlines)
even with an explicit deadline; feedback cannot. Queued input does not release
direct Bash calls, inline-only work or blocking collections. The root and
descendants' operation authorities, not delayed display events, determine whether work is still running
or holds an uncollected result. Read-only activity handles do not keep those
operations alive when their actual owner is shut down. Setup and cleanup are awaited on shutdown. Session writers
enforce exclusive leases. A conversation another bruh process is writing (a
terminal resumed it, say) is in use, not missing and not a lost connection: `Watch`
and every command naming it fail with `ABORTED`, nothing is set up or queued, and
the browser says so in place of the transcript and composer, offers no new
conversation to type into, and looks again every few seconds (or at once, on
request) so the conversation opens there as soon as the other process lets go.
Provider/model/effort changes and compaction are queued
core actions, applied between turns; a selection is validated before it is queued. The transcript projects
original journal Items, not compacted model context. Provider opaque blobs never
reach the browser. New conversation IDs are UUIDs; resumed journals may have
other validated session stems. IDs never contain directory separators or name
arbitrary host paths. The socket-only resume path is described in [daemon](daemon.md).

Each conversation has a link, `/c/{id}`. The server serves the app shell, which
holds no conversation data, for every such path whose ID passes that same
validation; other paths under `/c/` are not found. Opening a link, after signing
in if need be, opens that conversation. A link to a
conversation the server does not have fails in place like any missing
conversation and creates none, unless this tab created it. If the server
never materialized its journal, after a restart the tab starts a new one in
its place, in the picked project (replacing the history entry), or goes home
if it cannot. Preparing the working marker or naming a conversation can
materialize its journal before any records have been appended. The address follows the open
conversation, and is `/` at home: choosing, creating or forking one, or going
home, adds a history entry, so Back and Forward move between conversations and
the home page.

The same server serves attached terminals on its [daemon](daemon.md) socket,
over the same conversations and `Watch` stream: a terminal and a browser on one
conversation are two watchers of it, not two writers. Ordinary `bruh` without a
daemon builds the same server in its own process, with no listener, and runs
its terminal on it through the same service. `bruh daemon` binds only the socket unless `--web`, `--http` or
`--listen` enables HTTP; `bruh web` enables HTTP and binds the socket best-effort.
An attached terminal opening a new conversation can request a terminal profile;
viewing a conversation through another frontend does not change its profile.

Sessions across the store (`~/.bruh/sessions`) are listed and loadable;
the saved workspace and provider are restored on resume.

## Automatic conversation names

Persistent root conversations on a name-capable backend receive concise model-
generated names through core's preemptible idle maintenance. The first useful
completed human turn may establish a name; greetings can defer with `null`, and
later task information can refine an automatic name. Durable attempt cursors keep
reopening and auxiliary work from repeating an attempt. Naming does not create a
turn, stream a chat message, block `Send`, or change measured context; its usage
remains auxiliary accounting. `Stop` while idle cancels maintenance.

The web frontend never persists a clipped first message as a name. Until a real
name exists the UI uses its generic conversation label. Manual rename and explicit
clear pin automatic naming off, including across reopen; a late automatic result
cannot undo them. `SessionNameChanged` is applied only for the current root path
and generation and a newer metadata revision. `Title.revision` and
`Snapshot.title_revision` carry that revision through Watch; clients update the
matching sidebar row and reject older title observations, including delayed list
responses, so the next manual rename uses the revision actually displayed.

## Projects

A conversation's cwd is its project, and every listed conversation names it. The
browser groups conversations by project and gives each project a colour and a
shape (an icon) derived from its name, so that it looks the same everywhere and
from one visit to the next: tiles in the sidebar and on the home page, a badge
on every conversation, a pill and a stripe on the open one. Colours are spread
over the busiest projects first, so the first twelve never share one. Named colour
preferences take priority over automatic allocation: `gaming` uses
violet, and `family` uses magenta, regardless of
conversation count. Within the first twelve, these colours are reserved before
the remaining projects are assigned theirs. Picking a
project opens its page, a new conversation there, and new conversations start
there; the choice survives reload. The server's own cwd is always a project, even without
conversations. The sidebar lists every conversation, whatever project is picked.
**Only this project**, below the search, narrows it to the open conversation's
project; that choice also survives reload. A project can be starred, from its
card on the home page or its own page: starred projects lead the sidebar's
tiles and the home page's cards, always shown even while the list is folded,
and the sidebar's tiles mark them. Starring never changes a project's colour.
The stars are this browser's choice, kept in local storage like the picked
project, and followed across its tabs. A conversation can be pinned, from the
small pin beside its options in the sidebar (on hover; on touch, from the
options menu) or beside its row on its project's page: pinned conversations
lead the sidebar's list under a **Pinned** heading of their own, and lead the
project's page, always shown even while it is folded. Pins are kept like the
stars, in this browser's local storage. Expanding the project list never
makes search or conversation history unreachable, even on a short screen.
Ctrl/Command+K opens and focuses search. With a search query, Enter opens
the first match. Down focuses the first result; Up and Down move between
results. Up from the first returns to search. Escape in search clears a query
before closing the drawer on a phone. Ctrl/Command+Shift+O starts a new
conversation under the same conditions as the button. These shortcuts don't
act through a dialog, menu or the phone's browser sheet.

The list is live. `WatchConversations` sends the whole list first, then each
change as whole changed rows and removed IDs, with the same heartbeats as
`Watch`. Every process writing the session store records its activity in the
store's catalog, so the server watches the catalog rather than its own
conversations: one shared poller reads it every second while any list stream is
open (and at once after this server creates, forks or renames a conversation),
and stops when none is. Each stream compares the latest list with what its
client already holds, so a slow stream skips intermediate lists without missing
a change. A client replaces its list when a snapshot arrives and reopens a lost
stream with backoff; title observations keep their revision guard.

Rename uses the session store's
revision check. The model picker is AI Elements' ModelSelector: a popover
growing up from the composer's model button (instant, no backdrop). That button
opens it and, while it is open, closes it; the workspace menu's Model settings
opens it there too, with one searchable list of every configured provider instance's models,
grouped by instance under its vendor's logo (bundled, never fetched), the
current instance first; below it the chosen model's reasoning effort, context
window and quota, and Compact / Use model. It loads each available instance's
list when it opens, and the chosen model's details once a model is known. Its
height is fixed so filtering never moves it. It has no trigger in the top bar:
the composer's model button opens it (AI Elements' trigger: the vendor's logo,
the model, then its effort, and "pending" while a change waits for the turn to
end), as does the workspace menu's Model settings. Focus search on a fine pointer, not
on touch where doing so would raise a keyboard. Closing with Escape returns
focus to the opening control. Unconfigured providers are shown as unavailable;
credentials remain on the host. Validate provider readiness, model and effort
before queueing the change. Provider/model/effort choices use a frontend-owned,
atomically replaced settings sidecar and survive reload. Provider identities are structured
`{type, name}` pairs in the protocol, the settings sidecar and journal metadata;
bare strings are not accepted. The picker distinguishes configured instances of
the same provider type. Catalog, context-window and quota observations are keyed
by the complete pair, never by type alone. Metadata requests may omit the
provider to use the server's default instance; configuring a conversation requires
both components. Sidecars without a provider use the journal's structured ID.
Chats are retained on disk; destructive deletion is not offered.

### Provider setup

[Provider setup](setup.md) replaces the projects on an empty workspace only
when `ListProviders.first_run` is true. Saving there starts the first conversation.
**Set up** under Providers always opens the picker deliberately to change the
default without starting a conversation. If `CreateConversation` returns an
unchosen `ProviderNotReady` detail, check `ListProviders` for the same first-run
permission before offering the picker. Otherwise show the error and point to
**Set up**. A failed or missing check cannot open setup. After a first-run save,
retry that creation once, in the same directory. Dismissing setup drops any
entered key and cancels pending requests.

### Provider sign-in

The home page’s provider rows and the model picker offer **Sign in** for a
configured provider instance that is unavailable and supports interactive login.
Sign-in runs on the host. Open the authorization link in your browser; if the
redirect cannot reach the host (for example, when browsing from another
machine), paste the final redirect URL or code in the sign-in form. Completion
refreshes provider readiness and the picker’s catalog without changing the
conversation’s selection or replaying a request. Cancel or leave the panel to
stop waiting and cancel the attempt.

Authorization links and pasted values are transient: they do not appear in
conversation state, journals, cached views or diagnostics. The link opens in a
new tab without a referrer. The flow uses the [same scoped RPCs as the
attached terminal](daemon.md#provider-sign-in).

## Agents

A conversation is a tree of [agents](agents.md): the root, and those agents create
with the `agents` tool, persisted beside the root's journal and restored when the
conversation opens. Every agent is on the `Watch` stream: its status (state, phase,
current call, model, spend, context, who it is answering, the computer it is
attached to — see [computers](computers.md#indicator)), its transcript and its
live output, the same shape as the root's. The browser lists them beside the
transcript, displaying each agent's current model beside its name, and shows any
one's conversation; what is typed there goes to that
agent's queue as the human's input (`Send` with `agent`). The browser and terminal
controls stop running turns; the named Stop RPC and `agents stop` can also
settle idle held replies. Human input to any agent unpauses agents paused for want of it.
Deleting an agent deletes those it created; the root cannot be deleted.

A message from another agent or session arrives typed: `Message.sender` names
the sender, its kind (request, note, reply, handoff), the request's id (for a
reply, the first request it answers), whether it came from another session (or
an external client or schedule), the sending session's id when it has one, and
the header as written. `Message.text` still starts with that header, so a
reader that does not know `sender` (an older browser or terminal) shows the
message as before; one that shows the sender leaves exactly `sender.header`
out. The server reads the headers of
[agents](agents.md#requests-notes-and-replies) and
[session messaging](session-messaging.md#notes-and-explicit-requests); the
browser falls back to reading them itself from an older host. A script's
`MessageSent` effects are cards under its call: to whom, as what, a one-line
preview and its status (queued, answered, failed), opening to the message and
any answer. A reply links to the card of the request it answers, sent to that
agent with that number (a script's message, or an agent's start with its task):
the latest such card before the reply, else the first after it (a background
script's cards come with its collection, which can follow the reply). A reply
whose request has no card on the loaded page (an earlier page, a direct
`agents` send) names the request as text. An incoming session request shows
its id, which only its sender can wait on.
On phones and touch screens the agent list starts collapsed to leave room for
messages. The heading still shows counts of running, paused and failed agents.

Input delivery is a separate runtime projection, not an inference from status or
chat bubbles. `Agent.delivery` and the `AgentUpdate.delivery` change carry core's
[scheduling ledger](scheduling.md#delivery-ledger-and-active-blockers): input IDs,
owner/generation, queued/accepted/submitted/discarded states, command blockers and
current provider/tool/operation waits. Reconnect snapshots read the owning inbox;
older revisions cannot overwrite them. Queued entries carry a bounded message
preview; accepted history records identity and disposition, not another copy of
its message, and submitted is not a read receipt. This ephemeral state does not
enter transcript bubbles or exports.

Unsent attachments belong to the selected conversation and are cleared when switching
chats, including between empty conversations, but not by reconnecting. Text drafts
remain scoped to each chat and are kept in localStorage until sent or signing out
(an expired sign-in keeps them), so they survive a phone's browser restoring the
page after the system ended it in the background, which empties sessionStorage.
A conversation works in the server's cwd or in a known project: the cwd of a
conversation already listed. `CreateConversation` accepts no other directory, and
not one that has since disappeared. A conversation takes no MCP commands of its
own; the host's servers are configured from the home page.
Host-configured builtins, skills, compaction and MCP are available. The native
`browser` tool is also registered when Firefox is available, using the same
browser flags and environment configuration as terminal sessions; `--no-browser`
disables it. Each conversation constructs its own lazy browser tool and
`BrowserCatalog` before its registry is shared with descendant agents. Creating
or resuming a conversation does not launch Firefox or import a personal profile;
existing browser profile selection remains the host's explicit authorization.
Reopened conversations use the newly constructed registry, not a saved tool
catalog. Desktop tools are not installed in the web frontend.

### The live browser pane and `<bruh-browser-activity>`

Each conversation's browser tool carries a `BrowserCatalog`
([browser spec](browser.md#live-viewing-human-takeover-and-repro-recording)),
which lists the root's browser and every agent's as soon as their tools exist.
The web UI shows them in a live Browser pane: a resizable split pane on
desktop, a full-height sheet with its controls at the bottom on phones. The
pane, and the top bar's Browser toggle, belong to the agent whose conversation
is viewed: viewing another agent shows its browser, and stops the stream and
frames of the last; an agent whose browser is not running can have it opened;
one with no browser tool gets a pane that says so, with nothing to open. The
toggle shows while the conversation has any browser, its state (running, the
human in control, none) that of the viewed agent's. Takeover, marks, private
mode and input act on that browser, and the composer offers its recorded
steps, which go with a message to that agent. While
the sheet is open the chat behind it is inert, and opening it or taking
control on a touch screen moves focus out of the chat: nothing typed for the
page can reach the composer (a password once did). Viewer
pixels never enter `Watch` or the transcript cache, and only a mark the human
asks for writes a keyframe to `~/.bruh/screenshots/`. The pane's module loads
on demand, ahead of time once a conversation has browsers, and a module that
fails to load offers to try again rather than taking the page down.

- **Status on `Watch`.** The snapshot's `browsers` and the `browsers` update
  carry the whole list — running, headless or in a window on the host, tabs
  and titles, the agent's active tab, control, private mode, steps recorded,
  native streaming available. The
  server publishes when the catalog's revision changes, coalescing a burst over
  80 ms, and asks a watched, running browser every 2 seconds for what changes
  unannounced, such as titles; it publishes only what differs. The UI never
  assumes a command took effect: control flips when `Watch` says so.
- **Media.** `StartBrowserStream` returns Firefox's complete WebRTC offer and
  `AnswerBrowserStream` takes the page's answer; video then flows from Firefox
  to the page directly, over the LAN or Tailscale, with no relay. The offer
  ranks Firefox's candidate on the address the request reached this server by
  first: the address the viewer can reach this host at.
  `SwitchBrowserStream` shows another tab; `StopBrowserStream` ends one. While
  the video connects, or when it cannot (a viewer behind a proxy, no UDP), the
  pane shows JPEG frames from `GET /api/browser/frame?conversation=&agent=&tab=&quality=&since=`:
  plain bytes rather than a base64 RPC, `204` when the pixels are those of
  `since`, `409` when Firefox is not running (the pane offers to start it),
  `502` with the reason when a capture failed (shown, retried with backoff),
  cookie-authenticated like every `/api/` call. `GetBrowserFrame` is the same
  frame as an RPC for a client with only the service, the attached terminal:
  `unchanged` for `since`'s pixels, `FAILED_PRECONDITION` when nothing runs,
  `UNAVAILABLE` when a capture failed, the same bounds but a quality of 1 to
  100 (the route clamps one up to 255); binary protocol
  only, as `BrowserInput` (its `quality` is a JSON number). Frames are the fallback for
  links WebRTC cannot use, often a phone's, so they keep within a budget:
  new frames spend at most ~400 KB/s (an unchanged `204` costs nothing), JPEG
  quality steps down 80 → 65 → 50 while the frames' size is what sets their
  pace (through the budget's wait, or a link too slow to carry them, measured
  by how long their bytes take to arrive; not the link's latency), before
  their rate slows, and back up once, for a few seconds, no frame was held
  back and new frames spent under half the budget. A stream gets 15 seconds to be
  set up, both sides' ICE gathering included, then 5 to render its first
  frame; one that does not, fails, or stays disconnected for 3 is torn down
  and retried with backoff. Streams stop when the pane closes or the page is
  hidden. Only one tab switch is in flight per stream, and the stream ends on
  the tab the pane shows.
- **Control.** `ControlBrowser` takes or returns control, turns private mode on
  or off, marks a moment (a note and a keyframe the model can open), or discards
  recorded steps. `OpenBrowser` starts Firefox without an agent action. While
  the human holds control, `BrowserInput` carries their pointer, wheel, keys,
  typed text, navigation and tab commands, in order, one request at a time with
  later events batched behind it. It is the one request with JSON numbers, and
  the server cannot decode JSON numbers — serde_json's `arbitrary_precision` is
  on in bruh's build, and the generated JSON codec does not support it — so the
  UI sends it in Connect's binary protocol. Keyboard input goes through a
  hidden field, so IME composition, paste and phone keyboards work; on touch
  screens a tap clicks, a drag scrolls the page, a pinch zooms the view and a
  long press right-clicks, and a keys bar offers Esc, Tab, Enter, Backspace and
  arrows. After events that end a click, `BrowserInput` answers whether focus
  is now somewhere to type (`editable`), so a tap on a field in the page raises
  the phone's keyboard as the page itself would, and a tap elsewhere puts away
  a keyboard a tap raised; one opened with the keyboard button stays. iOS opens
  a keyboard only from a gesture, so there the button does it. On a Mac, the remote Firefox being Linux: Command alone with an
  arrow, Backspace or Delete is the line or document move it is on a Mac (Home
  and End, Control+Home and Control+End, deleting to the line's start or end;
  with Shift, selecting), other Command shortcuts map to Control, and Option
  alone with Left, Right, Backspace or Delete maps to Control with it, a word
  move there. Option with Command or Control is sent as the chord it is.
- **Handover.** `Send` takes the steps recorded in that agent's browser and puts
  their block between the human's text and any attachment manifest; a message
  may be nothing but steps. A colon command the root runs takes none: it is an
  instruction to the harness, not a message, and whatever it gives the model
  (`:skill`'s request, say) is its own text. If the message is refused, or the call is abandoned
  before the message is queued, the steps go back to wait for the next one. `entry` strips the block from the human's text and
  sends its summary as `Message.browser_activity`, which the transcript shows as
  a collapsed "Browser activity · N steps" card. The composer shows the steps
  waiting to go, with a discard button and, while the human still holds
  control, a way to return it.

### The live phone pane

A phone connected to the host (over `adb`) gets a Phone toggle in the top bar,
shown while `GET /api/phone/devices` lists one (polled every 15 s). The pane takes
the browser pane's place; opening one closes the other. It is the machine's
phone, the same in every conversation: video over the `/api/phone/stream`
WebSocket, decoded with WebCodecs, and — after Take control — the person's
touches, wheel, keys, typed and pasted text. The stream socket is
same-origin-checked like `/api/speech`. Protocol, ownership and what the agent
is told are in the [phone spec](phone.md#live-view-and-takeover).

### Background tasks

The session panel's Tasks section sits below the agents. It appears once the
root has started a background task and stays for the life of the
conversation; its heading counts them all, those running and those ready
(results waiting to be collected), and folds it. It lists every task, newest
first: what it was started with on one line (a bash command as typed, a
script's line count and first line), then its state (queued, running, ready,
finished, failed, cancelled), tool, number and time, which counts on while it
is open. A task opens in place: its one line becomes the command or source
whole (once, not repeated below), then its other arguments and its output.
Where its result went is left to the state word; the panel does not explain
collection. One task is open at a time, and its output streams only while
the panel is on screen: each open output is a connection, and a browser has
few to a host. Like the terminal's
[tasks panel](panels.md#background-tasks) it is read-only and lists the root's
tasks, the ones the status counts.

A task's output is its stdout and stderr from the start, interleaved in the
order they were read, stderr in the error colour, streamed while the task runs
and following the end unless scrolled up; it can be copied. It is drawn as a
terminal would leave it: a carriage return redraws the line, escape sequences
are dropped, including one a read cut in two. The browser keeps about 20,000
lines and 2 M characters, a single line at most 256 Ki characters (its end),
and forgets a half-written line it trimmed. While open it is
`WatchTaskOutput`: everything kept so far, then
each new piece (gathered for 50 ms, at most 256 KiB a message, a heartbeat
while quiet), ending with `ended` after the task has. Each chunk carries its
byte offset, and `end` is where the next message starts (exclusive), so a
dropped stream resumes with `from` set to the last `end`,
and a chunk that starts past the previous one's end follows output that was not
kept. Watching never opens a conversation; a task the host has no output for
is `NotFound`.

The output is display state in core (`bruh_core::task::output`), not the
result: every operation the task table runs gets one, current for its future,
and a tool that reads a command's output as it comes (local `bash`) copies it
there. An operation admitted inside another (a script's nested call) writes to
its parent's as well, so a script's task shows what its commands printed; a
script's host calls run on tasks of their own and carry its output, or its
withholding, with them.
A call with secrets substituted in (`SecretToolWrapper`) writes none, nor do
operations it admits: its output is checked for leaks only once it ends. Each
keeps exactly the first 128 KiB and the last 384 KiB; an ended visible task
older than the newest 100 drops its output (checked whenever a task is
admitted, ends, is cancelled or is promoted), and hidden foreground
operations drop it with their entry. A command run on another computer has
none yet.

The list is `Snapshot.task_list` and then `WatchResponse.task_list`: the whole
list, replacing the last, published when a task is added, changes state, or
has its result collected, never just because time passed. An
open task's `elapsed_ms` is as of the message; clients count on from when it
arrived. A list carries the newest 100 tasks and how many older ones it left
out. Arguments that are JSON stay JSON, any string in them longer than 8 KiB
cut there and ending in `…`; others are cut whole; either way `args_clipped`
says so. Like browsers and secrets, the list is live state, never part of the
transcript cache.

## Experimental inline widgets

Web agents can publish reusable, frontend-only HTML widgets through the `widgets`
tool. `publish` copies a self-contained UTF-8 HTML build from `path` (relative to
that agent's cwd, or absolute) into `web-widgets` beside the sessions directory.
Each publication has a new immutable UUID and a title. Ordinary npm dependencies,
TypeScript, React and CSS are supported by building with normal host tools first
(e.g. Vite with `vite-plugin-singlefile`); dependencies must be bundled, not fetched
from a CDN. Publishing does not run a build, npm lifecycle scripts or widget code
on the server. Definitions are shared across this trusted account's web chats,
survive restart, and are not rewritten when reused. `list` discovers saved IDs.
Limit each HTML definition to 4 MiB, the store to 256 definitions / 256 MiB,
and each instance's JSON object input to 256 KiB. Stored instances are bounded
to 4,096 / 64 MiB. Publication is atomic; failures leave no visible partial file.
Definitions can be removed manually; old instances then show an unavailable error
instead of running other code.

`render` takes `{id, data}`, persists an immutable input instance, and returns a
small JSON `{kind:"widget", id, title, instance}` reference. This stays complete
within the scripting audit's per-call result bound even for large input. The
instance's JSON is loaded through authenticated `GET /api/widget-instances/{instance}`,
which returns `{kind:"widget", id, title, data}`. Successful direct results and
recorded nested `widgets` render calls are displayed inline outside collapsed tool
details, without needing the agent to repeat the HTML or even return the nested
result from its script. The recorded result references the durable instance,
not a browser-side side effect. Calls outside the bounded audit are not displayed;
only complete recorded references are interpreted. An assistant may also emit a
`widget` Markdown fence containing `{id, data, title?}`. Do not render
widgets from human text, ordinary code, incomplete streaming fences, or failed
tool calls. Reload and replay show the same immutable definition and original
JSON input from the server; local interactions within a widget are ephemeral.
Removing an instance manually makes that display unavailable too. This is not a tool
bridge, bidirectional agent UI protocol or persistent app-state system.

### Browser inspection and previews

Each saved input instance has a standalone preview at `/widgets/instances/{instance}`.
`render` includes this `preview_path` in its small result; web hosts also supply
an absolute `preview_url` using their configured listening address. The read-only
`preview` action takes `{instance}` and returns the same link for an existing
instance without posting another widget or changing its saved input. It verifies that
the referenced instance and definition are still available. Preview links contain
only random IDs, never input JSON, credentials or access tokens.

The preview loads the ordinary authenticated widget APIs and uses the same
`WidgetView`, iframe sandbox, message validation and original immutable input as
the inline conversation. It is selected before mounting the chat application:
opening, signing in, refreshing or inspecting a preview must not create a
conversation, send a model prompt, open Watch or spend inference tokens. An
unauthenticated visitor gets the normal sign-in form and stays on that preview
once authenticated. Missing/corrupt IDs and missing instances fail locally.
The shell contains no private input and keeps the app's restrictive CSP.

For agent inspection without copying the web account key into a browser,
`preview` additionally materializes an owner-only, self-contained local preview
under `web-widgets/previews` and returns its `local_preview_url` (`file://`).
This contains the same immutable build and input in an opaque
`sandbox="allow-scripts"` iframe, with the same input/resize bridge. Its restrictive
CSP permits bundled scripts/styles and inline media, not network requests,
workers, forms or nested frames. Input JSON is non-executable data and cannot
terminate its data container; neither HTML nor input is placed in the URL.
These inspection files are disposable, bounded to 32 / 128 MiB, and can be removed
manually without affecting saved definitions, instances or web previews.

Agents can use the ordinary `browser` tool with `fresh_profile: true` to open the
local preview, take a screenshot, read its text, click controls, and iterate on
a newly published build. The web preview remains available through normal login.
The iframe remains opaque; inspection by the browser automation transport does
not grant widget JavaScript parent DOM or API authority. Reusing saved input for
a changed build requires a new render instance; existing previews never silently
switch to newly generated code.

The authenticated metadata and frame routes are `/api/widgets/{id}` and
`/api/widgets/{id}/frame`. The UI embeds the frame with `sandbox="allow-scripts"`
(no same-origin, forms, popups, downloads or top navigation permissions). The
frame response additionally enforces that sandbox through CSP. Its opaque
origin cannot read the parent, credentials or bruh APIs; the server's write
origin checks remain unchanged. Only widget frames may be embedded by this UI;
the app shell still forbids being framed. Widget CSP allows bundled inline
scripts/styles and data/blob media, not remote resources, API connections,
subframes or workers. No widget HTML is inserted into the app DOM.

Before widget code runs, the frame installs `window.bruhWidget.ready`, a promise
resolving to the instance's JSON input, and `window.bruhWidget.data` (initially
`null`). It accepts input only from its parent window, sets `data`, resolves
`ready`, and dispatches `bruh-widget-input` with the JSON in `event.detail`.
The parent's `bruh-widget:input` message is sent after a frame's
`bruh-widget:ready` message and whenever its data changes. Frames report
`bruh-widget:resize` with a numeric `height`; the UI validates the sending window
and bounds frame height to 120–1600 CSS pixels. No received message can execute
a host action. Tool and Markdown instances use the same frame component.

## Uploads

Authenticated upload/download endpoints store data under a dedicated web upload
directory using random IDs; original names are metadata, not filesystem paths.
Images (PNG/JPEG/WebP/GIF) are decoded with bounded dimensions and normalized to a
model-readable JPEG within the existing read tool's size limit. Images larger than
2048 pixels are downscaled to fit; smaller images are never upscaled. The first frame
of animations is used. Other files are stored unchanged, up to 20 MiB each.
Uploads have a server-wide disk quota, bounded concurrent processing, and are
retained across reload/restart. Failed writes leave no partial attachment.

User turns append a server-created attachment manifest containing host paths and
instructions to inspect with existing tools. Images are delivered to the model
by the image-capable read tool; other formats use read or host tools (e.g.
pdftotext for PDFs). Unsupported extraction is a visible tool failure, not a claim
that every document format is understood. UI shows original message + attachment
cards rather than the internal manifest. Vision depends on the selected model.
Downloaded files use attachment disposition; previews are normalized raster images,
not active HTML/SVG. No arbitrary host-file download API is exposed.

## Network policy

Bind a specific loopback, RFC1918 or Tailscale IP, never wildcard/public. Tailscale
provides encrypted transport; bare LAN HTTP does not. TLS termination/public
hosting/multi-user isolation are not part of this version. Everyone with access
has the host account's tool authority: this is not a filesystem sandbox.

The CLI creates an owner-only `~/.bruh/web-token` or accepts `BRUH_WEB_TOKEN`.
Login exchanges it for a SameSite=Strict, HttpOnly cookie with a 400-day Max-Age
(a phone's browser restoring a page the system ended in the background drops session cookies); the token is not stored
in browser localStorage, URLs or logs. All HTTP API and RPC requests other than login
are authenticated. Validate Host for every request and same-origin Origin for every
HTTP RPC and every other browser write. The Unix socket instead checks the peer's
UID and grants the daemon user's authority: only that listener accepts arbitrary
existing creation directories and terminal construction options. Supplying those
fields over HTTP does not bypass its known-project restriction or authentication.
Serve assets with a restrictive CSP, no
remote images/scripts/fonts, no framing of the app shell and no MIME sniffing.
Only the isolated widget frames have the inline-script and embedding policy
specified above. Login/logout and
API responses are not cached. Static shell contains no account data.

The live browser pane adds one path that is not HTTP: WebRTC video from the
host's Firefox straight to the page, over UDP to the host candidates Firefox
offers (LAN and Tailscale addresses; no STUN, TURN or relay). It carries the
browser's pixels only, to a viewer that authenticated to ask for them;
signalling and every input travel the authenticated RPCs. Where UDP does not
reach, the frames endpoint serves the same picture over HTTP.

Bound concurrent watchers, request sizes, upload count/size/quota and each
watcher's queue (a lagging watcher is resynchronized with a snapshot). The RPC
protocol is bruh's own, not the AI SDK provider transport. Official AI Elements are rendering
components; actual inference remains in bruh's existing providers.

## Verification

Offline Rust router/runtime tests use scripted providers and temporary stores,
speaking Connect to the router in memory; no network in the normal test suite.

Widget tests cover immutable publication, durable large input instances, quotas,
concurrent writes, invalid IDs, authentication and response-local sandbox headers.
UI tests cover fences, recorded nested calls, source-checked input/resize messages,
missing data, retry and cleanup. An ignored loopback test drives real Firefox
against the embedded UI, checking two inputs for one build, interaction, reload,
opaque parent/cookie access and CSP-blocked API fetches.

UI tests cover stream reduction, replay, usage and attachment representation.
Generated-image preview/download tests decode recorded Watch messages in the
normal UI suite. With Node dependencies installed, an explicitly ignored
cross-language check can feed fresh Watch messages directly to the UI assertions.
The live browser pane's server side runs against `bruh_browser::testing`'s fake
Firefox in the normal suite: statuses on Watch, frames and their status codes,
stream signalling, control, binary input and steps riding with `Send` (refused,
commands, attachments). Its requests decode with serde_json's
`arbitrary_precision` on, as in the shipped binary. An ignored real-Firefox
test drives control, input, frames and the handback through the server end to
end; video is checked against a real Firefox by `bruh-browser`'s
`tests/live_firefox.rs`, through `LiveBrowser` rather than these calls. The pane's UI tests cover the
WebRTC and frames paths with fake peers, input mapping, touch, the mobile sheet
and the composer's handback.

Manual browser smoke tests use the embedded binary with an isolated mock provider,
including upload, stream, cancel, reload, model/settings, mobile layout and the
live browser pane (video, takeover, input, private mode, marks, tabs). Windows
browsers require no native client, but platform-specific testing must be stated
honestly.
