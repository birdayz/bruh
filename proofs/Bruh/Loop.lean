/-
# Bruh.Loop — the agent loop and messaging

One module per model. Each file states what it models (with `crates/...:LINE` references to
origin/main 05f323f7), what it hides, and its theorems.

| module | models | headline theorems |
|---|---|---|
| `Bruh.Loop.Inbox` | the input queue and its bounded drain | `exactly_once`, `taken_once`, `no_loss`, `taken_in_order`, `no_overtaking`, `running_command_blocks_human_input`, `feedback_accepted_within`, `commit_failure_discards_slice_tail` |
| `Bruh.Loop.Turn` | the turn machine and the safe boundary | `request_history_complete`, `no_input_between_call_and_result`, `accept_requires_boundary` |
| `Bruh.Loop.Requests` | requests, replies and awaited answers in one session | `at_most_once`, `never_silently_lost`, `answered_never_runs`, `owed_request_reachable`, `failure_answers_everything`, `dead_slot_resolved`, `discarded_request_is_stranded` |
| `Bruh.Loop.Reply` | which text answers a request | `answer_is_final_without_silence`, `silent_step_erases_the_answer` |
| `Bruh.Loop.Deadlock` | synchronous waits between agents | `no_deadlock`, `run_bounded`, `waits_end`, `no_deadlock_with_deadlines`, `cross_session_ask_cycle_deadlocks` |
| `Bruh.Loop.Fencing` | cross-session messages and generation fencing | `stale_admit_is_refused`, `stale_revoke_is_refused`, `stale_entry_is_never_committed`, `one_terminal_outcome`, `request_pending_or_settled`, `accepted_in_own_generation`, `revoked_yet_delivered` |

The `#print axioms` lines below make the build show what each headline theorem rests on: nothing
beyond Lean's own `propext`, `Classical.choice` and `Quot.sound`, and no `sorryAx`.
-/

import Bruh.Loop.Inbox
import Bruh.Loop.Turn
import Bruh.Loop.Requests
import Bruh.Loop.Reply
import Bruh.Loop.Deadlock
import Bruh.Loop.Fencing

#print axioms Bruh.Loop.Inbox.exactly_once
#print axioms Bruh.Loop.Inbox.taken_once
#print axioms Bruh.Loop.Inbox.no_loss
#print axioms Bruh.Loop.Inbox.taken_in_order
#print axioms Bruh.Loop.Inbox.no_overtaking
#print axioms Bruh.Loop.Inbox.running_command_blocks_human_input
#print axioms Bruh.Loop.Inbox.feedback_accepted_within
#print axioms Bruh.Loop.Inbox.freach_inv
#print axioms Bruh.Loop.Inbox.commit_failure_discards_slice_tail
#print axioms Bruh.Loop.Turn.request_history_complete
#print axioms Bruh.Loop.Turn.no_input_between_call_and_result
#print axioms Bruh.Loop.Turn.accept_requires_boundary
#print axioms Bruh.Loop.Requests.at_most_once
#print axioms Bruh.Loop.Requests.never_silently_lost
#print axioms Bruh.Loop.Requests.lost_not_delivered
#print axioms Bruh.Loop.Requests.answered_never_runs
#print axioms Bruh.Loop.Requests.owed_request_reachable
#print axioms Bruh.Loop.Requests.waiting_answer_is_owed
#print axioms Bruh.Loop.Requests.failure_answers_everything
#print axioms Bruh.Loop.Requests.dead_slot_resolved
#print axioms Bruh.Loop.Requests.ok_turn_answers_served
#print axioms Bruh.Loop.Requests.waiting_turn_holds_served
#print axioms Bruh.Loop.Requests.discarded_request_is_stranded
#print axioms Bruh.Loop.Reply.answer_is_final_without_silence
#print axioms Bruh.Loop.Reply.silent_step_erases_the_answer
#print axioms Bruh.Loop.Reply.joined_reply_then_silence_erases_the_answer
#print axioms Bruh.Loop.Deadlock.no_deadlock
#print axioms Bruh.Loop.Deadlock.no_deadlock_with_deadlines
#print axioms Bruh.Loop.Deadlock.step_decreases
#print axioms Bruh.Loop.Deadlock.run_bounded
#print axioms Bruh.Loop.Deadlock.waits_end
#print axioms Bruh.Loop.Deadlock.cross_session_ask_cycle_deadlocks
#print axioms Bruh.Loop.Fencing.stale_admit_is_refused
#print axioms Bruh.Loop.Fencing.stale_revoke_is_refused
#print axioms Bruh.Loop.Fencing.stale_entry_is_never_committed
#print axioms Bruh.Loop.Fencing.one_terminal_outcome
#print axioms Bruh.Loop.Fencing.request_pending_or_settled
#print axioms Bruh.Loop.Fencing.accepted_in_own_generation
#print axioms Bruh.Loop.Fencing.nothing_pending_after_close
#print axioms Bruh.Loop.Fencing.nothing_pending_after_replace
#print axioms Bruh.Loop.Fencing.closed_inbox_admits_nothing
#print axioms Bruh.Loop.Fencing.revoked_yet_delivered
