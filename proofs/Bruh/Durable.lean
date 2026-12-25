/-
# Bruh.Durable: durable execution (RFC 0035)

The area module of the durable-execution audit. One module per part of the
mechanism; each models the code at the cited commit.

| module | models | headline theorems |
|---|---|---|
| `Journal` | the journal file: torn tails, atomic batches | `reopen_prefix`, `reopen_after_crash`, `reopen_idempotent`, `replay_whole_batches` |
| `Fold` | `Durable::fold` and what its fields mean | `fold_append`, `fold_working`, `fold_owed`, `fold_held_owed`, `fold_accepted`, `fold_ever` |
| `Machine` | the executor state machine, with exits | `Reach.refines` |
| `Safety` | its invariant and the guarantees that follow | `Reach.inv`, `write_ahead`, `at_most_once_effectful`, `at_most_once_detached`, `started_if_ran`, `honest_result`, `lost_only_started_effectful`, `cut_off_only_detached`, `attempts_bounded`, `complete_at_rest`, `nothing_survives_exit`, `terminal_stable` |
| `Replay` | recovery is idempotent | `recover_twice`, `replay_ending_settles` |
| `CrashLoop` | the resume bound: where it holds, where it fails | `provider_crash_loop_bounded`, `provider_crash_loop_ends`; refuted: `rerun_crash_loop_unbounded` |
| `Target` | at-most-once across an attachment: a counterexample | refuted: `ran_there_then_here` |
| `Phase` | a resumed turn waits for what the live one did | `recovered_eq_live` |
| `Inbox` | the durable inbox: accepted once, never lost | `accepted_once`, `never_lost`, `queue_is_unaccepted_store` |
| `Tasks` | background tasks across a restart | `open_task_is_held`, `task_never_dropped`, `told_once`, `spool_kept_while_open` |
| `Liveness` | progress under explicit fairness assumptions | `internal_decreases`, `quiescent_complete`, `calls_answered`, `recovery_enabled`, `turn_can_end` |

`Journal`, `Phase`, `Inbox` and `Tasks` have a namespace of their own
(`Bruh.Durable.Journal.reopen_prefix`). The other modules are one development,
the state machine split over files, and share `Bruh.Durable`
(`Bruh.Durable.write_ahead` is in `Safety`).

`Bruh.Check` fails the build when a declaration here rests on an axiom other
than `propext`, `Classical.choice` and `Quot.sound`; a `sorry` is one.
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
