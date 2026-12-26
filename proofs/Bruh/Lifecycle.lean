/-
  Bruh.Lifecycle — lifecycle and cancellation, the proofs.

  The models and theorems behind docs/specs/lifecycle.md, scripting.md
  (§ Invocation and ownership), scheduling.md (§ Races, completion and failure)
  and daemon.md (§ Losing the daemon, § The attached terminal). Every model
  definition cites the code it abstracts; audit/lifecycle/REPORT.md says what
  each theorem means, what is assumed, and what was refuted.

  | module | models | headline theorems |
  |---|---|---|
  | `Tasks`, `TasksOwn` | `task::Tasks` (operation table) | `tasks_owned`, `open_task_is_supervised`, `no_orphan_future`, `close_cancels_everything`, `wait_resolves_after_close`, `coordinator_holds_no_permit`, `permit_holder_is_running` |
  | `TasksResults` | results, notices, journal facts per task | `terminal_is_final`, `result_delivered_once`, `one_notice`, `background_task_accounted`, `notice_is_owed`, `unobserved_notice_is_queued`, `last_observer_queues_the_owed_marker`, `owed_only_while_observed`, `observed_marker_is_queued_again`, `journal_facts_once`, `dropping_an_observer_cancels_nothing`, `collecting_open_work_changes_nothing` |
  | `TasksSlots` | execution permits and the handoff | `slots_bounded`, `handed_off_work_gives_its_foreground_permit_back`, `handed_off_permits_all_come_back`, `handed_off_work_cannot_starve_foreground_calls`, `foreground_call_runs_beside_handed_off_work`, `handed_off_work_runs_in_neither_pool`, `handed_off_queued_work_waits_for_a_background_permit`, `explicit_background_leaves_foreground_free`, `queued_handoff_skips_foreground`, `late_handoff_returns_foreground`, `nested_work_leaves_foreground_free`, `nested_work_returns_foreground_permits` |
  | `TasksTeardown` | after `close_inner` | `pending_never_grows`, `a_worker_can_always_go`, `workers_settle_after_close`, `settle_schedule_exists`, `interrupt_window` |
  | `TaskFacts` | `prepare_facts` / `confirm_facts` / `commit_state` | `fixed_started_first`, `fixed_start_is_released`, `fixed_spool_after_result`, `failed_append_keeps_task_facts`, `retry_commits_task_facts` |
  | `Process` | `process::Scope`, `Group`, `STOPPING`, the grace loop | `no_group_outlives_teardown`, `waited_group_is_gone_or_killed`, `closed_scope_admits_nothing`, `suspended_detached_is_left_alone`, `hard_kill_reaches_every_owned_group`, `closed_scope_kills_on_adoption`, `Registry.one_live_graceful_signal`, `GraceLoop.grace_loop_bound` |
  | `Deadline` | the await structure of teardown | `bound_sound`, `tasks_shutdown_bound`, `retire_bound`, `agents_suspend_bound`, `conversation_suspend_bound`, `conversation_close_bound`, `conversation_bounds_ms`, `end_all_bound`, `hub_suspend_bound`, `hub_close_bound`, `frontend_exit_bound`, `watchdog_bounds_exit` |
  | `Tree` | `agents::Agents` table | `tree_is_closed`, `delete_removes_subtree`, `closed_table_is_empty`, `stale_build_cannot_install`, `dead_creator_cannot_install`, `suspending_table_admits_nothing`, `suspension_gains_no_agent` |
  | `Retire` | an agent being deleted, shut down or suspended, its creation and its driver | `turn_stopped_before_signal`, `retired_agent_is_silent`, `endings_reach_their_signal`, `late_install_is_refused` |
  | `Handoffs` | `execution::Handoffs` | `value_has_one_fate`, `nothing_taken_after_end`, `hold_released_or_dropped`, `provisional_take_decided_once`, `worker_decides_after_close`, `overflow_recovers_the_reply` |
  | `Script` | host-call window, interpreter admissions, wait-for ranks | `Submitter.in_flight_bounded`, `Submitter.queue_only_when_full`, `Submitter.pending_accounted`, `Admission.interpreters_bounded`, `Admission.waiting_script_holds_no_admission`, `no_resource_deadlock` |
  | `Daemon` | a hosted conversation, its watchers and reaper, numbered stops | `detach_leaves_work_running`, `reap_only_at_rest`, `watched_is_never_reaped`, `reaped_stays_at_rest`, `stop_spares_later_turns`, `late_stop_is_harmless` |
-/
import Bruh.Lifecycle.Basic
import Bruh.Lifecycle.Tasks
import Bruh.Lifecycle.TasksOwn
import Bruh.Lifecycle.TasksResults
import Bruh.Lifecycle.TasksSlots
import Bruh.Lifecycle.TasksTeardown
import Bruh.Lifecycle.TaskFacts
import Bruh.Lifecycle.Process
import Bruh.Lifecycle.Deadline
import Bruh.Lifecycle.Tree
import Bruh.Lifecycle.Retire
import Bruh.Lifecycle.Handoffs
import Bruh.Lifecycle.Script
import Bruh.Lifecycle.Daemon
