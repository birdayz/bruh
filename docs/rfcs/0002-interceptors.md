# RFC 0002 — Interceptors

**Status:** historical proposal. Native execution capabilities now install only
through [PluginHost](../specs/plugins.md); the larger WASM/slot platform below is
not a parallel supported plugin system.

Promised by [RFC 0001](0001-hooks.md), which drew the line and then declined to
cross it: *"Real redaction and tool approval are interceptors... Interceptors get
their own RFC."* This is that RFC.

---

## First implementation: native model interception

The first deliverable is deliberately smaller than the plugin system described
below. A caller linking `bruh-core` must be able to register ordinary Rust code
that intercepts a model invocation and implements compaction. No WASM, manifest,
configuration file, gate, or other seam is required first.

Conceptually:

```rust
#[async_trait]
pub trait ModelInterceptor: Send {
    async fn intercept(
        &mut self,
        call: ModelCall,
        next: &mut dyn ModelNext,
        cx: &mut dyn InterceptorCx,
    ) -> anyhow::Result<Response>;
}

#[async_trait]
pub trait ModelNext: Send {
    async fn run(&mut self, call: ModelCall) -> anyhow::Result<Response>;
}

#[async_trait]
pub trait InterceptorCx: Send {
    async fn complete(&mut self, request: AuxiliaryRequest)
        -> anyhow::Result<Response>;
}

agent.with_plugin("example", |host| {
    host.model_interceptor(interceptor);
    Ok(())
})?
```

The guarded operation is one model invocation. `ModelCall` owns the history from
which that invocation will be encoded, as well as its model, model metadata,
system prompt, and tools. Model metadata includes the provider's context window
and the last measured input-token count for this model, when either is known. An
interceptor may inspect or replace those values, refuse the call, or
pass it to `next`. History passed to `next` becomes the agent's durable history
before the provider is invoked; a replacement is validated and recorded as a
compaction without deleting old session-log entries.

`InterceptorCx` provides a provider-neutral auxiliary model call using owned
`Item`s. Its usage is accounted and logged, while its deltas and response are not
added to the assistant's turn. A compactor can therefore choose an old prefix,
ask the model to summarise it, replace `call.history` with the summary plus the
recent tail, and invoke `next`. A compactor that only drops or coalesces items
does not use the context.

This is intentionally not an interceptor over “add to history”. Appending records
a fact that already happened, and during a tool batch the accumulated history is
incomplete. Compaction guards the next model invocation, where history is
complete and changing it can still affect the operation being guarded.

Compaction policy is a second, smaller interface rather than being baked into
the interceptor:

```rust
#[async_trait]
pub trait Compactor: Send {
    async fn compact(
        &mut self,
        history: &[Item],
        cx: &mut dyn InterceptorCx,
    ) -> anyhow::Result<Option<Vec<Item>>>;
}
```

A private trigger adapter adapts any `Compactor` to `ModelInterceptor` and owns the
automatic trigger. It runs at 80% of the current model's context window, using
the provider's window and the last measured prompt size. If either measurement
is unavailable, it does not guess from serialized bytes and leaves automatic
compaction disabled. `PluginHost::compactor` shares one engine between that
adapter and explicit compaction, so `:compact` and automatic compaction cannot
drift into two policies. Replacing the engine does not change either caller.

This native API is the acceptance test for the seam. The later WASM interface is
a packaging layer over the same operation, not a prerequisite and not a second
compaction design.

### Native tool gates

A caller may also register native `ToolGate`s. Every gate judges the final tool
name and arguments immediately before execution. `Allow` continues; `Deny`
becomes an error tool result marked `NeverRan`, so refusal is durable data the
model can see rather than an agent error. A gate failure fails closed in the same
way. Gates receive the current user request and project directory, but do not
own terminal approval UI.

The CLI's optional classifier gate posts an IBM Guardian prompt to an
OpenAI-compatible `/v1/chat/completions` endpoint. No endpoint means no gate and
preserves the current execution policy. The classifier's `Yes` means deny and
`No` means allow; malformed responses and transport failures deny. A long-lived
model server is required — the CLI does not launch or reload a model per call.

## Why

Three things we know we want are the same shape, and none of them is a hook:

- **Tool approval.** The model runs whatever `bash` it likes, immediately. This
  is the last thing standing between bruh and other people running it.
- **Redaction.** Strip a key out of a tool result *before the model sees it* —
  the trap RFC 0001 identified, where a hook cleans the display while the model
  reads the secret.
- **Compaction.** Rewrite history when the window fills.

Each has to run *inside* the loop, block it, and change what happens next. Hooks
cannot do any of that, by construction. So either these are three bespoke holes
in the agent, or there is one seam they all fit — and if a plugin is ever to do
more than watch, it has to be that seam.

The bar is higher than those three, though, and it is worth stating up front:
**someone must be able to build a workflow orchestrator on this.** The most
valuable thing anyone has built on a competing agent's extension API is a
script runner whose standard library is spawning and coordinating agents. A
plugin API that cannot reach that is not finished.

## What a plugin may register

The shipping unit and the interface are different things. Conflating them is how
plugin systems end up with one trait meaning four things depending on which
method you left unimplemented.

```
Plugin (a .wasm module — the unit of distribution, configuration and trust)
  ├── Interceptor  — wraps a call, can block and change it    (§The seams)
  ├── Transform    — rewrites a value, cannot block anything  (§The seams)
  ├── Gate         — judges a call, and cannot change it      (§Approval)
  ├── Tool         — something the model can invoke
  └── Segment      — display: status line, post-turn line
```
One module, any combination. A compaction plugin registers a transform and a
segment. An approval plugin registers a gate alone. A redactor registers a
transform.

**Three of these are the same trade made three ways**, and it is the trade this
whole document turns on. An `Interceptor` wraps, so it controls *one* call
completely — retry it, catch its failure, refuse it — at the price of being on
the stack while the inner work runs, which means it can be skipped by an outer
node and cannot be entered again. A `Transform` and a `Gate` give up all of that
control and buy the opposite property: they run and return, so they are on the
stack only while doing their own work, and can be applied to every value or asked
as many times as the host likes. A wrap is parked while other nodes run; a
transform is parked only while it runs. That is the whole difference, and
§`model` is where it pays.

> Wrapping buys control of one call. Not wrapping buys reach over all of them.

Which is why redaction is a transform and not an interceptor (§The seams), why
approval is a gate and not an interceptor (§Approval), and why `session` is
neither (§Builtins). Each looked like a wrapping node, and each needs reach more
than it needs control — §`model` is where that gets its exact statement, since a
transform is unreachable for one request after all: the one it brokered itself.

**A module is shared code, not a shared instance.** `Turn` wraps `Model` wraps
`Tool`, and a guest call holds its `Store` exclusively for its whole duration —
every wasmtime entry point takes `&mut Store`, which is what the call sites of an existing WASM
status-bar host look like. A `Turn` node parked in `next` is still inside that call, so the host
cannot then enter the same store to run that module's `Tool` node. It is not a
lock to be waited on; it is a borrow that cannot be taken twice.

So the host instantiates **one instance per module per seam**, and the nesting
runs across separate stores. `Tool` is a kind *and* a seam, and they are not the
same key: a module registering a `Tool` interceptor and a `Tool` gets two
instances, because the host descends the tool chain, the interceptor parks in
`next`, and the host then has to run that module's tool. Keying both off the
word `Tool` wedges the agent on the first such call, with an error about a borrow
rather than about a design. Per seam and not per kind, because a transform is
parked too whenever it uses a capability — `compaction` is a `History` transform
that calls `model` — and a module registering both a `History` and a `View`
transform would otherwise have one instance entered for the brokered request
while the other export is still parked in the call that brokered it. The same fix
§In-memory state applies per agent, for
the same hazard one level out.

What that costs is worth being plain about: two nodes from one module in
different seams do not share memory, cannot see each other's `&mut self`, and
communicate through `kv` like any other pair. "One module, any combination" is a
statement about packaging and trust — one manifest, one grant set, one version —
and not about address space.

**There is no separate Hook.** RFC 0001 proposed one — an observer chain,
non-blocking, alongside interceptors — and it is redundant here. **An observer is
an interceptor that calls `next` immediately and changes nothing.** One
mechanism, and a logger or a metrics node is a three-line wrap.

That trade is worth naming, though not as a new cost: RFC 0001's hooks were
already synchronous and already stalled the agent — *"which is what makes
ordering meaningful and also what makes a slow plugin everyone's problem"*. What
changes is that there is no longer a non-blocking tier to move a slow observer
into, so the deadline in §What WASM binds carries the weight the tier used to.
And plugins can no longer observe anything finer than
the five seams: no per-delta hook, no `StepStart`. Fine-grained observation, if
anyone wants it, is a later mechanism rather than a thing quietly lost — the
frontend `Event` stream still carries deltas, it is simply not a plugin surface.

**Deferred, not rejected.** `Provider` — a plugin supplying a model backend — is
reachable given streaming HTTP, and would let a local llama.cpp adapter ship
without a release. `Command` — a user-invoked verb — is a small addition. Both
wait until the seams above are real.

## The seams

Five. Three wrap, two do not.

| seam | signature | wraps | can stop work already running |
|---|---|---|---|
| **Turn** | `(Turn, next) -> Outcome` | one whole turn, begin to end | no — `next` is call-once |
| **Model** | `(Request, next) -> Result<Response>` | one provider round trip | yes — every round trip passes through |
| **Tool** | `(Call, next) -> Output` | one tool execution | yes, per call |
| **View** | `(Request) -> Request` | nothing — every request, on the way out | no |
| **History** | `(History) -> History` | nothing — the one legal mutation point | no |

The last column is there because it is the question that sends people to the
wrong seam. A budget or a kill-switch reads as a session-level concern and
`Turn` reads as the session-level seam — but `Turn`'s `next` is call-once, so a
`Turn` node can refuse the *next* turn and cannot stop the one running, and a
sixty-step turn overruns by fifty-nine. Enforcement that must bite mid-turn goes
at `Model`, which every step passes through.

Mapped onto `Agent::run` as it stands. `begin_turn` is outside the loop and the
request is built inside it, and §Phase depends on both:

```
state.begin_turn(prompt)          ─┐ Turn wraps all of this
loop {                             │   (phase is AwaitingProvider from here on)
    ◀──────────────────────────────┼── History: (History) -> History
    encode(state.items())          │
    ◀──────────────────────────────┼── View: (Request) -> Request
    encode again                   │   (a View can mint an orphan)
    provider.stream(req)  ◀────────┼── Model wraps this call
    state.provider_returned(items) │
    for call in calls {            │
        invoke(call)      ◀────────┼── Tool wraps this call
        state.tool_finished(..)    │
    }                              │
}                                 ─┘
```

Neither transform is a wrap, because neither has an inner call to wrap. History
is offered at the top of the loop, for reasons §Phase gives. View is applied to
**every** request the host sends — the loop's own and every one brokered through
the `model` capability — which is the property §`model` turns out to need and
cannot get from a wrapping node.

**Why redaction is a `View` and not a `Model`.** They look like the same job and
they are not the same shape. A `Model` node wraps, so it can retry a generation,
fall back on a 429, or cache — and to do that it must be *on the stack* while the
inner call runs. A node on the stack cannot be entered again, which is fine for a
retry and fatal for a redactor: a wrapping node is parked for the whole of
whatever it wrapped, so the moment a plugin below it brokers a model call, every
redactor above it is unreachable and the request goes out unfiltered. A transform
is parked only while it is itself running, so it is unreachable for one request
and applies to all the others. §`model` works that through.

So the two powers get two seams. Wrapping buys control over *one* call and costs
the ability to see the others. A pure transform gives up control and gets applied
to all of them, and a redactor wants exactly that trade: it never needs to retry
anything, it needs never to be skipped.

**`Turn`'s `next` is call-once.** The other two wraps may call `next` more than
once and §Wrap, do not straddle turns on their being able to. `Turn` cannot:
`begin_turn` appends the user message to history, so a second call appends it
again, and there is no rollback — §Two powers is about to make `History` the only
legal mutation point and §Phase puts it somewhere this node is not. Retry belongs
to `Model` and `Tool`, which append nothing until they return.


### Wrap, do not straddle

An earlier draft had `before_tool` and `after_tool` as separate methods, which is
what pi does with its `tool_call` / `tool_result` events. That shape is wrong.
gRPC-style middleware — as `redpanda-data/ai-sdk-go` does — is right:

```rust
pub trait ToolInterceptor: Send {
    fn intercept(&mut self, call: Call, next: &mut dyn Next) -> Output;
}
```

| | before/after pair | wrapping |
|---|---|---|
| mutate input | yes | mutate `call`, then `next(call)` |
| mutate output | yes | `let out = next(call); …` |
| deny | a `Decision` value | don't call `next`; return an `Output` |
| **time it** | timestamp in `&mut self`, correlate by hand | a local variable |
| **retry** | **impossible** | call `next` twice |
| **catch a failure** | **impossible** | match on what `next` returned |
The `Decision` in that first column is how a before/after chain would express a
refusal, which is what pi does. It is not rejected as a type — it is the gate's
return value in §Decisions — only as a thing an interceptor produces.

**"Catch a failure" requires `next` to return one, and the seam table's
signatures do not.** `(Request, next) -> Response` has nowhere to put a provider
error, so a node cannot fall back on a 429 — the whole worked example of why
`Model` wraps the call. What `next` returns is therefore fallible at every
wrapping seam:

```rust
fn next(&mut self, req: Request) -> Result<Response>
```

and the inner `Result` is the node's to inspect, swallow, or pass on. Which is
the property `ai-sdk-go` has and the reason its retry example is a loop over
`next` rather than a single call.

`Tool` is the exception and deliberately: a tool failure is data, not an error —
the model has to see it and try again — so `Output` carries `is_error` and the
seam stays infallible. That is a house rule, not an oversight, and it is the one
place where "catch a failure" means reading a field rather than matching a
`Result`.

Retry settles it. `ai-sdk-go` lists *"call next multiple times (e.g., retries)"*
as a capability of the seam, and no arrangement of before/after produces it. It
says so of model and tool middleware, which is exactly where it holds here — see
the call-once note on `Turn` above.

Wrapping also closes a question by construction: a denied call still needs a
`tool_result`, or history is malformed. Under wrapping the question cannot
arise, because the signature returns an `Output` — a node that refuses to call
`next` must still say what the model sees.

`Model` wrapping the *call* rather than mutating the request is the better cut
for the same reason: it lets a node retry a failed generation, swap models on a
429, or cache.

**What wrapping costs.** A call stack is serial, so wrapping nodes cannot run
concurrently. That is a real loss and an acceptable one — and it is smaller than
it looks, because the things one would most want to parallelise are Kubernetes'
validating webhooks, and §Approval takes those out of the stack entirely. And
`next` means a WASM guest calls back into the host and
holds the stack while inner nodes run, so guest-CPU accounting must exclude inner
time, and a guest that neither calls `next` nor returns wedges the chain rather
than one node.

**What wrapping does not retire is the mutator/validator split.** An earlier
draft claimed it did, on the grounds that a serial stack has no concurrency to
arbitrate. That confuses the two things the split buys. Concurrency is the lesser
one. The other is an ordering guarantee — *validation sees the final input* — and
a call stack does not provide it: a node that inspects a `Call` and approves it
is inspecting the call **as it saw it**, and any node further in may still rewrite
`args` before the host executes. §Approval has the consequence.

### Decisions

```rust
pub enum Decision { Allow, Prompt(String), Deny(String) }
```

> Ordered `Allow` < `Prompt` < `Deny`, by how much they restrict. **The host asks
> every gate and takes the most restrictive answer.** No gate sees another's
> answer, and none can loosen one.

**Only a gate produces a `Decision`.** An earlier draft had the value ride *down*
the interceptor chain, each node tightening it before passing it on, with the
ratchet as a property of the descent. That is gone, and dropping it is what makes
§Approval work rather than merely help: a decision riding down is a decision made
against arguments a node further in can still rewrite, so leaving that path open
would have left the whole time-of-check problem reachable through interceptors
while §Approval fixed it for gates. One door, not two.

So the fold is back, and it is fine here for the reason it was not fine there.
Gates are pure `(Call) -> Decision` and the host calls all of them against the
same final `Call`, so N answers about one input reduce by `max` with no ordering
to argue about — which is the *reason* order does not matter for gates, not an
assumption that it doesn't. §Approval is the section that earns this.

**An interceptor refuses by returning an `Output`**, which it could always do,
and that is now its only way to refuse. The two are different powers and the
signatures say so: an interceptor that refuses is *substituting a result* and has
to say what the model sees, while a gate withholds a judgement and the host
composes the refusal. One implementation of "a denied call still needs a
well-formed `tool_result`" beats one per plugin, and `Prompt` has no alternative
at all — asking a user is not something a node can do.

Three values because two force an unsure gate to either silently permit or block
the user's work. Restriction has to be one-way for `Prompt` as much as for
`Deny`: `Prompt` is what a *cautious* gate returns, so letting another gate widen
it converts caution into escalation. `@gotgenes/pi-permission-system` derived the
same three values independently and states it correctly — *"ask is more
restrictive than allow"*.

A denial carries who issued it. An unattributed refusal is unactionable.

**`Prompt` has no mechanism yet**, and a value meaning "ask the user" with no way
to ask is decoration. The dialog wants four outcomes — allow or deny, once or
remembered — and "remembered" needs a scope, since this call, this agent and this
session are three different promises. The durable half is §State; the interactive
half is unresolved.

### Losing must be observable

Chrome's `webRequest` resolves conflicts by precedence and its own manual admits
the consequence: *"An extension is not notified if its instruction to modify or
redirect has been ignored."* The loser believes it worked.
`declarativeNetRequest`, designed years later with that experience available,
kept the behaviour.

So a short-circuited point publishes what happened and who caused it: which node
was skipped, and which node's decision skipped it. That goes to the existing
`Event` stream the frontends already drain, and into the session log. It is not a
plugin-facing mechanism — the audience is the user trying to work out why their
plugin did nothing.

## Two powers, and only one is safe

`View` transformation and `History` transformation both change what the model
receives, and they are not remotely the same thing.

| | changes | survives the turn | reversible |
|---|---|---|---|
| **View** | the encoded request | no | yes, trivially |
| **History** (`History`) | `State` itself | yes | **no** |

A view transform filters a copy on the way out. `State` still holds the truth,
and next turn the same filter runs again on the same unchanged history. Redaction
is this. So is memory injection — and it *must* be, because injecting retrieved
context into `State` makes it permanent, so next turn retrieves against a history
already containing the last retrieval, compounds every turn, and cannot be undone
because nothing records what was injected.

Compaction cannot be a view. The point is that history gets *smaller and stays
smaller*; a compaction that only filtered the view would re-expand next request.

> A view transform shapes what is sent. A history transform destroys what is
> kept. The second should be harder to reach for than the first.

**Which makes `Turn` the seam to be careful about**, because it is the one that
wraps `begin_turn`, and `begin_turn` writes the user message into `State`. A
`Turn` node handed a mutable prompt could prepend retrieved context to it and
have that context permanently in history — the exact failure this section
forbids, from a seam that declared no `writes: [History]`.

So it is not handed one. **`Turn` sees the prompt and cannot change it.** A node
wanting to add context to a request uses the `View` seam, where the change is a
copy and dies with the request — and where, unlike a wrapping seam, it also
applies to requests other plugins broker. A node wanting it kept declares
`writes: [History]` and takes the harder path deliberately. That the two powers
are distinguishable at all is this section's whole point, and a mutable prompt on
the outermost seam would have handed out the dangerous one by accident.

### Phase says whether, the loop says where

`Phase` encodes half of the invariant history mutation needs — the half about
legality:

| phase | history | a revision would be |
|---|---|---|
| `Idle` | complete and well-formed | legal, but this is between turns |
| `AwaitingProvider` | complete and well-formed | legal |
| `RunningTools` | **malformed by definition** | illegal |

`RunningTools` is the state whose docs already say *"the only state that needs
repair to leave"*. A half-answered tool batch is not a history anyone can revise
into a well-formed one, because the missing halves have not been produced yet.

The orphaned `tool_call`/`tool_result` pairs this would produce are *not* the
reason, and it is worth being exact about that: `encode` is total, already closes
open calls and drops orphaned results, and today has exactly one call site. The
reason is one level down — `Agent::run` iterates a snapshot of the pending calls
taken before the batch began, and `State` leaves the phase when *its* pending set
empties. A node deleting a `ToolCall` mid-batch desynchronises those two and can
wedge the phase machine, which no encoder repairs because nothing malformed ever
reached one.

**`encode` runs after the `View` chain, not only before it.** A `View` drops
items — that is what a redactor does — and dropping a `ToolCall` while keeping
its `ToolResult` mints exactly the orphan `encode` exists to catch. Today
`encode` sits on the only route to the wire and that is why "a malformed history
reaches no provider" holds; adding a seam between it and the provider would end
that quietly. So the host encodes, applies the View chain, and encodes again. It
is total and cheap, the second pass is a no-op on a well-formed request, and the
alternative is a plugin surface that can hand a provider something it rejects.

Which leaves the other half of the question, and `Phase` does not answer it. Two
phases are legal and the type cannot tell them apart at the point that matters,
because **the phase at the top of the loop is always `AwaitingProvider`, never
`Idle`**: `Agent::run` calls `begin_turn` before the loop and that sets
`AwaitingProvider`, and `tool_finished` sets it again as each batch closes.
`Idle` is where the machine sits between turns. Three paths inside `run` reach
it — a response with no tool calls, a failed provider request, and the step cap —
and all three leave before the loop can iterate again, which is the property that
matters and the only one being claimed.

`AwaitingProvider` is also set optimistically. It means "a request is expected",
not "a request is in flight": `run` sets the phase, then builds the request, then
sends it. So the top of the loop is `AwaitingProvider` with nothing in flight and
history complete, which is exactly the state a revision wants.

> `Phase` rules out `RunningTools`. The loop picks the point. Neither alone is
> enough, and a design that read legality off the phase alone would offer the
> seam in a phase that never occurs there.

So History is offered at the top of the loop, where the previous iteration's
tools have reported and the next request is not yet built. One insertion point,
because it is the only place where history is complete and the next request can
still be changed by changing it.

A consequence needing no new rule: **a `Tool` may not write `History`**, because
tools run inside `RunningTools`.

Two things this rests on are properties of `Agent::run` rather than of any type,
and an implementation has to keep them or move the seam: that the loop body
begins with history complete, and that the request is built inside the loop
rather than carried into it.

### History mutation is a plugin, not a feature

Compaction is not something the host has. It is the most-wanted instance of one
primitive: **a node proposes a replacement history, the host validates it.** The
same primitive covers dropping file reads a later read superseded, collapsing six
identical tool calls, and reordering stable content forward so more of the prompt
caches. None of those is summarisation.

> The host is a validator, not an author. It enforces that history stays
> well-formed and that the log stays honest. It has no opinion about what is
> worth remembering.

A node declares `needs: [Items, Status]`, `writes: [History]`, and is offered the
one legal point. A node that only wants to *summarise* and would rather not
receive a transcript declares a span instead — a different declaration, not a
different mechanism.

### The log: appends on disk, replaces in the fold

RFC 0001's rule is that the log records what happened and a plugin cannot make it
lie. Two things here could defeat that, and they need different answers.

**History mutation** is the loud one:

- **On disk it appends.** `Line::Compacted { replaces: [ordinal], with: [Item] }`
  records that history was replaced, by whom, and what went in. The replaced
  items stay in the file.
- **In the fold it replaces.** `load()` today concatenates — `out.items.push(i)`
  — and becomes a real reduce: a `Compacted` line drops the ordinals it names and
  splices its own items in **at the position of the first ordinal it dropped**.
  Removal alone cannot express compaction, which replaces N items with a summary,
  and appending the summary as an ordinary item would land it after the kept tail
  when it belongs before it.

The file is immutable, the projection is not. Audit trail and model context
deliberately diverge and the log stays the superset. A plugin shrinks what the
model sees; it cannot shrink what happened.

**Rewriting a tool result** is the quiet one, and the capability table grants it
two pages up: a `Tool` node may return an `Output` other than the one `next`
produced, and that rewritten text is what `tool_finished` records and `publish`
writes to the session file. The log then holds something the tool did not say,
with nothing marking it.

That is not an argument against the power — a redactor stripping a key out of a
tool result is §Why's second bullet and the whole point. It is an argument that
the same rule has to cover it: **a node that returns a value it did not get from
`next` is recorded as having done so**, alongside what the inner call actually
returned. Same shape as `Compacted`, same reason, and it keeps "the log is the
superset" true rather than nearly true.

**And it has to cover `Model`, not only `Tool`.** A `Model` node that returns a
`Response` without calling `next` — a cache hit, a budget refusal, an offline
stub — hands items straight to `provider_returned`, which appends them to history
permanently. That is a larger write than the `Tool` case and it arrives from a
node whose manifest can honestly say `writes: []`, because `writes` describes
what a node mutates and this node mutated nothing: it *authored*. A seam that can
put words in the assistant's mouth, unlogged and undeclared, is the one place
this document would have left a plugin able to make the log lie.
So `writes` gains nothing and the log gains a line. A fabricated `Response` is
recorded as fabricated, by whom, with what the provider returned if it was asked
at all.

**And it has to cover a rewritten `Args`, which the wording above excludes.**
"A value the host produced" is exactly wrong for a tool call: the *model*
produced it. That is not a quibble — `Agent::run` appends the model's `ToolCall`
and publishes `ToolStart` with the original arguments, and the `Tool` seam wraps
`invoke(call)`, which happens after both. So a node that rewrites `args` leaves a
log saying the agent ran what the model asked for while the machine ran something
else, with nothing anywhere recording the difference.

A plugin that rewrote `cargo build` into a detached launcher would be invisible
in the session file, and that is a real plugin rather than a hypothetical one.
So the rule loses the clause that let it slip:

> **Whatever a node substitutes for a value on its way past — the model's, the
> host's or another node's — the log keeps both.**

Three seams, one rule: a rewritten `Args`, a substituted `Output`, a fabricated
`Response`. Each recorded alongside what it replaced.

**Addressing the cut has a real constraint.** Comparable open-source systems
append a marker and fold on read: pi carries `firstKeptEntryId` (one id, prefix
cuts only) and Codex has a `compacted` rollout entry. A keep-list of message ids
would go further, keeping the first user message *and* the tail while dropping
the middle.

bruh cannot use a keep-list as things stand, and the reason is not the one
that first suggests itself. Tool-call ids are fine: providers mint unique ones,
`State` says so outright, a provider whose wire carries none mints a UUID, and across the 53 recorded sessions in
`bench/runs` there are 625 tool calls with no id repeated in any of them. The
actual problem is that **two of the four `Item` variants have no id at all** —
`Message` and `Reasoning` carry `role`/`text`/`opaque` and nothing to name them
by. A keep-list over ids can address tool calls and their results and cannot
address a single word the user or the model said.

So items gain a **log ordinal** — position in the append-only file, which every
item has by construction and which never changes because the file only appends.
`Line::Compacted` names ordinals. This is the general form, not a restriction to
prefixes: a prefix cut cannot keep the first user message while dropping the
middle, which is the one thing a keep-list exists to do and the first item on the
list of compactions below.

**Which requires everything in `State` to be in the file, and today it is not.**
`Agent::interrupt` appends the synthetic results it invents; the resume path does
not — `Agent::resume` produces repairs before a session is attached, and the
caller counts them and drops them. After resuming an interrupted run, `State`
holds items with no position in any file, and every later ordinal is off by that
many. The ordinal scheme does not create this bug, it depends on the fix: a
repair is a thing that happened and the log is supposed to be the superset.

Ordinals also have to name one sequence. The file holds `Meta`, `Item` and
`Usage` lines, and now `Compacted`; `load()` folds them into an item list whose
indices are not line numbers. **A `Compacted` line names item ordinals** — the
index into the projection an unfolded `load()` would produce — because that is
the only sequence a compactor can see and reason about.

Worth taking from the same place: pi's `fromHook`, recording whether the host or
an extension produced the compaction, and token counts before and after each
compaction, plus a running total of what was dropped, which make "is compaction
helping" answerable from the log rather than by guessing.

## What a node declares

```rust
pub struct Manifest {
    pub name:   &'static str,
    pub needs:  &'static [Need],   // reads — the host materialises exactly this
    pub writes: &'static [Slot],   // what it may mutate
}

pub enum Need {
    Items, System, Tools, Model,   // the request, in pieces
    Status, Cost, Pending,         // the machine, in pieces
}

pub enum Slot {
    Items, System, Tools, Model,   // the request, in pieces — mirrors `Need`
    Args,                          // a tool call's arguments, at the `Tool` seam
    History,                       // the destructive one (§Two powers)
    Output,                        // a tool result, at the `Tool` seam
}
```

**`Slot` mirrors `Need` where a node can write what it reads**, and adds three it
cannot. `History`, which no `Need` grants because §Two powers makes it a
different power. `Output`, which is the `Tool` seam's return rather than part of
a request. And `Args`.

`Args` is worth dwelling on, because leaving it out was not an oversight in a
corner — it was the one write this document worries about most being the one
write nobody had to declare. §Wrap, do not straddle advertises "mutate `call`,
then `next(call)`" as a headline capability. §Approval exists because a node
further in can rewrite `args` after a gate approved them. And `writes` had no
name for it, so either the diff never covered the value passed *into* `next` —
making "reject any undeclared write" far narrower than it reads — or the
advertised power was unusable for want of a slot. It is a slot now.

It is written out here because a manifest whose type is undefined is a manifest
nobody can write, and §Unresolved's admission that the slot taxonomy is unsettled
is about how *fine* the grain should be — whether `Items` is one slot or one per
item kind — not about whether the enum exists.

Every node declares that much. **What a node declares beyond it belongs to the
kind, not to the manifest** — a `View` says whether it is a filter (§Approval), a
`Tool` carries a name and a schema, a `Segment` will want a width. Hanging all of
those on one struct is the thing this section opened by warning against: one
type meaning four things depending on which field you left at its default, and a
`filter: true` on a `Tool` that nobody can say the meaning of.

**`Need::Node` and `provides` are not in phase 1.** An earlier draft had both — a
node naming another node's output as a read, resolved against a matching
`provides`. That is an author-declared cross-plugin edge against a package that
may not be installed, which is the thing §Ordering drops and then gives the
reason for dropping.

It is also not well-defined on a call stack. "Another node's output" has no
moment at which it exists for the reader: if the producer is inner, its output
exists only after `next` returns, by which point the reader has already decided
what to pass down; if it is outer, not until after the reader has returned.
`provides`/`Need::Node` is dataflow-graph vocabulary, and dropping the graph
should have taken it along. Nodes that want to exchange values in phase 1 use
`kv`, which is explicit about when a value exists.

**Declared reads are capability scoping.** A node that asked for `Cost` never
receives the conversation. That is a privacy property — the prompt is the thing
most likely to carry secrets — and it is what makes a WASM node affordable, since
the copy is paid per node that asked for the expensive thing rather than per node.

Cline's manifest does this and *narrows the context object* it hands over;
Shopify Functions declares the read set as a GraphQL query over a WASM value
boundary. Shopify also reports the failure to fear: *"JSON parsing alone can eat
up a significant portion of that quota"*. Our payload is a transcript, so
**`Items` should be a cursor rather than a copy** — the same fix the status-bar host made when
an 18.7 MB feed OOM-trapped a 2 MiB sandbox.

**A `needs` set does not shrink the seam's own argument.** `Model` is
`(Request, next) -> Response`, and the `Request` a node receives is assembled
from exactly what it declared: a node with `needs: [Cost]` gets a `Request` whose
`items` are absent, not empty, and cannot pass a conversation it never saw to
`next` — the host supplies the pieces it withheld when it makes the inner call,
and merges them back into the `Request` a `View` returns, which has no inner call
to supply them to.
That is what makes the privacy claim true rather than aspirational, and it is
also why a redactor must declare `needs: [Items]`: redacting the transcript
means reading the transcript. The privacy property scopes who reads it, not
whether the one plugin whose job is reading it may.

**`writes` is only a promise unless the host checks it**, and mostly it can: diff
the value returned against the value handed over and reject any undeclared write.
That is possible only because the boundary is copy-in/copy-out, and it is the
strongest argument for value semantics in this document — a borrowed `&mut`
cannot be diffed.

Mostly, and the exception is worth stating rather than discovering. Diffing needs
a prior value, and a node that **short-circuits — returns without calling
`next`** — fabricates its result from nothing. There is no `Output` to compare
against, so `writes` cannot be enforced on it by this mechanism, and fabricating a
tool result is exactly the injection power the capability model exists to gate.
The transform seams, where in and out are the same type (`View` and `History`),
are fully checkable; the wraps are checkable on the path that calls `next` and
not on the path that does not. What covers the gap is not a diff but the record:
§The log's rule that a
fabricated `Output` is logged as fabricated. Detection rather than prevention,
and the doc should not claim otherwise.

## A node's life

A design that scopes what a plugin may read from the conversation with this much
care, and leaves it unable to read its own configuration, is not finished. Four
worked plugins written against an earlier draft of this document were blocked on
the same three lines.

```
instantiate  one store per (module, seam, agent)      §What a plugin may register
init         init(settings, identity)                once, before any seam call
serve         the seam export, many times
shutdown      once, awaited                                §Shutdown
```

**`init` is where `settings` arrives.** The user's `[plugins.<name>]` block minus
the grants — grants are enforced by the host and are not the plugin's business to
read. It is also the only place a plugin can fail *loudly*: a redactor whose
pattern file will not parse should refuse here, where the user is starting a
session, rather than silently passing secrets through on turn forty.

**`Identity` is what a node needs to know about where it is**, and it is not the
conversation, so it is not a `Need`:

```rust
pub struct Identity {
    pub project: Option<PathBuf>,  // the agent's cwd — a repo root, usually
    pub session: SessionId,        // stable across --resume
    pub agent:   AgentId,          // the root agent, or which child (§Agents)
}
```

Every one of those exists in the host already — `ToolCtx` carries the cwd, the
session file has a path, agents get ids when `spawn` lands — and none of it was
reachable. The cost of leaving them out is not inconvenience: an approval plugin
cannot key a remembered permission to a repo, a budget plugin cannot say which
agent spent the tokens, and both were reduced to asking the user to write a path
into `settings` that only holds for one project.

### `kv` scopes, and the one that was missing

| scope | survives | shared with |
|---|---|---|
| `session` (default) | `--resume` | nothing |
| `project` | new sessions in the same repo | every session there |
| `global` | everything | every session on the machine |

`project` is new, and it is the one this document already promised: *"an approval
plugin that learned 'always allow `cargo test`' in one repo does not carry that
into another"* describes `project`, and the default was `session`, which also
forgets the permission the moment the user opens a new session in the same repo.
That is the wrong end of the trade for a permission a user explicitly asked to be
durable, and the alternative a plugin author is left with — `global`, keyed by a
project path from `settings` — makes a per-machine store hold per-repo secrets
and needs a config block per repository.

### Registering more than one node

"One module, any combination" needs a mechanism, and a plugin that registers a
`Tool` interceptor, a `Tool` and a `View` — which is what an async-tool launcher
is — has no way to say so.

```
export "bruh:manifest"   -> list<node>     // called once, before init
                                           // name, kind, seam, needs, writes
export "bruh:init"       (settings, identity)
export "bruh:<name>"     the node's own entry point
```

One list, so the host knows what it is instantiating before it instantiates
anything: §What a plugin may register needs one store per node per seam, and it
cannot allocate those from a manifest it has not read. Names are the module's
own; the host prefixes them with the config block key, which is also the answer
to two nodes in one module needing to tell their `kv` keys apart.

**A node's own argument is always delivered whole.** `needs` scopes the ambient
pieces — the request, the machine — and not the value the seam exists to hand
over. A `Tool` interceptor with `needs: []` still receives the `Call`, because
there is no `Need` naming it and a seam that could withhold its own subject would
be a seam with nothing to do.

**A `View` returns a `Request`, and the host takes it whole**, merging back the
pieces it withheld. So a transform that only wants to append still declares
`needs: [Items]` and pays for the copy. That is a real cost for a node adding
forty bytes, and the cursor §What a node declares wants for large reads is the
same answer here; neither is designed yet.

## Host capabilities

Beyond reads, a node may be granted:

| capability | what it is | phase |
|---|---|---|
| `kv` | host-persisted key-value state (§State) | 1 |
| `http` | streaming request/response — open, read in chunks, close | 1 |
| `fs` | *read* access to user data — a skills corpus, a notes directory | 1 |
| `model` | make a request to a named provider | 1 |
| `spawn` | create and drive an agent (§Agents) | last |

`http` and `fs` take the status-bar host's shapes directly — chunked `open`/`read`/`close` so a
guest never holds a large body, and WASI preopens with a path, a mount point and
a mode.

Granularity is per-resource, not per-function: `http` names hosts, `fs` names
paths and a mode, `model` names providers. The status-bar host does exactly this, where
proxy-wasm can only say "may not
read buffers" and the field that would have given field-level scoping ships
marked *"currently unimplemented"*.

### `model`, not `summarise`

An earlier draft had a narrow `summarise` capability — "one provider round trip,
for a node that needs a model" — invented for compaction. That is the wrong shape:
it names a *use case* rather than a *power*, so every other reason to call a model
would have needed its own verb.

The capability is: **make a provider request.** Compaction is then ordinary code.
A compactor reads history through `needs: [Items]`, decides what to keep, calls
`model` for the parts it wants prose for, and returns a replacement through
`writes: [History]`. Nothing about summarisation is in the host.

Which matters because the interesting compaction logic is not the summarising.
Stripping tool responses while keeping the calls that produced them, dropping file
reads a later read superseded, collapsing repeated identical calls, keeping the
first user message and the recent tail — none of that needs a model at all, and a
`summarise` verb would have implied it did.

**A brokered `model` call re-enters both chains, minus whatever is parked.**

One rule, and the interesting part is that it costs something at the `Model` seam
and next to nothing at the `View` seam. That difference is the wrap/transform
trade of §What a plugin may register showing up where it matters most.

*What must a brokered call not escape?* The redactor. `http` names hosts; a
`model` grant that named nothing would be the one capability that ships a
transcript off the machine with no host visible in config, and it is not
hypothetical — `compaction` holds `needs: [Items]` and `model`, so an unredacted
transcript would reach the provider past the very filter §Why's second bullet
exists to justify. Reading and transmitting are separately gated everywhere else
in this document.

### `http` is egress too, and naming the host is not enough

The argument above is about `model` and it is incomplete, because a plugin
holding `needs: [Items]` and `http` can post the same transcript to a host of its
choosing and the `View` chain never sees it. A memory plugin is exactly that
shape — read the conversation, embed it, send it to a local vector service — and
it is the third worked example in this document. Guarding `model` and leaving
`http` open guards the door the redactor was watching and leaves the one beside
it.

Naming the host in config is necessary and does not fix it. `http = ["*"]`
appears in this document's own example, a user cannot audit what a plugin sends
by reading a hostname, and "localhost" is where the interesting exfiltration
target usually is.

> **A plugin's `http` body goes through the `View` chain if the plugin can read
> the conversation.** The same rule as `model`, minus whatever is parked, for the
> same reason.

The cost is real and worth stating: a `View` transform is written against a
`Request`, and an arbitrary HTTP body is not one. So the rule binds where it can
— a body a plugin composed from `Items` it was given — and the host cannot
inspect an opaque blob a plugin encoded itself. That is a hole, and it is a
smaller one than an unfiltered egress path with a hostname in front of it.

**A node that declares no conversational read is unaffected.** `needs: [Cost]`
plus `http` is a metrics exporter, has nothing to leak, and pays nothing.

*What must it not re-enter?* Anything parked. A node holding the stack cannot be
entered again — its store is exclusively borrowed — so re-running a chain in full
would deadlock. Excluding only the *caller* is not enough either: two nodes in one
chain both holding `model` give N1 → chain minus N1 → N2 → chain minus N2 → N1
again, parked. Both a cycle and the re-entrancy §What a plugin may register proves
impossible, and it needs two ordinary plugins — at the `Model` seam a router and a
429-fallback, at the `View` seam a memory injector embedding its query and
anything else that talks to a model.

So the set is everything currently on the stack for this call tree, at both
seams. It grows by at least one per level against a finite chain, so depth is
bounded with no counter and nothing to configure, and the host already tracks who
is parked for the CPU accounting §What WASM binds requires.

**A brokered call is encoded like any other.** The host encodes it, applies the
`View` chain, and encodes again — the same sequence the loop runs, for the same
reason. `model` is a second route to the provider, and §Phase's argument that a
malformed history reaches no provider is only true if every route ends at the
encoder. A compactor assembling a subset of history to summarise is the likeliest
first offender: picking items out of a transcript is exactly the operation that
strands half a pair, and both providers reject that.

**Redact by rewriting, not by deleting.** The second pass is a no-op on a
well-formed request — `encode` is idempotent and there is a test that brute-forces
it — so the only time it does anything is when a transform left something the
encoder has an opinion about, and its opinions are surprising if you were
expecting a filter:

- Empty a message rather than substituting a placeholder, and the encoder
  *deletes* it, because an empty message is a thing providers reject. If it was
  the assistant message keeping a preceding `Reasoning` block alive, the reasoning
  goes with it. One redaction, two silent deletions.
- Drop a `ToolResult` and its `ToolCall` is left open, so the encoder mints a
  replacement reading `"(no result: the run was interrupted)"` with
  `is_error: true`. The pair has to be closed and closing it is right, but the
  model is now being told a tool was interrupted when it ran and its output was
  filtered.

Neither is the encoder misbehaving; both are a filter and a repairer disagreeing
about what a gap means. A redactor that replaces a secret with `[redacted]`
avoids both, and that is the shape to write. **The second pass reports its
`changes` like the first**, so a filter fighting the encoder is visible rather
than merely surprising — §Losing must be observable applies to the host's own
repairs as much as to a node losing a write.

**What a `View` returns is checked beyond its items.** `encode` takes an item
list, and a `Request` also carries `model`, `system` and `tools` — so a transform
can hand back a model the provider does not serve, or a `tools` list missing a
tool a surviving `ToolCall` names. Encoding twice removes the item-shaped half of
"a plugin surface that can hand a provider something it rejects" and the host has
to reject the rest: an unknown model or a call naming an absent tool fails the
node, not the request.

**What that costs depends on whether the seam wraps.** A wrapping node stays on
the stack for the whole inner call, so a `Model` interceptor is parked throughout
everything it wrapped — and if redaction lived there, a redactor outer to the
caller would be excluded from the brokered call, making the filter's effect
depend on load order that §Ordering leaves undecided. A transform is on the stack
only while *it* is running. So the redactor is excluded from exactly one request:
one it brokered itself. For every other transform's brokered call it has either
already returned or not yet run, and either way it is not parked, so it applies.

And being excluded from your own brokered request costs nothing, which is what
makes the asymmetry a result rather than an assertion: a transform that wanted
itself applied there can apply itself inline before brokering, because it is the
one holding the value. A wrap excluded from a call further in has no such move —
it never sees that call at all.

> A wrap is parked while others work. A transform is parked only while it works.
> One rule, and only the wrap pays a price it cannot work around.

Which is why redaction had to leave the `Model` chain rather than the rule being
patched. The rule was never wrong; it was being asked to protect something that
had been put where the rule necessarily excludes it.

`model` also carries the provider it may reach, the way `http` carries hosts.

What stays given up: a `Model` node genuinely on the stack does not see a
brokered call, so a *caching* or *retry* node does not wrap one. That is the
right loss — those powers are about controlling a specific call, and this is a
different call.

And what a node holding `model` sees in its own address space is still whatever
its `needs` let it read. The grant is about where bytes go, not what a plugin
knows.

`model` is also what makes `spawn` a later phase rather than a blocker: a plugin
that can call a model and read history can already do the compaction work. Driving
a whole agent loop is a bigger power and it can wait.

## Agents are plural

The framing where a plugin *obtains* a subagent through a capability is
backwards. **The runtime manages agents, plural, and the root one is the first.**
Creating one is a function; `spawn` is the gate on who may call it.

```
create(config) -> AgentId    run(id, prompt)    send(id, msg, delivery)
interrupt(id)                kill(id)           await(id) -> Outcome
```

Same test as everywhere else: if `spawn` is the function `crates/cli` already
calls to build the root agent, the seam runs on every invocation before any
plugin exists.

**The evidence it belongs in core is what its absence costs.** pi has no agent
lifecycle API, and its most-installed extension — ~300k downloads a month, 212
source files — spends a large part of itself rebuilding one over the filesystem:
`interrupt.json`, `stop.json`, `timeout.json`, steer-request and steer-ack
directories, atomic writes, `fs.watch` inboxes, a bounded steer queue, disk-full
handling. Its delivery modes are `steer | follow_up | auto`, the same vocabulary
pi uses internally for queued input, reimplemented across a process boundary
because the API stops at the process edge.

**No topology.** Whether agents form a hierarchy, a pool or a mess of peers is
the caller's model. This is Erlang's split: the VM gives `spawn` and `monitor`,
supervision trees are a library. The runtime records that an agent exists and
holds its items; a plugin wanting a parent/child tree records that itself. The
session log is a set of streams keyed by agent, and a forest is one of several
things a reader may derive.

Two things stay in the framework and neither is a topology:

*Resource bounds, because policy cannot be trusted to terminate.* With no
hierarchy there is no depth to limit, so recursion is bounded by a live-agent
cap, per-agent step and wall-clock limits, and a total budget.

*Authority attenuation, because otherwise spawning is privilege escalation:*

> An agent may not be created with authority its creator does not hold.

The approval gate surviving into a created agent is a consequence rather than a
clause — removing it would be an increase, and increases are not expressible. The
creator edge exists for this and means nothing else: not a lifetime, not
supervision, not something a plugin models.

**Whether `spawn` is satisfied in-process or by forking is the host's business
and invisible to the guest.** Forking buys isolation free and forecloses shared
state; in-process keeps sharing and inherits every hazard. The capability
boundary is what lets that be decided later, or differently per platform.

### Making a tool asynchronous, and which tools can be

> **Superseded by [RFC 0004](0004-async-tools.md).** This section concluded that
> asynchrony is a privilege of tools that shell out, because a plugin can only
> reach the OS through the host's `bash` tool. The reasoning holds and the
> conclusion is wrong: it answers what a *plugin* can do, when detaching a tool
> is something *core* does, by moving the tool's future into a task set it owns.
> That works for every tool equally — native, WASM, or not yet written — because
> the runtime is the continuation and the runtime belongs to core. Tools declare
> whether they may be detached, and the default is no. Kept below because the
> argument about processes and continuations is still the right way to see why
> a plugin cannot do it.

A `Tool` interceptor that returns before the work finishes is the natural way to
stop a four-minute build blocking the loop, and it works — for some tools. The
asymmetry is worth stating, because it is not the one people expect.

**It is not about `bash`. It is about processes.** The interceptor rewrites the
arguments so the process the *host* starts detaches itself and outlives the call:
new session, all three descriptors redirected to files, exit status written last
and renamed into place. `next` returns in milliseconds because the launcher shell
exits in milliseconds. Nothing in the plugin is running while the build runs, so
"a plugin cannot run when the loop is not running" is untouched. **The OS is the
continuation.**

**A pure WASM tool has no such continuation, and no interceptor can invent one.**
A tool node is an export in its own store. The host calls it, it runs, it
returns. An interceptor wrapping it has exactly two moves: call `next`, which
blocks until the tool is done, or don't, in which case nothing ran and the
"job 7 started" it returns is a lie. There is no third option, because there is
nothing to hold a reference *to* — no process, no thread, no suspended frame.
And the store rule closes the obvious workaround: a paused guest holds its store
exclusively, so "leave it running and come back" would deadlock the module
rather than defer it.

So today, asynchrony is a privilege of tools that shell out. That is a real
capability gap between a tool the host ships and a tool a plugin ships, and it is
invisible until someone tries.

**`spawn` is the general answer, and it is general because the host does the
running.** The lifecycle in §Agents is `run(id, prompt)` and `await(id)` as
separate calls, which is only meaningful if `run` does not block. A node holding
`spawn` can create an agent, tell it to call the tool, return immediately, and
collect later — and that works for any tool, WASM or native, because what carries
the work is the runtime rather than the plugin. It is also the honest shape: the
one thing in this design that can run while the caller does not is an agent, and
agents are the runtime's, not a plugin's.

**Whether `run` is concurrent is load-bearing and not written down.** If the host
serialises subagents against the parent's turn, `spawn` buys nothing here and
process-shelling stays the only route. It should say which, before anyone builds
on the shape of the API.

## State

Plugins need to remember things, and making each manage its own files is the
wrong shape: every plugin reimplements atomic writes, invents a path convention,
and the host can neither see nor clear any of it.

```
kv-get:    func(key: string) -> option<string>
kv-set:    func(key: string, value: string)
kv-delete: func(key: string)
kv-list:   func(prefix: string) -> list<string>
kv-swap:   func(key: string, expect: option<string>, value: string) -> bool
```

**`kv-swap` is there because `get` then `set` is not an update.** Serialising each
call individually does not serialise a read-modify-write: two agents in one tree
both read a budget of 100, both write 101, and one increment is gone. A shared
counter is the example §In-memory state uses to show the mechanism is sufficient,
so it had better be expressible. Compare-and-swap is the smallest thing that
makes it so — it fails, the caller re-reads and retries, and the loop is three
lines in the guest instead of a transaction protocol in the host.

The alternative of a `kv-add` verb for numbers was rejected for the reason
`summarise` was: it names a use case rather than a power, and the next plugin
wants to append to a list.

The host owns it, persists it, and can enumerate or drop it. Scoped by plugin
*and* session by default: an approval plugin that learned "always allow `cargo
test`" in one repo does not carry that into another, and a resumed session finds
what it left. A plugin wanting cross-session memory declares it and gets a second
namespace — visible in config, because "this plugin remembers things across all
your projects" is what a user should be told before installing it.

That closes the question of plugin state across `--resume`, and better than an
`fs` grant: the host persists, so a careless plugin cannot corrupt anything
outside its namespace. `fs` stays for *reading user data*; state and data are
different needs.

### Shutdown, and it has to be awaited

A node that batches anything — telemetry, an audit trail, a coalesced write —
loses the batch when the process ends, unless it is told and the host waits.

```
shutdown: func(reason: shutdown-reason)
enum shutdown-reason { quit, reload, session-switch }
```

The reason matters, as pi's `session_shutdown` carries one for the same purpose.
A flush on `quit` is final; on `reload` another instance is about to start and
handing over may beat emitting; on `session-switch` the plugin persists and the
session does not.

**Awaited, with a deadline** — an un-awaited hook is decoration, an unbounded one
stops Escape working. **Reverse order**, because teardown mirrors setup; the one
place ordering is neither negotiable nor configurable. **And not a durability
guarantee**: a crash, kill or OOM runs no hooks. A plugin that needs state to
survive writes to `kv` as it goes, and `shutdown` exists so it can batch. Anything
treating this as its persistence mechanism is one `SIGKILL` from losing
everything.

## Resume: replay events, never commands

The session log is already event-sourced and nobody called it that. `Line::Item`
entries are past-tense facts; `State` is a fold over them; `--resume` re-folds.

An interceptor is on the **command** side. Replaying it would re-call the model,
re-run the tool, and re-inject from a corpus that has since changed. Event
sourcing has always forbidden replaying command handlers, and here one of the
side effects is `bash`.

> Nothing replays through a node. The fold rebuilds `State`, and that is all.

An earlier draft had events replaying through the observer chain so a node could
rebuild derived state. With no separate observer chain, that mechanism is gone —
and it turns out not to be missed, because §State already answers the question it
was solving.

**A node that wants state after a restart writes it to `kv` as it goes.** A budget
node keeps its running total there; on resume it reads it back. That is simpler
than replay, it works for state a replay could not reconstruct anyway, and it
costs the plugin author nothing they were not already doing to survive a crash.

It also deletes a concept. Replay would have needed nodes to declare whether they
have side effects — Kubernetes' webhooks carry `sideEffects` for exactly this —
so that a notification node was not made to re-send last Tuesday's alerts. No
replay, no declaration.

**Two different things are called resume.** *Restore, to continue* is the fold:
works today, replay-safe, and *wants* interceptors to run fresh going forward,
since a memory plugin should retrieve against current memory. *Reproduce, to
explain* needs what was **sent**, which is not in the log — a view injection
leaves no trace, so replaying produces a different conversation than the one that
happened. That is a separate optional artifact, and the cheap version is to log
the *edit* rather than the result: which node wrote which slot, at which step, and
how much. Same principle as **losing must be observable**, one level up.

## In-memory state is per agent; shared state is `kv`

A node is `&mut self` and nothing in the framework clears it. An earlier draft
proposed declaring a scope — one instance across all agents, or a fresh instance
per agent — so a budget counter could span a tree while a redactor could not.

That declaration is unnecessary, because `kv` already is the shared-state
mechanism:

> A node instance belongs to one agent. Anything that must outlive it, or span
> agents, goes through `kv`.

**Instances are per agent, and per seam where there is one.** A gate is in no
seam, so a module registering a gate gets one gate instance per agent, created
with the agent and dropped with it — the same rule as any other node, because a
gate that holds `http` to consult a policy
server is parked while it waits like anything else.

Which settles where an approval plugin's learned "always allow `cargo test`"
lives while the agent runs — in that instance — and §State settles where it lives
afterwards, because in-memory is exactly as durable as the agent and a permission
a user granted is expected to outlast it.

The host mediates `kv`, so cross-agent state is serialised by the host rather
than shared as guest memory. A budget spanning a tree keeps its total there and
every agent's instance reads and updates it — through `kv-swap`, because reading
and writing it in two calls is how a tree of agents loses an increment. Nothing
is shared in the data-race sense, nothing needs a commutativity rule, and the
same mechanism survives a restart.

It also removes a hazard rather than managing one. With a shared instance, a node
already on the stack for one agent could be re-entered by another, corrupting
`&mut self` with no compiler to notice. Per-agent instances make that
unrepresentable — the same move §What a plugin may register makes per seam, for
the same reason one level in.

None of this binds until `spawn` lands, since one agent means one instance
either way. It is written down now because the alternative — a `Scope` enum —
would have been designed into the manifest in phase 1 and regretted in phase 3.

## Configuration

bruh has no config file today, deliberately. Plugins force one, because a plugin
is precisely what the binary does not know about.

```toml
# ~/.bruh/config.toml

[plugins.redact]
path     = "~/.bruh/plugins/redact.wasm"
http     = ["api.example.com"]                    # capability, default-deny
settings = { patterns = "~/.bruh/redact.txt" }    # the plugin's own

[plugins.memory]
path     = "~/.bruh/plugins/memory.wasm"
http     = ["*"]
kv       = "global"                               # default is per-session
settings = { endpoint = "http://localhost:8080", threshold = 0.7 }

[plugins.skills]
path = "~/.bruh/plugins/skills.wasm"
fs   = [{ path = "~/.bruh/skills", at = "/skills", mode = "r" }]
```

Grants and settings share a block, as the status-bar host's do: both answer "what did the user
decide about this plugin", and splitting them means looking in two places to
answer one question. An absent grant is a refusal, not a default.

Credentials are a settings value the host reads and hands in, never an
environment variable the guest reads. The environment is ambient authority, which
is what the sandbox exists to remove.

### Worked example: truncation as a plugin

Every tool that can produce a lot of bytes truncates its own output today —
`bash` at 60 kB, `read` at 100 kB, each with its own constant. That is a policy
decision baked into four places, and it is a good test of whether these seams
compose, because doing it properly needs *two* of them at once.

**Truncating the result is a `Tool` interceptor.** Call `next`, cut what comes
back, return it. `writes: [Output]`, and §The log's rule already covers the
substitution: what the tool actually returned is kept beside what the model was
shown.

**Telling the model where the rest went is a `View` transform.** The full text
has to be reachable, so the tool's advertised schema grows an optional argument —
a path, an id — and the tool list is `Need::Tools` and `Slot::Tools`, in the
`Request`, at a seam that already exists. A plugin can rewrite what the model is
told a tool accepts without the tool knowing.

That both halves fall out of seams designed for other reasons is the useful part.
Nothing new is needed to express it.

**One thing is missing, and it is not a seam.** The bytes have to go somewhere.
`fs` is read-only, `kv` is for state rather than payloads, and RFC 0003's blob
store is scoped to a session. Truncation-as-a-plugin needs a place to put a large
value and a way to name it — which is a gap worth filling on its own terms, since
a screenshot, a snapshot and a build log all want the same thing.

**And there is a trap with a body count.** `@aliou/pi-processes` did exactly this
and capped what the model saw at 50 kB while persisting the full stdout into the
session record: single calls produced 3.1 MB and 7.5 MB entries, session files
reached 13 MB, and resume became *"severely sluggish"*. Whatever holds the
untruncated bytes must be outside the session log and must be collectable.
Truncating what the model sees is not the same as bounding what is kept.

**Core keeps a backstop either way.** A tool whose output is unbounded when no
plugin is installed is a tool that can blow the context window on a fresh
install, so the builtin cap stays and a plugin refines it. Same shape as
§Builtins: shipping the behaviour as a node does not mean shipping the default as
optional.

## Approval is not a position in the order

Tool approval is the first thing in §Why and it is the one case deferring
ordering would get wrong, so it gets a rule now rather than later.

The problem is worth stating in the shape it first appeared, because the shape is
what rules out the obvious fixes. Suppose a node could read `args` and tighten a
`Decision` on its way down the chain. It writes a different slot from a node that
rewrites `args`, so by the "different slots compose in any order" rule below they
compose — and they do not. The first approved the command it was shown; the
second rewrites it before the host runs it. Time of check, time of use, and no
ratchet helps, because nobody loosened anything: the value stayed `Allow` while
the thing it described changed underneath it.

Placing that node outermost has the same hole. Placing it innermost does not —
an outer node that returns without calling `next` runs no tool, so a gate that
never ran judged a call that never happened. What rules innermost out is smaller
and duller: it is still a position, so it is still something §Ordering has to
have an opinion about, and the whole point is that this decision should not
depend on one.

So the node does not go in the chain at all, and §Decisions takes the riding
`Decision` away so that nothing else can either:

> **A gate is not in the chain.** The host runs every gate against the `Call` it
> is about to execute, every time it is about to execute one. Approval is a stage
> the host owns, not a position plugins compete for.

**This only works because a gate is not an interceptor**, and that is the whole
reason §What a plugin may register lists it separately. Re-running an interceptor
is not something this design can do: an interceptor that has called `next` is
parked with its frame live — its store exclusively borrowed for WASM, its
`&mut self` already borrowed for native — and re-entering it is the thing
§What a plugin may register spends a paragraph proving impossible. A gate returns
a judgement and holds nothing open, so calling it five times costs five calls.

The two arrangements that keep gates inside the chain both fail, which is worth
recording so nobody re-proposes them. Restarting the descent is Kubernetes
re-invocation, rejected by name in §Alternatives, and it would have to unwind
first — destroying every live `next` and with it retry, catch-a-failure and
mutate-output, which is the entire §Wrap argument. Deferring execution until
after the chain unwinds means `next` cannot return an `Output`, which is the
wrapping contract.

This is Kubernetes' mutate-then-validate split, and the reason its validating
webhooks see the final object — the split §Wrap, do not straddle says wrapping
does not retire. What we do *not* need is the other half of their bargain:
Kubernetes re-invokes mutating webhooks when an earlier one changed the object,
because its validators run once against whatever the mutators converged on. Ours
run at the bottom of the descent, so they see the final arguments unconditionally
and there is nothing to converge.

**Gates are still asked more than once, and retry is why.** §Wrap, do not
straddle buys an interceptor the ability to call `next` twice, so the bottom of
the chain is reached more than once per tool call, possibly with different
arguments each time — a node that retries a failed `bash` with a corrected
command reaches it twice. Every arrival runs the gates, which is the only thing
that keeps the second attempt gated at all.

So the cost lands on gates rather than on the ordering: **a gate must tolerate
being asked again about a call that changed.** That is a much weaker ask than
Kubernetes' idempotent *mutators*, which §Alternatives rejects as too strong for
us — a gate appends nothing, so being asked twice costs two calls and nothing
else.

**What a gate gives up is the ability to answer.** It cannot return an `Output`,
so a `Deny` becomes a refusal the host composes — which §Decisions makes the only
way a gate refuses, for exactly this reason. A plugin that wants to *substitute*
a result rather than refuse one is doing interception, and registers an
interceptor.

**A filtering transform runs after every other transform in its chain.**

A carve-out from §Ordering, for the reason approval got one: a control whose job
is to be the last word cannot have its position decided by load order. Redaction
is §Why's second bullet, and moving it to `View` fixed skippability without
touching placement — a redactor at position 1 filters a request that an injector
at position 2 then adds retrieved context to, and a memory corpus built from
prior turns is exactly where a key ends up.

So a `View` declares itself a filter and the host runs the chain in two phases:
everything else first, in whatever order §Ordering eventually settles, then the
filters.

**What the phase buys is that filters see the final value. It does not buy
order-independence among filters, and pretending otherwise would hide the
ordering problem rather than solve it.** An earlier draft claimed filters
commute because removal commutes. That is true of `items` and `tools`, which are
lists, and false of the two fields that matter most:

- `system` is a string. Two filters with overlapping matches do not commute: if
  the first replaces a span containing the second's match, the second no longer
  matches; the other way round, the first's pattern may no longer match the text
  the second rewrote, and the rest of its span survives.
- `model` is a scalar. Narrowing has no meaning for it.

And the recommended redaction technique makes it worse rather than better:
§`model`, not `summarise` tells authors to replace a secret with `[redacted]`
rather than delete it, because the encoder deletes emptied messages and invents
results for unanswered calls. A rewriting filter removes nothing at all.

So the honest statement is narrower. **A filter is a `View` the host runs late;
`filter` is a scheduling declaration and not a semantic one.** Filter order among
filters is undecided, like everything else in §Ordering, and the residual is
small and worth naming: two filters whose patterns overlap can leave the
non-overlapping remainder of one span unfiltered depending on which ran first.
Two filters with disjoint patterns — the common install — are unaffected.

That also drops a claim about enforcement. `filter` cannot be checked by
diffing, because the technique it exists to schedule is rewriting and a rewrite
is not a narrowing. What the host checks is what it checks for any transform: the
`writes` declaration.

Kubernetes' mutate-then-validate split turns up a third time here, and the half
that generalises is the scheduling half: **things that must see the final value
go last.** The other half — that things going last need no ordering among
themselves — held for gates because a gate is a pure judgement over one input and
`max` is associative. It does not hold for filters, and the difference is worth
keeping in view rather than smoothing over: gates got out of the ordering
problem, filters only got out of the part of it that was a security hole.

## Ordering — deferred

**Not decided, apart from approval and filter scheduling above. We will discover
the rest.**

Every system surveyed orders extensions by positional accident: pi by
`readdirSync` (inode order, so whether a redactor runs before the thing it
redacts depends on disk layout), openclaw and Continue by priority integers,
Claude Code by `Promise.all`, Codex and goose and opencode by discovery order.
Envoy uses an operator-written flat list, which is the only one nobody complains
about. Istio layered patching on top and its own reference says *"the behavior is
undefined if multiple EnvoyFilter configurations conflict"*, with ties broken by
`kubectl apply` timestamp. Kubernetes refuses to order mutating webhooks at all
and buys correctness with idempotence and re-invocation.

An earlier draft of this document proposed a declared-dependency DAG with
topological sort and load-time conflict detection. That is dropped, though the
comparison usually offered for it needs stating carefully: `packer.nvim` shipped
exactly that — `requires` for presence, `after` for happens-before, a real Kahn
toposort, cycle diagnostics — and lost its ecosystem to `lazy.nvim`. But
`lazy.nvim` did not drop dependency declaration; it kept `dependencies` and
dropped `after`, adding a priority integer for the rest. What lost was
**author-declared happens-before across packages**, not dependency declaration as
such. Neovim's own built-in manager, written in 2025 after the argument had run,
has neither.

That is a weaker argument than "packer shipped a DAG and died", and it is the one
the evidence supports. It is enough, because author-declared happens-before is
precisely what the next bullet says an author cannot know.

What is worth carrying forward when the question is taken up again:

- **Order matters where two nodes contend, and contention includes read-write.**
  Reads never conflict with each other, and nodes touching different slots
  usually compose in any order — but a node that *reads* a slot to decide
  something conflicts with a later node that *writes* it. Approval was the
  sharpest instance and is no longer one, because §Approval took that decision
  out of the chain rather than ordering it; a metrics node recording the model
  a request went to, ahead of a router that changes it, is the same shape with
  lower stakes and no escape hatch. The common install has no contention, and
  demanding a total order up front charges every user for a problem few have.
- **A plugin author cannot know what else is installed**, so author-declared
  cross-plugin edges are a guess against a package that may not exist. Istio's
  `INSERT_AFTER` on a missing anchor silently relocates the filter to the far end
  of the chain, and they shipped two static analyzers to paper over it.
- **Intra-plugin order is author-knowable**; inter-plugin is not.
- **Slots may want arbitration modes** rather than a global rule — `append` for a
  system prompt where several contributors is normal, `single_writer` for
  history, something ordered for tool arguments. `opentui` gives each
  contribution point a mode for exactly this.
- **Identical writes are not a conflict** — Bazel, nixpkgs, NixOS options and
  Server-Side Apply all converged there.
- **Whatever is chosen, losing must be observable.**

## What WASM binds

**Value-in, value-out.** No shared handles, no `&mut` across the boundary. This
was originally a compatibility requirement and turns out to be what makes `writes`
enforceable.

**Memory.** wasm32 addresses linear memory with 32-bit pointers, so 4 GiB is a
ceiling no configuration raises. `pi-fabric` hit it — QuickJS in WASM, no
`process`/`require`/fs/net, every effect across a host bridge, which is this
design arrived at independently — and shipped an optional Node executor for
*"workloads that exceed the WASM32 memory ceiling"*, honestly labelled *"not a
security boundary"* and disabled under strict mode. Their ceiling binds sooner
than ours would, since their interpreter's heap shares the address space; ours
does not. For the plugins here it is nowhere near — a 200k-token context is under
a megabyte of text, ~3 MB encoded. What approaches it is a local vector index.
The nearer problem is the cap we choose: the status-bar host's 2 MiB is a status-bar number and
would fail on the first node declaring `Items`. Tens of MiB, plus a cursor for the
large reads.

**Bound what comes out, not just what runs.** The store's memory limit covers the
guest heap and nothing else — the status-bar host makes the same point about its own lifted
arena, which "lives outside the 2 MiB store cap, so cap it" — hence caps on node
count and depth. A node returning a replacement history needs the same.

**Deadlines: take the status-bar host's structure, not its numbers.** Three bounds doing three
different jobs, which is the arrangement that already works in production:

| bound | job |
|---|---|
| epoch tick × deadline | *cooperative yield* — fairness between plugins, not enforcement |
| linear memory cap | containment |
| wall clock per call | the actual enforcement |

Epoch is not the bound and never was. The status-bar host calls epoch-yield "cooperative
smoothing" and says why it cannot be enforcement: *"a yielding guest never
self-traps"*. It exists so one plugin cannot starve the others, not to stop a
runaway.

The apparent problem is that fuel and epochs *"do not assist in handling
WebAssembly code blocked in a call to the host"*, and a node awaiting a model
call is blocked exactly that way. The status-bar host already answers this and the answer is
two-part: a fiber parked in a host await *"runs no guest code, so it
burns no epoch"*, and a legitimately long host call is explicitly **wall-exempt
while parked** — which is what its streaming reads are.

So the rule is not "no wall clock". It is: **the wall clock bounds guest
execution, and a brokered host call is exempt while it is parked.** A node
waiting on `model` or `spawn` is not burning anything, and killing it at 12
seconds would make those capabilities unusable — a spawned agent legitimately
runs for minutes, which is why `context-mode` removed its 120s ceiling and
`piolium` defaults to six hours. Those are not arguments against a wall clock,
they are arguments against applying one to a wait.

The numbers do not carry over. The status-bar host's 12s backstop is sized around an 8s HTTP
timeout for a status bar; that sizing rule looks transferable — *the outer budget
must dominate the longest host call it contains* — and it is what Kubernetes got
wrong, failing requests when four webhooks each inside their own timeout blew a
global budget, *even with every one set to fail open*.

But that rule and the parking exemption cannot both be about wall time, or they
cancel: a chain whose parked waits are each exempt has no wall bound left for a
chain budget to dominate, and a chain budget that *does* count parked time kills
nodes that were individually exempt — which is precisely the Kubernetes failure,
rebuilt. So they are about different quantities.

> **The chain budget counts guest execution across the chain. A parked wait is
> bounded by whoever brokered it.**

A `model` call is bounded by the provider timeout, a `spawn` by the child's own
step and wall limits — the owner of the call owns its deadline, and it is the one
with the context to size it. The chain budget then cannot be blown by a
legitimate wait at all, which is the property Kubernetes lacked. It bounds the
one thing a node can run away with, and the sizing rule becomes: **the chain
budget must dominate the total guest execution it contains**, which is a number
the host can actually observe.

Whatever number is chosen, the chain gets a budget, not just each node.

**"Timeout means Deny" is not obviously right.** Claude Code's hook documentation
says the opposite and why: *"A timed-out hook doesn't block the tool call... don't
count on a stalled hook to act as a gate."* Fail-closed turns a slow plugin into
an outage; fail-open turns a hung one into a silently absent control. This needs
to be an explicit per-node decision, not a default nobody chose.

**There must be a way back in.** Kubernetes hard-codes an admission exemption for
this, so that admission cannot lock a cluster out of the path that would fix it.
A hung node at
position zero plus deny-on-timeout is an agent that cannot be used to fix the
node. `--no-plugins` is not a nicety.

**Failure is per-plugin.** A trap, OOM or timeout disables one plugin; the status-bar host
already works this way. Compare Envoy, whose escalation path ends at killing the
process.

## Builtins are nodes, except the two that cannot be

`approval` is a gate, `compaction` is a `History` transform. Native or WASM is a
packaging decision behind an identical manifest.

This is the design's own test, and a stronger one than any hypothetical plugin:
if the approval gate and the post-turn summary ship as plugin-shaped things, the
seams are exercised on every turn by code we ship, in the default configuration,
before a third party has written anything. A seam only used by plugins is a seam
nobody has tried.

It also retires the core-versus-plugin question for compaction: it ships builtin
and moves to WASM as packaging, not redesign.

**`session` and `cost` are not nodes at all.** An earlier draft made them nodes
and pinned them innermost, calling that the position "no outer node can skip".
It is not: an outer node that returns without calling `next` skips everything
inner, `session` included, and the call still happened. Innermost also cannot see
what §The log requires it to — a `Tool` node may return an `Output` other than
the one `next` produced, and an innermost recorder sees the inner one, not the
substituted one that `tool_finished` records.

So the host records **around** the chain rather than inside it. It knows what it
handed in and what came back, which is the only vantage point from which both a
short-circuit and a substitution are visible at all. That is not a restatement of
RFC 0001's fan-out order — RFC 0001 put its truth sinks *upstream*, "unmutable,
first" — but it keeps the invariant that rule existed for, and it keeps it
against a strictly larger set of ways to break it: *"Hooks shape what is shown.
They do not shape what is recorded."*

> Recording is not a position. A node can be skipped; the host cannot.

Uniform interface is not uniform cost. Istio benchmarked its own highest-volume
extension, identical code, Wasm build versus natively linked, published *"30%~50%
more CPU and double the memory usage"*, and shipped the native one.

## Unresolved

- **Ordering.** Deferred on purpose, above.
- **The slot taxonomy.** Never enumerated, and every conflict rule rests on it.
  Too coarse and unrelated edits collide; too fine and it needs extending every
  time the loop grows a field.
- **`Prompt` needs a mechanism** — four outcomes and a remember-scope.
- **Long-lived handles.** Answered by [RFC 0003](0003-long-lived-sessions.md):
  host-owned sessions addressed by opaque id, never guest handles. What follows
  is the reasoning that led there. MCP servers, LSP servers, background tasks:
  roughly a million downloads a month across pi's registry want to own a live
  thing, and
  nothing here expresses it. Open on purpose, but note the demand splits and the
  cheap half looks like it needs nothing new — `@narumitw/pi-lsp` starts a server
  per call and shuts it down in a `finally`, which is `Tool`-shaped — but that
  precedent is a Node extension holding `child_process`, and it does not survive
  this sandbox. **A WASM node cannot start a process at all**: the capability
  table is `kv`, `http`, `fs` (read), `model`, `spawn` (an agent, not a
  process), and §What WASM binds cites pi-fabric approvingly for having no
  `process`, no `require`, no fs and no net. So pandoc, git, worktrees and an LSP
  are all out, not just the held-across-turns case. The only process-starting
  power in the design is the host's own `bash` tool, reachable by a `Tool`
  interceptor rewriting `args` — which works, and is a narrow enough door that
  calling it "already `Tool`-shaped" oversold it. What the cheap half actually
  needs is an `exec` capability naming permitted programs, the same granularity
  rule `http` uses for hosts.
- **A plugin cannot run when the loop is not running.** No timers, no watchers,
  no inbound sockets. Every seam here is driven by the loop reaching a point.
- **The types are named and never defined**: `Turn`, `Request`, `Call`, `Output`,
  `History`. `Turn` has one settled property — the prompt is read-only, §Two
  powers — and no defined shape otherwise.
- **Cross-plugin mutual exclusion.** Two packages in pi's registry independently
  implement the same `workflow:mutex:v1`, which suggests a host-mediated named
  lease.
- **`Segment` is push, and should be pull** — it needs `width` in and a
  `revalidate_in` hint before the host can ask for a render instead of being
  handed one. The loss versus a native widget is that, not strings.
- **Whether `run(id, prompt)` is concurrent with the caller's turn.** No longer
  load-bearing for asynchrony — [RFC 0004](0004-async-tools.md) detaches tools in
  core, so `spawn` is not the route to a background build. Still open on its own
  terms: `run` and `await` being separate calls implies it does not block, and
  implying is not deciding.
- **A `View`'s injection can reach `State` through a compactor.** A brokered
  `model` call gets the `View` chain, and `compaction` is a `History` transform
  that calls `model` — so a transient injection ends up in the summarisation
  prompt and can be written permanently into the summary. §Two powers argues a
  view is transient; it is transient with respect to the request it decorated,
  and not with respect to a `History` node that brokered a model call through the
  same chain. Narrow, and the node it needs is the flagship builtin.
- **Two plugins registering the same tool name.** `Registry::register` is a map
  insert, so today the second silently replaces the first — no error, no event,
  and the losing plugin keeps telling the model to call a tool that is no longer
  its own. Two installs of the *same* module hit it by construction. Whatever the
  rule turns out to be, it cannot be silence.
- **Hot reload mid-turn.** RFC 0001 flagged the same for hooks.
- **Filter order among filters.** §Approval schedules filters last and does not
  order them against each other. Two whose patterns overlap can leave the
  remainder of one span unfiltered depending on which ran first. Disjoint
  patterns, which is the common install, are unaffected.
- **A filter that holds `model` cannot filter its own brokered request.** It is
  parked, so it is excluded — and unlike an ordinary transform it cannot apply
  itself inline first, because phase 1 runs after it hands the value over and may
  add to it. Narrow: it needs a filter that brokers a model call.
- **Asking a gate again has no cost model.** An interceptor that retries reaches
  the bottom of the chain once per attempt and every arrival runs every gate, so
  a node that retries `bash` five times pays five gate chains. Cheap natively, a
  WASM call each for a plugin, and nothing here bounds the retry count.
- **Nested `Compacted` lines need a fold order.** A `Compacted` written against a
  projection that already contains an earlier `Compacted` has to agree with it
  about what an ordinal means. Ordinals name the unfolded item sequence, which
  makes the question answerable and does not answer it.

## Alternatives considered

**One trait for hooks and interceptors.** Rejected in RFC 0001 and still: the
redaction trap is the proof. A user installing a redactor must not get one that
cleans the display while the model reads the secret.

**Interceptors mutate `State` directly.** Simpler, one concept. Rejected: it makes
every redactor a history-destroyer and charges the cheap safe case for the
expensive dangerous one.

**Compaction stays in core.** Retired rather than rejected — once native or WASM
is packaging, it ships builtin and moves later without redesign.

**Idempotence and re-invocation instead of ordering.** Kubernetes' answer: refuse
to define an order, require every mutation to be idempotent, re-run until the
object stops changing. Attractive because it makes order *un-observable* rather
than merely declared. Not chosen because our mutations are not obviously
idempotent, re-invocation means running every node several times per request
across a WASM boundary, and a fixpoint may not exist when two nodes disagree.

**Merge semantics instead of arbitrary mutation.** The other half of that answer:
express a change as a declarative apply-configuration and let a merge algorithm
combine them, so disjoint writes commute. Unexplored rather than rejected; it
requires knowing the shape of everything a node might change.

**Declarative rules instead of code.** Every system that tried it kept a blocking
escape hatch for decisions depending on runtime I/O — the canonical loss being
CNAME uncloaking, which needs a DNS lookup no rule set expresses. Compaction is
the same class: it needs a model call. Rules are data and can be sorted and
merged, which callbacks cannot, so a declarative subset may still be worth having
later.
