# RFC 0004 — Tool definitions and asynchronous tools

**Status:** draft, settled enough to build. Argue with it before it is.

**Scheduling update:** the [cooperative scheduling contract](../specs/scheduling.md)
supersedes this RFC's unconditional blocking collection and global FIFO ordering.
It separates owned work from yieldable observation; explicit background execution
and typed result collection remain. Its runtime waiting, ordering and detailed
delivery diagnostics are implemented.

Supersedes [RFC 0002](0002-interceptors.md) §Making a tool asynchronous, and
narrows [RFC 0003](0003-long-lived-sessions.md) to the same correction.

---

## What the earlier answer got wrong

RFC 0002 concluded that asynchrony is *"a privilege of tools that shell out"*: a
`Tool` interceptor rewrites `bash`'s arguments so the process the host starts
detaches and outlives the call, and the OS is the continuation. A pure WASM tool
has no such escape.

The reasoning is sound and the conclusion is wrong, because it answers *what can
a plugin do about this* when the question is *what should the agent do about
this*. Both earlier documents reached for a plugin because the plugin system was
what was being designed.

**The runtime is the continuation.** A tool is `async fn run(...) -> ToolOut`.
Detaching one is moving its future into a task set the agent owns — no process,
no socket, no capability. That works for a native tool, a WASM tool, and a tool
nobody has written yet, because what carries the work is tokio, and tokio belongs
to core.

Which retires the uncomfortable answer RFC 0002 was left with. *Can a `Tool`
interceptor make another plugin's pure WASM tool asynchronous?* No — and it does
not need to, because core can, for every tool equally. The capability gap between
a tool the host ships and a tool a plugin ships was an artifact of solving it in
the wrong layer.

---

## Tools are defined once, at registration

Four accessors callable at any moment is the wrong shape for something the host
must advertise consistently. A tool hands over one value:

```rust
pub struct ToolDef {
    pub name:        String,
    pub description: String,
    pub parameters:  serde_json::Value,   // JSON Schema for the arguments
    pub asyncness:   Async,
}

pub trait Tool: Send + Sync {
    /// Read once, when the tool is registered. Never again.
    fn def(&self) -> ToolDef;
    async fn run(&self, args: serde_json::Value, ctx: &ToolCtx) -> ToolOut;
}
```

**Read once is the load-bearing part.** The host derives the advertised schema
from this — injecting an argument, amending the description — and a tool that
could answer differently later would make what the model was told a lie. One
read, one derived spec, stored.

`Registry::register` becomes fallible while it is being touched, because a
duplicate name has to be a load error rather than a silent overwrite; it is a
`BTreeMap::insert` today, so the second registration wins and the first plugin
keeps telling the model to call a tool that is no longer its own. RFC 0003 §1.5
decided this and this is where it lands.

---

## Three declarations, because there are three response shapes

```rust
pub enum Async {
    /// The default. The result is the point, or returning early is unsafe.
    Never,
    /// Every call is handed back to the framework to finish.
    Always,
    /// The caller chooses, per call.
    Sometimes,
}
```

The three exist for one reason: **each produces a different response shape, and
the host can only advertise one per tool.**

| declares | arguments | what a result looks like |
|---|---|---|
| `Never` | as written | the result |
| `Always` | as written | `{ future_id }` |
| `Sometimes` | host injects `background: bool` | `oneOf [ result, { future_id } ]` |

| tool | declares | why |
|---|---|---|
| `edit`, `write` | `Never` | the next call must see the result; a detached edit is a race with no winner |
| `read`, `glob`, `grep` | `Never` | fast, and the answer is the point |
| `bash` | `Sometimes` | `ls` should block, `cargo build` should not, and only the caller knows which |
| a future `serve`, `watch` | `Always` | it never finishes; a synchronous shape would be a lie |

`Never` is the default, so every tool that exists today is correct without being
touched, and a tool author who has not thought about cancel-safety gets the
behaviour that cannot break.

**Only `Sometimes` gives the model a knob, and it is a boolean.** That is
deliberate and it is the one place this design has direct evidence behind it.
`@aliou/pi-processes` shipped a flat `alertOnSuccess: true` and reports the agent
*"set it on almost every start"*; replacing it with a three-valued
`notify.onSuccess` defaulting to `context` meant *"the agent stopped opting in"*
and long commands finished silently. They fixed it by changing the default **and
rewriting the tool descriptions**. The three-ness here lives in Rust and in the
response schema. The model sees a boolean or nothing.

### Where the schema actually goes

Neither provider bruh speaks to has a tool *output* schema. Anthropic sends
`input_schema`, the Responses API sends `parameters`; both are inputs only. So
`oneOf` cannot be a field, and the announcement lives in three places the host
owns end to end:

- **the description** — one generated sentence, identical for every tool of the
  same declaration, appended by the host rather than written by tool authors;
- **the argument schema** — for `Sometimes`, the host injects `background`, so it
  cannot be misnamed, made required, or forgotten;
- **the result itself** — `future_id` is a field, so the model matches on
  structure rather than parsing prose.

MCP does have `outputSchema`, so a bridge could one day send the real `oneOf`.
Nothing here depends on that.

---

## The tool returns one of two things

```rust
pub enum ToolOut {
    Done { text: String, is_error: bool },
    /// Started, and handed to the framework to finish.
    Deferred(BoxFuture<'static, Done>),
}
```

That is the whole contract. **A tool never mints an id, never keeps a table,
never implements polling, and never implements cancel.** It returns a value or a
future; everything after that is the framework's.

**`background: true` is authoritative, not advisory.** A tool may finish fast and
return `Done` anyway — nothing is broken by that — but a tool that ignores the
flag to be clever makes the model's expectation unpredictable, and predictable
wins. A `Deferred` from a tool declaring `Never` is a bug: the host awaits it
inline and says so.

### Cancellation is drop

Aborting a task drops its future at an await point, and nothing after that point
runs.

> A tool declaring anything but `Never` must be cancel-safe: dropping its future
> must leave the world in a state the next call can cope with, and must reap
> whatever it started.

For anything holding an OS process that means `Drop`, because an async cleanup
path is exactly what will not be polled. `bash` now does this — its child leads
its own process group and a `Reap` guard kills the group unless disarmed. That
landed as a prerequisite, not a follow-up: without it, cancelling a backgrounded
build leaks the build.

**Guard the pid before signalling.** `kill(0, …)` signals the caller's own
process group and `kill(-1, …)` signals everything the user can signal. Two
agent projects shipped that bug independently.

---

## What core owns

```
TaskSet                       one per agent
  id        monotonic
  tool,args what was asked, verbatim
  started   when
  state     running | finished | failed | cancelled
  result    the Done, once there is one
  handle    the JoinHandle, while there is one
```

### The three ways a task stops

**The process exits.** The set is dropped, every handle aborted, every tool's
`Drop` runs. A `SIGKILL`ed bruh runs none of that; a pid recorded beside the task
and a sweep at next start is the only honest mitigation.

**The agent stops it.** A `tasks` builtin, because the model needs a verb:

```
tasks list              what is open, what finished, how long
tasks collect <id>      the real result; blocks until it is there
tasks collect <id> --now  whatever the state is, immediately
tasks cancel <id>       abort and reap
```

A blocking `collect` is how a model *waits* without a sleep primitive, and it is
honest about what it is doing.

**The user stops it.** Tasks are `Event`s, so a frontend can list them and offer
a key. Core emits, the frontend decides what it looks like.

---

## Telling the model, without lying to it

**A collected result goes into history** as the result of the `tasks collect`
call. The original call already had its `{future_id}` answered, so pairs stay
well-formed, and the transcript reads honestly: asked for the build, told it
started, later collected what it produced.

**The list of open tasks does not.** "task 7 running, 3m12s" is true for one
request and wrong ten minutes later — RFC 0002 §Two powers is the argument:
injecting it into `State` makes it permanent, compounds, and cannot be undone
because nothing records what was injected. So it is a view, rebuilt per request,
dying with the request. Core does it directly today; when the `View` seam exists
this becomes its first builtin transform with nothing about it changing, which is
the test that the seam was cut in the right place.

**Completion enters the agent's ordinary input inbox.** The inbox is one
core-owned FIFO for human messages submitted during a run, task completions, and
future channels. A completion enters as a structured task id rather than prose;
core claims and formats it only when the entry is delivered, so a result collected
first makes the marker stale and silent. Adjacent completion markers share one
runtime-authored user message, but never batch across an intervening human
message. Human entries remain separate durable user items rather than JSON or
newline-delimited private framing.

**Delivery interrupts a tool chain only between model steps.** One provider
response and all tool calls it returned are indivisible: every call is executed
and answered before inbox input is appended. Core drains immediately before the
next provider request, so that request can contain both the completed tool
results and newly queued user messages. If the provider returned no calls, core
drains before becoming idle and continues when the drain produced input. An
entry arriving during an in-flight provider request therefore waits through the
tool batch returned by that request, not through the rest of a multi-step chain.
Skipping those returned calls would require synthetic results and belongs to an
explicit interrupt path, not normal queue delivery. See
[`docs/specs/input.md`](../specs/input.md) for the complete contract.

**Who started it decides whether it wakes the model.** Model-launched jobs append
that user message and trigger a turn because the task is part of the model's
plan. A future user-launched task should notify its frontend without waking the
model, because that work is the user's business.

The completion message names the task id, tool, and final state, then points to
`tasks collect`; it does not place untrusted process output in a user message. A
result collected before the boundary needs no notification. The kickoff response
says that collection is optional because completion wakes the agent by default.

### Completion prior art

- [`@aliou/pi-processes`](https://github.com/aliou/pi-processes/blob/main/docs/notifications.md)
  sends a persisted Pi custom message. Its default `turn` attention uses Pi's
  `steer` delivery with `triggerTurn: true`: it wakes an idle agent, while an
  active run receives the message only after its current tool calls. A separate
  `context` mode deliberately waits for the next human prompt. The project
  changed successful completion back to `turn` after finding that opt-in wakeups
  made long one-shot commands finish silently.
- [Claude Code background commands](https://code.claude.com/docs/en/interactive-mode#how-backgrounding-works)
  return a task id immediately and retain output in a file. Its documented
  [subagent contract](https://code.claude.com/docs/en/sub-agents#run-subagents-in-foreground-or-background)
  sends the owning agent a completion notification when a background command
  ends, and returns a background subagent's result to the main conversation as a
  notification in a later turn. This is the same wake-up shape, with the result
  kept out of the notification path.
- [Codex CLI unified exec](https://github.com/openai/codex/blob/main/codex-rs/core/src/tools/handlers/shell_spec.rs)
  uses the polling alternative: a still-running command returns a session id,
  and the model calls `write_stdin` with an empty write to wait or poll for more
  output. That contract makes waiting explicit, but it does not give an idle
  model an unsolicited follow-up. Bruh keeps explicit collection without making
  it the only route back to a result.

**Waiting should be declarable, not polled.** `MAX_STEPS` is 64, and a model that
checks `tasks list` every step burns the turn cap and pays a full transcript
round trip each time. The best answer anyone has shipped is
`@aliou/pi-processes`'s `notify.logMatches[]` — the model says *what it is
waiting for* (`ready`, a type error) and is woken on that, rate-limited. A
`tasks watch <id> <pattern>` verb fits the table above unchanged, and is the
thing to build after the basics work.

---

## Limits, and one of them is not optional

- **A cap on concurrent tasks per agent.** A model that can detach can detach
  fifty. Over the cap, a detach request runs synchronously and says so — degrade,
  do not fail. Almost nobody in the survey has this; Codex's 64 and goose's 5
  were the outliers, and everyone else has none.
- **A wall-clock bound per task.** An unbounded background task is a leak with a
  friendly name.
- **Uncollected results are named, not dropped.** At turn end a finished
  uncollected task appears in the view; at session end it goes in the log with
  its output.
- **Do not persist raw output anywhere.** `@aliou/pi-processes` capped
  model-visible output at 50 KiB and then wrote the full stdout into the session
  record: single calls produced 3.1 MB and 7.5 MB entries, session files reached
  13 MB, and resume became *"severely sluggish"*. Truncating what the model sees
  is not enough if the bytes are kept somewhere else. This lands on bruh's
  session log, and `ToolOut` growing a second shape is exactly when it would be
  introduced.
- **Task output is untrusted.** It is attacker-controlled by construction. ANSI
  from a detached job reaches the TUI without a human having asked for it, and
  the same bytes reach the model as prose. Strip control sequences before
  display, and mark task output as data rather than instruction where it is
  surfaced.

---

## Accounting

A running task burns wall time, and a task that is ever a subagent burns tokens.
`docs/specs/token-accounting.md` accounts for everything a provider bills and has
no notion of a tool holding resources for four minutes. Tasks belong in the same
status line as context and cost — a background task nobody can see is how a user
ends up with six builds running.

---

## What changes

1. **`Tool` becomes `def()` + `run()`**, with `ToolDef` carrying `asyncness`.
   Every existing tool declares `Never` by default and needs no other change.
2. **`Registry::register` becomes fallible**, and a duplicate name is a load
   error.
3. **`ToolOut` becomes `Done | Deferred`.**
4. **`Agent` gains the task set** and the `tasks` builtin.
5. **`bash` declares `Sometimes`** — its process group and `Reap` guard are in.
6. **`Agent` owns one bounded-drain FIFO inbox** for queued human messages and
   structured task-completion markers. It drains between model steps; separate
   human items stay separate, adjacent task markers batch, and idle input wakes
   a model turn. An already-collected task result is silent.
7. **RFC 0002 §Making a tool asynchronous is superseded**; RFC 0003's version
   narrows to the same correction, and its architecture is unaffected.

---

## Unresolved

- **Does a detached task survive its turn?** It must, or a build cannot outlive
  the step that launched it. Whether it survives the *session* is a different
  question; probably not, but a build started at the end of a turn is the case
  that argues otherwise.
- **The sequential loop weakens.** `Agent::run` runs a batch sequentially on
  purpose — *"two edits racing on one file is a real loss"* — and a detached call
  leaves the batch immediately. The guarantee needs restating as "sequential
  among attached calls" rather than quietly eroding.
- **What a detached tool may touch.** Two detached `bash` calls writing one file
  race, and the sequential loop was the protection. Whether that needs a declared
  write set, a lease, or a documented warning is open.
- **Cancellation acknowledgement.** `abort()` returns before the future has
  finished dropping. A task reported cancelled may still be unwinding, and
  `tasks list` should not claim otherwise.
- **Sandboxes break pid assumptions.** Under a `bwrap`-style sandbox the spawned
  pid may be a forking wrapper rather than the command, so signals never reach
  the thing that matters. Worth knowing before anyone runs bruh inside one.
