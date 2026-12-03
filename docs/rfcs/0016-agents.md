# RFC 0016 — Agents

**Status:** accepted. [Agents](../specs/agents.md) is the design of record for
what is built: the tool, direct inbox requests/notes/replies, limits,
persistence and resume, and the terminal views except viewing an agent.
Persistence uses a manifest beside the agents' journals rather than plugin
records in the root's journal.

**Superseded waiting design:** [Agents](../specs/agents.md) removes the task
integration and reply waits below. Sends immediately acknowledge queue acceptance;
a child's final reply enters each requester's inbox once per turn and wakes an
idle recipient. The request tree is acyclic, but information dependencies can
cycle; this RFC's claim that waits cannot deadlock was too strong.
[Cooperative scheduling](../specs/scheduling.md) still governs ordinary tool waits
and input delivery diagnostics, not agent-reply observation.

A session can run several agents at once. Each has its own conversation, model
and turn, outlives the call that created it, and talks to the others by message.
The agent the user is talking to is the **root**. There is no separate concept of
a "subagent": every agent is an `Agent`, and the root is just the one the
session started with.

---

## Why

Today a model can only delegate to itself. It can push a slow command into the
background (`background: true`, `tasks collect`), but the work it most wants to
hand off is work that needs a model: "find every caller of this and tell me which
ones assume X", "keep the test suite green while I refactor", "review this diff".
Doing that inline costs the root its context window and its attention.

A one-shot delegation tool (call, wait, get a final answer) solves the context
problem and nothing else. The helper is gone once it answers, so a follow-up
question pays for the whole exploration again; the root blocks for the duration
or invents polling; and the user cannot see or steer the helper while it works.
What is wanted is closer to a colleague than a function: started once, given work
over time, asked follow-up questions, able to say something when it has
something to say, and stopped when no longer needed.

## Prior art

- **Claude Code** has both shapes. The `Task`/`Agent` tool is one-shot (optionally
  backgrounded, read back with an output tool). Agent teams add named teammates
  that persist, a `SendMessage` tool between them and the main conversation, and
  `TeammateIdle`/`TaskCreated` hooks.
- **Codex** (`multi_agents_v2`): `spawn_agent` (with `task_name`, optional history
  fork), `send_message` (deliver without starting a turn), `followup_task`
  (deliver and start a turn if idle), `wait_agent`, `list_agents`,
  `interrupt_agent`, `close_agent`. Agents form a tree with path names
  (`/root/task1/task_3`); a finished agent's final answer is delivered to its
  creator; finished agents stay open until closed.
- **bruh** already has every piece of plumbing an agent needs, once per session:
  a core-owned inbox that delivers input at step boundaries and starts a turn
  when idle; runtime-authored messages with `origin`; background tasks that notify
  on completion; a journal per session; native plugins with records, tools and
  commands. This design reuses all of it rather than adding a second mechanism.

## Model

### An agent

An agent is a full `Agent`: provider, model, effort, tool registry, system prompt,
working directory, inbox, task table and session journal of its own. It is
**idle** or **running**, exactly as the root is. While idle it does nothing and
costs nothing. A message arriving in an idle agent's inbox starts a turn, the same
way a background task's completion starts one today. When the turn ends it is idle
again, with its conversation intact.

So "persistent" needs no new state machine: it is the lifetime of an `Agent` that
is not the root, kept in a table instead of dropped after one answer.

Each agent has a **name**, unique within the session, chosen by its creator
(`explorer`, `reviewer`, `tests`). `root` is reserved. Names are what tools and
the user address; there is no numeric id to copy around.

### Messages

A message is text from one agent to another. It enters the target's inbox as a
user-role item with `origin: agent(<sender>)`, and is rendered to the target
model with its sender, e.g.

```text
[request from root]
Find every caller of `Registry::retain` and say which assume the tool exists.
```

or `[note from explorer]`, so the recipient knows whether its final message will
be read as an answer.

Delivery follows [input](../specs/input.md): at the target's next step boundary
if it is running (after its current tool batch, before the next request), or
immediately as a new turn if idle. Messages from different senders are delivered
in arrival order and never merged with human input.

Provenance matters beyond display. An agent message is not human input: it does
not count as a human turn, does not satisfy "latest human instruction" for tool
gates or compaction, and cannot invoke `:` commands or plugin controls. A tool
gate deciding whether a child may run `rm -rf` must see the human's request, not a
sibling's paraphrase of it.

### Requests go down, notes go anywhere

There are two kinds of message, decided by direction, not by a flag:

- A **request** goes from an agent to one of its descendants. It is answered by
  the final assistant message of the turn that consumes it, and the sender can
  wait for that answer.
- A **note** goes anywhere else: to a parent, a sibling, the root. It is
  delivered and nothing comes back. A child that finds the tests red tells the
  root with a note; the root, if it wants more, sends the child a request.

The restriction is what keeps waiting simple. Every wait points down the tree,
and a tree has no cycles, so no set of agents can end up waiting on each other:
the deepest waited-on agent never waits on anyone above it, finishes, and the
chain above it unwinds. There is no deadlock to detect or break, and no special
behaviour for a waiting call. An agent busy answering its parent can still be
told something by a sibling; the note simply waits for its next step boundary
like any other input.

How the sender of a request gets the answer is the existing background-task contract
([core tools](../specs/core-tools.md#background-completion)), unchanged: sending is
an `Async::Sometimes` operation.

- **Foreground** (the default): the call blocks until the target's turn ends and
  returns the reply as its result. The sender decided it needs the answer now.
- **`background: true`**: the call returns a `future_id` at once. The reply is
  that task's result: `tasks collect` blocks for it, `tasks list` shows it
  pending, `tasks cancel` withdraws it, and if nobody collects it the ordinary
  completion notification wakes the sender when it lands.

So waiting for an agent is not a new mechanism. It is `tasks collect`, with the
same durations, error states and suppression of redundant notifications that a
backgrounded `cargo test` has today. The plugin implements a request as a deferred
future resolved by the target's turn end; core neither knows nor cares that the
work was done by another model.

Details:

- Several messages delivered into one turn are each answered by that turn's final
  message; every waiting sender's task resolves with it.
- An agent that answers with an empty final message resolves its requests with
  `(no reply)`, never by leaving them pending.
- A turn started by the user typing directly to an agent (see
  [Frontend](#frontend)) answers nobody; the user saw it.
- `stop` resolves the requests the stopped turn was answering as errors
  (`explorer was stopped`); `delete` does the same for everything queued; a turn
  interrupted by bruh exiting resolves as `interrupted` on resume, as background
  tasks do. A sender is never left waiting on an answer that is not coming.
- `tasks cancel` withdraws the sender's interest. If the message was not yet
  delivered it is removed from the target's queue; if it was, the target keeps
  working — other senders may be waiting on the same turn — and its answer is
  dropped for this sender.
- A request that wants no answer is a background send that is never collected;
  the completion notification is the cost. If that turns out to be noisy, a
  `reply: false` flag on `send` can suppress it.
- A note returns `delivered to root` (or `queued for root`) immediately. It has
  no task, no `background` and no `timeout_ms`, and the recipient's final message
  goes to no one.

### Tree, flat names

Every agent records its **parent**: the agent whose `create` made it. The tree
decides lifetime (deleting an agent deletes its descendants) and accounting
(a subtree's cost rolls up). Names stay flat and session-wide, because a message
should be addressable without knowing where the target sits, and because two
agents both called `explorer` in one session is confusion, not structure.

## The tool

One tool, `agents`, beside `tasks`, with an `action`:

| action | arguments | does |
|---|---|---|
| `create` | `name`; optional `task`, `model`, `effort`, `cwd`, `fork`, `tools`, `background` | start an agent; with `task`, send it as the first message and wait for (or defer) its reply |
| `send` | `to`, `message`, optional `background`, `timeout_ms` | to a descendant: a request — wait for the reply, or get a `future_id` for it. To anyone else: a note, returned at once |
| `list` | — | every live agent: name, parent, state, model, turns, cost, last activity, first line of its last reply, and requests pending on it |
| `stop` | `name` | cancel the agent's current turn, as Escape does for the root; it stays, idle |
| `delete` | `name` | stop it and its descendants and remove them; their journals stay on disk |

`create` with a `task` and `send` are `Async::Sometimes`, so the host injects the
`background` field exactly as it does for `bash`; `list`, `stop`, `delete` and a
`create` without a task return immediately.

**`create`**

- `model`/`effort` default to the creator's; a cheaper model for exploration is a
  reason to set them. Any configured provider may be named, and is checked with
  `ready()` before the agent exists, as `:model` does.
- `cwd` defaults to the creator's working directory, resolved as `:cd` resolves it.
- `fork: true` starts from a copy of the creator's conversation instead of an
  empty one; the task is then the next message. Fresh is the default because a
  forked child pays for the whole parent context on its first request. A fork with
  the same provider and model shares the parent's prompt prefix and can hit its
  cache.
- `tools` narrows the child's tool set (`["bash", "read"]` for a read-only
  reviewer). It can only remove: an agent never has a tool its creator lacks.
- The child's system prompt is the ordinary one plus a short preamble: its name,
  its parent's name, that the last message of each turn is the answer to whoever
  asked, and that `agents send` reaches anyone else.
- Create-and-wait (`create` with `task`, foreground) is the one-shot delegation
  other harnesses have — except that the agent is still there afterwards for a
  follow-up `send`.

**`send`** to an unknown name is an error naming the live agents. Sending to
yourself is an error. `background` and `timeout_ms` on a note are ignored, and
the result says it was a note. A child speaks up unprompted with a note to `root`
("tests are red after your last edit").

**`stop`** is not `delete`: a stopped agent keeps its conversation and answers
the next message.

### Waiting

The sender of a request chooses, per message, with the same guidance the system
prompt already gives for `bash`: wait in the foreground when the next step needs
the answer; send in the background when there is other useful work, or several
agents to ask at once, and `tasks collect` each when needed. A sender with nothing
else to do can also end its turn after a background send and be woken by the
completion notification; an idle agent sends no requests, so that is the cheapest
wait of all.

A foreground wait is an ordinary blocking tool call, exactly like a long `cargo
test`: input arriving meanwhile, from the user or a note, is queued and delivered
at the next step boundary; Escape cancels the call; `timeout_ms` ends the wait
with the request still pending as a background task, since the target is still
doing the work. Nothing about it is specific to agents.

Waiting for whichever of several agents answers first is the one thing `tasks`
cannot express yet: `collect` takes one id. A `collect` taking several ids and
returning the first to finish is a small change to `tasks` that this design
would use, and that backgrounded `bash` calls would benefit from as well.

## Limits

Agents multiply spend and can talk to each other forever. Limits are part of the
design, not tuning:

- **Live agents per session:** 8 by default.
- **Depth:** a child may create agents, a grandchild may not (depth 2). Deeper
  trees are rarely useful and always hard to follow.
- **Unattended turns:** each agent may take at most N turns (default 20) that were
  not started by the human, counted since the human last spoke to the root.
  Exceeding it pauses the agent, resolves its pending requests as errors, and
  tells its parent. This is what ends two agents that keep sending each other
  work.
- **Elevation:** `sudo: true` is refused in agents other than the root. An
  authentication prompt appearing for work the user did not start is the wrong
  thing to answer.

All configurable; all reported as tool errors the model can read.

## Concurrency and the filesystem

Agents run concurrently, each on its own task, and share the machine. Two agents
editing the same file is the obvious hazard, and this design does not solve it:

- Read-mostly roles (explore, review, search the web) are safe and are the
  expected first use. `tools` makes "read-mostly" enforceable for the file tools;
  `bash` stays as dangerous as it is for the root.
- Agents that edit should be given separate directories (`cwd`), e.g. a git
  worktree the creator made first. A `worktree: true` option on `create` that
  makes and later removes one is a natural follow-up, not part of this RFC.
- `edit` already fails when its `old` text is not found, which is what a
  concurrent change to the same region looks like. It does not catch a change to a
  different region of a file the agent is about to rewrite with `write`.

Computers ([computers](../specs/computers.md)) are shared: an agent sees the same
active targets as its creator, and a remote command runs on the same machine.

## Where it lives

**A native plugin, `bruh-agents`**, not core. Core stays one agent; the plugin
owns the table. It needs from core:

1. **`AgentFactory`**, a host-supplied trait: build an `Agent` like the root (same
   providers, tool construction, context discovery, plugins, storage) for a given
   provider, model, effort, cwd, system preamble and tool allow-list. The CLI's
   startup code and ACP's `Factory` already do this; the work is extracting it
   rather than writing it.
2. **`MessageOrigin::Agent { from: String }`** and an inbox entry carrying it, so
   provenance is structural, never parsed from text. Providers send it as an
   ordinary user message with the rendered header.
3. **A turn-end hook** that tells the plugin which messages the turn consumed
   and what its final message was, so it can resolve their requests. The stop
   policy seam ([goal](../specs/goal.md)) runs at the same point and is a model to
   follow.
4. **A foreground call that becomes a task on timeout.** `timeout_ms` hands a
   still-running request to the task table instead of failing it. The deferred
   future already exists; only the hand-over is new.

The plugin registers the `agents` tool, an `:agents` command, and record handlers.
It runs each child's loop on its own tokio task (`run_pending` in a loop, woken by
the child's inbox), forwards children's events to the frontend tagged with the
agent's name, and owns limits and the tree.

### Persistence

Each agent has its own journal, created at `create` time, like any session. Its
header carries `parent` (the parent journal's path) and `name`, so the catalog can
hide children from the session picker and show them under their root.

The root's journal records the tree as plugin records: `created {name, parent,
journal, model, ...}`, `deleted {name}`. Resuming the root replays them and reopens
each live child from its journal, **idle**. A turn that was running when bruh
exited is not restarted; requests waiting on it resolve as `interrupted` on
resume, the same rule background tasks follow. Messages queued but not yet
delivered are lost with the process, as queued human input is today.

Deleting an agent keeps its journal (it is history); a later `:agents` can show
deleted agents, and opening one read-only is the session picker's job.

### Cost

Each agent accounts its own usage in its own journal. The root's status bar shows
the session total (root plus live and deleted agents) and the root's own context
level; `:agents` shows each agent's. A child's context window fills on its own and
it compacts on its own.

## Frontend

Three questions, three surfaces, in increasing depth: *is anything running?*
(the status bar), *what is it doing right now?* (the live strip), *what are all
of them, and let me act on one* (the panel). Opening an agent's own transcript is
a fourth, for when one needs watching closely. Everything here follows the
existing [panel](../specs/panels.md) language; none of it is in core.

Every agent gets a colour, picked from the palette at creation and kept for its
life, so `explorer` is the same colour in the status bar, the strip, the panel
and the transcript rows that mention it. Colour is never the only cue: names are
always written.

### Status bar

One segment beside the background-task counts, absent when there are no agents:

```text
 RUNNING  codex/gpt-5.6-sol  high      ~/projects/bruh · 3 agents (1 running, 1 paused) · 2 bg
```

Wide terminals spell the agents out instead, in tree order, each with its state
glyph — spinner running, `·` idle, `‼` paused by a limit:

```text
… ~/projects/bruh · ⠹explorer ·tests ‼reviewer · 2 bg
```

It degrades to `3 agents` and then disappears, before the directory does. When
the root is blocked waiting on a request, the root's own phase says so:
`WAITING explorer` instead of `RUNNING`, so a long wait reads as a wait, not a
hang.

### Live strip

While any agent other than the one being viewed is running, the live region above
the prompt — where running tool calls already spin — gets one row per running
agent, showing its **current action** drawn by the same renderer as the
transcript:

```text
  ⠹ explorer  ❯ Search Registry::retain in crates · 2m10s · 14 tools
  ⠼ tests     ❯ bash cargo test -p bruh-core · 40s
```

This is the payoff of drawing tool calls as what they do: a delegated agent is
visibly reading and searching, not a black box with a timer. At most three rows;
more running agents add `+2 more running · Ctrl-T`. Idle agents are not shown.
The rows are live only: they never enter scrollback, so a long-running agent does
not flood the root's transcript with its every step.

### Root transcript

The root's transcript records what crosses its boundary, as durable rows:

- **Creation:** `⇢ explorer created · gpt-5.6-luna · read-only`.
- **Requests** are ordinary tool rows, drawn by an `agents` renderer:
  `❯ ⇢explorer Find every caller of Registry::retain… · 3m10s` with the first
  lines of the reply beneath when the call waited, or `· task 7` when it did not.
  A collected reply is a `tasks collect` row with the same treatment.
- **Notes** from agents are messages, headed with the sender in its colour:
  `── NOTE · tests` then the text.
- **Lifecycle:** `explorer stopped`, `explorer deleted`, and `reviewer paused:
  20 unattended turns` as an error line.

A child's own tool calls and reasoning never appear here.

### Panel: `Ctrl-T` / `:agents`

The full list, as a table in tree order with the root first, ordered by creation
within each parent:

```text
 Agents
 3 agents · 1 running · $0.42 this session
 ───────────────────────────────────────────────────────────────────────────────
   AGENT          STATE     MODEL           ACTIVITY                          COST
 ❯ root           waiting   gpt-5.6-sol     on explorer · 3m                 $0.31
   ├ explorer     running   gpt-5.6-luna    Search Registry::retain in crat… $0.06
   │ └ grep-docs  idle      gpt-5.6-luna    "Found 4 mentions in docs/…"     $0.01
   └ tests        paused    gpt-5.6-luna    20 unattended turns              $0.04
 ───────────────────────────────────────────────────────────────────────────────
 explorer · child of root · ~/projects/bruh · tools: bash, read
 Pending: request from root (foreground, 3m10s)
 Last reply: "Seven callers; two assume the tool exists: …"

 ↑↓/jk move  Enter view  s stop  d delete  Esc/q/Ctrl-T close
```

- **ACTIVITY** is the current action for a running agent, what it is waiting on
  for a waiting one, the first line of the last reply (quoted) for an idle one,
  and the reason for a paused one.
- Narrow terminals keep AGENT and STATE and drop MODEL, then COST, then
  ACTIVITY, as the sessions table does. The tree guides stay.
- The footer details the selection: parent, working directory, tools if
  narrowed, every request pending on it and from whom, and the last reply.
- `s` stops the selected agent's turn; `d` deletes it and its descendants after
  a one-key confirmation naming how many that is. The root cannot be stopped or
  deleted from here (Escape stops its turn, as always).
- Deleted agents are listed below a divider, dimmed, with their final cost,
  until the session ends; Enter opens their transcript read-only.

### Viewing an agent

Enter on an agent switches the screen to it: the transcript is rebuilt from that
agent's history (the machinery `:sessions` resume and resize already use), its
live output streams in as the root's does, and the prompt talks **to that
agent**. What is typed there is human input to it — gates see it as the human's
instruction — and answers nobody, since the human is watching.

The status bar's left edge says whose screen this is, in the agent's colour,
`explorer ▸ RUNNING`, and the prompt marker carries the name (`explorer>`).
`Ctrl-T` then Enter on `root`, or `:root`, goes back; the root's transcript is
rebuilt as it was, with anything that happened meanwhile already in it. Escape
keeps its meaning — stop the turn of the agent on screen — rather than switching
views, because overloading the key that stops runaway work is how the wrong
thing gets stopped.

`:agent NAME` jumps straight to a view without the panel.

ACP and the web frontend get the same events and can follow later.

## Phasing

1. This RFC, argued with.
2. Core seams: `AgentFactory` extracted from the CLI, `MessageOrigin::Agent`,
   turn-end hook.
3. Plugin with `create`/`send`/`list`/`stop`/`delete`, requests down the tree
   as tasks (foreground, background, collect, cancel), notes elsewhere, limits,
   fresh context only, in-memory (lost on exit). Status bar segment, live strip,
   root transcript rows, and the `Ctrl-T`/`:agents` panel without viewing.
4. Journals and resume.
5. Viewing and talking to an agent in the TUI, `:agent NAME`, `:root`.
6. `fork`, `worktree`, and `tasks collect` over several ids.

## Open questions

- **Interrupting with a message.** Codex distinguishes delivering a message from
  delivering one and starting a turn, and offers interrupt-and-redirect. Here a
  message always starts a turn on an idle agent and waits for the boundary on a
  running one. Is "stop, then send" enough for redirection?
- **Interim answers.** A request is answered by the final message of the turn
  that consumes it, so an agent that must wait for a sibling's note answers
  "standing by" first. Seen live: Claude worked around it by asking again once
  the sibling had finished. An explicit way to leave a request open (or to
  answer it from a later turn) may be worth having.
- **Notifications carry no answer.** A background request's completion tells
  the sender to `tasks collect`, costing a round trip to read an answer that is
  usually short. A completion that can carry its result inline would save it.
- **Questions upward.** A child that needs a decision from its parent can only
  send a note and end its turn, then be asked again. That is the price of waits
  pointing down. If children often need to ask, the parent's reply could resolve
  the child's *next* request automatically ("answer and continue"), still without
  anyone waiting upward.
- **Children reading the root's context files.** A child in the same directory
  discovers the same AGENTS.md. Fine for coding; for a reviewer persona, maybe the
  creator should be able to replace them.
- **Shared scratch space.** Agents pass text. Large artifacts (a list of 400 call
  sites) belong in a file; a per-session scratch directory that every agent knows
  about would make that conventional instead of ad hoc.
- **Naming the root.** `root` is accurate for the tree and wrong in conversation;
  a child told "your parent is root" may address the user's agent oddly. `lead`?
- **`Ctrl-T`.** Free today, and mnemonic for a team; readline users may expect
  transpose there. The alternative free chords are few.
- **Model choice by role.** Configured agent profiles (`reviewer: model, effort,
  tools, preamble`) would make `create` shorter and behaviour repeatable. Wanted
  eventually; deliberately out of the first version.
