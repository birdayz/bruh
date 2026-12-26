# WIP status for #129 (paused)

Done:
- Fix: calls a script awaits (nested foreground calls) now watch their script's handoff signal.
  ToolOut::coordinate carries a watch::Sender; scheduling's spawn_coordinator stores it as the
  task's handoff, so promote() (the 120 s handoff, or an explicit background start) signals it.
  Nested calls are spawned with Tasks::spawn_awaited (Pool::Awaited). Running calls give their
  foreground permit back. Calls that have not started, and calls started later, wait for a
  background permit. The queued-phase select now checks "handed off" first.
- Spec: docs/specs/scheduling.md sentence corrected to cover nested calls.
- Tests: task::tests::calls_awaited_by_a_handed_off_coordinator_give_back_their_foreground_permits,
  task::tests::calls_of_a_background_coordinator_wait_in_the_background_pool,
  execution::tests::nested_calls_of_background_scripts_do_not_starve_later_foreground_calls.
  All pass, together with the related existing tests (21 passed).

Next:
1. Confirm that the 3 new tests fail with the fix disabled (the check was interrupted by the pause).
2. Full build/clippy/test in the bruh-extras copy (target dir shared-target/fix-129 only; -j 2, slot lock, memory gate).
3. Delete this file, open the PR (Fixes #129), run review.execute({target:'pr:N', post:false}), fix findings, report.
