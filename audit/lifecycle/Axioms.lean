/-
  The axioms each headline theorem of Bruh.Lifecycle depends on. Run by
  audit/lifecycle/check.sh; the expected answer is a subset of Lean's three
  standard axioms (propext, Classical.choice, Quot.sound) and never `sorryAx`.
-/
import Bruh.Lifecycle

open Bruh.Lifecycle

#print axioms Tasks.tasks_owned
#print axioms Tasks.open_task_is_supervised
#print axioms Tasks.no_orphan_future
#print axioms Tasks.close_cancels_everything
#print axioms Tasks.wait_resolves_after_close
#print axioms Tasks.coordinator_holds_no_permit
#print axioms Tasks.terminal_is_final
#print axioms Tasks.result_delivered_once
#print axioms Tasks.one_notice
#print axioms Tasks.background_task_accounted
#print axioms Tasks.notice_is_owed
#print axioms Tasks.notice_lost_when_drained_observed
#print axioms Tasks.journal_facts_once
#print axioms Tasks.dropping_an_observer_cancels_nothing
#print axioms Tasks.collecting_open_work_changes_nothing
#print axioms Tasks.slots_bounded
#print axioms Tasks.handed_off_work_keeps_its_foreground_permit
#print axioms Tasks.foreground_starvation
#print axioms Tasks.explicit_background_leaves_foreground_free
#print axioms Tasks.pending_never_grows
#print axioms Tasks.a_worker_can_always_go
#print axioms Tasks.workers_settle_after_close
#print axioms Tasks.settle_schedule_exists
#print axioms Tasks.interrupt_window
#print axioms TaskFacts.code_settled_before_started
#print axioms TaskFacts.code_settled_before_started_folds_open
#print axioms TaskFacts.code_start_never_journaled
#print axioms TaskFacts.code_spool_removed_before_result
#print axioms TaskFacts.fixed_started_first
#print axioms TaskFacts.fixed_start_is_released
#print axioms TaskFacts.fixed_spool_after_result
#print axioms Process.no_group_outlives_teardown
#print axioms Process.waited_group_is_gone_or_killed
#print axioms Process.closed_scope_admits_nothing
#print axioms Process.suspended_detached_is_left_alone
#print axioms Process.hard_kill_reaches_every_owned_group
#print axioms Process.closed_scope_kills_on_adoption
#print axioms Process.Registry.one_live_graceful_signal
#print axioms Process.GraceLoop.grace_loop_bound
#print axioms Deadline.bound_sound
#print axioms Deadline.tasks_shutdown_bound
#print axioms Deadline.retire_bound
#print axioms Deadline.agents_suspend_bound
#print axioms Deadline.conversation_suspend_bound
#print axioms Deadline.frontend_exit_bound
#print axioms Deadline.watchdog_bounds_exit
#print axioms Deadline.end_all_is_sequential
#print axioms Deadline.sequential_close_exceeds_watchdog
#print axioms Tree.tree_is_closed
#print axioms Tree.delete_removes_subtree
#print axioms Tree.closed_table_is_empty
#print axioms Tree.stale_build_cannot_install
#print axioms Tree.dead_creator_cannot_install
#print axioms Retire.code_deleted_agent_acts
#print axioms Retire.fixed_deleted_agent_is_silent
#print axioms Handoffs.value_has_one_fate
#print axioms Handoffs.nothing_taken_after_end
#print axioms Handoffs.hold_released_or_dropped
#print axioms Script.Submitter.in_flight_bounded
#print axioms Script.Submitter.queue_only_when_full
#print axioms Script.Submitter.pending_accounted
#print axioms Script.Admission.interpreters_bounded
#print axioms Script.Admission.waiting_script_holds_no_admission
#print axioms Script.no_resource_deadlock
#print axioms Daemon.detach_leaves_work_running
#print axioms Daemon.reap_only_at_rest
#print axioms Daemon.watched_is_never_reaped
#print axioms Daemon.reaped_stays_at_rest
#print axioms Daemon.stop_spares_later_turns
#print axioms Daemon.late_stop_is_harmless
