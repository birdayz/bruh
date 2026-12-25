# Reproductions for the lifecycle audit

Each refuted property of `audit/lifecycle/REPORT.md` that the code can show
is shown here by a test against the real code at `05f323f7`. They are not part
of bruh's test suite: `run.sh` applies them to a detached, throwaway worktree
and runs them there.

```sh
audit/lifecycle/repro/run.sh            # fresh temp dir, about 15 min cold
audit/lifecycle/repro/run.sh /some/dir  # reuse a directory (and its target/)
```

| file | applied to | finding | Lean counterpart |
|---|---|---|---|
| `scheduling_tests_f1.rs` | appended to `crates/core/src/scheduling_tests.rs` | F1: foreground work handed to the background keeps its foreground permit; eight such commands starve every later foreground call | `Tasks.handed_off_work_keeps_its_foreground_permit`, `Tasks.foreground_starvation` |
| `task_reattach_g1_g2_g3_n2.rs` | appended to `crates/core/src/agent/tests/task_reattach.rs` | G1: a background script's later background task is never journaled; G2: `TaskSettled` is journaled before `TaskStarted`; G3: a collected task is settled and its spool removed before the collecting call's result is journaled | `TaskFacts.code_start_never_journaled`, `TaskFacts.code_settled_before_started`, `TaskFacts.code_spool_removed_before_result` (N2, in the same file: a process started inside `Tool::run` is in the root scope only; no Lean counterpart) |
| `agents_lifecycle_d1.rs` | appended to `crates/agents/src/tests/lifecycle.rs` | D1: after `agents delete` returned, the deleted agent takes another model step and writes a file | `Retire.code_deleted_agent_acts` |
| `audit_w1.rs` | added as `crates/cli/tests/audit_w1.rs` | W1: `Hub::end_all` closes conversations one after another; eight busy conversations exceed the 15 s exit watchdog | `Deadline.end_all_is_sequential`, `Deadline.sequential_close_exceeds_watchdog` |

## What they printed (2025-12, `05f323f7`, Linux x86_64)

```
AUDIT-F1 visible running background tasks: 8
AUDIT-F1 ninth foreground call returned: {"future_id":"…:9","hint":"…","notification":"You will receive a user message when this task finishes.","reason":"still running after 0s, so it was moved to the background rather than stopped","status":"queued"}
AUDIT-F1 tenth (non-yielding) foreground call finished: false
AUDIT-F1 control (explicit background) foreground call returned: hi

AUDIT-G1 after the first turn, TaskStarted facts: ["late"]
AUDIT-G1 live nested task: …:2 state Running
AUDIT-G1 after two more turns, TaskStarted facts: ["late"]
AUDIT-G1 journal has the nested task open: false
AUDIT-G1 after restart, the nested task's handle resolves to: Err("task future_id …:2 belongs to a different or expired task owner: another session, a fork, or a run of bruh before a restart that did not record its tasks")
AUDIT-G1 after restart, tasks taken back: [("late", Failed)]

AUDIT-G2 journal order: ["ToolResult(f1)", "TaskSettled x1", "ToolResult(s2)", "TaskStarted(hang)"]
AUDIT-G2 live state of the task: Some(Cancelled); journal fold says open: true
AUDIT-G2 needs_work_at (keeps the journal in the working index): true
AUDIT-G2 after restart the cancelled task is: Some(Failed)
AUDIT-G2 notice after restart: Background task notification. The following tasks you started have finished. … |  | - Task …:3 (`hang`) was lost in a restart of bruh: it ran inside bruh, so it was stopped and its result is gone. It may have partly run: check its effects before repeating it.

AUDIT-G3 batch of x1 = #9 (TaskSettled in it: true), batch of x2 (the collect) = #10 (TaskSettled in it: false)
AUDIT-G3 spool existed when x1's batch was written: true; when x2's batch was written: false
AUDIT-G3 after a crash between the batches: task open in the journal: false, spool exists: false
AUDIT-G3 the recovered agent resolves the task's handle to: Err("task future_id …:1 predates a restart of this session, and that task was not kept: its result was collected, it was cancelled, or its loss was reported")
AUDIT-G3 recovery's answer to the collect call x2: ["(interrupted: bruh restarted while this call was running. It may have partly run: check its effects before repeating it.)"]

AUDIT-N2 process started by deferred work: in the agent's scope: true; in the root scope: true
AUDIT-N2 process started inside Tool::run: in the agent's scope: false; in the root scope: true

AUDIT-D1 delete returned ["worker"] after 25.293903ms; worker still listed: false; file exists at return: false
AUDIT-D1 after delete: the killed command was gone at Some(25.358285ms), the file appeared at Some(229.940414ms), the SIGTERM-ignoring command was gone (SIGKILL at the end of the grace) at Some(2.008447323s)
AUDIT-D1 4.505477878s after delete: process groups alive: false false; file written by the deleted agent exists: true
AUDIT-D1 file content: "written by an agent that had been deleted"

AUDIT-W1 conversations=1 exit_after=5.2s status=Some(0) watchdog_fired=false commands_left=0
AUDIT-W1 conversations=3 exit_after=6.3s status=Some(0) watchdog_fired=false commands_left=0
AUDIT-W1 conversations=8 exit_after=15.2s status=Some(1) watchdog_fired=true commands_left=0
AUDIT-W1   daemon stderr: bruh: teardown took over 15s; exiting
```

`run.sh` was run end to end against a fresh worktree, and again against the
same one after the D1 and G2 tests were revised (re-applied by hand,
byte-identical to what `run.sh` appends); the D1 and W1 lines above are from
those runs. The tests print and assert little: read the lines.

D1 needs the grace to stay open, so its background command ignores `SIGTERM`
and writes its pgid only once the trap is set; the test waits for that file.
(An earlier version did not wait. On a machine under heavy load the `SIGTERM`
then arrived before the trap, the command died, the grace ended at once and
no file was written: the finding is a race the stubborn process makes wide,
not an unconditional one.)

The F1 test uses a 30 ms foreground wait where the product uses 120 s
(`FOREGROUND_WAIT`, `crates/core/src/tool.rs:1133`); the receipt's wording
("still running after Ns …") is the product's.
