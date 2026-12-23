# RFC 0037 — The terminal is always a client

**Status:** proposed on branch `rfc/tui-client`. Supersedes the part of
[RFC 0028](0028-attached-terminal.md) that keeps the interactive terminal on
core's in-process handles.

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
- the full call detail Ctrl-R shows, and RFC 0036's `ListExecutionCalls`;
- anything else the parity suite turns up in stage 1.

MCP control, secrets, the browser view, dictation, quotas and the session
catalog already go over the protocol (attached terminals use them today).

### Scope

The interactive terminal. The plain line reader and one-shot `-p` draw no
transcript UI and keep driving core directly; they can follow later.

## Performance

The attached terminal already decodes every update one by one (it gets no
16 ms gathering), so the cost is known in kind. The hot path is streamed text:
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
  shows is a core value and a protocol message, nothing in between.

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
