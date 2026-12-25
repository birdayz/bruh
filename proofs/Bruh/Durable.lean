/-
# Bruh.Durable: durable execution (RFC 0035)

The area module of the durable-execution audit. Models and theorems:

* `Bruh.Durable.Journal`   the journal file: torn tails, atomic batches
* `Bruh.Durable.Fold`      `Durable::fold` and what its fields mean
* `Bruh.Durable.Machine`   the executor state machine, with exits
* `Bruh.Durable.Safety`    its invariant and the guarantees that follow
* `Bruh.Durable.Replay`    recovery is idempotent
* `Bruh.Durable.CrashLoop` the resume bound: where it holds, where it fails
* `Bruh.Durable.Target`    at-most-once across an attachment: a counterexample
* `Bruh.Durable.Phase`     a resumed turn waits for what the live one did
* `Bruh.Durable.Inbox`     the durable inbox: accepted once, never lost
* `Bruh.Durable.Tasks`     background tasks across a restart
* `Bruh.Durable.Liveness`  progress under explicit fairness assumptions
-/
import Bruh.Durable.Journal
import Bruh.Durable.Fold
import Bruh.Durable.Machine
import Bruh.Durable.Safety
import Bruh.Durable.Replay
import Bruh.Durable.CrashLoop
import Bruh.Durable.Target
import Bruh.Durable.Phase
import Bruh.Durable.Inbox
import Bruh.Durable.Tasks
import Bruh.Durable.Liveness

/-! ## Axiom audit

Every headline theorem depends on Lean's three standard axioms at most. The
checks below fail the build if that changes (a `sorry` would show as
`sorryAx`). -/

/-- info: 'Bruh.Durable.Journal.reopen_prefix' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.Journal.reopen_prefix

/-- info: 'Bruh.Durable.Journal.reopen_after_crash' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.Journal.reopen_after_crash

/-- info: 'Bruh.Durable.Journal.reopen_idempotent' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.Journal.reopen_idempotent

/-- info: 'Bruh.Durable.Journal.replay_whole_batches' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.Journal.replay_whole_batches

/-- info: 'Bruh.Durable.fold_append' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.fold_append

/-- info: 'Bruh.Durable.fold_working' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.fold_working

/-- info: 'Bruh.Durable.fold_owed' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.fold_owed

/-- info: 'Bruh.Durable.fold_held_owed' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.fold_held_owed

/-- info: 'Bruh.Durable.fold_accepted' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.fold_accepted

/-- info: 'Bruh.Durable.fold_ever' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.fold_ever

/-- info: 'Bruh.Durable.Reach.refines' depends on axioms: [propext, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.Reach.refines

/-- info: 'Bruh.Durable.Reach.inv' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.Reach.inv

/-- info: 'Bruh.Durable.write_ahead' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.write_ahead

/-- info: 'Bruh.Durable.at_most_once_effectful' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.at_most_once_effectful

/-- info: 'Bruh.Durable.at_most_once_detached' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.at_most_once_detached

/-- info: 'Bruh.Durable.started_if_ran' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.started_if_ran

/-- info: 'Bruh.Durable.honest_result' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.honest_result

/-- info: 'Bruh.Durable.lost_only_started_effectful' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.lost_only_started_effectful

/-- info: 'Bruh.Durable.cut_off_only_detached' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.cut_off_only_detached

/-- info: 'Bruh.Durable.attempts_bounded' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.attempts_bounded

/-- info: 'Bruh.Durable.complete_at_rest' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.complete_at_rest

/-- info: 'Bruh.Durable.nothing_survives_exit' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.nothing_survives_exit

/-- info: 'Bruh.Durable.terminal_stable' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.terminal_stable

/-- info: 'Bruh.Durable.recover_twice' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.recover_twice

/-- info: 'Bruh.Durable.replay_ending_settles' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.replay_ending_settles

/-- info: 'Bruh.Durable.provider_crash_loop_bounded' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.provider_crash_loop_bounded

/-- info: 'Bruh.Durable.provider_crash_loop_ends' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.provider_crash_loop_ends

/-- info: 'Bruh.Durable.rerun_crash_loop_unbounded' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.rerun_crash_loop_unbounded

/-- info: 'Bruh.Durable.ran_there_then_here' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.ran_there_then_here

/-- info: 'Bruh.Durable.Phase.recovered_eq_live' depends on axioms: [propext, Classical.choice] -/
#guard_msgs in
#print axioms Bruh.Durable.Phase.recovered_eq_live

/-- info: 'Bruh.Durable.Inbox.accepted_once' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.Inbox.accepted_once

/-- info: 'Bruh.Durable.Inbox.never_lost' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.Inbox.never_lost

/-- info: 'Bruh.Durable.Inbox.queue_is_unaccepted_store' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.Inbox.queue_is_unaccepted_store

/-- info: 'Bruh.Durable.Tasks.open_task_is_held' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.Tasks.open_task_is_held

/-- info: 'Bruh.Durable.Tasks.task_never_dropped' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.Tasks.task_never_dropped

/-- info: 'Bruh.Durable.Tasks.told_once' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.Tasks.told_once

/-- info: 'Bruh.Durable.Tasks.spool_kept_while_open' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.Tasks.spool_kept_while_open

/-- info: 'Bruh.Durable.internal_decreases' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.internal_decreases

/-- info: 'Bruh.Durable.quiescent_complete' depends on axioms: [propext] -/
#guard_msgs in
#print axioms Bruh.Durable.quiescent_complete

/-- info: 'Bruh.Durable.calls_answered' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.calls_answered

/-- info: 'Bruh.Durable.recovery_enabled' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in
#print axioms Bruh.Durable.recovery_enabled

/-- info: 'Bruh.Durable.turn_can_end' depends on axioms: [propext] -/
#guard_msgs in
#print axioms Bruh.Durable.turn_can_end

