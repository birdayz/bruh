# AGENTS.md

A coding agent in Rust. Minimal core, interfaces on the outside.

## Build

```
cargo build
cargo test          # no network; providers are tested against recorded fixtures
cargo clippy --all-targets
just install        # release build to ~/bin/bruh, and replaces the bundled skills in ~/.bruh/skills; safe while bruh is running
```

Both must be clean before anything is done.

## Rules

- The core never prints. It emits `Event`s; frontends decide what they look like.
- The interactive frontends are clients of `BruhService` (RFC 0037): the
  terminal reaches its conversation's host only through it, a daemon's or the
  one in its own process. Something new the terminal does with a conversation
  is an RPC first (spec in `docs/specs/web.md` or `daemon.md`), never a
  handle passed around it. A new thing a frontend shows is a core value and a
  protocol message, nothing in between: the host (`crates/web`) converts core
  to the protocol, and the browser and the terminal render the protocol's
  messages (`bruh-proto`); nothing converts them back. The plain line reader
  and one-shot `-p` still drive core directly.
- A GUI frontend is planned. Nothing in core may assume a terminal, a keypress,
  or an escape code — `bruh_core::fmt` returns plain `String` for that reason.
- Put new settings that only affect one strategy, engine or mode under its own
  sub-struct. Keep the existing `tui.theme` and `tui.colors` paths for
  compatibility; do not use them as a precedent.
- Provider-specific names stay inside that provider's crate. Everything crossing
  a boundary is an `Item`.
- So does provider-specific design: a provider's limits, quirks, auth and
  measurements are specified in its crate's `README.md` and the doc comments on
  the code that implements them, not in `docs/specs/` or core. The specs describe
  the seam every provider shares.
- Tool failure is data, not an `Err` — the model has to see it and try again.
- No network in tests. Record a fixture instead.
- No personal data in tracked files: docs, bench scripts and tests write `$HOME`,
  `~`, `Path.home()` or a placeholder user, never a real home path, hostname,
  tailnet or scratch directory; `scripts/check-personal-data.py` checks home
  paths, tailnets and scratch directories in CI (hostnames are on the author).
- Linux and macOS only. Platform code is chosen where a module is declared
  (`sys/linux.rs`, `sys/macos.rs`), never with `cfg` inside a function:
  [`docs/specs/platforms.md`](docs/specs/platforms.md).

## Specs

`docs/specs/` holds the specifications: how the architecture fits together, what
the core data types mean, and how each feature is supposed to behave.

The spec is the intent; the code is the current approximation. When they
disagree, that is a bug in one of them — decide which, then fix that one. Change
the spec first when changing behaviour on purpose.

Where the code is known not to do what a sentence of a spec says, the sentence
stays and a line `Known gap: #NNN.` follows it, naming the open issue. The change
that fixes the gap removes the line, also when the issue stays open for others.

- [`docs/specs/plugins.md`](docs/specs/plugins.md) — native process and session plugins, provider kinds, and journal replay.
- [`docs/specs/provider.md`](docs/specs/provider.md) — the provider seam.
- [`docs/specs/platforms.md`](docs/specs/platforms.md) — Linux and macOS: what runs
  where, and how platform code is laid out.
- [`docs/specs/extensions.md`](docs/specs/extensions.md) — building a binary with native plugins.
- [`docs/specs/core-tools.md`](docs/specs/core-tools.md) — the built-in tools.
- [`docs/specs/tools.md`](docs/specs/tools.md) — reactive tool registration and
  request snapshots.
- [`docs/specs/scripting.md`](docs/specs/scripting.md) — bounded TypeScript execution,
  schema-generated capabilities, nested admission and execution presentation.
- [`docs/specs/token-accounting.md`](docs/specs/token-accounting.md) — who
  measures, who accumulates, who formats.
- [`docs/specs/context.md`](docs/specs/context.md) — the working directory, `:cd`,
  and project instructions.
- [`docs/specs/agents.md`](docs/specs/agents.md) — several agents in one
  session: requests down the tree, notes anywhere, persistence, the terminal.
- [`docs/specs/session-messaging.md`](docs/specs/session-messaging.md) — explicit
  cross-session notes and requests through live, generation-fenced inbox owners.
- [`docs/specs/panel.md`](docs/specs/panel.md) — the session panel: the agents' tree
  and the sections agents publish with `panel.*` in script.
- [`docs/specs/review.md`](docs/specs/review.md) — code review in the harness: the
  `review` script namespace and `bruh review`.
- [`docs/specs/configuration.md`](docs/specs/configuration.md) — managed config ownership,
  live component generations, operation leases, and retirement.
- [`docs/specs/input.md`](docs/specs/input.md) — queued human and runtime input at model-step boundaries.
- [`docs/specs/project-schedules.md`](docs/specs/project-schedules.md) — daemon-owned reminders, cron jobs, and project run history.
- [`docs/specs/scheduling.md`](docs/specs/scheduling.md) — cooperative waits, operation ownership,
  input responsiveness, and core-owned delivery diagnostics.
- [`docs/specs/lifecycle.md`](docs/specs/lifecycle.md) — the ownership tree, graceful then hard
  teardown, signals, crash recovery, and what each frontend guarantees on exit.
- [`docs/specs/forks.md`](docs/specs/forks.md) — forking: committed history, new ownership, and opening the fork.
- [`docs/specs/markdown.md`](docs/specs/markdown.md) — streaming Markdown into
  an append-only transcript: which rows can never change again.
- [`docs/specs/browser.md`](docs/specs/browser.md) — driving Firefox, and how an
  image gets from a tool to a model.
- [`docs/specs/daemon.md`](docs/specs/daemon.md) — the daemon's socket, attached
  terminals, and what a terminal that closes leaves running.
- [`docs/specs/setup.md`](docs/specs/setup.md) — provider setup: the first-run wizard, what
  providers declare for it, where keys are stored, and headless runs.
- [`docs/specs/mcp.md`](docs/specs/mcp.md) — stdio MCP subprocess ownership,
  reconciliation, and revocation.
- [`docs/specs/secrets.md`](docs/specs/secrets.md) — password manager integration,
  opaque secret handles in `script`, Firefox secret injection, and output leak guards.
- [`docs/specs/desktop.md`](docs/specs/desktop.md) — driving this machine's
  desktop: why a window rather than a screen, and where the transports differ.
- [`docs/specs/phone.md`](docs/specs/phone.md) — driving an Android phone over
  adb: refs from the accessibility tree, a live scrcpy view, human takeover.
- [`docs/specs/sandbox-controller.md`](docs/specs/sandbox-controller.md) — durable sandbox
  execution targets, observed readiness, reconciliation and replacement recovery.
- [`docs/specs/speech.md`](docs/specs/speech.md) — dictation into the terminal's and
  browser's prompt: a speech server (whisper-server), live text, German and English.

Three kinds of document, three jobs:

- `docs/specs/` — the design of record. What the code does, or will.
- `docs/rfcs/` — proposals that have not earned a spec yet. Argue here first.
  [0001](docs/rfcs/0001-hooks.md) hooks, [0002](docs/rfcs/0002-interceptors.md)
  interceptors, [0003](docs/rfcs/0003-long-lived-sessions.md) long-lived
  sessions, [0004](docs/rfcs/0004-async-tools.md) asynchronous tools,
  [0005](docs/rfcs/0005-browser-toolset.md) Anthropic's browser toolset,
  [0006](docs/rfcs/0006-computer-use.md) computer use,
  [0007](docs/rfcs/0007-reactive-tools.md) reactive tool catalogs,
  [0026](docs/rfcs/0026-browser-live-view.md) interactive browser live view, takeover, and repro recording,
  [0028](docs/rfcs/0028-attached-terminal.md) the terminal as a client of the bruh daemon,
  [0029](docs/rfcs/0029-secrets.md) password manager integration and out-of-band secret transport,
  [0031](docs/rfcs/0031-resume-after-restart.md) resuming interrupted work after a restart (superseded by 0035),
  [0033](docs/rfcs/0033-benchmark-driven-optimization.md) benchmark-driven optimization: tune/hold-out split, compliance, throughput,
  [0034](docs/rfcs/0034-terminal-browser-view.md) the browser view in the terminal: frames, kitty/sixel, takeover by click,
  [0035](docs/rfcs/0035-durable-execution.md) durable execution: the journal as a state machine, model checked in TLA+,
  [0036](docs/rfcs/0036-script-activity.md) what a script did, at a glance: its calls summarized by kind,
  [0037](docs/rfcs/0037-terminal-client.md) the terminal is always a client of `BruhService`, in process too.
- [`docs/TODO.md`](docs/TODO.md) — the work queue. Not a design anywhere.

## Proofs

`proofs/` holds Lean models of the agent loop, durable execution, the
configuration runtime and lifecycle, with machine-checked theorems that the
specs cite by name. `proofs/check.sh` builds and checks them (it needs elan; CI
runs it as the job `proofs`). A model cites the code it was read from by file
and line: a change to cited code is read against its model, and CI reports the
citations a pull request touches. [`proofs/README.md`](proofs/README.md) says
how.
