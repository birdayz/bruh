# Proofs

Lean 4 models of the parts of bruh whose correctness is an argument about
interleavings, crashes and restarts, and machine-checked theorems about those
models. They came out of the correctness audit (#95).

A model is a small transition system written from the code: a state, and one
step for each critical section. Every definition that stands for code cites the
lines it stands for. A theorem is then one of two things:

- a guarantee, which the specs in `docs/specs/` state in prose and link by
  name; or
- a counterexample: a trace of the model that breaks a property the spec
  promises. It says what the code does wrong today, names an open issue, and
  goes when that issue is fixed.

Lean checks the step from model to theorem. Nothing checks the step from code
to model: that is a reading, done by a person or an agent, and the citations
are how it is done and done again when the code changes
([below](#when-the-code-changes)).

## What is modelled

| Area | Modules | Backs |
|---|---|---|
| [`Bruh.Loop`](Bruh/Loop.lean) | the agent loop and messaging | `input.md`, `scheduling.md`, `agents.md`, `session-messaging.md` |
| [`Bruh.Durable`](Bruh/Durable.lean) | durable execution | `session.md`, `daemon.md`, `lifecycle.md`, RFC 0035 |
| [`Bruh.Config`](Bruh/Config.lean) | the configuration runtime, the tool registry, MCP | `configuration.md`, `tools.md`, `mcp.md` |
| [`Bruh.Lifecycle`](Bruh/Lifecycle.lean) | lifecycle and cancellation | `lifecycle.md`, `scheduling.md`, `scripting.md`, `daemon.md`, `agents.md` |

Each area's root module has a table of its modules and their headline theorems.
Each module's header says what it models, what it hides, and what it assumes.

**`Bruh.Loop`.** `Inbox` is the input queue and its bounded drain at a
model-step boundary; `Turn` the turn machine and the boundary at which input may
enter; `Requests` one agent's slot in the agents table, with requests, replies
and awaited answers; `Reply` which text answers a request; `Deadlock` the waits
between agents; `Fencing` cross-session messages and the generation of an inbox
owner. An entry is an id, a kind and a size, its text is opaque, and a step is
one critical section of the queue's or the table's lock. The transport between
sessions and its ledger are outside: the model is core's side.

**`Bruh.Durable`.** `Journal` is the journal file as bytes: appends, the scan on
open, the torn tail. `Fold` is `Durable::fold` transcribed. `Machine` is one
agent's executor with its exits, hand-offs and recoveries: the calls and turns
of RFC 0035's TLA+ model (`docs/rfcs/0035-durable-execution/DurableExecution.tla`),
with the transitions the code takes. `Safety` is its
invariant and `Guarantees` what follows from it; `Target` is where calls run;
`Replay`, `CrashLoop`, `Phase`, `Inbox`, `Tasks` and `Liveness` are the rest. The model is one journal with one executor
at a time (the lease is assumed), unique call ids, and a call as an id with an
effect class; the provider and the working index are outside. The machine
still models the old group-wide return barrier: it does not cover a fast
result committed while a parallel sibling still runs. The safety
theorems assume `Tools.WF`: a call that changes what the agent is attached to
is a `script`, effectful and not a machine tool. A script sent to the
background changes it too, under the guard argued at `Step.attachBg`. Where the calls run is in the
journal (`Fact::Attached`), so the theorems hold across an attachment, up to
the case `Bruh.Durable.never_both_unless_moved` names. `Tasks` assumes that a task's facts ride in the batches
the spec names. The audit's proposed repair specification,
`Lifecycle.TaskFacts.applyFixed`, proves the release rules used to design the
fixes for #102, #103 and #114. The pinned implementation model is still the
historical queue; the Rust fixes have separate regression tests. The queue
and per-call commit transcriptions and the shared citation-pin migration are
tracked in [#150](https://github.com/birdayz/bruh/issues/150).

**`Bruh.Config`.** `Managed` and `Drained` are generations, leases and the wait
for the last lease; `Runtime` one managed section's task against the hub; `Hub`
acceptance and the last good snapshot; `Writers` bruh's own edits of the file
under its lock; `Providers` the provider reconciler; `Tools` sources, snapshots,
exposure, and one snapshot per model step; `Mcp` generations, fencing and
connection ownership for one server id, and what each registry mounted on the
host, a conversation's or a child agent's, holds of that server. Each model
keeps one value (a section, a catalog, a connection) and the steps that read or
change it; values are opaque.
Liveness is stated on infinite executions under named fairness assumptions, or
as a bound on the number of steps. Not modelled: what closing a connection does
to processes (#100), the tools a child agent copies from its creator, a setup
task that panics (#113), the file observers.

**`Bruh.Lifecycle`.** `Tasks` with `TasksOwn`, `TasksResults`, `TasksSlots` and
`TasksTeardown` is one agent's operation table: who owns running work, what
becomes of a result, the execution permits, and what is left after a close.
`TaskFacts` is the batch a task's journal facts ride in; `Process` process
groups, scopes and the graceful stop; `Deadline` the awaits of teardown and how
long they can take; `Tree` the agents table; `Retire` an agent being ended;
`Handoffs` what a script execution owns; `Script` the host-call window and the
interpreter admissions; `Daemon` a hosted conversation, its watchers and its
reaper. A model is a total step function, an action whose guard fails changes
nothing, and a reachable state is any finite list of actions: every
interleaving of every thread, task and model request.

### Counterexamples

These theorems are true of the models and say that the code is wrong. Each goes
with its issue: the fix changes the code, the model follows, and the property
the counterexample refuted is proved in its place.

| Theorem | Issue |
|---|---|
| `Bruh.Lifecycle.TaskFacts.code_start_never_journaled` | #102, fixed by #145; `applyCode` is historical |
| `Bruh.Lifecycle.TaskFacts.code_settled_before_started` | #103, fixed by #145; `applyCode` is historical |
| `Bruh.Config.Providers.superseded_build_is_published` | #113 |
| `Bruh.Lifecycle.TaskFacts.code_spool_removed_before_result` | #114, fixed by #145; `applyCode` is historical |
| `Bruh.Lifecycle.Tasks.nested_work_of_background_scripts_starves_foreground_calls` | #129, fixed by #154; the model has not followed yet |
| `Bruh.Lifecycle.Retire.suspend_retires_an_agent_it_did_not_ask` | #152, fixed by #155; the model has not followed yet ([#158](https://github.com/birdayz/bruh/issues/158)) |

`Bruh.Lifecycle.TaskFacts` also holds the repaired model (`fixed_*`), as a
statement of what the fix has to achieve.

Other traces mark where a guarantee ends rather than a defect, and the specs say
so in words: `Bruh.Config.Writers.external_edit_can_be_lost`,
`Bruh.Config.Mcp.Call.send_after_revoke_reachable`,
`Bruh.Config.Mcp.Mounts.diagnostic_is_told_again_after_reconnect`,
`Bruh.Loop.Fencing.revoked_yet_delivered`,
`Bruh.Loop.Deadlock.cross_session_ask_cycle_deadlocks` (the bound is the
deadlines, #111).

## Build and check

```sh
proofs/check.sh
```

It needs [elan](https://lean-lang.org/install/), which fetches the toolchain
named in `lean-toolchain`. A first build takes a few minutes. It checks four
things:

1. Every module builds, without a warning.
2. No declaration of a `Bruh.*` module depends on an axiom other than
   `propext`, `Classical.choice` and `Quot.sound`
   ([`Bruh/Check.lean`](Bruh/Check.lean)). A `sorry` is an axiom, and so is what
   `native_decide` adds, so neither passes. The check walks all declarations,
   not a list of them, and first makes sure that it finds an axiom planted for
   it.
3. The citations follow the rules below (`citations.py check`).
4. Every `Bruh.` name that the specs, this file and `AGENTS.md` write in
   backticks is a declaration (`citations.py names`, elaborated by Lean). In that
   prose a name written without `Bruh.` is not checked, and the comments of the
   Lean files, such as the tables of the root modules, are not read.

CI runs it as the job `proofs` on every pull request.

## Conventions

- One namespace per area, `Bruh.<Area>`, and one module per mechanism. A new
  area is imported in `Bruh/Check.lean`; the check fails for a module it does
  not reach.
- A `def`, `structure`, `inductive` or `abbrev` has a doc comment directly
  above it that either cites the code it models, or says `Proof-side`: an
  invariant, a rank, a ghost counter, anything with no counterpart in the code.
- A citation is a path, a colon and lines: `crates/core/src/inbox.rs:24-49`,
  `inbox.rs:143-168, 799-807`. A path may leave out `crates/`. A bare file name
  is enough when one file has that name, or when the Lean file has named the
  full path before. A line range is never written without its file: `check`
  refuses `120-140` anywhere outside a citation. It cannot tell a single line
  number from any other number, so a bare one is neither checked nor moved.
- The line numbers are those of one commit, the one in `cited-at`.
- A theorem's name is its address: the specs link theorems by name, so a rename
  changes the specs in the same commit, and the build fails until it does.
- No `sorry`, no `axiom`, no `native_decide`, and no dependency: the models use
  Lean's core library only.

## When the code changes

The citations are pinned to the commit in `cited-at`, so they stay right
whatever happens on `main`: `git show "$(cat proofs/cited-at)":crates/core/src/inbox.rs`
is the file a citation of `inbox.rs` means.

A change to cited lines is a change to something a model describes. CI reports
it on the pull request that makes it, as annotations and in the job's summary;
the report never fails the job:

```sh
proofs/citations.py drift                    # every citation whose lines changed since cited-at
proofs/citations.py drift --since main       # those this branch changed, or changed again
```

For each citation it names, read the definition against the new code:

- The model still describes the code: a rename, a moved block, a new log line.
  Nothing to do.
- The code now does something the model does not. Change the model, and repair
  the proofs. A theorem that can no longer be proved is the finding: the change
  broke a guarantee a spec states, so either the change is wrong or the spec
  changes with it.

A change to the models cites the code it was read against, so it moves the pin:

```sh
proofs/citations.py move <commit>
```

This rewrites every line number to where its lines are in `<commit>`, writes
`cited-at`, and lists the citations whose lines changed on the way. Those are
the ones to read; their new numbers are a guess to correct by hand. Then
`proofs/check.sh`.

`proofs/test_citations.py` tests the checker itself.

### Citations not read

The move of the pin from e905bffb to 07fcb912 read the citations of
`Bruh.Lifecycle` again. These others changed text between the two commits, keep the number the
move guessed, and have not been read against the new code. `drift` no longer
reports them, so they are listed here until a change reads them and takes
them off (#153):

- `Durable/Inbox.lean`: `Inbox::restore_durable` and
  `replace_session_identity`, both rewritten by #143;
  `Durable/Machine.lean`: the recovery of an idle journal (`agent.rs`).
- `Loop/Fencing.lean`: `replace_session_identity` (#143).
- `Loop/Reply.lean`: `TurnReply`, its `record`, the watcher's fold and the
  silent step, all changed by the fix for #108, and the line of
  session-messaging.md it cites; `Loop/Requests.lean`: the answer block at a
  turn's end.

## The audit

The reports of the audit, with every finding, its severity and its
reproduction against the code, are on the audit branches, not in this tree:

| Area | Branch | Report |
|---|---|---|
| `Bruh.Loop` | [`audit/lean-loop`](https://github.com/birdayz/bruh/tree/audit/lean-loop) | [`audit/lean/REPORT.md`](https://github.com/birdayz/bruh/blob/audit/lean-loop/audit/lean/REPORT.md) |
| `Bruh.Durable` | [`audit/audit-durable`](https://github.com/birdayz/bruh/tree/audit/audit-durable) | [`audit/durable/REPORT.md`](https://github.com/birdayz/bruh/blob/audit/audit-durable/audit/durable/REPORT.md) |
| `Bruh.Config` | [`audit/audit-config`](https://github.com/birdayz/bruh/tree/audit/audit-config) | [`audit/config/REPORT.md`](https://github.com/birdayz/bruh/blob/audit/audit-config/audit/config/REPORT.md) |
| `Bruh.Lifecycle` | [`audit/audit-lifecycle`](https://github.com/birdayz/bruh/tree/audit/audit-lifecycle) | [`audit/lifecycle/REPORT.md`](https://github.com/birdayz/bruh/blob/audit/audit-lifecycle/audit/lifecycle/REPORT.md) |

A path in a comment that begins with `audit/` is a file on the area's branch.
