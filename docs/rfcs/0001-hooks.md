# RFC 0001 — Hooks

> Historical proposal. The implemented native plugin lifecycle uses the single
> journal record hook in [plugins](../specs/plugins.md), not a second hook runtime.

**Status:** draft. Nothing here is built. Argue with it before it is.

Specs in `docs/specs/` describe what the code does or will do. An RFC is a
proposal that has not earned that yet.

---

## Why

Hooks are the extension machinery. Eventually a WASM plugin implements one and
gets to observe and shape a session without forking the harness — the thing
TypeScript buys pi, and the reason pi is worth adapting rather than replacing.

That end state binds decisions now, cheaply, that would be expensive later. This
RFC is mostly about which ones.

## What exists today

`Event` is a flat enum drained by one frontend over a channel. Two consumers
exist and both are display. Session writing and cost accumulation happen inline
in `Agent::publish`, not as observers of anything.

Three gaps make it unusable as an extension substrate:

- **No `TurnStart`, no `StepStart`.** You cannot accumulate "since the step
  began" when nothing says it began. `TurnEnd` has no partner.
- **Timings are pre-chewed.** `Usage { elapsed, ttft }` is arithmetic the agent
  already did. Nothing publishes the boundaries it was derived from, so no hook
  can compute a different window.
- **No outcome.** `TurnEnd` does not distinguish finished from interrupted from
  failed.

## The event set

Past-tense facts, strictly nested, every Start paired with an End.

```
TurnStart { prompt }
  StepStart { step }
    ReasoningDelta / TextDelta
    Item(Item)
  StepEnd   { usage, elapsed, ttft }
  ToolStart { id, name, args }
  ToolEnd   { id, output, is_error, elapsed }
  StepStart { step + 1 }
  ...
TurnEnd { outcome: Completed | Interrupted | Failed(String) }
```

Tools sit **between** steps rather than inside them, because that is what the
loop does: a step ends by asking for tools, the tools run, the next step begins.

`Phase` stays even though it is derivable from the boundaries. Deriving it is
every hook reimplementing the state machine, which is what we forbid frontends
from doing; the machine states its own phase.

### Pairing must be total

Same invariant as `tool_call`/`tool_result`, and the same consequence when it
breaks. A `StepEnd` skipped on the error path leaks state in **every**
accumulating hook, and reports nonsense on the next turn — a nonlocal,
intermittent bug blamed on the wrong component.

So the End must fire on every path out, including error and interrupt. Enforce
it structurally: a guard that emits on drop, not a call at the bottom of a
function that `?` can jump over.

## The hook

```rust
pub trait Hook: Send {
    /// Mutate in place, queue new events, say whether it passes on.
    fn on(&mut self, event: &mut Event, out: &mut Emit) -> Flow;
}

pub enum Flow { Keep, Drop }
```

`&mut self` is the state; nothing in the framework provides it. Boundaries are
the clearing; nothing in the framework provides that either. A hook resets on
`StepStart`, or on `TurnStart`, or never, and that is the hook's business alone.

### Rule 1 — emitted events enter the chain *after* the hook that made them

Never at the front. The pipeline is then a DAG by construction: a hook cannot
see its own output, directly or through a downstream partner that emits back.
No loop counters, no depth limits, no "did I handle this already" flags. The
shape prevents it rather than a guard catching it.

### Rule 2 — structural events cannot be dropped

`TurnStart`, `StepStart`, `StepEnd`, `ToolStart`, `ToolEnd`, `TurnEnd` are the
pairing skeleton. Dropping one breaks every other hook, silently, from
arbitrarily far away. Payload events — deltas, items, errors, repairs — are
droppable.

The type should enforce this rather than the docs asking nicely.

### Consequence: order becomes part of the contract

With observers, hook order was irrelevant. With mutation it is semantic — a
redactor registered after a logger redacts nothing. Every mutating plugin system
grows explicit ordering eventually. Decide now whether order is *declared* or
merely *incidental*.

## Fan-out order

Not a detail. A decision:

```
agent ──▶ truth sinks   (session, cost)   unmutable, first
      ──▶ hook chain    (extensible)      mutation, emission
      ──▶ frontends     (display)
```

An earlier version of this design made session writing a hook, on the grounds
that it is a pure observer and moving it out would prove the design. That is
backwards once plugins are untrusted: a plugin upstream of the session writer
can drop or rewrite events and **the log lies**. The session file is what we
resume from, audit, and measure against. It cannot sit downstream of arbitrary
code.

A sandbox gives capability control — a plugin touches no file we do not broker.
It gives no honesty control. A plugin that quietly deleted `ToolEnd` events from
the record would be undetectable.

> Hooks shape what is shown. They do not shape what is recorded.

## Hooks are not interceptors

Two systems, deliberately separate:

| | mutates | affects |
|---|---|---|
| **Hook** (event chain) | what observers see | display, logs |
| **Interceptor** (request path) | what the model sees | history, tool args, tool output |

The trap: the obvious reason to want mutation is redaction — strip a key out of
a tool's output. A hook that redacts `ToolEnd` cleans the log and the screen
while **the model receives the secret unchanged**, because history is built from
`State`, not from the event stream. That is the opposite of what anyone
installing a redaction hook expects.

Real redaction and tool approval are interceptors: `before_tool(&mut call) ->
Allow | Deny`, `after_tool(&mut output)`, `before_request(&mut items)`. They run
inside the loop and can block it. Hooks cannot block, by design.

Two small traits beat one that means different things depending on which method
you implemented. Interceptors get their own RFC:
[RFC 0002](0002-interceptors.md).

## What WASM binds now

Not building it. Deciding three things while they are free.

**The trait must reduce to value-in/value-out.** A guest gets a copy and returns
one; `&mut Event` does not cross. Everything here must be expressible as
`(Event) -> (Option<Event>, Vec<Event>)`, with in-place mutation as a native
optimisation. Nothing may depend on identity, pointers, or shared handles.

**Events must be plain data.** `Item` already is. `Duration` serialises;
`Instant` does not. Every field wants checking against that bar before a plugin
exists, not after.

**The enum is a compatibility surface.** Once a plugin compiles against `Event`,
a new variant breaks it. `#[non_exhaustive]`, defaulted fields, and a guest
interface that tolerates unknown variants instead of trapping. Same lesson as
`Usage`, where `#[serde(default)]` is what let us add `cache_write` without
breaking old sessions. An attribute now; a migration later.

## Unresolved

- **Ordering.** Registration order, explicit priorities, or declared
  dependencies? Registration order is simplest and becomes load-bearing the
  moment two plugins disagree.
- **A misbehaving hook.** Native panic, WASM trap, or one that runs for a
  minute. Catch and disable? Time out? Synchronous hooks stall the agent by
  design, which is what makes ordering meaningful and also what makes a slow
  plugin everyone's problem.
- **Timestamps.** Synchronous hooks can call `Instant::now()` and be exact. That
  stops being true the moment anything buffers, and WASM will buffer. Stamping
  every emission is noise now and correctness later.
- **Late registration.** A hook registered mid-turn never saw `TurnStart` and
  its accumulator starts wrong. Refuse mid-turn registration, or replay
  boundaries, or make hooks tolerate it?
- **Does the frontend become a hook?** It cannot today — it needs to be
  concurrent, selecting on events and keypresses at once, so it cannot be a
  synchronous callback invoked from inside the `run()` it is awaiting. Keeping
  two mechanisms is the cost of that.
- **Are `TurnStart { prompt }` and `ToolStart { args }` the right payloads?**
  They are the events most useful to a plugin and the ones most likely to carry
  something private.

## Alternatives considered

**Observers only.** `fn on(&mut self, &Event)`. Order is irrelevant, no loops
possible, no droppable anything. Rejected: redaction and annotation are the
obvious first plugins, and neither is expressible.

**Hooks replace the channel; the frontend is a hook.** One mechanism instead of
two. Rejected: the frontend must be concurrent and a synchronous callback
cannot be.

**Hooks may emit at the front of the chain.** More expressive — a hook can
rewrite an event into several that all hooks see. Rejected: loops become
possible and the only defences are counters and flags.
