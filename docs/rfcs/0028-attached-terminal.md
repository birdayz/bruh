# RFC 0028 — The terminal on the daemon

**Status:** explicit attachment and automatic reconnect are implemented; the
design of record is [`docs/specs/daemon.md`](../specs/daemon.md).
[RFC 0037](0037-terminal-client.md) supersedes the in-process column below and
"no serialization round trip on the local TUI path": without a daemon, the
interactive terminal now runs on an embedded host through `BruhService`, and
(stage 2) the in-process terminal on core's handles is gone. Host controls,
service-managed upgrades and client environment transfer remain open. This
revision replaces the separate native service and exact-build handshake design.

## Decision

A long-lived **bruh daemon** can own a conversation: its root, its agents, its
operations, processes and MCP servers. The terminal and the browser are clients
of that same conversation, using **one typed Protobuf service and one `Watch`
stream**, `bruh.web.v1.BruhService`. A terminal that closes, crashes or loses its
SSH connection takes no daemon-owned work with it.

Attachment is explicit. Ordinary `bruh`, one-shot `bruh "prompt"`, the plain line
reader, ACP and local tests keep their in-process ownership and normal core
Rust types. There is no serialization round trip on the local TUI path.

| | In-process terminal | Attached terminal |
|---|---|---|
| Who runs the agent | the `bruh` process the human started | `bruh daemon`, or `bruh web` |
| Terminal ↔ core | core handles behind the TUI seam | the same seam, adapted from `BruhService` |
| Terminal closes unexpectedly | its work ends | detaches; the daemon's work continues |
| Browser on the same conversation | a different process cannot take its writer lease | another watcher, not another writer |
| Transport | none | binary Protobuf over HTTP/2 on an owner-only Unix socket |

`bruh daemon` binds only its Unix socket by default. `--web`, `--http` or
`--listen` enables HTTP as well; `bruh web` keeps the browser-first command.
`bruh --attach` opens a new conversation in the current directory, or resumes a
journal with `--resume <journal>`. `--socket` selects the daemon on both ends.
There is no automatic daemon spawning or implicit attach.

## Why extend the existing service

The existing browser protocol already has the correct ownership model:
conversations live on the server, `Watch` streams a snapshot then changes,
commands are unary, and a second tab is a second watcher. The earlier projection
was insufficient for the TUI: it lacked per-request usage and timing, turn
numbers, complete action outcomes, task transitions, plugin statuses, queued
settings and context files.

Those are reasons to extend the shared schema, not to introduce a second
protocol. The API now carries typed usage, tool dispatch counts, numbered turns,
structured retry and stop notices, progress, action results, inbox/delivery
state, tasks and command catalogs alongside the existing transcript and agent
updates. The browser may ignore fields it does not draw; the terminal converts
them into the core values its renderer consumes. Both clients observe the same
ordered stream over the same conversation hub.

The wire is a frontend contract, not a serialization of the core heap. Core
`Item`, `Event`, `Action` and snapshots remain ordinary in-process types.
Conversions live in `crates/web/src/proto_conv.rs` and the frontend adapters;
core does not depend on generated protocol types or acquire serde derives for
RPC. Provider opaque blobs stay on the server. Existing JSON payload fields for
tool arguments, presentation and result metadata remain opaque payloads; they
are not a tunnel for serialized core events, commands or snapshots.

There is no `DaemonService`, `daemon-api` crate, `Hello`, executable fingerprint
or exact-build lockstep. The generated Protobuf schema is the compatibility
boundary. Compatible additive changes do not require a daemon restart merely to
attach; this is not a promise that arbitrarily old clients implement new
features or that breaking schema changes are safe.

## Calls and stream

The attached TUI uses the existing service:

| RPC | Role in the terminal |
|---|---|
| `GetAccount` | daemon workspace and `HOME`; establishes connectivity, not a version handshake |
| `CreateConversation` | create in a directory with typed construction options, or open a journal path on the socket |
| `Watch` | initial snapshot, then ordered transcript, agent, runtime, task and command updates; heartbeats |
| `GetTranscript` | page earlier settled entries for root or child agents |
| `Send` | human input or a root plugin command prepared server-side; optional caller-only command message/table |
| `Configure`, `Compact`, `RunAction` | queued selection, compaction, effort, naming and directory actions; optional generation check |
| `Stop` | stop root turn *n*; numbered child stops are rejected; without a turn, ordinary stop or idle-maintenance cancellation |
| `DeleteAgent` | delete an agent subtree |
| `ListProviders`, `GetModelInfo`, `GetProviderQuota` | daemon-owned provider metadata and human-demand quota |
| `ListConversations`, `RenameConversation` | saved-session catalog and naming |

`Watch` snapshots contain windowed settled transcripts, live output and runtime
state. On attach the terminal shows the window at once and obtains earlier
entries through `GetTranscript` after its first frame. Later replacement snapshots, including lag recovery,
rebuild the terminal from the same shared state and transcript paging rather
than relying on missed deltas. A child transcript is read through this API too,
not by opening the daemon's journal on the client's filesystem.

Heartbeats may arrive before the initial snapshot during setup, then every
20 seconds. They carry no state; their absence for 50 seconds is a loss. A
stream that ends, fails or falls silent is reattached by the terminal: it
reopens the session's journal (joining it if still hosted), watches it again
and replaces its view as for lag, showing `OFFLINE` and the reason meanwhile.
Commands are never silently replayed: while disconnected they are refused, a
message stays in the editor, and a stop is not kept for later.

## Transport and authority

- `$XDG_RUNTIME_DIR/bruh/daemon.sock`, or `~/.bruh/run/daemon.sock` when
  `XDG_RUNTIME_DIR` is absent or relative; override with `--socket`.
- The socket's directory is `0700`, the socket is `0600`. Both ends check
  `SO_PEERCRED` and refuse another UID. The native generated client uses gRPC
  framing with binary Protobuf over h2c; the browser uses Connect over HTTP.
  They are transports of the same `BruhService`, not two application protocols.
- A socket client has the daemon user's authority. Socket creation accepts any
  existing absolute directory and typed terminal construction options; the
  HTTP creation path keeps its known-project restriction and browser auth.
  A request field does not grant the socket's trust to an HTTP caller.
- No token, cookie or browser `Origin` is needed on the Unix socket. HTTP keeps
  its token/cookie, Host and same-origin checks.
- `ssh://` and a `bruh daemon dial-stdio` relay are not implemented. Running the
  attached terminal on the daemon host inside an SSH session works, but is not
  a remote socket transport.

## Profiles and environment

A terminal-created conversation is built deliberately differently from a
browser-created one:

| | `terminal` profile | `browser` profile |
|---|---|---|
| bash | with `pkexec` elevation when available | plain |
| desktop tool | yes | no |
| computers, `compute` routing | yes | no |
| browser tool | with the live pane's `BrowserCatalog` (any daemon conversation can be watched) | with the live pane's `BrowserCatalog` |
| system prompt | terminal (computers) | chart instructions |
| context discovery | yes | no |

`CreateConversation.options` carries provider, model, effort,
`--no-context-files`, `--no-skills`, `--project-skills`, `--no-browser`,
`--browser-profile` and `--no-desktop`. A conversation keeps its recorded
construction options across reopen; attaching does not turn a browser
conversation into a terminal one. `--no-session` is refused: daemon
conversations are always saved.

Tools run in the daemon's process environment, not the shell that ran
`bruh --attach`. `PATH`, an activated venv, `direnv`, `SSH_AUTH_SOCK` and desktop
session variables come from wherever the daemon was started. There is no
per-conversation client environment transfer or bundled service unit that
imports it today.

## Lifecycle and upgrades

- **Quit** (`:q`, Ctrl-D) stops a running turn by number and shows its end, then
  detaches. The conversation remains hosted until idle reclamation.
- **Signals or terminal loss** detach without stopping anything in the daemon.
  Raw-mode Ctrl-C is a key, not a process signal.
- An attached watcher prevents idle reclamation. After the last watcher leaves,
  the conversation is reclaimed after ten minutes only when it has no running
  agents, queued input or outstanding owned operations.
- The daemon's own teardown still closes every conversation subtree gracefully,
  then hard ([lifecycle](../specs/lifecycle.md)). Installing a binary does not
  move running conversations into it. Restarting the daemon ends their work.
- Draining and successor handoff are not implemented. Attached terminals
  reconnect after a restart and reopen the conversation from its journal; the
  work the restart cut off is not resumed. Neither an upgrade nor a reconnect
  silently resubmits input.

The daemon holds each hosted journal's writer lease. Browsers and multiple
attached terminals can therefore share it. The attached session picker changes
only the selecting client's watch, after opening and loading the target; it
never resumes another journal inside the shared conversation or stops the
previous session's work. A failed selection leaves the previous session usable.
Drafts and editor history remain local to each terminal and session. An ordinary
in-process terminal holding the lease still causes `ABORTED` rather than a
second writer.

## The terminal's seam

`bruh-tui::link` separates queue operations, commands, task state and agent-table
access from the renderer. The local implementation wraps normal core handles.
The remote implementation lives in `crates/cli/src/attach.rs`, using generated
`BruhService` calls and locally cached typed state. `driver::Root::elsewhere`
lets its `News` come from that adapter instead of a local agent loop.

The TUI still renders `Item`s and folds `driver::News`; only their source
changes. Provider and session-store implementations are proxies: they read the
daemon's metadata and never perform inference or become journal writers.
Synchronous UI actions block the terminal thread for one bounded round trip,
and are refused at once while disconnected. The seam carries the connection's
state (`link::Connection`) so the terminal can show it, and a refused message
(`Queue::push_user` returns the refusal) goes back into the editor.

## Remaining work

- Host controls: MCP state/actions and authorization, computers, browser
  profiles, provider sign-in, configuration diagnostics and live forks in the
  attached UI. `ForkConversation` already exists in the shared service.
- Explicit `:detach`.
- Optional service management, graceful drain/upgrade, SSH relay and
  per-conversation client environment.

Ordinary `bruh` remains in-process; making attachment the default is not part of
this implementation.

## Rejected

- **A separate `DaemonService` carrying core serde JSON, pinned to one build.**
  Creates two protocols for the same conversation, couples core to wire
  serialization, and forces restart lockstep. Extend the existing typed schema
  and `Watch` stream instead.
- **Newline-delimited JSON over a raw socket.** Loses the streaming,
  cancellation, errors and tooling already available in the RPC stack.
- **Run the TUI in the daemon and stream terminal bytes (tmux-style).** The
  renderer needs the client terminal's size, keyboard protocol and scrollback;
  the browser and terminal should remain frontends of one conversation.
- **Auto-spawning a daemon from the terminal.** The environment of whichever
  shell happened to start it first is a source of surprises. Start it
  deliberately.

## Verification

The web suite exercises the shared service and conversation hub, including
transcript replay and result presentation. The existing local TUI suite remains
on the in-process path. CLI PTY tests in `crates/cli/tests/attach.rs` cover a turn,
live/replayed tools, hangup leaving a turn running, reattachment to the saved
journal, a cut connection and a daemon restart reconnected in place. Every
other way of losing the daemon — a silent stream, refusals, a held lease,
unanswered calls and attempts, a loss during recovery, lag that cannot be
paged — is a scripted service killed and restarted on its socket
(`crates/cli/src/attach_reconnect_tests.rs`), plus one restart of a real
in-process daemon; what the terminal shows and keeps is tested against a
scripted connection (`crates/tui/src/tests/attached_connection.rs`). Unix socket checks cover directory permissions, path selection and
binding failures. Protocol generation is `just web-proto`; there is no separate
daemon generation target or core serde round-trip suite for attachment.
