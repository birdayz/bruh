---
name: write-a-bruh-plugin
description: Write a plugin for bruh — a WASM module that intercepts, transforms, gates, adds tools, or renders. Use when asked to build, design, or review a bruh plugin, or to check whether something a user wants is expressible as one. Covers the five registerable kinds, the five seams, the manifest, host capabilities, config, and the rules that bite.
---

# Writing a bruh plugin

bruh is a coding agent. A plugin is one `.wasm` module that the agent loads and
calls at fixed points in its loop.

**The design is [`docs/rfcs/0002-interceptors.md`](../../../docs/rfcs/0002-interceptors.md)
and it is a draft — nothing here is built yet.** This skill is how to write a
plugin *against that design*: it is a reading guide and a checklist, not an API
you can compile today. If the RFC and this file disagree, the RFC wins and this
file is the bug.

## Step 1 — pick the kind, and get this right first

Almost every mistake in this design is choosing the wrong kind. There are five,
and the choice is forced by one question: **does your plugin need to control one
call, or to see all of them?**

```
Interceptor  wraps a call            can retry, catch failures, refuse, substitute
Transform    rewrites a value        applies to every value, cannot block
Gate         judges a call           re-askable, cannot change anything
Tool         something the model invokes
Segment      display: status line, post-turn line
```

> Wrapping buys control of one call. Not wrapping buys reach over all of them.

That trade is the whole design. An interceptor is *on the stack* while the work
it wrapped runs — so it can retry that work, but an outer node can skip it and it
can never be entered again while it is parked. A transform or a gate runs and
returns, so it holds nothing open, and the host can apply it to everything or ask
it as many times as it likes.

Three things that look like interceptors and are not:

| you want to | use | because |
|---|---|---|
| strip secrets from requests | **Transform** (`View`, `filter`) | a wrapping redactor is unreachable for any call brokered beneath it |
| approve or deny tool calls | **Gate** | a decision must be re-askable against the arguments that will actually run |
| record what happened | **neither** — the host does it | any node can be skipped by an outer node returning early |

If you are reaching for an interceptor, say out loud why you need to call `next`
twice or catch its failure. If you cannot, you want a transform or a gate.

## Step 2 — pick the seam

Five seams. Three wrap, two do not.

| seam | signature | when it runs |
|---|---|---|
| `Turn` | `(Turn, next) -> Outcome` | one whole user turn |
| `Model` | `(Request, next) -> Response` | one provider round trip |
| `Tool` | `(Call, next) -> Output` | one tool execution |
| `View` | `(Request) -> Request` | every request the host sends, brokered ones included |
| `History` | `(History) -> History` | top of the loop, the one legal mutation point |

```
state.begin_turn(prompt)          ─┐ Turn wraps all of this
loop {                             │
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

**`View` vs `History` is the safety question.** A `View` filters a copy on the
way out; `State` still holds the truth and the same filter runs again next turn.
A `History` transform destroys what is kept, permanently, with no undo.

- Redaction is a `View`. Memory injection is a `View` — it *must* be, because
  writing retrieved context into `State` makes it permanent, so next turn you
  retrieve against a history already containing the last retrieval and it
  compounds every turn with nothing recording what was injected.
- Compaction is a `History` and it is not the only one: dropping file reads a
  later read superseded, collapsing six identical tool calls, and reordering
  stable content forward so more of the prompt caches are all the same
  primitive. None of them needs a model.

## Step 3 — write the manifest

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
```

Every node declares that much. Anything else belongs to the *kind*, not to the
manifest all kinds share — a `View` says whether it is a filter, a `Tool` carries
a name and a schema. Do not expect a `filter` field on a `Tool` to mean anything.

**Declare the least you need.** `needs` is capability scoping, not a hint: a node
that asks for `Cost` never receives the conversation, and the host materialises
exactly what you named. It is also what makes your plugin affordable — the copy
is paid per node that asked for the expensive thing.

**`writes` is checked, not trusted.** The host diffs what you returned against
what it handed you and rejects an undeclared write. This works fully at the
transform seams, where in and out are the same type. At a wrapping seam it works
on the path that calls `next` and not on the path that returns without calling
it — a fabricated `Output` has no prior value to diff against, so it is caught by
being *recorded* as fabricated rather than prevented.

**Declaring yourself a filter** means your `View` runs in the last phase, after
every other transform. Set it if your job is to be the last word — a redactor that runs
before a memory injector filters a request the injector then adds to.

It is a *scheduling* declaration, not a semantic one. It does not promise that
filters commute: two filters whose patterns overlap can give different results
depending on which ran first, because the recommended technique is rewriting and
a rewrite is not a removal. Disjoint patterns are unaffected, which is the
common case. And a filter that holds `model` cannot filter its own brokered
request at all — see Step 7.

## Step 4 — ask for capabilities

Beyond reads:

| capability | what it is |
|---|---|
| `kv` | host-persisted key/value state |
| `http` | streaming request/response — open, read in chunks, close |
| `fs` | *read* access to user data |
| `model` | make a request to a named provider |
| `spawn` | create and drive an agent (not phase 1) |

Granularity is per-resource: `http` names hosts, `fs` names paths and a mode,
`model` names providers. **An absent grant is a refusal, not a default.**

The user grants them in `~/.bruh/config.toml`, in the same block as your own
settings:

```toml
[plugins.redact]
path     = "~/.bruh/plugins/redact.wasm"
http     = ["api.example.com"]
settings = { patterns = "~/.bruh/redact.txt" }

[plugins.memory]
path     = "~/.bruh/plugins/memory.wasm"
http     = ["*"]
kv       = "global"                    # default is per-session
settings = { endpoint = "http://localhost:8080", threshold = 0.7 }
```

Credentials are a settings value the host reads and hands you. Never an
environment variable — the environment is ambient authority, which is what the
sandbox exists to remove.

### `kv`

```
kv-get:    func(key: string) -> option<string>
kv-set:    func(key: string, value: string)
kv-delete: func(key: string)
kv-list:   func(prefix: string) -> list<string>
kv-swap:   func(key: string, expect: option<string>, value: string) -> bool
```

**Use `kv-swap` for anything you read-then-write.** `get` then `set` is not an
update: two agents in a tree both read a budget of 100, both write 101, and one
increment is gone. Swap fails, you re-read and retry.

Scoped per plugin, and by default per session. Three scopes:

| `kv` | survives | shared with |
|---|---|---|
| `session` (default) | `--resume` | nothing |
| `project` | new sessions in the same repo | every session there |
| `global` | everything | every session on the machine |

**`project` is the one an approval plugin wants.** A remembered "always allow
`cargo test`" should outlive the session and not follow the user into an
unrelated repository, and the other two get one of those wrong each. It shows up
in config either way, because "this plugin remembers things across all your
projects" is something a user should be told before installing it.

Which repo you are in comes from `Identity.project`, handed to you at `init` —
not from the conversation, so it is not a `Need`.

## Step 5 — know when you run, and how to read your own config

```
instantiate  one store per (module, seam, agent)
init         init(settings, identity)     once, before any seam call
serve        the seam export, many times
shutdown     once, awaited
```

**`settings` arrives at `init`**, not through a capability. It is your
`[plugins.<name>]` block minus the grants — grants are the host's to enforce and
not yours to read.

**`init` is also where you fail loudly.** A redactor whose pattern file will not
parse should refuse here, while the user is starting a session, rather than
passing secrets through on turn forty.

**`identity` is where you are**, and it is not the conversation, so it is not a
`Need`:

```rust
pub struct Identity {
    pub project: Option<PathBuf>,  // the agent's cwd — a repo root, usually
    pub session: SessionId,        // stable across --resume
    pub agent:   AgentId,          // the root agent, or which child
}
```

Use `identity.project` to key per-repo state, `identity.agent` to attribute
spend in a tree. Do not ask the user to write a path into `settings`; that only
ever holds for one project.

## Step 6 — the rules that bite

**Redact by rewriting, not by deleting.** The host encodes, applies your
transform, and encodes again. The encoder has opinions:

- Empty a message instead of substituting a placeholder and it is *deleted*, and
  if it was the assistant message keeping a preceding `Reasoning` block alive,
  the reasoning goes too. One redaction, two silent deletions.
- Drop a `ToolResult` and its `ToolCall` is left open, so the encoder mints
  `"(no result: the run was interrupted)"` with `is_error: true`. The model is
  now told a tool was interrupted when it ran and you filtered its output.

Replace the secret with `[redacted]` and neither happens.

**A `Turn` node's `next` is call-once.** `begin_turn` has already appended the
user message; calling `next` twice appends it twice and there is no rollback.
Retry belongs to `Model` and `Tool`, which append nothing until they return.

**A `Turn` node cannot change the prompt.** It sees it. Changing it would write
retrieved context permanently into history from a seam that declared no
`writes: [History]`. Add context at `View` instead.

**A `Tool` may not write `History`.** Tools run while the tool batch is
half-answered, and a history with an unanswered call is not one anyone can
revise.

**Your brokered `model` calls go through the chains too**, minus whatever is
parked. You are parked while you make one, so your own transform does not apply
to your own request — apply it inline first if you need it. **A filter cannot do
that**: the earlier phase runs after you hand the value over, so anything it adds
reaches the provider unfiltered. Narrow, but it is your plugin's own hole.

**Refusing:** an interceptor refuses by returning an `Output`, and has to say
what the model sees. A gate refuses by returning `Deny` and the host composes the
refusal. `Decision` is ordered `Allow < Prompt < Deny` and the host takes the
most restrictive answer any gate gave.

## Step 7 — check it against what is not decided

Do not build on these. They are open in the RFC on purpose:

- **Ordering** between plugins, except that gates are out of the chain and
  `filter` transforms run last. Order *among* filters is undecided too.
- **A filter that holds `model`** cannot filter its own brokered request: it is
  parked, so it is excluded, and it cannot apply itself inline first because the
  earlier phase runs after it hands the value over.
- **`Prompt`** has no mechanism yet — there is no way to ask the user anything.
- **Long-lived handles.** No MCP server held across turns, no background task.
  Per-call spawn is `Tool`-shaped and does work.
- **A plugin cannot run when the loop is not running.** No timers, no watchers,
  no inbound sockets. Every seam is driven by the loop reaching a point.
- **Hot reload mid-turn.**
- The types `Turn`, `Request`, `Call`, `Output` and `History` are named and not
  yet defined.

## Reviewing a plugin

Ask in this order:

1. Is it the right kind? Reach for `Interceptor` only for retry, catch, or
   substitution.
2. Does `needs` name the least it can, and does `writes` match what it touches?
3. If it filters, is `filter: true` set, and does it rewrite rather than delete?
4. Does it read-then-write `kv` without `kv-swap`?
5. Does it hold `model` or `http` and read `Items`? That combination sends the
   transcript somewhere — is the destination named in config?
6. Does it depend on anything in Step 7?
