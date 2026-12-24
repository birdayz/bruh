# RFC 0037 — The terminal is always a client

**Status:** implemented (see [Stage 1](#stage-1-as-built),
[Stage 2](#stage-2-as-built) and [Stage 3, as built](#stage-3-as-built)):
interactive `bruh` without a daemon runs on an embedded host, within all
three [performance](#performance) thresholds ([measured](#measurements)),
nothing in the interactive terminal reaches its host except through
`BruhService`, and the terminal renders the protocol's messages: nothing
converts them back into core's values. Supersedes the part of [RFC 0028](0028-attached-terminal.md)
that keeps the interactive terminal on core's in-process handles.

## Problem

The terminal reaches a conversation two ways (RFC 0028):

| | In-process terminal | Attached terminal |
|:-|:-|:-|
| Talks to | core's handles (`Root`, the inbox, `Agent`, `Providers`, `SessionStore`) | `bruh.web.v1.BruhService` over the daemon's socket |
| Renders | core values | core values, rebuilt from protocol messages |

The attached terminal pretends to be in process. `crates/cli/src/attach.rs`
(3,789 lines) implements the terminal's `link` traits and core's own
`Provider`, `ProviderLogin` and `SessionStore` over RPC (`Link`,
`RemoteProvider`, `RemoteLogin`, `RemoteStore`), and `crates/web` converts
every protocol message back into the core value it came from (21 conversion
functions in `proto_conv.rs`, 8 in `effects.rs`, for `from_proto` alone).

Every new thing a frontend shows therefore exists five times: the core type,
its protobuf message, the conversion out, the conversion back in, and the two
renderers (TypeScript and the terminal). RFC 0036's script activity is the
latest: a core struct, `ScriptActivity` in `effects.proto`, `to_proto` and
`from_proto`, the web's rows and the terminal's. The two terminal paths also
drift: some things exist only in process (forks hosted beside the root,
plugin input prepared by the local command registry, session switching
through `HostedSession`, the inbox handle a resumed agents table attaches to),
and `crates/cli/tests/attach_parity.rs` exists to catch the rest.

RFC 0028 kept the in-process path so the local terminal pays no
serialization. That is a real but small cost, and it is the only thing the
second path buys.

## Decision

### One frontend interface

`BruhService` is the interface of every interactive frontend. The terminal is
always its client, as the browser is. Core stays as it is: ordinary Rust
types, no dependency on generated protocol types, no serde for RPC (RFC 0028's
rule stands). Conversion runs one way, from core to the protocol, in the
conversation host (`crates/web`).

### Without a daemon, the host runs in the terminal's process

Interactive `bruh` with no daemon to attach to starts the same conversation
host `bruh daemon` runs, inside its own process and without a listener, and
connects the terminal to it over an in-memory transport: a `tokio::io::duplex`
pair carrying the same HTTP/2 gRPC framing the Unix socket carries. The bytes
are the attached terminal's; the code is the attached terminal's. Only the
transport's constructor differs.

An in-memory channel passing messages without encoding is a later
optimization if measurement asks for it (§ Performance). It is not where
this starts: identical framing means identical behaviour, including
backpressure, cancellation and errors.

### Ownership does not change

An embedded host belongs to its terminal. Quitting stops or suspends a
running turn exactly as the in-process terminal does today; a crash takes
both, as it does today; a terminal attached to a daemon still only detaches.
What is now `RootLocation::{Local, Attached}`, a branch through the
terminal, becomes the host's ownership policy (owned by the terminal, or by a
daemon), set when the host is built. The embedded host opens no socket and no
port, so no other client can join it.

### The terminal renders protocol types

The terminal's view model is built from what `Watch` and the unary calls
return: transcript entries, tool results with their presentation JSON and
typed effects (`google.protobuf.Any`), agent, task and runtime updates. It
reads the same messages the browser reads. The `from_proto` half of the
conversions, the `Remote*` stand-ins for core traits and `link::Start::local`
go away.

The generated protocol types and the client move into their own crate
(`bruh-proto`), shared by the host and the terminal, so `bruh-tui` depends on
the protocol rather than on the web server.

### What only the in-process path can do, the protocol gains first

Nothing the terminal does today is dropped. Before the in-process path is
removed, each of these has an RPC or is shown not to need one:

- plugin input prepared by the local command registry (`Queue::push_plugin`);
- forks hosted beside the root (`live::Host`);
- session switching with full teardown (`HostedSession`, `sessions.switch`);
- the inbox a resumed session's agents table attaches to (`Queue::local`);
- the full call detail Ctrl-R shows, and RFC 0036's `ListExecutionCalls`
  (now paged by the terminal's script detail, Ctrl-O);
- anything else the parity suite turns up in stage 1.

MCP control, secrets, the browser view, dictation, quotas and the session
catalog already go over the protocol (attached terminals use them today).

### Scope

The interactive terminal. The plain line reader and one-shot `-p` draw no
transcript UI and keep driving core directly; they can follow later.

## Performance

The attached terminal decoded every update one by one (before stage 1 it got
no 16 ms gathering; every terminal stream gathers now), so the cost is known in kind. The hot path is streamed text:
a few hundred deltas a second at most, each a small message whose encoding
and decoding cost microseconds. Start-up adds building the host, which the
in-process terminal does too, and a windowed transcript snapshot, which
`GetTranscript` already pages.

The change ships when, against today's in-process terminal on the same
machine:

- first frame when resuming a 10,000-entry journal is within 10%;
- keystroke to frame while a turn streams is within 2 ms at the median;
- CPU for a streamed turn is within 10%.

Measured, not assumed, and recorded in the PR.

## Migration

1. **Embedded host, existing adapter.** `bruh` without a daemon builds the
   host in process and attaches the terminal through the in-memory transport,
   using today's attach adapter unchanged. The terminal's rendering does not
   change. The in-process path stays behind a flag for comparison; the TUI
   suite and `attach_parity.rs` run against the embedded host with the mock
   provider. Every gap becomes an item in the list above.
2. **Close the gaps, drop the second path.** The missing RPCs land; interactive
   `bruh` no longer drives core directly; tests build an embedded host.
3. **Render protocol types.** The terminal's view model reads `pb` messages;
   `from_proto`, the `Remote*` stand-ins and the `link` traits' in-process
   implementations are deleted. `bruh-tui` depends on `bruh-proto`, not on
   `bruh-core`'s driver and agent types.

Each stage is a PR that leaves `cargo test` and the terminal working.

## Stage 1, as built

**Transport.** `bruh_web::Server::embedded` returns a `socket::Channel`
whose connector makes a `tokio::io::duplex` pair (256 KiB a direction, the
backpressure a socket buffer gives) and serves the other end with the same
socket-privileged `BruhService` the daemon's Unix socket serves
(`socket::serve_connection`). No listener exists, so nothing else can
connect. The peer is this process, so the connection has no HTTP/2
keepalive and `Watch` sends no heartbeats; the terminal's stall detection
is off for it.

**Host.** `crates/cli/src/daemon/embedded.rs` builds the daemon's
`CliFactory` and `Server` with the terminal's options and none of the
daemon's jobs: no adoption of other journals, no project schedules, no idle
reclamation, each conversation its own MCP servers as in process. Its
diagnostics (construction, configuration, MCP, recovery, messaging setup) go
to the terminal's diagnostics panel, not standard error; two rare
persistence failures in session messaging and a fork's call-log copy still
write to standard error (stage 2). New journals are
named `<seconds>-<pid>.jsonl` as in process, not `web-<uuid>`; with
`--no-session` its conversations get no journal and a `--resume`d one is
read, not continued, as in process.

**Terminal.** `attach::run_embedded` is the attached terminal with its
channel, plus what an owner hands it: the exit channel for signals, the
daemon probe for *(b)ackground*, selection saving and the diagnostics
feed. `bruh_tui::run_embedded` runs it as `RootLocation::Embedded`.

**Ownership.** `RootLocation` is the policy: `Local` and `Embedded` are
owned by the terminal (`RootLocation::owned`), `Attached` is not. An owned
root's quit stops a running turn and waits for its end, or offers
*(b)ackground* beside a running daemon; terminal loss, `SIGHUP`, `SIGTERM`
and a failing terminal suspend; `SIGINT` stops. `FinalSession::
suspend_requested` tells the owner which, and it closes the host the same
way: `Server::close` suspends every conversation (agents included),
`Server::close_stopping` stops them. Live forks run beside an embedded root
as beside a local one.

**Opt-out.** `BRUH_IN_PROCESS=1` keeps the terminal on core's handles.
The in-process path is also kept, automatically, for `--session <path>`
and for a `--resume` journal outside `~/.bruh/sessions/` (the host opens
journals of its session directory only, by the id their name gives).

**Tests.** The render suite (`crates/cli/tests/render.rs`) runs on the
embedded host; harness journals moved into the session directory.
`attach_parity.rs` drives every case three ways and compares the embedded
host and the daemon against core's handles. Cases that hit a behaviour
difference below run with `Session::in_process(true)` and say why.
`embedded_performance.rs` holds the measurements (ignored by default).

### Gaps found in stage 1

Stage-2 RPCs. Each works today through a **stage-1 bridge**: the terminal
reads the host in its own process, outside the protocol. A daemon-attached
terminal still lacks them.

- **Live forks beside the root** (Ctrl-F, `:live`): the fork source is the
  root's committed snapshot, read with `Server::conversation_snapshots` for
  the conversation shown now; forks are in-process sessions built by the
  in-process fork factory. Needs a snapshot export (or forks hosted by the
  host, as `ForkConversation` does for the browser).
- **Computers panel** (`:computers`): `Server::conversation_computers`, and
  the catalog behind it downcast from `Computers::host`. Needs list, toggle
  and disconnect RPCs.
- **`:browser-profile`**: works on this machine's profile directories,
  which are the host's. Needs an RPC only for a remote daemon.

Behaviour differences (no bridge; the render cases named run on core's
handles). Each needs the terminal's side of the adapter to change, not only
the host, so each is a stage-2 item:

- **Switching sessions mid-turn** (`sessions.switch` teardown,
  `HostedSession`): the embedded terminal switches at once, as an attached
  one does, and the old conversation stays hosted, its turn running, until
  the terminal quits and stops it. In process the switch waits for the turn
  and tears the old session down.
  `session_picker_queues_the_switch_until_the_current_tool_loop_finishes`.
  Stage 2: the adapter defers a picker switch to the turn's end as the
  in-process queue does, and the owner closes the conversation it leaves.
- **Re-selecting the session already shown** is a no-op; in process it
  reloads the journal and prints its `session` line.
  `ctrl_s_opens_the_session_resume_picker_and_switches`,
  `panel_vim_and_arrow_navigation_and_q_work_through_the_real_keyboard`.
- **A journal another process holds**: refused with the daemon's wording
  ("open in another bruh session") in the line under the status bar, not
  core's `switch to … failed: … open in another bruh process` row.
  `ctrl_s_says_why_a_session_open_elsewhere_cannot_be_resumed`.
- **Recovery notices on resume**: the host continues a cut-off turn the
  same way (`Agent::recover`) but sends only a recovery that gave up to the
  diagnostics, not "continuing the turn …" or "repaired N unanswered tool
  call(s)".
- **Live palette and scrollback settings** are read once at start, as
  attached; in process they follow configuration edits.
- **Streamed code highlighting** depends on how much of a fenced block had
  arrived when its rows were laid out, on either path: streamed delta by
  delta, the terminal on core's handles colours a block from a parse of its
  unfinished text (`main` in `fn main() {` stays plain), where frames of
  gathered text give the embedded and attached terminals the whole line.
  The parity `markdown` case now streams its answer in one delta; laying a
  block out again once it closes is a terminal fix for both paths.
- **Idle after startup**: the host finishes setting the conversation up
  behind the first frame and wakes once about 1.6 s after it
  (`an_idle_session_sleeps` now lets startup settle before measuring).

Checked and not gaps:

- **Plugin input prepared locally** (`Queue::push_plugin`/`push_control`):
  the attached `CommandSource::prepare` sends root commands to the host
  (`Send` with `command_only`), which applies their input and control; the
  terminal pushes none itself. Only the in-process switch handoff does.
- **The inbox a resumed agents table attaches to** (`Queue::local`): the
  agents table, notes and replies come from `Watch` (the `agents` and
  `agent_notes_and_replies` parity cases).
- **Ctrl-R detail**: both terminals draw it from transcript entries. The
  script detail (Ctrl-O, RFC 0036) pages `ListExecutionCalls` on a host,
  embedded or a daemon, and the store's call log in process.
- **Selection saving**: an embedded terminal saves the picker's selection
  as in process (an attached one does not).

Found and fixed on the way, for attached terminals and browsers too:

- **Rows lost from a fast stream.** `Watch` read its backlog with a
  non-blocking read first and took a lag there for an empty queue, so the
  next read continued past the updates the channel had dropped: a watcher
  that fell behind lost streamed text with no replacement snapshot. On an
  embedded host under load that was a run of rows never written while
  narrowing (`narrowing_during_streaming_on_an_embedded_host`, now run).
  A lag is a lag whichever read finds it; a test stalls a watcher behind
  200,000 deltas over the embedded channel (6 of 6 failed before).
- **One message per delta.** Every `Watch` stream now gathers streamed text
  for 16 ms, as the browser's did (`docs/specs/web.md`).
- **Serial resume.** Opening a journal loads it while the session is built,
  from the header the catalog already has.
- A session switch's name reaches the window title; `GetModelInfo` asks its
  lookups together; an idle conversation no longer polls its browsers every
  two seconds; the interactive start no longer builds an MCP connector an
  embedded host does not use.

### Measurements

`crates/cli/tests/embedded_performance.rs`, release build, the scripted
model, this repository's development machine (24 cores, shared with other
work), the two paths interleaved run by run. At the head of the stage-1 PR,
load average 18 to 27:

| | in process | embedded host | difference | threshold |
|:-|-:|-:|-:|:-|
| first frame, resuming a 10,000-entry journal (median of 7) | 158 ms | 152 ms | −4 % | within 10 %: passes |
| keystroke to frame while streaming (median of 90; p90) | 1.15 ms (2.73) | 1.37 ms (2.53) | +0.22 ms | within 2 ms: passes |
| CPU for a streamed turn, ~2,000 deltas in 12.5 s (median of 5) | 880 ms | 920 ms | +4.5 % | within 10 %: passes |

The same probes on the way there (each a separate build, so the machine's
load differs between rows; compare within a row):

| build | first frame | CPU, streamed turn |
|:-|:-|:-|
| first stage-1 build (load 14 → 9) | 100 / 122 ms (+22 %) | 860 / 1,130 ms (+31 %) |
| Watch gathers deltas for terminals | — | 790 / 730 ms (−8 %) |
| journal load beside the session build | 122 / 113 ms (−8 %) | — |
| all of it (load 47 → 69) | 247 / 212 ms (−14 %) | 1,230 / 1,280 ms (+4 %) |

**Where the time went.** This machine allows unprivileged users no call
graphs, so the profiles are flat (`perf record` of the whole process;
`profile_a_streamed_turn` and `profile_the_first_frame` take them).

- *Streamed turn:* the embedded host took 813 samples more than in process
  (4,658 against 3,845): 418 in the transport (h2 frame scheduling, hyper,
  connectrpc decoding, buffa encoding), 83 in the host's view and
  conversions, 72 in the attach adapter, 69 in Tokio wakeups and 30 in lock
  contention. All of it is per message, and the terminal got one message
  per delta. Gathering deltas for 16 ms, as the browser's stream already
  did, cut the messages by an order of magnitude; it also hands the
  terminal fewer, larger deltas to lay out, which is why the embedded host
  then used less CPU than core's handles.
- *First frame:* startup marks put the embedded host's extra time in
  series: the journal loaded (60 ms) and only then the session was built
  (65 ms); then session messaging (18 ms) and the host's view of the
  conversation (14 ms). The flat profile also showed the system's TLS roots
  parsed twice, for an MCP connector the interactive start built and the
  embedded host never used. Loading the journal beside the build (from the
  catalog's copy of its header) and not building the unused connector
  removed both.

## Stage 2, as built

**Every stage-1 bridge is an RPC, or gone.** The terminal no longer reads
its host in its own process:

- **Live forks** (Ctrl-F, `:live`) are the browser's `ForkConversation`: the
  host captures the shown conversation's committed history when asked, builds
  the fork as it builds the browser's (fresh registry, owners and agent tree,
  the captured provider, model, effort and cwd, the publication gate, the
  call-log copy), and the terminal watches the new conversation through its
  own `Watch` in a live view (`bruh_tui::ForkFactory::fork` returns the
  `Start`, root and options for it). The live selector lists the views this
  terminal opened, each a conversation of the host, and switching shows
  another `Watch`. Nothing in `ForkConversation` had to change: what the
  terminal's own fork did beyond it was hosting the fork in the terminal
  process (MCP projection for its Ctrl-M, its own secrets control and
  browser catalog), which a hosted conversation already has over the
  protocol, and restoring a fork journal's startup selection, which the
  host does on open. Daemon-attached terminals fork too.
- **`:browser-profile`**: `ListBrowserProfiles` and `SetBrowserProfile`
  (socket only) work on the host's profile directories for the shown
  conversation's browser; `bruh_web::browser_profiles` is the one
  implementation, which the plain line reader calls directly.
- **The computers panel** (Ctrl-H, `:computers`) is removed, not ported. The
  indicator of an agent's computer stays (`AgentStatus.execution`), as do
  `compute` and the web's computer UI.
- **Session switching** on a host the terminal owns is the host's:
  `SwitchSession` queues the server-owned switch `sessions.switch` runs, so a
  pick mid-turn waits for the tool loop, the source is torn down with the
  same countdown, and the terminal follows the redirect keeping its draft
  (`switched to …`). A journal held by another process fails it with
  `switch to … failed: it is open in another bruh process`, the in-process
  wording. Re-selecting the session shown reloads it on any host (a fresh
  `Watch`, the `session` line, history again). A daemon's attached terminal
  still only changes its own selection.
- **Journals anywhere.** `CreateConversation.path` may name a journal outside
  the session directory for a socket client (live as `file-<name>-<hash>`),
  and `CreateConversation.journal` creates one where `--session` says,
  optionally as a copy of the `--resume`d one that does not continue its
  turn. So `--session <path>` and an outside `--resume` run on the host.
- The last host diagnostics on standard error (session messaging's
  persistence failures, a fork's call-log copy) go to the terminal.

**Removed.** `BRUH_IN_PROCESS`, `RootLocation::Local`, `bruh_tui::run` and
`run_hosted`, `HostedSession`, `SessionResources` and the live host's
runners and switch jobs, `link::Start::local`, `Queue::local` and
`AgentTable::local` (core's handles still implement the `link` traits, for
the TUI crate's own tests only), `link::Snapshots`, the embedded bridge
(`attach::Bridged`, `Server::conversation_snapshots` and
`conversation_computers`, `Computers::host`), the terminal's fork factory
(`crates/cli/src/forks.rs`: `Factory::construct`, its publication gate,
`project_mcp`, `close_unhosted`; what the plain line reader needs to switch
sessions moved to `crates/cli/src/switching.rs`), the in-process TUI's
startup in `crates/cli/src/lib.rs` and its `LocalSecretControl`, and the
computers panel.

**Tests.** The five render cases pinned to core's handles run on the
embedded host. `attach_parity.rs` compares a daemon's terminal with the
embedded host's. The TUI crate's live-view tests fork through a scripted
`ForkFactory`; the in-process runner tests went with the runners.
`embedded_performance.rs` measures this build, beside `BRUH_BASELINE` (a
stage-1 binary run with `BRUH_IN_PROCESS=1`) when given.

**Measured.** `embedded_performance.rs` in release with the scripted
model, interleaved run by run, `BRUH_BASELINE` a release build of the
stage-1 merge base (`1e2963b8`) run with `BRUH_IN_PROCESS=1`, against this
build's embedded host; load average 25 falling to 7 over the run:

| | stage 1, in process | stage 2, embedded host | difference | threshold |
|:-|-:|-:|-:|:-|
| first frame, resuming a 10,000-entry journal (median of 7) | 149 ms | 135 ms | −9 % | within 10 %: passes |
| keystroke to frame while streaming (median of 90; p90) | 0.84 ms (1.15) | 0.82 ms (1.08) | −0.02 ms | within 2 ms: passes |
| CPU for a streamed turn, ~2,000 deltas in 12.4 s (median of 5) | 750 ms | 760 ms | +1.3 % | within 10 %: passes |

The startup banner's `daemon` row became `host`: `daemon unix:<socket>`
attached, `embedded (this process)` otherwise.

**Differences that remain** (not gaps: decided or minor):

- Recovery notices other than a give-up are not shown on resume.
- Palette and scrollback settings are read once at start.
- The picker lists the host's session directory; the in-process catalog also
  listed journals the store had created elsewhere.
- Streamed code highlighting depends on frame boundaries (stage 1's note).

## Stage 3, as built

**One crate for the protocol.** `crates/proto` (`bruh-proto`) holds the
generated `bruh.web.v1` messages and service (`bruh_proto::pb`,
`bruh_proto::service`, generated there by `just web-proto`) and the client
side of the transport (`bruh_proto::client`: `Channel`, `connect`,
`Transport`, `WatchStream`). `bruh-web` (the host) and `bruh-tui` (the
terminal) both depend on it; neither depends on the other.

**The seam speaks the protocol.** `crates/tui/src/link.rs` keeps its traits,
implemented only by the connection (`crates/cli/src/attach.rs`), in `pb`
types: the root's news is `link::News` (`Started`, the root's
`agent_update::Change` as `Watch` sent it, `Title`, `Switch`) through the
terminal's own `link::Root`; `Queue::snapshot` is a `pb::InboxSnapshot` and
actions are `pb::ActionSpec`; tasks are `pb::TaskTally`, `pb::TaskList` and
`pb::TaskUpdate`; the agents table `pb::AgentStatus`, `pb::DeletedAgent`
and `pb::Delivery` (an agent's computer is its `AgentStatus.execution`);
commands `pb::CommandCatalog`, `pb::PluginStatusInfo` and `pb::SendResponse`;
secrets `pb::SecretState`; the browser view `pb::BrowserStatus`, frames and
`pb::BrowserInputEvent`; MCP `pb::McpServer` and `pb::McpAction`; script
calls the `ListExecutionCalls` response. Two seams replace the core traits the
connection used to stand in for: `link::Providers` (`ListProviders`,
`GetModelInfo`, `GetProviderQuota`, `StartProviderLogin`,
`SubmitProviderLogin`) and `link::Sessions` (`ListConversations`,
`RenameConversation`, and the conversation `Watch` shows).

**The terminal reads what the browser reads.** Its ledger, resumed history,
recoveries and viewed agents hold `pb::Entry`. A tool result renders from
`pb::ToolResult`: its presentation and metadata JSON read with core's
`ToolPresentation` and `ResultMetadata` (their serde form is that JSON's
schema), its effects (`ScriptActivity`, commits, pushes, test runs, schedules,
skills, messages) as the `effects.proto` messages they are
(`crates/tui/src/result.rs`), so RFC 0036's activity rows and Ctrl-O detail
read `pb::ScriptActivity` directly. What the connection used to derive from a
root status (a call starting, the phase, new settings, a step's usage, an
action's end) the terminal tells apart itself, as the browser does
(`Ui::root_status`); notices, progress, nested calls and the turn's end are
read as sent. The session's cost is the host's (`AgentStatus.cost`); a
turn's footer is what it grew by while the turn ran (`crates/tui/src/tokens.rs`,
whose step and turn lines are pinned by a test to core's words). The status
bar's state (`view::Status`) is the terminal's. A message's attachments (an
upload from the browser) are drawn as `Attachment:` rows after its text.

**Removed.** Every `from_proto` conversion: in `proto_conv.rs`
`entry_to_item`, `tool_result_from_proto`, `output_kind_from_proto`,
`phase_from_proto`, `cost_from_proto`, `settings_from_proto`,
`pending_action_from_proto`, `inbox_from_proto`, `action_finished_from_proto`,
`stop_outcome_from_proto`, `commands_from_proto`, `command_table_from_proto`,
`task_update_from_proto`, `task_list_from_proto`, `delivery_from_proto`,
`agent_entry_from_proto`, `live_step_from_proto`, `deleted_agent_from_proto`,
`secret_state_from_proto`, `browser_status_from_proto`,
`browser_input_to_proto`; in `effects.rs` `presentation_from_proto` and the
nine readers behind it; `bruh_web::quota::from_proto`; and in `attach.rs`
`mcp_from_proto`, `attached_from_proto`, `browsers_from_proto` and the
event translation of the old `apply_root`. The host keeps what it reads
itself: `action_from_proto` (an action `RunAction` asks for),
`tally_from_proto` (its conversation view keeps the tally as a message),
`effects::kind_from_proto` (a request's activity filter) and
`provider_identity::from_proto` (the connection names the shown provider
as the terminal does, by `ProviderId`). The stand-ins
`RemoteProvider`, `RemoteLogin`, `LoginProvider` and `RemoteStore` (with
`session_page`). The link traits' in-process implementations (for core's
`Inbox`, `Commands`, `Tasks`, `Agents`, `BrowserCatalog` and
`StoreCalls`) and `link::Start::local`, `Ui::local`. The terminal's
copies of protocol messages (`McpRuntimeEntry` and kin,
`BrowserProfileEntry`, `computers::Attached`). Viewing another agent from its
journal: the terminal never reads a journal; a viewed agent is the
connection's cached transcript.

**What bruh-tui still uses of bruh-core**, each a value or a pure helper, no
driver, agent or handle: `fmt` (durations, counts, arguments: the plain
renderer's words); `tool::{ToolPresentation, CodeExecution, Command,
ExecutionCall, ResultMetadata, …}` (the schema of `presentation_json` and
`metadata_json`, read with their `Deserialize`); `provider::ProviderId`
(the identity the picker, quota pane and selection saves pass around, built
from `pb::ProviderIdentity`'s two strings) and `provider::quota`'s size
limits (the pane re-checks the shared bounds); `action::Settings` (a
provider, model and effort, as a pick is saved); and
`session_store::validate_name` (the rule a session name must meet, checked
before a rename is sent). bruh-tui no longer depends on bruh-agents,
bruh-secrets, bruh-browser or bruh-web; `bruh-shell` (how a command reads)
and `bruh-speech` (the dictation engine's seam) stay.

**Tests.** The terminal's own tests script core events through the host's
projection (`bruh_web::Projection`, what `Watch` would carry), so a test
reads the changes the host really sends; small fakes implement the link
traits in `pb`. The attach adapter's tests assert the changes it hands the
terminal. The host's conversion tests assert that core → `pb` carries every
field instead of converting back. `render.rs` and `attach_parity.rs` pass
unchanged in what they assert.

**Differences** (decided):

- A human message's browser steps are drawn as the summary block the terminal
  has for them (`⌁ N browser steps in X's browser`), where stage 2's
  connection flattened them into the message's text.
- An idle → idle status no longer clears an idle compaction's progress row, as
  stage 2's connection already behaved; a progress row ends with its last
  progress or its action.
- With no delivery received yet, `:delivery` shows an empty owner.
- Viewing an agent whose transcript is not cached yet shows its heading and
  fills in when `Watch` sends it, instead of reading its journal.

**Measured.** `embedded_performance.rs` in release with the scripted model,
interleaved run by run, `BRUH_BASELINE` a release build of `main` before this
change (`a9016984`, stage 2) against this build; both run on an embedded host.
At `0f05db12` (the hot path as merged), load average 88 falling to 35:

| | main (stage 2) | stage 3 | difference | threshold |
|:-|-:|-:|-:|:-|
| first frame, resuming a 10,000-entry journal (median of 7) | 131 ms | 129 ms | −1 % | within 10 %: passes |
| keystroke to frame while streaming (median of 90; p90) | 1.16 ms (2.16) | 1.16 ms (2.17) | +0.00 ms | within 2 ms: passes |
| CPU for a streamed turn, ~2,000 deltas in 12.6 s (median of 5) | 1.00 s | 1.02 s | +2 % | within 10 %: passes |

An earlier run, at `5609d371` under heavier load (30 rising to 103): 493 / 435 ms
(−12 %), 2.41 / 2.55 ms (+0.14 ms), 1.06 / 1.05 s (−1 %). Reading `pb` in the
terminal costs about what converting it to core's values in the connection did;
the per-message work moved, it did not grow.

## Specs to change

- RFC 0028's table and its statement that the local terminal has no
  serialization round trip; this RFC supersedes them.
- `docs/specs/daemon.md` § Processes: without a daemon, `bruh` hosts the
  conversation in process behind `BruhService`, not "runs the terminal and
  agent in process" on core's handles; § Protocol: "core handles and types
  remain normal Rust values in process" holds for core, not for the terminal.
- `docs/specs/web.md` § Protocol: the protocol is every interactive
  frontend's, not the browser's with a terminal adapter.
- `AGENTS.md`: frontends are clients of `BruhService`; a new thing a frontend
  shows is a core value and a protocol message, nothing in between (stage 3).

Stage 1 changed RFC 0028, `daemon.md`, `web.md`, `lifecycle.md` and
`docs/TODO.md`; stage 3 `AGENTS.md`, `daemon.md` (`bruh-proto`, one-way
conversion) and `web.md` § Protocol.

## Alternatives

- **Keep both paths.** Every new kind of extracted information keeps costing
  a conversion back into core and a parity test; the paths keep drifting.
- **Protobuf as core's own types.** Core would depend on generated wire types,
  and the journal, `Item` and `Event` would follow field numbers. RFC 0028
  rejected coupling core to the wire; so does this.
- **Always run a daemon.** RFC 0028 rejected spawning one implicitly; an
  embedded host keeps one process and the same lifetime the human expects.
- **An in-memory channel without encoding, from the start.** Faster, but a
  second transport with its own behaviour under backpressure and
  cancellation. Kept as an optimization if § Performance fails.

## Not done

- The plain line reader and one-shot `-p` as clients.
- Letting a browser join an embedded host (it has no listener; start
  `bruh daemon` for that).
