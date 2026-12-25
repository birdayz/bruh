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
| `task_reattach_g1_g2.rs` | appended to `crates/core/src/agent/tests/task_reattach.rs` | G1: a background script's later background task is never journaled; G2: `TaskSettled` is journaled before `TaskStarted` | `TaskFacts.code_start_never_journaled`, `TaskFacts.code_settled_before_started` |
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
AUDIT-G2 notice after restart: … - Task …:3 (`hang`) was lost in a restart of bruh: it ran inside bruh, so it was stopped and its result is gone. It may have partly run: check its effects before repeating it.

AUDIT-W1 conversations=1 exit_after=5.4s status=Some(0) watchdog_fired=false commands_left=0
AUDIT-W1 conversations=3 exit_after=7.0s status=Some(0) watchdog_fired=false commands_left=0
AUDIT-W1 conversations=8 exit_after=15.2s status=Some(1) watchdog_fired=true commands_left=0
AUDIT-W1   daemon stderr: bruh: teardown took over 15s; exiting
```

The F1 test uses a 30 ms foreground wait where the product uses 120 s
(`FOREGROUND_WAIT`, `crates/core/src/tool.rs:1133`); the receipt's wording
("still running after Ns …") is the product's.
