use super::*;
use bruh_core::tool::Diff;
use serde_json::Value;

/// The message, when `any` holds one of that type and it decodes.
fn unpack<M: Message + MessageName>(any: &Any) -> Option<M> {
    any.unpack_if::<M>(M::TYPE_URL).ok().flatten()
}

/// `json`, read as the protocol's message, holds every effect of
/// `presentation` as its own message and the rest in the JSON beside them:
/// nothing is lost on the way through proto3 JSON.
#[track_caller]
fn sends_whole(presentation: &ToolPresentation, json: Value) {
    let result: pb::ToolResult = serde_json::from_value(json).unwrap();
    let (rest, effects) = presentation_to_proto(Some(presentation));
    assert_eq!(result.presentation_json, rest);
    assert_eq!(result.effects, effects);
}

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

#[test]
fn commits_and_pushes_travel_as_effects_with_every_field() {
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
    let ToolPresentation::Command(command) = presentation else {
        panic!("a command")
    };
    let result: pb::ToolResult = serde_json::from_value(json).unwrap();
    let commits: Vec<pb::Commit> = result.effects[..2].iter().filter_map(unpack).collect();
    assert_eq!(
        commits,
        command
            .commits
            .iter()
            .map(commit_to_proto)
            .collect::<Vec<_>>()
    );
    for (sent, commit) in commits.iter().zip(&command.commits) {
        assert_eq!(
            (
                sent.hash.as_str(),
                sent.subject.as_str(),
                sent.files.len(),
                sent.added as usize,
                sent.removed as usize
            ),
            (
                commit.hash.as_str(),
                commit.subject.as_str(),
                commit.files.len(),
                commit.added,
                commit.removed
            )
        );
    }
    let push = unpack::<pb::Push>(&result.effects[2]).unwrap();
    assert_eq!(push, push_to_proto(&command.pushes[0]));
    assert_eq!(
        (push.remote.as_str(), push.branch.as_str(), push.to.as_str()),
        (
            command.pushes[0].remote.as_str(),
            command.pushes[0].branch.as_str(),
            command.pushes[0].to.as_str()
        )
    );
}

#[test]
fn a_test_run_travels_as_an_effect() {
    let (presentation, json, fixture) = wire(
        include_str!("../../core/src/fixtures/test-report-presentation.json"),
        "ui/src/components/test-report-result.json",
    );
    assert_eq!(json, fixture, "the web's fixture is stale");
    assert_eq!(json["effects"][0]["@type"], pb::TestReport::TYPE_URL);
    let rest: Value = serde_json::from_str(json["presentationJson"].as_str().unwrap()).unwrap();
    assert!(rest.get("tests").is_none(), "{rest}");
    let ToolPresentation::Command(command) = presentation else {
        panic!("a command")
    };
    let report = command.tests.unwrap();
    let result: pb::ToolResult = serde_json::from_value(json).unwrap();
    let sent = unpack::<pb::TestReport>(&result.effects[0]).unwrap();
    assert_eq!(sent, test_report_to_proto(&report));
    assert_eq!(sent.failures.len(), report.failures.len());
    assert_eq!(sent.suites.len(), report.suites.len());
}

#[test]
fn a_script_sends_every_test_run() {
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
    let (json, effects) = presentation_to_proto(Some(&presentation));
    let passed: Vec<_> = effects
        .iter()
        .filter_map(unpack::<pb::TestReport>)
        .map(|report| report.passed)
        .collect();
    assert_eq!(passed, [1, 2]);
    assert!(!json.unwrap().contains("\"tests\""));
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
    assert_eq!(
        serde_json::from_str::<ToolPresentation>(&json.unwrap()).unwrap(),
        diff
    );
    assert_eq!(presentation_to_proto(None), (None, Vec::new()));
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

/// A script's schedule changes travel as `Schedule` effects, every field
/// there, times as Timestamps.
#[test]
fn schedule_changes_travel_typed() {
    use bruh_core::tool::{
        ScheduleAction, ScheduleChange, ScheduleField, ScheduleState, ScheduleTarget,
        ScheduleTiming,
    };
    use pb::__buffa::oneof::schedule::Timing;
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
    let (json, effects) = presentation_to_proto(Some(&presentation));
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
    assert_eq!(wire["id"], "7c1e");
    assert_eq!(wire["name"], "Hourly status check");
    assert_eq!(wire["message"], "Check the build.");
    assert_eq!(
        wire["upcoming"],
        serde_json::json!(["2027-01-15T09:00:00.123Z", "2027-01-15T10:00:00.123Z"])
    );
    let ToolPresentation::CodeExecution(execution) = presentation else {
        unreachable!()
    };
    let sent: Vec<pb::Schedule> = effects.iter().filter_map(unpack).collect();
    assert_eq!(
        sent,
        execution
            .schedules
            .iter()
            .map(schedule_to_proto)
            .collect::<Vec<_>>()
    );
    for (sent, change) in sent.iter().zip(&execution.schedules) {
        assert_eq!(sent.changed.len(), change.changed.len());
        assert_eq!(sent.upcoming.len(), change.upcoming.len());
        assert!(sent.previous.is_set());
    }
    assert!(matches!(&sent[1].timing, Some(Timing::At(at)) if at == "2027-01-19T14:30:00+01:00"));
    assert_eq!(
        sent[1].action.as_known(),
        Some(pb::schedule::Action::Created)
    );
}

/// A time no protobuf Timestamp holds costs its field, not the response.
#[test]
fn a_time_past_year_9999_is_left_out_not_fatal() {
    let change: bruh_core::tool::ScheduleChange = serde_json::from_value(serde_json::json!({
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
    assert_eq!(json["name"], "Far");
    let sent = unpack::<pb::Schedule>(&effects[0]).unwrap();
    assert!(!sent.next_at.is_set());
    assert!(
        matches!(&sent.timing, Some(pb::__buffa::oneof::schedule::Timing::At(at)) if at == "9999-12-31T23:59:59-01:00")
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
    sends_whole(&presentation, json);
}

/// A skill load as a browser receives it: the direct `skills` tool's
/// presentation is only its kind, and the load travels typed beside it.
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
    sends_whole(&presentation, json);
}

/// A script's loads travel as typed effects in the order it made them, and
/// its presentation JSON keeps only the count of those not listed.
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
    sends_whole(&presentation, json);
}

/// A script's messages travel as typed effects in the order it sent them: to
/// an agent and to a session, a note and requests, an awaited answer and a
/// failure; its presentation JSON keeps only the count of those not listed.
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
    sends_whole(&presentation, json);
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
fn a_scripts_activity_travels_as_an_effect_with_every_group() {
    let presentation = script_with_activity();
    let (json, effects) = presentation_to_proto(Some(&presentation));
    let [effect] = effects.as_slice() else {
        panic!("one effect: {effects:?}")
    };
    assert_eq!(effect.type_url, pb::ScriptActivity::TYPE_URL);
    // Said once: the presentation JSON beside it no longer carries it.
    let rest: Value = serde_json::from_str(json.as_deref().unwrap()).unwrap();
    assert!(rest.get("activity").is_none(), "{rest}");
    let sent = unpack::<pb::ScriptActivity>(effect).unwrap();
    use pb::activity_group::Kind;
    let kinds: Vec<_> = sent.groups.iter().map(|g| g.kind.as_known()).collect();
    assert_eq!(
        kinds,
        [
            Some(Kind::KIND_EXPLORE),
            Some(Kind::KIND_COMMAND),
            Some(Kind::KIND_BROWSER),
            Some(Kind::KIND_TOOL)
        ]
    );
    let calls: Vec<_> = sent.groups.iter().map(|g| g.calls).collect();
    assert_eq!(calls, [4, 2, 1, 3]);
    let [explore, command, browser, tool] = sent.groups.as_slice() else {
        unreachable!()
    };
    assert_eq!(explore.itemized, [0, 1, 2]);
    assert_eq!(explore.explore.len(), 4);
    assert!(explore.explore.iter().all(|item| item.action.is_some()));
    assert_eq!(
        explore
            .explore
            .iter()
            .map(|item| item.call)
            .collect::<Vec<_>>(),
        [Some(0), None, Some(2), None]
    );
    assert_eq!(explore.explore_omitted, 3);
    assert_eq!(command.failed, 1);
    assert_eq!(
        command
            .commands
            .iter()
            .map(|c| (c.command.as_str(), c.exit, c.call))
            .collect::<Vec<_>>(),
        [("cargo build", Some(101), Some(3))]
    );
    assert_eq!(command.commands_omitted, 1);
    assert_eq!(browser.pages, ["https://example.com/"]);
    assert_eq!(tool.name, "zigbee.list_devices");
    // And through proto3 JSON, as a browser reads and writes it.
    let result = pb::ToolResult {
        id: "call".into(),
        presentation_json: json,
        effects,
        ..Default::default()
    };
    let wire = serde_json::to_value(&result).unwrap();
    assert_eq!(wire["effects"][0]["groups"][0]["kind"], "KIND_EXPLORE");
    sends_whole(&presentation, wire);
}
