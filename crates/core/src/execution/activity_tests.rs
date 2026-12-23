use super::*;
use crate::tool::{CodeExecution, ToolPresentation};
use serde_json::json;

/// Each `(name, arguments, result, is_error)` admitted and settled in order,
/// the first 128 itemized as the audit itemizes them.
fn run(calls: &[(&str, String, &str, bool)]) -> ScriptActivity {
    let mut activity = Activity::default();
    for (ordinal, (name, arguments, result, is_error)) in calls.iter().enumerate() {
        let itemized = (ordinal < 128).then_some(ordinal);
        activity.begin(ordinal as u64, itemized, classify(name, arguments));
        activity.settle(ordinal as u64, result, *is_error, None);
    }
    activity.finish().unwrap_or_default()
}

fn ok(name: &str, arguments: serde_json::Value) -> (&str, String, &'static str, bool) {
    (name, arguments.to_string(), "ok", false)
}

fn kinds(activity: &ScriptActivity) -> Vec<ActivityKind> {
    activity.groups.iter().map(|g| g.kind).collect()
}

fn actions(group: &ActivityGroup) -> Vec<&Action> {
    group.explore.iter().map(|item| &item.action).collect()
}

fn read(path: &str, lines: Option<&str>) -> Action {
    Action::Read {
        path: path.into(),
        lines: lines.map(str::to_owned),
    }
}

#[test]
fn a_read_is_exploration_of_its_path_and_lines() {
    let activity = run(&[
        ok("read", json!({"path": "src/a.rs"})),
        ok(
            "read",
            json!({"path": "src/b.rs", "offset": 10, "limit": 5}),
        ),
        ok("read", json!({"path": "src/c.rs", "offset": 40})),
    ]);
    assert_eq!(kinds(&activity), [ActivityKind::Explore]);
    let group = &activity.groups[0];
    assert_eq!((group.calls, group.failed), (3, 0));
    assert_eq!(group.itemized, [0, 1, 2]);
    assert_eq!(
        actions(group),
        [
            &read("src/a.rs", None),
            &read("src/b.rs", Some("10-14")),
            &read("src/c.rs", Some("40-end")),
        ]
    );
    assert_eq!(group.explore[1].call, Some(1));
}

#[test]
fn edits_writes_and_file_changes_through_fs_are_edits() {
    let mut calls = vec![
        ok("edit", json!({"path": "a.rs", "edits": []})),
        ok("write", json!({"path": "b.rs", "content": "x"})),
    ];
    // As `fs_op::Request::syscall` names them.
    for syscall in [
        "write",
        "rm",
        "rmdir",
        "unlink",
        "mkdir",
        "mkdtemp",
        "rename",
        "copyfile",
        "chmod",
        "chown",
        "lchown",
        "symlink",
        "link",
        "ftruncate",
        "utime",
        "lutime",
        "futime",
        "fsync",
    ] {
        calls.push((
            Box::leak(format!("fs.{syscall}").into_boxed_str()),
            json!({"path": "/p/x", "fs": syscall}).to_string(),
            "ok",
            false,
        ));
    }
    let activity = run(&calls);
    assert_eq!(kinds(&activity), [ActivityKind::Edit]);
    assert_eq!(activity.groups[0].calls, 20);
    assert!(activity.groups[0].explore.is_empty());
}

#[test]
fn file_noise_around_one_read_folds_into_that_read() {
    let path = "/p/fixers.ts";
    let activity = run(&[
        ok("fs.realpath", json!({"path": path, "fs": "realpath"})),
        ok("fs.open", json!({"path": path, "fs": "open"})),
        ok("fs.fstat", json!({"fs": "fstat"})),
        ok("fs.read", json!({"fs": "read"})),
        ok("fs.read", json!({"fs": "read"})),
        ok("fs.close", json!({"fs": "close"})),
        // Read again in a loop: still one file.
        ok("fs.open", json!({"path": path, "fs": "open"})),
        ok("fs.close", json!({"fs": "close"})),
        ok("fs.stat", json!({"path": "/p/other", "fs": "stat"})),
        ok("fs.access", json!({"path": "/p/other", "fs": "access"})),
        ok("fs.scandir", json!({"path": "/p", "fs": "scandir"})),
        ok("fs.watch", json!({"path": "/p", "fs": "watch"})),
    ]);
    assert_eq!(kinds(&activity), [ActivityKind::Explore]);
    let group = &activity.groups[0];
    assert_eq!(group.calls, 12);
    assert_eq!(group.itemized.len(), 12, "every call stays one click away");
    assert_eq!(
        actions(group),
        [
            &read(path, None),
            &Action::List {
                path: Some("/p".into()),
                pattern: None
            }
        ]
    );
    assert_eq!(group.explore[0].call, Some(1), "the read is its open");
}

#[test]
fn the_host_knows_an_open_for_writing_is_an_edit() {
    assert_eq!(
        classify_fs("open", Some("out.txt".into()), true).kind(),
        ActivityKind::Edit
    );
    assert_eq!(
        classify_fs("close", None, true).kind(),
        ActivityKind::Edit,
        "a write's close belongs to the write"
    );
    assert_eq!(
        classify_fs("open", Some("in.txt".into()), false).kind(),
        ActivityKind::Explore
    );
}

#[test]
fn a_shell_command_that_only_explores_is_exploration_with_paths_under_its_cd() {
    let activity = run(&[
        ok("bash", json!({"command": "rg -n 'fn main' src"})),
        ok(
            "bash",
            json!({"command": "cd /repo && sed -n '1,20p' crates/a.rs && ls"}),
        ),
        ok(
            "child_process.execFileSync",
            json!({"command": "cd /repo && cat README.md"}),
        ),
    ]);
    assert_eq!(kinds(&activity), [ActivityKind::Explore]);
    let group = &activity.groups[0];
    assert_eq!(group.calls, 3);
    assert_eq!(
        actions(group),
        [
            &Action::Search {
                pattern: "fn main".into(),
                paths: vec!["src".into()],
                glob: None
            },
            &read("/repo/crates/a.rs", Some("1-20")),
            &Action::List {
                path: Some("/repo".into()),
                pattern: None
            },
            &read("/repo/README.md", None),
        ]
    );
    assert_eq!(group.explore[1].call, Some(1));
    assert_eq!(group.explore[2].call, Some(1));
}

#[test]
fn any_other_command_is_a_command_with_its_exit_status() {
    let activity = run(&[
        (
            "bash",
            json!({"command": "cargo build"}).to_string(),
            "error[E0425]: cannot find value `x`\n(exit 101)",
            true,
        ),
        (
            "bash",
            json!({"command": "false"}).to_string(),
            "(exit 1, no output)",
            true,
        ),
        ok("bash", json!({"command": "make install"})),
        (
            "child_process.spawnSync",
            json!({"command": "cd /repo && ./run.sh"}).to_string(),
            r#"{"status":2,"signal":null,"stdout":""}"#,
            true,
        ),
        (
            "bash",
            json!({"command": "sleep 100"}).to_string(),
            "(timed out after 1s)",
            true,
        ),
    ]);
    assert_eq!(kinds(&activity), [ActivityKind::Command]);
    let group = &activity.groups[0];
    assert_eq!((group.calls, group.failed), (5, 4));
    let ran: Vec<_> = group
        .commands
        .iter()
        .map(|c| (c.command.as_str(), c.exit, c.call))
        .collect();
    assert_eq!(
        ran,
        [
            ("cargo build", Some(101), Some(0)),
            ("false", Some(1), Some(1)),
            ("make install", Some(0), Some(2)),
            ("cd /repo && ./run.sh", Some(2), Some(3)),
            ("sleep 100", None, Some(4)),
        ]
    );
}

#[test]
fn a_clipped_command_is_a_command_never_guessed_exploration() {
    // An audit excerpt: the JSON was cut, and with it whatever followed.
    let excerpt = r#"{"command":"cat a.rs b.rs \"c d\".rs… [truncated]"#;
    let classified = classify("bash", excerpt);
    assert_eq!(classified.kind(), ActivityKind::Command);
    assert_eq!(
        classified.command.as_deref(),
        Some("cat a.rs b.rs \"c d\".rs…")
    );
    // Whole arguments of the same command read as exploration.
    let whole = json!({"command": "cat a.rs b.rs"}).to_string();
    assert_eq!(classify("bash", &whole).kind(), ActivityKind::Explore);
}

#[test]
fn a_call_that_committed_and_pushed_is_in_both_groups_and_not_a_command() {
    let mut activity = Activity::default();
    let command = json!({"command": "git commit -qm x && git push -q"}).to_string();
    activity.begin(0, Some(0), classify("bash", &command));
    activity.begin(
        1,
        Some(1),
        classify("bash", &json!({"command": "cargo test"}).to_string()),
    );
    activity.begin(
        2,
        Some(2),
        classify("bash", &json!({"command": "make"}).to_string()),
    );
    activity.effects(0, vec![ActivityKind::Commit, ActivityKind::Push]);
    activity.effects(1, vec![ActivityKind::Test]);
    activity.settle(2, "", false, None);
    activity.settle(1, "test result: FAILED\n(exit 101)", true, None);
    activity.settle(0, "", false, None);
    let activity = activity.finish().unwrap();
    assert_eq!(
        kinds(&activity),
        [
            ActivityKind::Commit,
            ActivityKind::Push,
            ActivityKind::Test,
            ActivityKind::Command
        ]
    );
    let [commit, push, test, command] = activity.groups.as_slice() else {
        unreachable!()
    };
    assert_eq!((commit.calls, commit.itemized.as_slice()), (1, &[0][..]));
    assert_eq!((push.calls, push.itemized.as_slice()), (1, &[0][..]));
    assert_eq!((test.calls, test.failed), (1, 1));
    assert_eq!(command.calls, 1);
    assert!(commit.commands.is_empty());
}

#[test]
fn calls_past_the_itemized_prefix_are_counted_and_itemized_only_within_it() {
    let mut calls = Vec::new();
    for i in 0..300 {
        calls.push(ok("zigbee.list_devices", json!({})));
        if i % 100 == 0 {
            calls.push(("zigbee.set_state", "{}".into(), "refused", true));
        }
    }
    let activity = run(&calls);
    assert_eq!(activity.groups.len(), 2);
    let [list, set] = activity.groups.as_slice() else {
        unreachable!()
    };
    assert_eq!(list.name.as_deref(), Some("zigbee.list_devices"));
    assert_eq!((list.calls, list.failed), (300, 0));
    assert_eq!((set.calls, set.failed), (3, 3));
    assert_eq!(list.itemized.len() + set.itemized.len(), 128);
    assert!(list.itemized.iter().chain(&set.itemized).all(|&i| i < 128));
    assert_eq!(set.itemized, [1, 102]);
}

#[test]
fn an_unsettled_call_counts_as_failed() {
    let mut activity = Activity::default();
    activity.begin(
        0,
        Some(0),
        classify("bash", &json!({"command": "make"}).to_string()),
    );
    activity.begin(1, None, classify("read", &json!({"path": "a"}).to_string()));
    let activity = activity.finish().unwrap();
    assert_eq!(
        kinds(&activity),
        [ActivityKind::Command, ActivityKind::Explore]
    );
    assert!(
        activity
            .groups
            .iter()
            .all(|g| g.calls == 1 && g.failed == 1)
    );
    assert_eq!(activity.groups[0].commands[0].exit, None);
    assert!(activity.groups[1].itemized.is_empty());
}

#[test]
fn groups_follow_first_appearance_and_each_tool_has_its_own() {
    let activity = run(&[
        ok("agents.spawn", json!({"name": "a", "task": "t"})),
        ok(
            "browser",
            json!({"action": "navigate", "url": "https://example.com/"}),
        ),
        ok("browser", json!({"action": "click", "ref": "e1"})),
        ok("agents.send", json!({"to": "a", "message": "hi"})),
        ok("sessions.ask", json!({"id": "s", "message": "hi"})),
        ok("agents", json!({"action": "create", "name": "b"})),
        ok("skills", json!({"action": "load", "id": "review"})),
        ok("skills", json!({"action": "list"})),
        ok("schedule.create", json!({"name": "n"})),
        ok("schedule.list", json!({})),
        ok("obs.get_status", json!({})),
        ok(
            "browser",
            json!({"action": "navigate", "url": "https://b.example/"}),
        ),
    ]);
    let shown: Vec<_> = activity
        .groups
        .iter()
        .map(|g| (g.kind, g.name.as_deref(), g.calls))
        .collect();
    assert_eq!(
        shown,
        [
            (ActivityKind::Spawn, None, 2),
            (ActivityKind::Browser, None, 3),
            (ActivityKind::Message, None, 2),
            (ActivityKind::Skill, None, 1),
            (ActivityKind::Tool, Some("skills"), 1),
            (ActivityKind::Schedule, None, 1),
            (ActivityKind::Tool, Some("schedule.list"), 1),
            (ActivityKind::Tool, Some("obs.get_status"), 1),
        ]
    );
    assert_eq!(
        activity.groups[1].pages,
        ["https://example.com/", "https://b.example/"]
    );
}

#[test]
fn groups_and_lists_keep_call_order_whatever_order_calls_settle_in() {
    let mut activity = Activity::default();
    for (ordinal, path) in ["a", "b", "c"].into_iter().enumerate() {
        let arguments = json!({"path": path}).to_string();
        activity.begin(ordinal as u64, Some(ordinal), classify("read", &arguments));
    }
    activity.begin(3, Some(3), classify("edit", "{}"));
    for ordinal in [3, 2, 0, 1] {
        activity.settle(ordinal, "ok", false, None);
    }
    let activity = activity.finish().unwrap();
    assert_eq!(
        kinds(&activity),
        [ActivityKind::Explore, ActivityKind::Edit]
    );
    let group = &activity.groups[0];
    assert_eq!(
        actions(group),
        [&read("a", None), &read("b", None), &read("c", None)]
    );
    assert_eq!(group.itemized, [0, 1, 2]);
}

#[test]
fn a_streaming_child_says_how_it_exited_after_it_started() {
    let mut activity = Activity::default();
    let arguments = json!({"command": "cd /r && ./server"}).to_string();
    activity.begin(
        0,
        Some(0),
        classify("child_process.spawn", &arguments).awaiting_exit(),
    );
    activity.settle(0, r#"{"pid":7}"#, false, None);
    activity.exited(0, r#"{"pid":7,"status":3}"#, true);
    let activity = activity.finish().unwrap();
    let group = &activity.groups[0];
    assert_eq!(
        (group.kind, group.calls, group.failed),
        (ActivityKind::Command, 1, 1)
    );
    assert_eq!(group.commands[0].exit, Some(3));
}

#[test]
fn lists_are_bounded_and_what_is_cut_is_counted() {
    let mut calls = Vec::new();
    for i in 0..100 {
        calls.push(ok("read", json!({"path": format!("f{i}")})));
        calls.push(ok("bash", json!({"command": format!("make t{i}")})));
    }
    let long = "x".repeat(PRESENTATION_LINE_BYTES + 50);
    calls.push(ok("bash", json!({"command": long})));
    let activity = run(&calls);
    let [explore, command] = activity.groups.as_slice() else {
        unreachable!()
    };
    assert_eq!(explore.calls, 100);
    assert_eq!(
        (explore.explore.len(), explore.explore_omitted),
        (ACTIVITY_EXPLORE_ITEMS, 100 - ACTIVITY_EXPLORE_ITEMS)
    );
    assert_eq!(command.calls, 101);
    assert_eq!(
        (command.commands.len(), command.commands_omitted),
        (ACTIVITY_COMMANDS, 101 - ACTIVITY_COMMANDS)
    );
    assert_eq!(command.commands[0].command, "make t0");

    // A presentation bounds what it was given, however it was made.
    let mut group = ActivityGroup::new(ActivityKind::Command);
    group.commands = (0..40)
        .map(|_| ActivityCommand {
            command: long.clone(),
            exit: None,
            call: None,
        })
        .collect();
    group.pages = vec![long.clone(); 33];
    let ToolPresentation::CodeExecution(execution) =
        ToolPresentation::CodeExecution(Box::new(execution(
            Vec::new(),
            Some(ScriptActivity {
                groups: vec![group],
            }),
        )))
        .bounded()
    else {
        unreachable!()
    };
    let group = &execution.activity.as_ref().unwrap().groups[0];
    assert_eq!((group.commands.len(), group.commands_omitted), (32, 8));
    assert_eq!((group.pages.len(), group.pages_omitted), (32, 1));
    assert!(group.commands[0].command.len() <= PRESENTATION_LINE_BYTES);
    assert!(group.pages[0].len() <= PRESENTATION_LINE_BYTES);
}

fn execution(calls: Vec<ExecutionCall>, activity: Option<ScriptActivity>) -> CodeExecution {
    CodeExecution {
        language: "typescript".into(),
        source: "await bash('ls')".into(),
        value: None,
        logs: Vec::new(),
        error: None,
        calls,
        omitted: OmittedCalls::default(),
        files: Vec::new(),
        commits: Vec::new(),
        pushes: Vec::new(),
        tests: Vec::new(),
        schedules: Vec::new(),
        schedules_omitted: 0,
        skills: Vec::new(),
        skills_omitted: 0,
        messages: Vec::new(),
        messages_omitted: 0,
        activity,
    }
}

fn call(name: &str, arguments: &str, result: &str, is_error: bool) -> ExecutionCall {
    ExecutionCall {
        name: name.into(),
        arguments: arguments.into(),
        result: result.into(),
        is_error,
        computer: None,
        elapsed_ms: None,
        images: 0,
    }
}

#[test]
fn a_journal_from_before_activity_gets_one_from_its_itemized_calls() {
    let calls = vec![
        call("read", r#"{"path":"a.rs"}"#, "…", false),
        call(
            "bash",
            r#"{"command":"cat one.rs two.rs… [truncated]"#,
            "…",
            false,
        ),
        call("bash", r#"{"command":"rg x"}"#, "", false),
        call(
            "zigbee.list_devices",
            "{}",
            "[uncertain: operation did not settle before execution ended]",
            true,
        ),
    ];
    let mut legacy = execution(calls, None);
    legacy.omitted = OmittedCalls {
        calls: 40,
        failed: 2,
    };
    let ToolPresentation::CodeExecution(restored) =
        ToolPresentation::CodeExecution(Box::new(legacy)).bounded()
    else {
        unreachable!()
    };
    let activity = restored.activity.expect("derived");
    let shown: Vec<_> = activity
        .groups
        .iter()
        .map(|g| {
            (
                g.kind,
                g.name.as_deref(),
                g.calls,
                g.failed,
                g.itemized.clone(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            (ActivityKind::Explore, None, 2, 0, vec![0, 2]),
            (ActivityKind::Command, None, 1, 0, vec![1]),
            (
                ActivityKind::Tool,
                Some("zigbee.list_devices"),
                1,
                1,
                vec![3]
            ),
            // The counted calls: nothing says what they were.
            (ActivityKind::Tool, None, 40, 2, vec![]),
        ]
    );
    assert_eq!(activity.groups[1].commands[0].command, "cat one.rs two.rs…");

    // One that has activity keeps it as it is.
    let kept = ScriptActivity {
        groups: vec![ActivityGroup::new(ActivityKind::Edit)],
    };
    let ToolPresentation::CodeExecution(restored) = ToolPresentation::CodeExecution(Box::new(
        execution(vec![call("edit", "{}", "ok", false)], Some(kept.clone())),
    ))
    .bounded() else {
        unreachable!()
    };
    assert_eq!(restored.activity, Some(kept));
    // And one without calls has none.
    let ToolPresentation::CodeExecution(restored) =
        ToolPresentation::CodeExecution(Box::new(execution(Vec::new(), None))).bounded()
    else {
        unreachable!()
    };
    assert_eq!(restored.activity, None);
}

#[test]
fn activity_journals_as_snake_case_and_skips_what_is_empty() {
    let mut group = ActivityGroup::new(ActivityKind::Explore);
    group.calls = 2;
    group.itemized = vec![0];
    group.explore = vec![ExploreItem {
        action: read("a", None),
        call: Some(0),
    }];
    group.explore_omitted = 1;
    let activity = ScriptActivity {
        groups: vec![group],
    };
    let json = serde_json::to_value(&activity).unwrap();
    assert_eq!(
        json,
        json!({"groups": [{
            "kind": "explore",
            "calls": 2,
            "itemized": [0],
            "explore": [{"action": {"kind": "read", "path": "a"}, "call": 0}],
            "explore_omitted": 1
        }]})
    );
    assert_eq!(
        serde_json::from_value::<ScriptActivity>(json).unwrap(),
        activity
    );
}
