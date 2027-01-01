# The daemon and attached terminals

**Status: implemented in part** ([RFC 0028](../rfcs/0028-attached-terminal.md),
[RFC 0037](../rfcs/0037-terminal-client.md) stages 1 to 3).
The shared protocol is `proto/bruh/web/v1/web.proto`, generated with its client
into `crates/proto` (`bruh-proto`); its service and conversation state live in
`crates/web/src/rpc.rs` and `conversation.rs`, the Unix listener in
`crates/web/src/socket.rs`, the conversions from core to the protocol in
`crates/web/src/proto_conv.rs` and `effects.rs`, and the terminal's connection
in `crates/cli/src/attach.rs`. `crates/tui/src/link.rs` is the terminal's seam,
in protocol types.
CLI PTY coverage lives in `crates/cli/tests/attach.rs`; rendering parity
between the embedded host and a daemon in `crates/cli/tests/attach_parity.rs`. Losing and
regaining the daemon is covered against a scripted service that can be killed
and restarted on its socket (`crates/cli/src/attach_reconnect_tests.rs`), and
on the terminal side against a scripted connection
(`crates/tui/src/tests/attached_connection.rs`).

A bruh daemon owns conversations; terminals and browsers watch and drive them.
A terminal that closes unexpectedly takes no daemon-owned work with it.

**Proved:** an attachment that ends changes nothing about the conversation's
turn, its queue, its owned operations or its place in the daemon
([`Bruh.Lifecycle.Daemon.detach_leaves_work_running`](../../proofs/Bruh/Lifecycle/Daemon.lean)).
The model is one conversation with counters for its watchers and leases; a
turn and the work behind it are a flag each.

## Processes

- Interactive `bruh` attaches to a running daemon when its socket answers.
  "Answers" is decided the same way wherever a running daemon matters
  (attaching at start, offering *(b)ackground* on quit): a missing socket
  or a refused connect means no daemon, at once; a socket that accepts has
  a daemon behind it, which gets 5 s to answer, since a loaded daemon is
  slow, not absent. Without one, it hosts the conversation in process behind `BruhService`
  and runs the attached terminal on it ([RFC 0037](../rfcs/0037-terminal-client.md)):
  the daemon's conversation host, built with no listener, reached over an
  in-memory transport carrying the socket's HTTP/2 gRPC framing. That
  embedded host belongs to the terminal (see
  [The embedded host](#the-embedded-host)). Nothing in the interactive
  terminal reaches its host any other way. One-shot and plain modes
  retain their own ownership on core's handles; no daemon is spawned
  automatically. Options that cannot be passed to a daemon keep the session
  out of the daemon.
- There is no editor-protocol (ACP) frontend. `bruh acp …` is refused rather
  than taken as a prompt; editors use the browser or an attached terminal.
- A one-shot prompt is the positional arguments after `-p`/`--print`, as in
  Claude Code, or stdin with `--prompt-stdin`
  ([input](input.md#one-shot-cli-input)). With `-p` the positional arguments
  are the prompt and never a command (`bruh -p web summary` asks about "web
  summary"). Without it, positional arguments are never a prompt: a first one
  that is not a command is an error (`bruh doctor` names the unknown command
  and points at `-p`), so a typo or a command bruh does not have cannot start
  a paid turn. `--` always ends the options; with `-p` before it, what follows
  is the prompt even when it looks like an option (`bruh -p -- --think`), and
  without `-p` text after it is refused. After a command word it only ends that
  command's options (`bruh review -- validate f`). This is the `--` reached by
  the top-level option scan, not a value an option requires or an argument of a
  command that owns its own parsing (`bruh service install` refuses `--`).
  It escapes command-line dispatch, not a session command the prompt starts
  with (`:goal`). Without `-p`, a first positional argument that is exactly
  the name of a command the option scan dispatches (`review`, `web`,
  `daemon`, `providers`…) is that command. `session`, `service`, `sandbox`
  and `compute iap-proxy` are recognised only as the very first argument,
  before any option (`bruh --plain session send alice hi` is an unknown
  command). A dash-led argument is an option unless it is a lone `-` or
  contains whitespace, which no option name does (`bruh -p "- item one"` is a
  prompt). The provider is chosen with `--provider` alone; `-p` is not short
  for it. `-p` followed by one word shaped like a provider instance
  (`anthropic/work`: two names joined by `/`, no dot) is the provider flag `-p`
  was before it ran prompts: for `daemon` and `web`, which take no prompt, it
  still selects the provider with a warning, so service units installed then
  keep starting; anywhere else it is refused before any request, naming
  `--provider` (`bruh -p -- anthropic/work …` makes it a prompt).
- `bruh daemon` hosts conversations and serves `BruhService` on its Unix
  socket. With `--web`, `--http` or `--listen` it also serves the [browser](web.md)
  (defaulting to `127.0.0.1:7777` when `--listen` is omitted); without them, it
  binds no TCP port.
- `bruh web` uses the same server with HTTP enabled and the socket best-effort:
  if it cannot bind the socket, it logs a warning and continues serving
  browsers. It does not forward to an already running daemon; use distinct
  sockets if both processes need attached terminals.
- `bruh service install` runs `bruh daemon --web` as a systemd unit; see
  [Running as a service](#running-as-a-service).
- `bruh --attach` runs the terminal on a daemon conversation: a new one in the
  current directory, or the one `--resume <journal>` names. It needs a terminal;
  it takes no prompt, `--plain` or subcommand. `--socket <path>` selects the
  daemon; the same flag selects the listening socket on `daemon` and `web`.

## Running as a service

`bruh service install|uninstall|status` ([RFC 0030](../rfcs/0030-systemd-service.md),
`crates/cli/src/service.rs`) manages a systemd unit that runs
`bruh daemon --web`. That one process serves both the browser and the socket.

**Scope.**
- `--user` (the default): `~/.config/systemd/user/<unit>.service`,
  `WantedBy=default.target`.
- `--system`: `/etc/systemd/system/<unit>.service`, `WantedBy=multi-user.target`,
  with `User=` set to the installing user or to `--uid`.
  - Root steps go through `sudo`, and each one is printed first.
  - As root, `--uid` is required.
  - Install refuses if the binary, or any directory above it, is owned by
    another account or is group- or world-writable.
  - For a non-loopback `--listen` it adds `After=network-online.target`. For a
    Tailscale address it also adds `After=tailscaled.service`.
- `--unit` names the unit (default `bruh`).

**Options.** Install takes `bruh daemon`'s options.
- They are validated by the same parser, so an invalid option fails at install
  time.
- Path values are made absolute. `--web` and `--cwd <current directory>` are
  added when absent, so with no options the browser is on `127.0.0.1:7777`.
- Install is declarative: the unit gets exactly the options given.
- A `# Installed with:` header line records the command, and `status` prints
  it.

**The unit.**
- `Type=exec`, with `ExecStart` set to the running binary's absolute path.
  `ExecStart` uses systemd quoting with `%` and `$` doubled.
- `Environment=PATH` is the installing shell's `PATH`, keeping only absolute,
  existing directories without duplicates. Nothing else is copied.
- `EnvironmentFile=-~/.bruh/service.env` holds secrets. bruh never writes that
  file. Install lists any `*_API_KEY` and `*_TOKEN` variables that the service
  will not get.
- `Restart=on-failure` with `StartLimitIntervalSec=0` retries without limit,
  for example a bind before Tailscale is up. The daemon exits 0 only after a
  signal, so this does not restart a deliberate stop.
- `KillMode=process` with `TimeoutStopSec=30`: `SIGTERM` goes to bruh alone,
  and bruh runs its own bounded teardown ([lifecycle](lifecycle.md)). It
  kills what it owns, except supervised `bash` commands of the turns it
  suspends: those keep running for the next daemon to reattach (RFC 0035), so
  systemd must not kill the rest of the unit when bruh exits. The crash reaper,
  which outlives bruh in the same unit, is the backstop for a daemon that dies
  without its teardown. (Until RFC 0035 this was `KillMode=mixed`.)
- `LimitNOFILE=65536`.
- No sandboxing directives: the agent works with the account's full authority.

**Upgrades.** Unless `--no-auto-restart` is given, `<unit>-upgrade.path`
(`PathChanged=` on the binary) starts a oneshot `<unit>-upgrade.service`. It
waits 2 s, then runs `systemctl try-restart <unit>.service`. A restart
suspends running turns instead of ending them: the new daemon adopts and
continues them ([Continuing work after a restart](#continuing-work-after-a-restart)).

**Ownership.** Every file bruh writes starts with a `Managed by` header.
- Install refuses to overwrite a file without that header unless `--force` is
  given.
- Uninstall removes only files with the header. It keeps drop-ins and `~/.bruh`.
- A reinstall rewrites only files that changed, and restarts an active unit only
  if something changed.

**Checks.**
- **Before starting:** install refuses when another daemon answers on the
  socket, or when the `--listen` port is in use and the unit is not already
  active.
- **After `enable --now`:** install waits up to 15 s for the socket to accept
  connections, then confirms the unit is still active a second later. If not, it
  prints the unit's status and fails, and the unit stays installed for
  inspection.
- **Another account:** when the unit runs as another account, only the unit
  state is checked.
- **Linger:** for a user unit, install reports when linger is off.
  `--linger` runs `loginctl enable-linger`.

## One typed service

Browser and attached terminal use `bruh.web.v1.BruhService`, defined in
`proto/bruh/web/v1/web.proto`, and the **same `Watch` stream** over the same
conversation hub. The native client uses binary Protobuf with gRPC framing over
h2c; the browser uses Connect at `/rpc`. Generated Rust types and the client
live in `bruh-proto`, which the host (`bruh-web`) and the terminal
(`bruh-tui`) share; the browser's types are generated beside them
(`just web-proto`). There is no second daemon service.

Core handles and types remain normal Rust values in the host; the interactive
terminal reaches them through this service even when its host is in the same
process, and renders the protocol's messages as the browser does (RFC 0037):
conversion runs one way, from core to the protocol, in the host. RPC conversion
is a frontend boundary, not serde serialization of `Event`, `Item`, `News` or
`Action`. The schema has typed transcript entries, runtime state and commands.
Existing tool argument, presentation and result-metadata JSON fields are
payloads within that contract, not a general core-state tunnel. Provider opaque
blobs stay on the server; the terminal consumes a display transcript, not a
lossless model-context export.

There is no `Hello`, build id, executable fingerprint or exact-build check.
`GetAccount` establishes connectivity and obtains workspace metadata. Protobuf
schema evolution is the compatibility boundary; this removes build lockstep,
not the need to keep the shared API compatible or update clients for new
features. Installing a new binary alone does not require restarting a compatible
daemon before another terminal can attach.

## The socket

`$XDG_RUNTIME_DIR/bruh/daemon.sock`, or `~/.bruh/run/daemon.sock` without an
absolute `XDG_RUNTIME_DIR`; `--socket` overrides it on both sides. Without
`--socket`, an attaching client that finds nothing answering on the first path
uses `~/.bruh/run/daemon.sock` if a daemon answers there. A system service has
no `XDG_RUNTIME_DIR` and listens on that path. The directory
is created `0700` (a symlink or another user's directory is refused; one of ours
that others could open is tightened), the socket is `0600`. Binding refuses to
replace a non-socket and refuses a path another daemon answers on; a stale socket
is replaced and the file is removed on normal server exit. Both ends check
`SO_PEERCRED`: the daemon drops connections from other UIDs, the client refuses
a daemon of another UID.

There is no socket token: a socket client has the daemon user's authority, as
a terminal on its own embedded host has. HTTP still requires browser authentication, Host
and same-origin checks. Socket-only privileges (journal-path/profile creation, directory changes and
observed effort metadata) are selected by the server listener, not a
client-supplied profile. HTTP rejects these local-only inputs. `ssh://` and a `dial-stdio` relay
are not implemented; attaching inside an SSH session on the daemon host is
still a local Unix-socket connection.

## Opening a conversation

`CreateConversation` on the socket accepts:

- `cwd`: a new conversation in that existing absolute directory (the daemon's
  cwd when empty). Unlike HTTP creation, any existing directory is accepted.
- `path`: open a journal and continue it. In the daemon's session directory,
  a journal the daemon created is named `web-<id>.jsonl` and opened as `<id>`,
  the name it is live under; any other is live under its file name. A journal
  elsewhere on the host is live under `file-<name>-<hash>`, the same id for
  the same path for the life of the server (`id_for_any`). Socket
  `ListConversations` includes those known external journals as well as
  save-enabled hosted conversations whose files are not yet written. Unopened
  external journals must exist on disk; an open one can be joined before its
  first write. Socket `ListConversations` omits journals held by a read-only
  ephemeral conversation. The browser catalog still lists only the
  session directory. The CLI makes
  `--resume` absolute before sending it; this is a path on the daemon host,
  not an uploaded client file.
- `journal`: a new conversation whose journal is written at this path (the
  terminal's `--session`), which must not exist yet; with `path` also set, it
  starts as a copy of that journal's whole log, which is only read, and its
  first open replays the copy without continuing a turn the source was
  running (as a fork does). `cwd` may accompany it.

The response identifies the conversation; `Watch(conversation_id)` opens an
existing id and observes its state. Multiple attached terminals and browser
clients on the same server can watch and submit input to that conversation;
the server queues their input and remains its only journal writer. Opening a
journal whose lease another process holds fails with `ABORTED`, not a new
conversation or another writer. A separate standalone terminal or server does
not become a shared conversation merely because its journal is listed.

[Session messaging](session-messaging.md) is independent of terminal attachment.
A current standalone root can register a messaging-only endpoint over its existing
inbox; it stays owned by its terminal process. Daemon roots expose the same
explicit message/request delivery capability. These socket-only operations do not
reconstruct a Conversation, open a second journal writer, or reuse the human-input
`Send` path. An older already-running binary remains unaddressable until explicitly
restarted with messaging support.

Typed `ConversationOptions` carries provider, model, effort,
`--no-context-files`, `--no-skills`, `--project-skills`, `--no-browser`,
`--browser-profile`, `--no-desktop`, and the **profile**:

- `terminal` builds the conversation as the interactive terminal's session
  is built: elevated bash where available, the desktop tool, computers and
  `compute`, the terminal's system prompt and context discovery. Its browser
  tool is the exception: the daemon hosts the
  conversation, so the web UI can watch it like any other, and the browser is
  registered with the live pane's catalog as a browser conversation's is.
- `browser` builds it as the browser does.

MCP servers are the daemon's, not a conversation's ([MCP](mcp.md#one-set-of-servers-per-host)).
No conversation waits for MCP setup: `CreateConversation` and a reopening
`Watch` return while servers are still applying, and their tools arrive as
each becomes ready.

A conversation keeps how it was built. The options are written to its settings
sidecar on creation and used when it is reopened, by either frontend. A browser
journal (`web-*` without recorded terminal options) stays a browser conversation
when a terminal opens it; an ordinary terminal journal (not `web-*`) opened by
a terminal uses that terminal's construction options. Already hosted
conversations are not rebuilt for a new watcher. `--no-session` is refused: a
daemon conversation is always saved. Construction diagnostics go to the daemon's
standard error.

## Watching

`Watch` is the browser's and terminal's one stream:

1. Heartbeats may arrive while setup/replay is pending; they carry no state.
2. A `Snapshot` carries the root and agent tree, settled transcript windows,
   unfinished output, settings, cost and measured context, delivery, context
   files, human-turn count, session path, running turn number, inbox, task tally
   and list,
   command catalog, deleted-agent records, whether a password manager is
   configured, and the last update sequence it includes.
3. Ordered updates carry transcript entries/deltas, statuses, numbered turns,
   per-step and auxiliary usage/timing (exact, not rounded to milliseconds: a
   terminal derives the step's throughput from it), tool dispatch counts, action
   outcomes, progress, structured retry/stop notices, inbox/delivery changes,
   agent removals, task transitions, task-tally changes without a transition (a
   result collected or delivered), the root's task list whenever a task is
   added, changes state or has its result taken, a running script's nested calls as they
   start and settle, and command/plugin status changes. Each
   carries the conversation's next update sequence. Core errors
   retain their error identity even when they do not end a turn; display-only
   error-level notices are distinct from core errors and turn failures. Browser-pane
   and title updates use this stream too. Heartbeats continue every 20 seconds.

The daemon folds this state from core events in the conversation view; there is
no separate native feed or full-core JSON mirror. Snapshots contain transcript
windows. `GetTranscript` pages earlier settled entries, guarded by the agent's
transcript epoch, for both root and child agents. On attach the terminal shows
the snapshot's window at once and pages earlier history after the first frame:
the root's goes to its ledger alone (counted in its place until it arrives, see
[markdown](markdown.md)), other agents' to their cached transcripts. History
paged for a projection that a replacement snapshot has since superseded is
dropped. Replacement snapshots (lag, a session switch, a reconnect) page their
history before they are shown. Other agents are read through the same API,
without access to the daemon's filesystem.

A watcher that falls behind receives a fresh snapshot instead of silently
losing updates. The terminal replaces its view and loads the earlier transcript
through `GetTranscript` again; it does not fold that replacement as appended
entries. If a child is deleted or its transcript epoch changes while paging, the
terminal retries from a fresh `Watch` snapshot rather than ending the root's
attachment. A replacement snapshot is not a transport reconnect; losing the
stream is (below).

## Continuing work after a restart

**implemented** ([RFC 0035](../rfcs/0035-durable-execution.md)). The daemon is the
durable executor. A shutdown (SIGTERM, SIGINT, a service restart) *suspends*
each conversation: the root's loop ends without stopping the turn it is
running, recording only `Suspended` (so resuming it is not counted as a crash
attempt), so the journal still says the turn is running; its processes get
their grace as usual. Its agents are suspended the same way (`Agents::suspend`):
their turns and owed replies stay in their journals, and no requester is told
"was stopped". Deliberate ends keep stopping the turn:
deleting a conversation, switching sessions, idle reclamation (which only ever
reaps idle conversations) and an explicit stop.

The next daemon continues the work with no client attached. The rule is level
triggered: at startup and every 30 s it lists the session store's index of
journals that may need work (`SessionStore::working`) and, for each:

- maps an agent's journal (`agents/<root stem>/<name>-<created>.jsonl`) to its
  root journal, and skips a root this daemon already hosts;
- leaves a journal not modified for 24 hours alone, logging it once;
- first folds the listed journals: ones with no running turn, owed reply,
  open background task whose completion notice is still owed, or queued input
  look like stale entries and are forgotten without opening a conversation. The
  store decides again under a lease excluding that journal's writers
  (`forget_working`),
  so a turn that started after the look keeps its entry;
- opens the rest through the path a `Watch` uses (`Agent::recover`), at most
  four at a time. The conversation's driver runs the recovered turn at once. A
  journal another process holds the writer lease of is skipped and stays in the
  index;
- once opened, each agent has replayed its journal under its lease and tried
  to reconcile its entry with the journal. Index I/O errors are reported on
  the next drive; the daemon does not perform a separate cleanup pass.

Background tasks come back with their conversation: replaying its journal
re-registers every task whose receipt was journaled and that was not settled,
under its original `future_id`. A journal with such a task whose completion
notice is still owed stays listed after its turn ends and counts as needing
work, so the job adopts it even when no turn was running. A suspended daemon left their supervised
commands running, so the next one adopts them and delivers the usual completion
notice when they end (or at once, for one that ended while no daemon ran);
work that only lived in the process (a background script) is reported lost in
one notice ([lifecycle](lifecycle.md#background-tasks-across-a-restart)).

Before the first adoption it waits until the host's MCP servers have each been
applied once (ready, failed or waiting for authorization), at most 30 s, so a
resumed turn does not start without tools it used. Shutdown joins the job before
conversations suspend, so nothing is adopted behind it.

`--no-resume` (`bruh daemon`, `bruh web`, and so `bruh service install`, which
forwards daemon flags) turns the job off. Journals still record the facts, and
a client opening a suspended conversation still continues it.

## Losing the daemon

An attached terminal reconnects by itself. The stream counts as lost when it
ends, fails, or carries nothing at all — heartbeats included — for 50 seconds
(HTTP/2 keepalive catches a dead peer sooner; this catches a daemon that answers
pings but nothing else). A lag snapshot whose history cannot be paged is a loss
too, not the end of the attachment. Losing the stream is not a turn's end: the
terminal invents none, and keeps showing what it last saw.

- **Visible.** The status bar's state segment reads `OFFLINE`. The line below it
  (full screen: the composer's last row, in place of the running turn's)
  counts down to the next attempt with the reason (`daemon not running
  (connection refused)`, `the connection to the daemon broke`, `no word from
  the daemon for 50s`, the daemon's own refusal), and says Enter retries now
  and Ctrl-D detaches. The loss is one warning line in the transcript and in
  diagnostics; coming back is one line under the restored history:
  `↻ reconnected to the daemon after 2.1s`, adding when the daemon had reopened
  the conversation from its journal, when a new conversation replaced an unsaved
  one, and when the turn that was running ended meanwhile.
- **Attempts.** The first is immediate, then 250 ms doubling to 10 s, without
  end. Each is bounded at 30 seconds. One attempt opens the session's journal
  with `CreateConversation` — joining the conversation while the daemon still
  hosts it, opening it again when the daemon restarted or reclaimed it — with
  the terminal's construction options but not its startup selection (the journal
  knows what was chosen since), then `Watch`es it and pages its history. A
  conversation never saved has no journal: `Watch` says whether the daemon still
  has it, and if not a new one in the same directory, with the same selection,
  takes its place. A saved conversation is never replaced. A changed root
  transcript epoch is how the terminal knows the daemon opened it anew.
- **Refusals wait for the human.** `NOT_FOUND` for a saved conversation (its
  journal is gone), `INVALID_ARGUMENT`, `PERMISSION_DENIED`, `UNAUTHENTICATED`
  and `UNIMPLEMENTED` stop the attempts; Enter tries again. Anything else —
  nothing listening, a journal lease held by another process (`ABORTED`), a
  timeout — keeps retrying.
- **Coming back** replaces the projection exactly as a lag snapshot does, under
  a new route: turn numbers and generations continue past the old ones, so a
  stop or generation-checked action aimed at the old stream cannot reach the new
  one, even when the daemon restarted and numbers from 1 again. The draft and
  editor history are untouched; it is the same session.
- **Nothing is kept to send later.** While disconnected the terminal refuses
  instead of queueing: Enter leaves the message in the editor (and retries now),
  a command, action, session switch or agent message is refused with
  `not connected to the daemon`, Esc says the turn cannot be stopped from here,
  and a stop asked for meanwhile is dropped. Quit detaches at once without a
  stop or waiting for a turn end that cannot arrive; the exit hint says nothing
  was stopped. A request in flight when the stream goes, or one the daemon
  refuses, puts the message back into the editor.
- **Bounded calls.** A call the terminal waits on is refused at once while
  disconnected and gives up after 15 seconds otherwise, so a daemon that stopped
  answering cannot freeze the terminal. Opening a selected session and model
  catalog and quota reads are bounded at 30 seconds. A request waiting to see
  its own update is released when the stream goes.

An attachment counts as a watcher: a conversation with one is never reclaimed
as idle. Once unwatched, it is reclaimed after ten minutes only when its agents
are idle, input is empty and no owned operations remain outstanding.

**Proved:** idle reclamation closes a conversation only when nobody watches
it, no request holds it, no turn runs and nothing is queued or owned
([`Bruh.Lifecycle.Daemon.reap_only_at_rest`](../../proofs/Bruh/Lifecycle/Daemon.lean));
while an attachment or a request holds it the reaper does nothing
([`Bruh.Lifecycle.Daemon.watched_is_never_reaped`](../../proofs/Bruh/Lifecycle/Daemon.lean));
and a reclaimed conversation never has work again
([`Bruh.Lifecycle.Daemon.reaped_stays_at_rest`](../../proofs/Bruh/Lifecycle/Daemon.lean)).
The model takes the reaper's decision and a request's lease as steps of one
lock, which is how the hub takes them, and assumes that work starts only
through a request that holds a lease.

## Agent-initiated switching

A shared daemon conversation never swaps journals in place (`RunAction` still
refuses `Action::Resume`). Instead, when a root conversation finishes a turn
with an accepted `sessions.switch` request, a server-owned switch job runs:

1. **Three-state lifecycle (`Open → Switching → Closed`):** while `Switching`,
   commands (`Send`, `RunAction`, `ForkConversation`) fail with
   `FAILED_PRECONDITION` (except an explicit force-switch/kill-now call during
   teardown), while existing `Watch` streams stay open so watchers see live
   `SessionSwitch` countdown updates and the terminal `SWITCHED` event.
2. **Prepare and pin target `B`:** serialize switch admission in `Hub`, refuse
   switching into a conversation already `Switching` or `Closed`, refuse
   profile privilege escalation (a browser conversation cannot open a terminal
   conversation unless `B`'s sidecar already records one), refuse a missing
   saved `cwd`, and pin `B` with a `ConversationLease` before tearing down
   `A`.
3. **Teardown `A` and redirect:** run `A`'s shared 10 s graceful teardown,
   publishing `SessionSwitch` progress (relative `remaining_ms`, process and
   active-agent counts) on `Watch` and in `Snapshot`. Then enqueue any
   provenance-wrapped `handoff` into `B`, install a short-lived `Hub`
   redirect for `A → B` so lagged/reconnecting watchers do not resurrect `A`,
   publish the terminal `SessionSwitch(SWITCHED, target_id = B.id)` frame,
   drain active watchers, and run `Conversation::close()` on `A` from the
   server job (never from inside `A`'s own driver task).
4. **Watchers follow:** browsers replace their URL with `/c/<B.id>`
   (`history.replaceState`) and open `Watch(B.id)`; attached terminals follow
   directly inside their watch pump without blocking on the UI thread. A
   terminal that followed a switch keeps its draft and says `switched to …`.

A terminal that owns its host ([the embedded host](#the-embedded-host)) asks
for the same switch when the human picks a saved session that is not already
hosted. `SwitchSession` (socket only) names the conversation, the generation
the choice was made in and the target journal. If the target is already open
on this host, it returns `ALREADY_EXISTS` without queuing a switch. The
terminal joins it by replacing its watch, keeping each conversation's draft
and work with its owner. Otherwise, the host runs the switcher's preflight
and queues the request in the conversation's inbox, refused as
`sessions.switch` refuses one. The switch then waits for the running turn's tool loop to end,
tears the source down as above and redirects its watchers; human input sent
meanwhile cancels it, as it cancels a script's. A target whose writer lease
another process holds fails the switch with `switch to <target> failed: it is
open in another bruh process`, on the source's `Watch` as a `switch`
notice. Choosing the conversation's own journal is the client's: the
terminal reloads it (below).

## Commands

- `RunMcpAction` authenticates, reconnects, cancels authorization for, enables
  or disables one of the daemon's MCP servers, named with the generation
  the client was shown, so it never applies to a server that has changed since.
  With a conversation it acts on that conversation's servers, which arrive on
  `Watch` (the snapshot's `mcp`, then whole-list updates); a conversation
  without an MCP runtime has none and refuses actions. Without one it acts on
  the host's, which arrive on `WatchHost`. Browsers may call it: a signed-in
  browser already directs agents that run commands on this host, so editing
  its MCP configuration grants nothing new.
- `SaveMcpServer`, `RemoveMcpServer` and `SaveMcpSettings` edit the
  daemon's MCP configuration for the browser's home page: one server whole,
  generation-checked like actions (a new server names none and must not exist
  yet), or the section-wide settings. The configuration file is rewritten
  under its lock, keeping the rest of the file and its comments; the live
  reconciler applies the result like any other edit.
  The attached terminal's Ctrl-M shows them. An authorization page opens on the
  terminal's machine, where the human is: the one this terminal asked to
  authenticate once the daemon has its URL, or any current one on request.
- `Send` queues a human message for the root or a named agent. Root plugin
  commands are prepared in the daemon; their input/control stays there and an
  optional caller-only message/table is returned. `command_only` refuses an
  unrecognized command instead of submitting it to the model.
- `Configure`, `Compact` and typed `RunAction` queue core actions. `RunAction`
  can carry a generation check or socket-only observed effort options. Selection
  validation is the same as `Configure`. In-place resume is refused on both
  transports: another session is another conversation, not a replacement of a
  shared id. Applied action outcomes and refreshed inbox state arrive on `Watch`.
  `Send`, `Compact` and `RunAction` return the update sequence their changes
  were published under, so a watcher can wait until it has seen them.
- `Stop` may name root turn *n*, so a late Esc never stops the next root turn.
  Numbered stops for named children are rejected; child stops currently target
  their current work only. Without a turn it performs ordinary stop or cancels
  idle maintenance. `maintenance_only`
  cancels auxiliary work without stopping any conversational turn, including one
  that started after the client last observed idle. `DeleteAgent` removes a
  named agent subtree; `Send`/`Stop` also operate on named agents.
- `GetProviderSetup`, `PrepareProviderSetup` and `SaveProviderSetup` are [first-run
  setup](setup.md#protocol): what can be set up, and checking and saving one
  provider's key, address and selection in this host's files.
- `ListProviders`, `GetModelInfo` and `GetProviderQuota` consult the daemon's
  provider registry. `ListConversations`, `RenameConversation` and
  `GetTranscript` provide the catalog, names and history.

Commands are not silently retried or replayed after disconnect. The public
service has no separate native `Call` or conversation `Close` RPC.

### Provider sign-in

`ListProviders` advertises interactive login and any nonsecret pre-consent
guidance per configured `(type, name)` instance. `StartProviderLogin` owns one
transient login attempt independently of any conversation; the daemon admits at
most one at a time. Only its response stream receives the authorization link
and an unguessable, single-use handle for optional `SubmitProviderLogin` input.
A submission requires the same transport (authenticated same-origin web or
same-UID socket) and that handle. Only the provider on the host interprets the
pasted redirect URL or code, which the service bounds at 8 KiB.

The attempt ends on success, failure, stream cancellation/disconnection,
daemon shutdown, or a five-minute deadline; it is never retried automatically.
Canceling or detaching does not stop any conversation. The attached terminal
uses the same Ctrl-P sign-in panel as in process for an unavailable provider
that advertises the capability. It refreshes provider readiness by exact
instance when loading the picker, before offering sign-in after a failed turn,
and after completing sign-in. A conversation may be opened with such a
provider before it is ready, but model requests still require readiness. No
authorization material is stored in the journal or published via `Watch`. The
terminal sign-in panel masks manual input. When the provider finishes, the
panel keeps terminal input until explicitly dismissed with Esc, discarding
any pasted callback and trailing keystrokes instead of passing them to chat.
Both renderers show this panel; full screen shows it as a card.

## The attached terminal

The interactive terminal runs on a daemon or on [the embedded
host](#the-embedded-host). Both use the client terminal's [renderer
selection](config.md#terminal-renderer). Neither `--inline` nor `--fullscreen`
prevents automatic attachment. Inline is the default. Full screen uses an
alternate screen with its own scrollback, composer and [session panel](panel.md).
The key, banner and display descriptions below describe inline unless noted;
see the [full-screen guide](../../crates/tui-fullscreen-tachyonfx/README.md)
for its controls and limitations. Both use the same host interface.

The terminal talks through `bruh_tui::link` (`Queue`,
`CommandSource`, `TaskView`, `AgentTable`) and a core `driver::Root` whose
loop is elsewhere (`Root::elsewhere`), backed by cached typed stream state
and RPCs. Provider and session-store proxies consult
the daemon; they neither infer locally nor write its journals. Synchronous UI
calls block the terminal thread for at most one bounded round trip (see
*Losing the daemon*); a failed call is shown in the line under the status bar
and among diagnostics, and a refused message goes back into the editor.

Rendering is the same on a daemon as on the embedded host: the same keys on
the same conversation draw the same scrollback, live region, styles, cursor
and title, apart from the journal's name and what is listed under *what
differs* below. The startup banner's `host` row names the daemon's socket
it is attached through (`daemon unix:/run/user/1000/bruh/daemon.sock`); on the
embedded host it reads `embedded (this process)`. Two things keep what the
terminal draws in the order it happened. A call that queues something returns
only once its own updates have been applied from `Watch`; until the terminal
next draws or waits on the terminal, later updates wait too (at most 250 ms),
so what was queued is drawn before what the host did about it. And the terminal has no
secrets control when the host says the conversation has no password manager.

Attaching should take well under half a second, so its startup path makes no
network or MCP waits, and no work that grows with the conversation: a
conversation of tens of megabytes is shown in tens of milliseconds, its
earlier history arriving afterwards. Highlighting grammars the transcript will
need start building before it is opened. The socket transport accepts no
compression, so the daemon does not gzip updates and pages for a peer on the
same machine. It fetches `ListProviders` concurrently with opening the
conversation. Each entry carries the instance's configured default model, so
the terminal makes no per-provider `GetModelInfo` call (cold model catalogs
are network work). Catalogs, context windows and effort levels load after the
first frame. The daemon does not wait for them either: opening a conversation
returns before its agents' context windows are looked up (a model catalog can
be a CLI process or a network round trip), and they arrive as status changes.

Ctrl-F / `:fork` calls [`ForkConversation`](web.md#forking) and opens the
returned conversation in place of the terminal's current watch, as when
selecting another session on a daemon. The source is not torn down; a running
turn continues as usual without that watcher. This also applies on the embedded
host. See [forking](forks.md). `:browser-profile`
lists and chooses the host's Firefox profiles for the shown conversation's
browser (`ListBrowserProfiles`, `SetBrowserProfile`, socket only), its
`--browser-profile` directory or the agents' default.

What differs on a daemon from the embedded host:

- **Quit** stops a running turn by number, then detaches. The conversation stays
  hosted until eligible for idle reclamation; when that journal exists, the
  terminal prints how to return: the complete command, ready to paste — the
  executable as invoked, `--attach`, `--socket` when one was given, and
  `--resume` with the journal of the session selected at exit (after any
  switch), shell-quoted. Before any turn has written a journal, it prints only
  the detached conversation id (`detached from conversation <id>`), omitting
  `--resume`.
  Proved: a stop that names turn `n` leaves a later running turn alone,
  unless that turn or a later one was itself asked to stop
  ([`Bruh.Lifecycle.Daemon.stop_spares_later_turns`](../../proofs/Bruh/Lifecycle/Daemon.lean),
  [`Bruh.Lifecycle.Daemon.late_stop_is_harmless`](../../proofs/Bruh/Lifecycle/Daemon.lean)).
  The model has one root loop: the renumbering of turns after a daemon
  restart is outside it.
- **Terminal loss or any signal** — hangup, SIGINT, SIGTERM — detaches without
  stopping anything. Terminal-reader EOF or failure is not an explicit Quit.
- **Quit while disconnected** detaches at once and stops nothing; the exit hint
  says so before the reattach command.
- **Switching sessions** (`:sessions`, Ctrl-S) changes only this terminal's
  selection (an embedded host switches at idle only for unopened journals:
  [above](#agent-initiated-switching)). The terminal opens and loads the target before leaving its current
  watch; a failed selection leaves the current session usable. An already hosted
  target is joined, not reopened or replaced, and switching away never stops its
  work or other clients. Drafts and editor history stay local to each terminal
  and session; switching back restores them. The selected child resets to root.
  The target's snapshot replaces the display before its later updates arrive.
  Stale selection metadata and stop requests cannot cross the session boundary.
  Selecting the session shown reloads it: a fresh `Watch` snapshot replaces
  the display, which says `session  <journal>` above its history, and the
  draft stays.
- **The browser view** (Ctrl-N, [browser](browser.md#in-the-terminal)) is
  the daemon's conversation's: statuses from `Watch`'s browser list, frames
  from `GetBrowserFrame` (the socket has no HTTP route), control and input
  through the web pane's RPCs, input in the binary protocol it needs. Every
  call is bounded as a panel's and none blocks the terminal thread; private
  mode is asked for and shown once `Watch` says so. The browser itself keeps
  the daemon's streaming catalog, so the web UI watching the same
  conversation still gets video; the terminal only ever asks for frames. The
  human's recorded steps are never fetched: `Send` takes them on the daemon
  for whichever agent the message goes to, the root's or a viewed child's,
  and puts them back when it is refused.
- Not yet available attached: explicit `:detach` and configuration
  diagnostics.
- A model or effort chosen attached is not saved as the next startup
  `selection`. In process it is, and after setup on this host has selected a
  default, the embedded picker also updates that default for new conversations.
  The configuration runtime still warns about restarting for `selection`
  (a diagnostics badge attached terminals do not show).
- Tools use the daemon's environment, not the attaching shell's. There is no
  client environment transfer, bundled socket-activation unit or `--drain`.

Replacing a binary does not move live conversations into a successor. Restarting
the daemon suspends its conversations; attached terminals reconnect and reopen
them from their journals, and the next daemon continues the work that was cut
off ([Continuing work after a restart](#continuing-work-after-a-restart)): a
call in flight is answered as lost or run again, and work that lived only in
the old process (a background script) is reported lost. Draining is not
implemented. See [lifecycle](lifecycle.md) for server teardown.

## The embedded host

Interactive `bruh` with no daemon to attach to runs the attached terminal on
a host in its own process (RFC 0037; `crates/cli/src/daemon/embedded.rs`,
`bruh_web::Server::embedded`). It is the only interactive terminal: nothing
in it reads the host except through `BruhService`.

- **Transport.** A `tokio::io::duplex` pair per connection, carrying the
  bytes the Unix socket would, served by the socket-privileged service.
  There is no listener: no browser or other terminal can join it (start
  `bruh daemon` for that). No HTTP/2 keepalive and no `Watch` heartbeats:
  the peer cannot vanish without this process, and an idle terminal wakes
  nothing.
- **Host.** The daemon's factory with the terminal's options, and none of
  the daemon's jobs: it adopts no other journal, runs no project schedules
  and reclaims nothing idle. Each conversation runs its own MCP servers.
  Host diagnostics, session messaging's persistence failures and a fork's
  call-log copy included, go to the terminal's diagnostics panel. New
  journals are named `<seconds>-<pid>.jsonl`; `--session <path>` and a
  `--resume` journal outside the session directory are opened where they are
  ([Opening a conversation](#opening-a-conversation)). `--no-session` is
  honoured: a new conversation has no journal, and a `--resume`d one is read
  without being continued.
- **Ownership.** The host belongs to the terminal, which ends it as
  [lifecycle](lifecycle.md#what-each-frontend-guarantees) says: quitting
  stops the watched turn by number and waits for its end, or, beside a
  running daemon, offers *(b)ackground* if the watched turn is running.
  Terminal loss, `SIGHUP` and `SIGTERM`
  suspend; `SIGINT` stops. The host then closes every conversation, watched or not, the same way:
  suspended (agents included) or stopped. On
  the way out it prints the resume line, not a reattach command; the
  banner's `host` row reads `embedded (this process)`.
- **Session switching** to an already hosted conversation replaces the
  terminal's watch. For an unopened journal, the terminal requests a host
  switch at the next idle boundary with the source torn down
  ([`SwitchSession`](#agent-initiated-switching)). A daemon's attached
  terminal only changes its own selection.
- **Differences** that remain are listed in RFC 0037: recovery notices
  other than a give-up are not shown, the palette and scrollback settings
  are read once at start; since stage 3, viewing an agent whose transcript the connection has not
  cached yet shows its heading until `Watch` sends it, and `:delivery`
  before any delivery arrived shows an empty owner.
