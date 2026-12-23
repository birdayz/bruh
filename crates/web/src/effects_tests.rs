use super::*;
use bruh_core::tool::{Command, Diff};
use serde_json::Value;

/// Core's presentation fixture as a ToolResult in proto3 JSON, as a browser
/// receives it. `BRUH_WRITE_FIXTURES=1` rewrites the web's copy.
fn wire(core: &str, web: &str) -> (ToolPresentation, Value, Value) {
    let presentation: ToolPresentation = serde_json::from_str(core).unwrap();
    let (presentation_json, effects) = presentation_to_proto(Some(&presentation));
    let result = pb::ToolResult {
        id: "call".into(),
        output: "…".into(),
        presentation_json,
        effects,
        ..Default::default()
    };
    let json = serde_json::to_value(&result).unwrap();
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(web);
    if std::env::var_os("BRUH_WRITE_FIXTURES").is_some() {
        std::fs::write(&path, serde_json::to_string_pretty(&json).unwrap() + "\n").unwrap();
    }
    let fixture: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    (presentation, json, fixture)
}

/// Read back as a terminal attached to the daemon reads it.
fn back(json: Value) -> Option<ToolPresentation> {
    let result: pb::ToolResult = serde_json::from_value(json).unwrap();
    presentation_from_proto(result.presentation_json.as_deref(), &result.effects)
}

#[test]
fn commits_and_pushes_travel_as_effects_and_come_back_where_core_keeps_them() {
    let (presentation, json, fixture) = wire(
        include_str!("../../core/src/fixtures/commit-presentation.json"),
        "ui/src/components/commit-result.json",
    );
    assert_eq!(json, fixture, "the web's fixture is stale");
    let types: Vec<&str> = json["effects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["@type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        [
            pb::Commit::TYPE_URL,
            pb::Commit::TYPE_URL,
            pb::Push::TYPE_URL
        ]
    );
    // Said once: the presentation JSON beside them no longer repeats them.
    let rest: Value = serde_json::from_str(json["presentationJson"].as_str().unwrap()).unwrap();
    assert!(
        rest.get("commits").is_none() && rest.get("pushes").is_none(),
        "{rest}"
    );
    assert_eq!(back(json), Some(presentation));
}

#[test]
fn a_test_run_travels_as_an_effect_and_comes_back_where_core_keeps_it() {
    let (presentation, json, fixture) = wire(
        include_str!("../../core/src/fixtures/test-report-presentation.json"),
        "ui/src/components/test-report-result.json",
    );
    assert_eq!(json, fixture, "the web's fixture is stale");
    assert_eq!(json["effects"][0]["@type"], pb::TestReport::TYPE_URL);
    let rest: Value = serde_json::from_str(json["presentationJson"].as_str().unwrap()).unwrap();
    assert!(rest.get("tests").is_none(), "{rest}");
    assert_eq!(back(json), Some(presentation));
}

#[test]
fn a_script_keeps_every_test_run_and_a_kind_this_side_does_not_know_is_skipped() {
    let report = |passed| TestReport {
        runner: TestRunner::Vitest,
        unit: TestUnit::Tests,
        passed,
        failed: 0,
        skipped: 0,
        duration_ms: None,
        suites: Vec::new(),
        suites_omitted: 0,
        failures: Vec::new(),
        failures_omitted: 0,
        filtered: 0,
    };
    let execution: bruh_core::tool::CodeExecution = serde_json::from_value(serde_json::json!({
        "language": "typescript", "source": "", "logs": [], "error": null, "calls": [],
    }))
    .unwrap();
    let mut execution = Box::new(execution);
    execution.tests = vec![report(1), report(2)];
    let presentation = ToolPresentation::CodeExecution(execution);
    let (json, mut effects) = presentation_to_proto(Some(&presentation));
    assert_eq!(effects.len(), 2);
    // A newer sender's kind, and a known one that does not decode.
    effects.insert(
        0,
        Any::pack(
            &pb::MergeCommit::default(),
            "type.googleapis.com/bruh.web.v1.Future",
        ),
    );
    effects.push(Any {
        type_url: pb::Commit::TYPE_URL.into(),
        value: vec![0xff].into(),
        ..Default::default()
    });
    assert_eq!(
        presentation_from_proto(json.as_deref(), &effects),
        Some(presentation)
    );
}

#[test]
fn a_diff_has_no_effects_and_no_presentation_has_none_either() {
    let diff = ToolPresentation::Diff(Diff {
        added: 1,
        removed: 0,
        lines: Vec::new(),
        path: Some("a.rs".into()),
    });
    let (json, effects) = presentation_to_proto(Some(&diff));
    assert!(effects.is_empty());
    assert_eq!(presentation_from_proto(json.as_deref(), &[]), Some(diff));
    assert_eq!(presentation_to_proto(None), (None, Vec::new()));
    // Effects need a presentation to hold them.
    let commit = pack(&pb::Commit::default());
    assert_eq!(presentation_from_proto(None, &[commit]), None);
}

#[test]
fn a_sender_that_still_puts_effects_in_the_json_keeps_them_there() {
    let old: ToolPresentation = serde_json::from_str(include_str!(
        "../../core/src/fixtures/commit-presentation.json"
    ))
    .unwrap();
    let json = serde_json::to_string(&old).unwrap();
    assert_eq!(presentation_from_proto(Some(&json), &[]), Some(old.clone()));
    let ToolPresentation::Command(Command { commits, .. }) = old else {
        panic!("{old:?}")
    };
    assert_eq!(commits.len(), 2);
}

/// What a newer sender may send: values this side has no name for.
#[test]
fn an_unknown_status_reads_as_modified_and_a_report_from_an_unknown_runner_is_dropped() {
    let commit = pb::Commit {
        files: vec![pb::CommitFile {
            path: "a.rs".into(),
            status: buffa::EnumValue::Unknown(99),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert_eq!(
        commit_from_proto(&commit).files[0].status,
        CommitFileStatus::Modified
    );
    let mut report = test_report_to_proto(&TestReport {
        runner: TestRunner::Go,
        unit: TestUnit::Packages,
        passed: 1,
        failed: 0,
        skipped: 0,
        duration_ms: None,
        suites: Vec::new(),
        suites_omitted: 0,
        failures: Vec::new(),
        failures_omitted: 0,
        filtered: 0,
    });
    assert!(test_report_from_proto(&report).is_some());
    report.unit = buffa::EnumValue::Unknown(99);
    assert_eq!(
        test_report_from_proto(&report).unwrap().unit,
        TestUnit::Tests
    );
    report.runner = buffa::EnumValue::Unknown(99);
    assert_eq!(test_report_from_proto(&report), None);
    report.runner = Runner::Unspecified.into();
    assert_eq!(test_report_from_proto(&report), None);
}

/// Counts and durations are 32 bits on the wire; more saturates rather than
/// wraps. (Points in time are Timestamps; see the year-9999 test.)
#[test]
fn counts_and_durations_past_32_bits_saturate() {
    let big = u32::MAX as usize + 2;
    let wire = push_to_proto(&Push {
        remote: "origin".into(),
        branch: "main".into(),
        from: None,
        to: "c".into(),
        commits: Vec::new(),
        commits_omitted: big,
    });
    assert_eq!(wire.commits_omitted, u32::MAX);
    assert_eq!(millis(u64::MAX), u32::MAX);
    assert_eq!(millis(1750), 1750);
}

/// A script's schedule changes travel as `Schedule` effects, times as
/// Timestamps, and come back as they were; one with an action this side cannot
/// name is skipped.
#[test]
fn schedule_changes_travel_typed_and_come_back() {
    use bruh_core::tool::{
        ScheduleAction, ScheduleChange, ScheduleField, ScheduleState, ScheduleTarget,
        ScheduleTiming,
    };
    let change = |action, timing, target| ScheduleChange {
        action,
        id: "7c1e".into(),
        name: "Hourly status check".into(),
        timing,
        target,
        message: "Check the build.".into(),
        state: ScheduleState::Active,
        next_at: Some(1_800_000_000_123),
        upcoming: vec![1_800_003_600_123, 1_800_007_200_123],
        changed: vec![ScheduleField::Timing, ScheduleField::Target],
        previous: Some(Box::new(bruh_core::tool::SchedulePrevious {
            name: "Old name".into(),
            timing: ScheduleTiming::At("2027-01-19T14:30:00+01:00".into()),
            target: ScheduleTarget::New,
            message: "Old message.".into(),
        })),
    };
    let cron = ScheduleTiming::Cron {
        cron: "0 * * * *".into(),
        timezone: "Europe/Berlin".into(),
    };
    let execution: bruh_core::tool::CodeExecution = serde_json::from_value(serde_json::json!({
        "language": "typescript", "source": "", "logs": [], "error": null, "calls": [],
    }))
    .unwrap();
    let mut execution = Box::new(execution);
    execution.schedules = vec![
        change(
            ScheduleAction::Updated,
            cron,
            ScheduleTarget::Session("s0123456789ab".into()),
        ),
        change(
            ScheduleAction::Created,
            ScheduleTiming::At("2027-01-19T14:30:00+01:00".into()),
            ScheduleTarget::This,
        ),
    ];
    let presentation = ToolPresentation::CodeExecution(execution);
    let (json, mut effects) = presentation_to_proto(Some(&presentation));
    assert!(!json.as_deref().unwrap().contains("schedules"));
    let wire: Value = serde_json::to_value(&effects[0]).unwrap();
    assert_eq!(wire["@type"], pb::Schedule::TYPE_URL);
    assert_eq!(wire["cron"]["expression"], "0 * * * *");
    assert_eq!(wire["nextAt"], "2027-01-15T08:00:00.123Z");
    assert_eq!(wire["target"]["kind"], "KIND_SESSION");
    assert_eq!(wire["previous"]["name"], "Old name");
    assert_eq!(wire["previous"]["message"], "Old message.");
    assert_eq!(wire["previous"]["at"], "2027-01-19T14:30:00+01:00");
    assert_eq!(wire["previous"]["target"]["kind"], "KIND_NEW");
    let mut future = unpack::<pb::Schedule>(&effects[0]).unwrap();
    future.action = buffa::EnumValue::Unknown(99);
    effects.push(pack(&future));
    assert_eq!(
        presentation_from_proto(json.as_deref(), &effects),
        Some(presentation)
    );
}

/// A time no protobuf Timestamp holds costs its field, not the response.
#[test]
fn a_time_past_year_9999_is_left_out_not_fatal() {
    let mut change: bruh_core::tool::ScheduleChange = serde_json::from_value(serde_json::json!({
        "action": "created", "id": "x", "name": "Far", "timing": {"at": "9999-12-31T23:59:59-01:00"},
        "target": "new", "message": "m", "state": "active",
        "next_at": 253_402_304_399_000_i64, "upcoming": [1_000],
    }))
    .unwrap();
    let execution: bruh_core::tool::CodeExecution = serde_json::from_value(serde_json::json!({
        "language": "typescript", "source": "", "logs": [], "error": null, "calls": [],
    }))
    .unwrap();
    let mut execution = Box::new(execution);
    execution.schedules = vec![change.clone()];
    let (_, effects) = presentation_to_proto(Some(&ToolPresentation::CodeExecution(execution)));
    let json = serde_json::to_value(&effects[0]).expect("still JSON");
    assert_eq!(json["@type"], pb::Schedule::TYPE_URL);
    assert!(json.get("nextAt").is_none(), "{json}");
    assert_eq!(
        json["upcoming"],
        serde_json::json!(["1970-01-01T00:00:01Z"])
    );
    change.next_at = None;
    assert_eq!(
        schedule_from_proto(&unpack(&effects[0]).unwrap()),
        Some(change)
    );
}

/// The wire form the browser's schedule-card tests decode.
#[test]
fn schedule_changes_as_a_browser_receives_them() {
    let presentation = serde_json::json!({
        "kind": "code_execution", "language": "typescript", "source": "await schedule.update(…)",
        "logs": [], "error": null, "calls": [], "schedules_omitted": 1,
        "schedules": [
            {"action": "updated", "id": "b2", "name": "Quarterly",
             "timing": {"cron": {"cron": "*/15 * * * *", "timezone": "UTC"}},
             "target": "this", "message": "New text.", "state": "active",
             "next_at": 1_800_000_000_000_i64, "upcoming": [1_800_000_900_000_i64],
             "changed": ["name", "message", "timing", "target"],
             "previous": {"name": "Hourly", "timing": {"cron": {"cron": "0 * * * *", "timezone": "Europe/Berlin"}},
                          "target": "new", "message": "Old text."}},
            {"action": "deleted", "id": "a1", "name": "Once", "timing": {"at": "2099-06-01T12:00:00+02:00"},
             "target": {"session": "s0123456789ab"}, "message": "Remind me.", "state": "active"},
        ],
    });
    let (presentation, json, fixture) = wire(
        &presentation.to_string(),
        "ui/src/components/schedule-result.json",
    );
    assert_eq!(json, fixture, "the web's fixture is stale");
    assert_eq!(back(json), Some(presentation));
}

/// A skill load as a browser receives it: the direct `skills` tool's
/// presentation is only its kind, the load travels typed beside it, and both
/// come back as they were.
#[test]
fn a_skill_load_as_a_browser_receives_it() {
    let presentation = serde_json::json!({
        "kind": "skills",
        "loads": [{
            "id": "/home/demo/.bruh/skills/code-review/SKILL.md", "name": "code-review",
            "description": "Review a change with reviewers that apply the repository's rules.",
            "directory": "/home/demo/.bruh/skills/code-review",
            "revision": "06ddfc917b187f7463c5494e4762dc60890c676c319b81d7b1898aed2aba73e3",
            "bytes": 9000, "instructions": "# Code review\n\nRun the review from the script tool.",
        }],
    });
    let (presentation, json, fixture) = wire(
        &presentation.to_string(),
        "ui/src/components/skill-result.json",
    );
    assert_eq!(json, fixture, "the web's fixture is stale");
    assert_eq!(json["presentationJson"], "{\"kind\":\"skills\"}");
    assert_eq!(json["effects"][0]["@type"], pb::SkillLoad::TYPE_URL);
    assert_eq!(json["effects"][0]["size"], 9000);
    assert_eq!(back(json), Some(presentation));
}

/// A script's loads travel as typed effects in the order it made them, its
/// presentation JSON keeps only the count of those not listed, and both come
/// back as they were.
#[test]
fn a_scripts_skill_loads_as_a_browser_receives_them() {
    let load = |name: &str, bytes: usize, instructions: &str| {
        serde_json::json!({
            "id": format!("/home/demo/.bruh/skills/{name}/SKILL.md"), "name": name,
            "directory": format!("/home/demo/.bruh/skills/{name}"),
            "revision": "a".repeat(64), "bytes": bytes, "instructions": instructions,
        })
    };
    let presentation = serde_json::json!({
        "kind": "code_execution", "language": "typescript", "source": "await skills.load('ui-copy')",
        "logs": [], "error": null, "calls": [], "skills_omitted": 1,
        "skills": [load("ui-copy", 5, "short"), load("browser", 2, "ä")],
    });
    let (presentation, json, fixture) = wire(
        &presentation.to_string(),
        "ui/src/components/skill-script-result.json",
    );
    assert_eq!(json, fixture, "the web's fixture is stale");
    let rest: Value = serde_json::from_str(json["presentationJson"].as_str().unwrap()).unwrap();
    assert!(rest.get("skills").is_none(), "{rest}");
    assert_eq!(rest["skills_omitted"], 1);
    let names: Vec<_> = json["effects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].clone())
        .collect();
    assert_eq!(names, ["ui-copy", "browser"]);
    assert_eq!(back(json), Some(presentation));
}

/// A script's messages travel as typed effects in the order it sent them: to
/// an agent and to a session, a note and requests, an awaited answer and a
/// failure; its presentation JSON keeps only the count of those not listed,
/// and both come back as they were.
#[test]
fn a_scripts_messages_as_a_browser_receives_them() {
    let presentation = serde_json::json!({
        "kind": "code_execution", "language": "typescript",
        "source": "await agents.ask('tests', 'Run the settings suite.')",
        "logs": [], "error": null, "calls": [], "messages_omitted": 2,
        "messages": [
            {"to": {"agent": "reviewer"}, "kind": "request", "request": "1",
             "body": "Review the changelog.", "bytes": 21},
            {"to": {"session": {"id": "s9f2c41e0a7b5", "title": "Docs site"}}, "kind": "note",
             "body": "We ship at 16:00.", "bytes": 17},
            {"to": {"agent": "tests"}, "kind": "request", "request": "2",
             "body": "Run the settings suite.", "bytes": 23, "awaited": true,
             "outcome": {"answer": {"text": "48 passed", "bytes": 9000}}},
            {"to": {"session": {"id": "s0123456789ab"}}, "kind": "request", "request": "m-7",
             "body": "ä", "bytes": 2, "awaited": true,
             "outcome": {"failure": "session request m-7 stopped"}},
        ],
    });
    let (presentation, json, fixture) = wire(
        &presentation.to_string(),
        "ui/src/components/message-script-result.json",
    );
    assert_eq!(json, fixture, "the web's fixture is stale");
    let rest: Value = serde_json::from_str(json["presentationJson"].as_str().unwrap()).unwrap();
    assert!(rest.get("messages").is_none(), "{rest}");
    assert_eq!(rest["messages_omitted"], 2);
    let effects = json["effects"].as_array().unwrap();
    assert!(
        effects
            .iter()
            .all(|e| e["@type"] == pb::MessageSent::TYPE_URL)
    );
    assert_eq!(effects[0]["agent"], "reviewer");
    assert_eq!(effects[0]["kind"], "KIND_REQUEST");
    assert_eq!(effects[1]["session"]["title"], "Docs site");
    assert_eq!(effects[2]["answer"], "48 passed");
    assert_eq!(effects[2]["answerSize"], 9000);
    assert_eq!(effects[3]["failure"], "session request m-7 stopped");
    assert_eq!(back(json), Some(presentation));
}

/// A message effect without a receiver or with a kind this side does not know
/// is no message: it is skipped, and the valid ones around it keep their order.
#[test]
fn a_malformed_message_is_skipped_and_the_rest_kept_in_order() {
    use pb::__buffa::oneof::message_sent::To;
    let message = |to: Option<To>, kind: buffa::EnumValue<pb::message_sent::Kind>, body: &str| {
        pack(&pb::MessageSent {
            to,
            kind,
            body: body.into(),
            size: body.len() as u32,
            ..Default::default()
        })
    };
    let agent = |name: &str| Some(To::Agent(name.into()));
    use pb::message_sent::Kind::{KIND_NOTE, KIND_REQUEST, KIND_UNSPECIFIED};
    let effects = [
        message(agent("a"), KIND_NOTE.into(), "first"),
        message(None, KIND_NOTE.into(), "nowhere"),
        message(agent("b"), KIND_UNSPECIFIED.into(), "no kind"),
        // A kind from a newer sender.
        message(agent("b"), 7.into(), "newer kind"),
        message(agent("c"), KIND_REQUEST.into(), "last"),
    ];
    let json = serde_json::json!({
        "kind": "code_execution", "language": "typescript", "source": "",
        "logs": [], "error": null, "calls": [], "messages_omitted": 1,
    })
    .to_string();
    let Some(ToolPresentation::CodeExecution(execution)) =
        presentation_from_proto(Some(&json), &effects)
    else {
        panic!("a code execution")
    };
    let bodies: Vec<_> = execution.messages.iter().map(|m| m.body.as_str()).collect();
    assert_eq!(bodies, ["first", "last"]);
    assert_eq!(execution.messages_omitted, 1);
}

fn script_with_activity() -> ToolPresentation {
    use bruh_core::tool::{
        ActivityCommand, ActivityGroup, ActivityKind, ExploreItem, ScriptActivity,
    };
    use bruh_shell::Action;
    let execution: bruh_core::tool::CodeExecution = serde_json::from_value(serde_json::json!({
        "language": "typescript", "source": "", "logs": [], "error": null, "calls": [],
    }))
    .unwrap();
    let mut execution = Box::new(execution);
    let mut explore = ActivityGroup::new(ActivityKind::Explore);
    explore.calls = 4;
    explore.itemized = vec![0, 1, 2];
    explore.explore = vec![
        ExploreItem {
            action: Action::Read {
                path: "a.rs".into(),
                lines: Some("1-20".into()),
            },
            call: Some(0),
        },
        ExploreItem {
            action: Action::List {
                path: None,
                pattern: Some("*.rs".into()),
            },
            call: None,
        },
        ExploreItem {
            action: Action::Search {
                pattern: "fn main".into(),
                paths: vec!["src".into()],
                glob: Some("*.rs".into()),
            },
            call: Some(2),
        },
        ExploreItem {
            action: Action::Count {
                path: "b.rs".into(),
            },
            call: None,
        },
    ];
    explore.explore_omitted = 3;
    let mut command = ActivityGroup::new(ActivityKind::Command);
    command.calls = 2;
    command.failed = 1;
    command.commands = vec![ActivityCommand {
        command: "cargo build".into(),
        exit: Some(101),
        call: Some(3),
    }];
    command.commands_omitted = 1;
    let mut browser = ActivityGroup::new(ActivityKind::Browser);
    browser.calls = 1;
    browser.pages = vec!["https://example.com/".into()];
    let mut tool = ActivityGroup::new(ActivityKind::Tool);
    tool.calls = 3;
    tool.name = Some("zigbee.list_devices".into());
    execution.activity = Some(ScriptActivity {
        groups: vec![explore, command, browser, tool],
    });
    ToolPresentation::CodeExecution(execution)
}

#[test]
fn a_scripts_activity_travels_as_an_effect_and_comes_back_where_core_keeps_it() {
    let presentation = script_with_activity();
    let (json, effects) = presentation_to_proto(Some(&presentation));
    let [effect] = effects.as_slice() else {
        panic!("one effect: {effects:?}")
    };
    assert_eq!(effect.type_url, pb::ScriptActivity::TYPE_URL);
    // Said once: the presentation JSON beside it no longer carries it.
    let rest: Value = serde_json::from_str(json.as_deref().unwrap()).unwrap();
    assert!(rest.get("activity").is_none(), "{rest}");
    assert_eq!(
        presentation_from_proto(json.as_deref(), &effects),
        Some(presentation.clone())
    );
    // And through proto3 JSON, as a browser reads and writes it.
    let result = pb::ToolResult {
        id: "call".into(),
        presentation_json: json,
        effects,
        ..Default::default()
    };
    let wire = serde_json::to_value(&result).unwrap();
    assert_eq!(wire["effects"][0]["groups"][0]["kind"], "KIND_EXPLORE");
    assert_eq!(back(wire), Some(presentation));
}

#[test]
fn an_activity_kind_or_action_this_side_does_not_know_is_skipped_and_counted() {
    let ToolPresentation::CodeExecution(execution) = script_with_activity() else {
        unreachable!()
    };
    let mut sent = activity_to_proto(execution.activity.as_ref().unwrap());
    sent.groups[1].kind = buffa::EnumValue::Unknown(99);
    sent.groups[2].kind = pb::activity_group::Kind::KIND_UNSPECIFIED.into();
    sent.groups[0].explore[1].action = None;
    let read = activity_from_proto(&sent);
    let kinds: Vec<_> = read.groups.iter().map(|g| g.kind).collect();
    assert_eq!(
        kinds,
        [
            bruh_core::tool::ActivityKind::Explore,
            bruh_core::tool::ActivityKind::Tool
        ]
    );
    assert_eq!(read.groups[0].explore.len(), 3);
    assert_eq!(read.groups[0].explore_omitted, 4);
    assert_eq!(read.groups[1].name.as_deref(), Some("zigbee.list_devices"));
}
