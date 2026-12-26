/-
# Bruh.Loop — the agent loop and messaging

One module per model. Each file states what it models (with `crates/...:LINE` references, line
numbers at the commit in `proofs/cited-at`), what it hides, and its theorems.

| module | models | headline theorems |
|---|---|---|
| `Bruh.Loop.Inbox` | the input queue and its bounded drain | `exactly_once`, `taken_once`, `no_loss`, `taken_in_order`, `no_overtaking`, `running_command_blocks_human_input`, `feedback_accepted_within`, `commit_failure_keeps_slice_tail` |
| `Bruh.Loop.Turn` | the turn machine and the safe boundary | `request_history_complete`, `no_input_between_call_and_result`, `accept_requires_boundary` |
| `Bruh.Loop.Requests` | requests, replies and awaited answers in one session | `at_most_once`, `never_silently_lost`, `answered_never_runs`, `owed_request_reachable`, `failure_answers_everything`, `dead_slot_resolved`, `discarded_request_is_stranded` |
| `Bruh.Loop.Reply` | which text answers a request | `answer_is_final`, `silent_step_keeps_the_answer`, `watcher_answer_is_answer`, `watcher_inherited_answer_is_answer` |
| `Bruh.Loop.Settlement` | saved answers, late Stop and forwards | `inherited_release`, `joined_not_covered`, `late_stop_keeps_unread`, `idle_forward_only` |
| `Bruh.Loop.Deadlock` | synchronous waits between agents | `no_deadlock`, `run_bounded`, `waits_end`, `no_deadlock_with_deadlines`, `cross_session_ask_cycle_deadlocks` |
| `Bruh.Loop.Fencing` | cross-session messages and generation fencing | `stale_admit_is_refused`, `stale_revoke_is_refused`, `stale_entry_is_never_committed`, `one_terminal_outcome`, `request_pending_or_settled`, `accepted_in_own_generation`, `revoked_yet_delivered` |

`Bruh.Check` fails the build when a declaration here rests on an axiom other than Lean's own
`propext`, `Classical.choice` and `Quot.sound`; a `sorry` is one.
-/

import Bruh.Loop.Inbox
import Bruh.Loop.Turn
import Bruh.Loop.Requests
import Bruh.Loop.Reply
import Bruh.Loop.Settlement
import Bruh.Loop.Deadlock
import Bruh.Loop.Fencing
