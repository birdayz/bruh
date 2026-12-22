use super::*;
use crate::{LocalStore, private_file};
use bruh_core::item::Image;
use bruh_core::provider::ProviderId;
use bruh_core::session::{AuxiliaryOutcome, ItemShape};
use bruh_core::session_store::SessionStore;
use bruh_core::{Opaque, Synthetic};

fn setup() -> (tempfile::TempDir, LocalStore, std::path::PathBuf, Meta) {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalStore::new(&dir.path().join(".bruh")).unwrap();
    let path = dir.path().join("session.jsonl");
    let meta = Meta {
        provider: ProviderId::new("fixture", "default"),
        model: "model".into(),
        cwd: "project".into(),
    };
    (dir, store, path, meta)
}

#[test]
fn version_three_round_trips_all_item_kinds_and_opaque_but_not_transient_images() {
    let (_dir, store, path, meta) = setup();
    let opaque = Some(Opaque::new(
        "fixture",
        "model",
        serde_json::json!({"signature":"untouched"}),
    ));
    let items = vec![
        Item::user("hello"),
        Item::Reasoning {
            text: "reason".into(),
            opaque: opaque.clone(),
        },
        Item::ToolCall {
            id: "1".into(),
            name: "read".into(),
            args: "{}".into(),
            opaque: opaque.clone(),
        },
        Item::ToolResult {
            id: "1".into(),
            output: "screenshot: /tmp/image.png".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            is_error: false,
            synthetic: Some(Synthetic::MayHaveRun),
            presentation: None,
            elapsed: Some(std::time::Duration::from_millis(90_123)),
            images: vec![Image {
                media_type: "image/png".into(),
                data: "transient".into(),
            }],
        },
        Item::Message {
            role: bruh_core::item::Role::Assistant,
            text: "done".into(),
            origin: None,
            opaque,
        },
        Item::user_from(
            "task complete",
            Some(bruh_core::item::MessageOrigin::Runtime),
        ),
        Item::user_from(
            "checkpoint",
            Some(bruh_core::item::MessageOrigin::Compaction),
        ),
    ];
    let mut writer = store.create(&path, &meta).unwrap();
    for item in &items {
        writer.append(item).unwrap();
    }
    let loaded = load(&path).unwrap();
    assert_eq!(
        serde_json::to_value(&loaded.items).unwrap(),
        serde_json::to_value(&items).unwrap()
    );
    assert!(matches!(&loaded.items[3], Item::ToolResult { images, .. } if images.is_empty()));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("transient"));
    let header: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(header["format"], "bruh-session");
    assert_eq!(header["version"], 3);
    assert_eq!(header["meta"]["model"], "model");
    assert_eq!(
        header["meta"]["provider"],
        serde_json::json!({"type":"fixture","name":"default"})
    );
    assert_eq!(text.lines().count(), items.len() + 1);
}

#[test]
fn typed_results_survive_actual_journal_write_read_and_replay() {
    use bruh_core::tool::{OutputKind, ReadMetadata, ResultMetadata};
    let (_dir, store, path, meta) = setup();
    let body = "\u{feff}first\r\nlast";
    let typed = Item::ToolResult {
        id: "raw".into(),
        output: body.into(),
        output_kind: OutputKind::RawText,
        metadata: ResultMetadata {
            computer: Some("devbox".into()),
            read: Some(Box::new(ReadMetadata {
                path: "/work/a.txt".into(),
                file_bytes: body.len(),
                total_lines: 2,
                start_line: 1,
                start_byte: 0,
                end_byte: body.len(),
                selected_end_byte: body.len(),
                truncated: false,
            })),
            notes: vec!["original note".into()],
        },
        elapsed: None,
        is_error: false,
        synthetic: None,
        presentation: None,
        images: Vec::new(),
    };
    let mut structured = typed.clone();
    let Item::ToolResult {
        output,
        output_kind,
        metadata,
        ..
    } = &mut structured
    else {
        unreachable!();
    };
    *output = serde_json::json!({"answer": 42}).to_string();
    *output_kind = OutputKind::Json;
    metadata.read = None;
    let expected = vec![typed, structured];
    let mut writer = store.create(&path, &meta).unwrap();
    for item in &expected {
        writer.append(item).unwrap();
    }
    let encoded = std::fs::read_to_string(&path).unwrap();
    let record = encoded.lines().nth(1).unwrap();
    let fast = decode::fast_only(record.as_bytes()).unwrap();
    let derived = serde_json::from_str::<Record>(record).unwrap();
    assert!(same(&Ok(fast), &Ok(derived)));
    assert_eq!(load(&path).unwrap().items, expected);
    drop(writer);
    let (_writer, replayed) = store.open_and_load(&path).unwrap();
    assert_eq!(replayed.items, expected);
}

#[test]
fn usage_timing_sits_beside_the_counts_and_is_optional_both_ways() {
    use std::time::Duration;
    let (_dir, store, path, meta) = setup();
    let usage = Usage {
        input: 10,
        cached_input: 4,
        cache_write: 2,
        output: 3,
        reasoning: 1,
    };
    let timed = UsageSample::timed(
        usage,
        Duration::from_millis(1500),
        Some(Duration::from_millis(300)),
    );
    let untimed = UsageSample::from(usage);
    let mut writer = store.create(&path, &meta).unwrap();
    writer
        .append_records(&[
            SessionRecord::Item(Item::user("hi")),
            SessionRecord::Usage(timed.clone()),
            SessionRecord::AuxiliaryUsage(untimed.clone()),
        ])
        .unwrap();
    drop(writer);

    let line = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .nth(1)
        .unwrap()
        .to_owned();
    let batch: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        batch["data"][1]["data"],
        serde_json::json!({"input":10,"cached_input":4,"cache_write":2,"output":3,"reasoning":1,
                           "elapsed_ms":1500,"ttft_ms":300})
    );
    // Unmeasured is absent, not zero.
    assert_eq!(batch["data"][2]["data"].get("elapsed_ms"), None);
    // A reader that predates timing still reads the counts it knows.
    let older: Usage = serde_json::from_value(batch["data"][1]["data"].clone()).unwrap();
    assert_eq!(older, usage);

    let (_writer, loaded) = store.open_and_load(&path).unwrap();
    assert_eq!(
        &loaded.records[1..],
        [
            SessionRecord::Usage(timed),
            SessionRecord::AuxiliaryUsage(untimed)
        ]
    );
    assert_eq!(loaded.usage, [usage, usage]);
}

#[test]
fn thinking_times_round_trip_per_item_and_older_forms_still_read() {
    use std::time::Duration;
    let times = vec![
        Some(Duration::from_millis(1500)),
        None,
        Some(Duration::from_millis(250)),
    ];
    let sample =
        UsageSample::timed(Usage::default(), Duration::from_secs(2), None).thinking(times.clone());
    let stored = serde_json::to_value(super::StoredUsage::from(sample)).unwrap();
    assert_eq!(stored["thinking_ms"], serde_json::json!([1500, null, 250]));
    let back = UsageSample::from(serde_json::from_value::<super::StoredUsage>(stored).unwrap());
    assert_eq!(back.thinking, times);
    // Written briefly before a step's stretches were timed apart.
    let old: super::StoredUsage =
        serde_json::from_value(serde_json::json!({"input":1,"output":1,"thinking_ms":900}))
            .unwrap();
    assert_eq!(
        UsageSample::from(old).thinking,
        [Some(Duration::from_millis(900))]
    );
    // Briefly also a list of numbers, one per stretch.
    let list: super::StoredUsage =
        serde_json::from_value(serde_json::json!({"input":1,"output":1,"thinking_ms":[900, 40]}))
            .unwrap();
    assert_eq!(
        UsageSample::from(list).thinking,
        [
            Some(Duration::from_millis(900)),
            Some(Duration::from_millis(40))
        ]
    );
    // None measured: nothing written.
    let none = serde_json::to_value(super::StoredUsage::from(
        UsageSample::from(Usage::default()),
    ))
    .unwrap();
    assert_eq!(none.get("thinking_ms"), None);
}

#[test]
fn stubbed_result_counts_round_trip_and_are_absent_when_none() {
    let stubbed = bruh_core::stub::Stubbed {
        results: 3,
        bytes: 40_000,
    };
    let sample = UsageSample::from(Usage::default()).stubbed(stubbed);
    let stored = serde_json::to_value(super::StoredUsage::from(sample)).unwrap();
    assert_eq!(stored["stubbed_results"], 3);
    assert_eq!(stored["stubbed_bytes"], 40_000);
    let back = UsageSample::from(serde_json::from_value::<super::StoredUsage>(stored).unwrap());
    assert_eq!(back.stubbed, stubbed);
    let none = serde_json::to_value(super::StoredUsage::from(
        UsageSample::from(Usage::default()),
    ))
    .unwrap();
    assert_eq!(none.get("stubbed_results"), None);
    assert_eq!(none.get("stubbed_bytes"), None);
}

#[test]
fn legacy_result_defaults_survive_actual_journal_replay() {
    let (_dir, store, path, meta) = setup();
    drop(store.create(&path, &meta).unwrap());
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    let record = r#"{"kind":"item","data":{"type":"tool_result","id":"old","output":"{}"}}"#;
    writeln!(file, "{record}").unwrap();
    let (_writer, replayed) = store.open_and_load(&path).unwrap();
    let Item::ToolResult {
        output,
        output_kind,
        metadata,
        ..
    } = &replayed.items[0]
    else {
        unreachable!();
    };
    assert_eq!(output, "{}");
    assert_eq!(*output_kind, bruh_core::tool::OutputKind::Text);
    assert!(metadata.is_empty());
}

#[test]
fn invalid_declared_result_kind_or_metadata_is_rejected_by_fast_and_real_replay() {
    let invalid = [
        r#"{"kind":"item","data":{"type":"tool_result","id":"x","output":"{broken","output_kind":"json"}}"#,
        r#"{"kind":"item","data":{"type":"tool_result","id":"x","output":"x","output_kind":"raw_text"}}"#,
        r#"{"kind":"item","data":{"type":"tool_result","id":"x","output":"x","output_kind":"raw_text","metadata":{"read":{"path":"a","file_bytes":2,"total_lines":1,"start_line":1,"start_byte":0,"end_byte":2,"selected_end_byte":2,"truncated":false}}}}"#,
        r#"{"kind":"item","data":{"type":"tool_result","id":"x","output":"x","output_kind":"future"}}"#,
        r#"{"kind":"item","data":{"type":"tool_result","id":"x","output":"x","metadata":{"read":{"path":"a"}}}}"#,
        r#"{"kind":"item","data":{"type":"tool_result","id":"x","output":"x","metadata":{"read":false}}}"#,
    ];
    for line in invalid {
        assert!(decode::fast_only(line.as_bytes()).is_err(), "{line}");
        assert!(decode::record(line.as_bytes()).is_err(), "{line}");
        assert!(serde_json::from_str::<Record>(line).is_err(), "{line}");
        let (_dir, store, path, meta) = setup();
        drop(store.create(&path, &meta).unwrap());
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, "{line}").unwrap();
        assert!(load(&path).is_err(), "{line}");
        assert!(store.open_and_load(&path).is_err(), "{line}");
    }
}

#[test]
fn auxiliary_diagnostics_reject_bare_or_missing_provider_identities() {
    for provider in [Some(serde_json::json!("fixture")), None] {
        let (_dir, store, path, meta) = setup();
        drop(store.create(&path, &meta).unwrap());
        let mut record = serde_json::json!({
            "kind":"auxiliary",
            "data":{
                "purpose":"diagnostic", "model":"model", "system_bytes":0,
                "request":{"items":0,"messages":0,"reasoning":0,"tool_calls":0,"tool_results":0,"serialized_bytes":0},
                "elapsed_ms":1, "outcome":{"status":"failed","error":"offline"}
            }
        });
        if let Some(provider) = provider {
            record["data"]["provider"] = provider;
        }
        let encoded = serde_json::to_vec(&record).unwrap();
        assert!(decode::record(&encoded).is_err());
        assert!(serde_json::from_slice::<Record>(&encoded).is_err());
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, "{record}").unwrap();
        assert!(load(&path).is_err());
        assert!(store.open_and_load(&path).is_err());
    }
}

#[test]
fn replay_retains_only_latest_projection_but_all_usage_and_diagnostics() {
    let (_dir, store, path, meta) = setup();
    let mut writer = store.create(&path, &meta).unwrap();
    writer.append(&Item::user("discarded")).unwrap();
    writer
        .append_usage(&Usage {
            input: 17,
            ..Default::default()
        })
        .unwrap();
    writer
        .append_auxiliary(&AuxiliaryCall {
            purpose: "compact".into(),
            provider: ProviderId::new("fixture", "default"),
            model: "model".into(),
            system_bytes: 19,
            request: ItemShape::default(),
            elapsed_ms: 30,
            outcome: AuxiliaryOutcome::Failed {
                error: "offline failure".into(),
            },
        })
        .unwrap();
    writer
        .append_compaction(&[Item::user("first summary")])
        .unwrap();
    writer.append(&Item::assistant("also discarded")).unwrap();
    writer
        .append_compaction(&[Item::user("last summary")])
        .unwrap();
    writer
        .append_usage(&Usage {
            input: 27,
            ..Default::default()
        })
        .unwrap();
    writer.append(&Item::assistant("kept")).unwrap();
    let loaded = load(&path).unwrap();
    assert_eq!(
        loaded.items,
        [Item::user("last summary"), Item::assistant("kept")]
    );
    assert_eq!(
        loaded.usage.iter().map(|u| u.input).collect::<Vec<_>>(),
        [17, 27]
    );
    assert!(
        matches!(&loaded.auxiliary[0].outcome, AuxiliaryOutcome::Failed { error } if error == "offline failure")
    );
}

#[test]
fn torn_final_json_is_read_only_on_load_and_removed_before_resuming() {
    let (_dir, store, path, meta) = setup();
    let mut writer = store.create(&path, &meta).unwrap();
    writer.append(&Item::user("before")).unwrap();
    drop(writer);
    let prefix = std::fs::read(&path).unwrap();
    let torn = [
        prefix.clone(),
        br#"{"kind":"item","data":{"type":"message""#.to_vec(),
    ]
    .concat();
    std::fs::write(&path, &torn).unwrap();
    assert_eq!(load(&path).unwrap().items, [Item::user("before")]);
    assert_eq!(std::fs::read(&path).unwrap(), torn);
    let mut writer = store.open(&path).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), prefix);
    writer.append(&Item::assistant("after")).unwrap();
    assert_eq!(
        load(&path).unwrap().items,
        [Item::user("before"), Item::assistant("after")]
    );
}

#[test]
fn a_valid_unterminated_header_or_record_is_preserved() {
    for record in [false, true] {
        let (_dir, store, path, meta) = setup();
        let mut writer = store.create(&path, &meta).unwrap();
        if record {
            writer.append(&Item::user("unterminated")).unwrap();
        }
        drop(writer);
        let mut bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.pop(), Some(b'\n'));
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(load(&path).unwrap().items.len(), usize::from(record));
        let mut writer = store.open(&path).unwrap();
        writer.append(&Item::assistant("after")).unwrap();
        assert_eq!(load(&path).unwrap().items.len(), usize::from(record) + 1);
    }
}

#[test]
fn complete_corrupt_or_unknown_records_are_errors_and_never_repaired_away() {
    for invalid in [
        "{\"kind\":\"item\"\n", // terminated but torn: not a recoverable final fragment
        "{\"kind\":\"future\",\"data\":null}\n",
        "{\"kind\":\"future\",\"data\":null}", // no newline is not permission to drop unknown data
        "{\"kind\":\"compacted\",\"data\":[{\"type\":\"unknown\"}]}\n",
        "\n",
        "{\"kind\":\"item\",\"type\":\"message\",\"role\":\"user\",\"text\":\"old envelope\"}\n",
    ] {
        let (_dir, store, path, meta) = setup();
        drop(store.create(&path, &meta).unwrap());
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(invalid.as_bytes());
        std::fs::write(&path, &bytes).unwrap();
        assert!(load(&path).is_err(), "{invalid}");
        assert!(store.open(&path).is_err(), "{invalid}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn historical_missing_and_future_headers_are_not_runtime_formats() {
    for header in [
        r#"{"kind":"meta","version":1,"provider":{"type":"fixture","name":"default"},"model":"model","cwd":"."}"#,
        r#"{"format":"bruh-session","version":99,"meta":{"provider":{"type":"fixture","name":"default"},"model":"model","cwd":"."}}"#,
        r#"{"kind":"item","data":{"type":"message","role":"user","text":"no header"}}"#,
    ] {
        let (_dir, store, path, _) = setup();
        std::fs::write(&path, format!("{header}\n")).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(load(&path).is_err());
        assert!(store.open(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn no_low_level_constructor_can_truncate_existing_contents() {
    let (_dir, _store, path, meta) = setup();
    std::fs::write(&path, b"precious").unwrap();
    assert!(private_file(&path).is_err());
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    assert!(Journal::create(file, &meta).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"precious");
}

#[test]
fn a_failed_append_poisons_the_writer_until_it_is_reopened() {
    let (_dir, _store, path, meta) = setup();
    let mut journal = Journal::create(private_file(&path).unwrap(), &meta).unwrap();
    let original = std::fs::read(&path).unwrap();
    // A read-only descriptor is a deterministic write failure, without filling a disk.
    journal.file = File::open(&path).unwrap();
    assert!(
        journal
            .append(&Record::Item(Item::user("fails").into()))
            .is_err()
    );
    journal.file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let error = journal
        .append(&Record::Item(Item::user("must not retry here").into()))
        .unwrap_err();
    assert!(error.to_string().contains("close and reopen"));
    assert_eq!(std::fs::read(&path).unwrap(), original);
    let (mut reopened, _) = Journal::open(journal.file).unwrap();
    reopened
        .append(&Record::Item(Item::user("recovered").into()))
        .unwrap();
    assert_eq!(load(&path).unwrap().items, [Item::user("recovered")]);
}

#[test]
fn creation_cannot_write_a_header_its_own_reader_rejects_as_oversized() {
    let (_dir, _store, path, mut meta) = setup();
    meta.model = "x".repeat(HEADER_LIMIT);
    assert!(Journal::create(private_file(&path).unwrap(), &meta).is_err());
    assert!(std::fs::read(&path).unwrap().is_empty());
}

#[test]
fn atomic_plugin_batches_preserve_unknown_namespaces_and_superseded_source_records() {
    let (_dir, store, path, meta) = setup();
    let mut writer = store.create(&path, &meta).unwrap();
    let first = vec![
        SessionRecord::Item(Item::user("before")),
        SessionRecord::Plugin(PluginRecord::new(
            "not-installed-here",
            7,
            serde_json::json!({"snapshot":"exact"}),
        )),
    ];
    writer.append_records(&first).unwrap();
    writer
        .append_records(&[SessionRecord::Compacted(vec![Item::user("summary")])])
        .unwrap();
    let loaded = store.load(&path).unwrap();
    assert_eq!(&loaded.records[..2], &first);
    assert_eq!(loaded.items, vec![Item::user("summary")]);
    let source = std::fs::read_to_string(&path).unwrap();
    let batch: serde_json::Value = serde_json::from_str(source.lines().nth(1).unwrap()).unwrap();
    assert_eq!(batch["kind"], "batch");
    assert_eq!(batch["data"][1]["data"]["type"], "plugin");
    drop(writer);
    // A torn batch cannot expose its completed first child as a committed item.
    let stable = std::fs::read(&path).unwrap();
    let mut torn = stable.clone();
    torn.extend_from_slice(br#"{"kind":"batch","data":[{"kind":"item","data":{"type":"message","role":"user","text":"not committed"}},"#);
    std::fs::write(&path, torn).unwrap();
    assert_eq!(store.load(&path).unwrap().records, loaded.records);
    drop(store.open(&path).unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), stable);
}

/// Equal outcomes, compared through the codec since `Record` has no `PartialEq`.
fn same(a: &serde_json::Result<Record>, b: &serde_json::Result<Record>) -> bool {
    match (a, b) {
        (Ok(a), Ok(b)) => serde_json::to_value(a).unwrap() == serde_json::to_value(b).unwrap(),
        (Err(_), Err(_)) => true,
        _ => false,
    }
}

#[test]
fn the_fast_decoder_agrees_with_the_derived_one_and_takes_the_journals_own_order() {
    let opaque = r#"{"provider":"p","model":"m","value":{"z":[1,2.5,null],"a":{"b":"c"}}}"#;
    let canonical = [
        r#"{"kind":"item","data":{"type":"message","role":"user","text":"hi\n\"there\""}}"#.to_string(),
        format!(r#"{{"kind":"item","data":{{"type":"message","role":"assistant","text":"x","origin":"runtime","opaque":{opaque}}}}}"#),
        format!(r#"{{"kind":"item","data":{{"type":"reasoning","text":"","opaque":{opaque}}}}}"#),
        r#"{"kind":"item","data":{"type":"reasoning"}}"#.to_string(),
        format!(r#"{{"kind":"item","data":{{"type":"tool_call","id":"1","name":"bash","args":"{{\"a\":1}}","opaque":{opaque}}}}}"#),
        r#"{"kind":"item","data":{"type":"tool_result","id":"1","output":"ok","elapsed":{"secs":1,"nanos":5},"is_error":true,"synthetic":"may_have_run"}}"#.to_string(),
        r#"{"kind":"item","data":{"type":"tool_result","id":"1","output":"ok"}}"#.to_string(),
        r#"{"kind":"item","data":{"type":"plugin","plugin":"skills","version":1,"payload":{"k":[true]}}}"#.to_string(),
        r#"{"kind":"batch","data":[{"kind":"item","data":{"type":"message","role":"user","text":"a"}},{"kind":"usage","data":{"input":3}}]}"#.to_string(),
        r#"{"kind":"usage","data":{"input":1,"cached_input":2,"cache_write":0,"output":4,"reasoning":1}}"#.to_string(),
        r#"{"kind":"auxiliary_usage","data":{}}"#.to_string(),
        r#"{"kind":"usage","data":{"input":1,"cached_input":0,"cache_write":0,"output":4,"reasoning":0,"elapsed_ms":1500,"ttft_ms":300}}"#.to_string(),
        r#"{"kind":"auxiliary_usage","data":{"input":2,"elapsed_ms":9}}"#.to_string(),
        r#"{"kind":"execution","data":{"call_id":"outer","calls":[{"name":"read","arguments":"{}","result":"excerpt [trace truncated]","is_error":false}]}}"#.to_string(),
        r#"{"kind":"auxiliary","data":{"purpose":"p","provider":{"type":"fixture","name":"default"},"model":"m","system_bytes":1,"request":{"items":0,"messages":0,"reasoning":0,"tool_calls":0,"tool_results":0,"serialized_bytes":0},"elapsed_ms":2,"outcome":{"status":"failed","error":"e"}}}"#.to_string(),
        r#"{"kind":"compacted","data":[{"type":"message","role":"user","text":"s","origin":"compaction"}]}"#.to_string(),
        r#"{"kind":"compacted","data":[]}"#.to_string(),
    ];
    for line in &canonical {
        let fast = decode::fast_only(line.as_bytes());
        assert!(fast.is_ok(), "{line}: {:?}", fast.err());
        let derived = serde_json::from_slice::<Record>(line.as_bytes());
        assert!(same(&fast, &derived), "{line}");
    }
    // Other orders, fields and mistakes: whatever the fast path makes of them,
    // the answer is the derived decoder's.
    let other = [
        r#"{"data":{"type":"message","role":"user","text":"data first"},"kind":"item"}"#,
        r#"{"kind":"item","data":{"role":"user","type":"message","text":"tag second"}}"#,
        r#"{"kind":"item","data":{"type":"message","role":"user","text":"t","unknown":[1]}}"#,
        r#"{"kind":"item","data":{"type":"tool_result","id":"1","output":"o","presentation":{},"images":[]}}"#,
        r#"{"kind":"item","data":{"type":"message","role":"user","text":"t","origin":null,"opaque":null}}"#,
        r#"{"kind":"item","data":{"type":"message","role":"user","text":"t","type":"message"}}"#,
        r#"{"kind":"item","data":{"type":"message","role":"user"}}"#,
        r#"{"kind":"item","data":{"type":"plugin","plugin":"p","version":1,"payload":1,"extra":1}}"#,
        r#"{"kind":"item","data":{"type":"plugin","plugin":"p","version":1,"payload":1,"type":"plugin"}}"#,
        r#"{"kind":"item","data":{"type":"unknown"}}"#,
        r#"{"kind":"item","data":{"type":7}}"#,
        r#"{"kind":"item","data":{"type":"message","role":"user","text":"t"},"extra":1}"#,
        r#"{"kind":"item","kind":"usage","data":{}}"#,
        r#"{"kind":"future","data":null}"#,
        r#"{"kind":"compacted","data":[{"type":"plugin","plugin":"p","version":1,"payload":1}]}"#,
        r#"{"kind":"batch","data":[{"kind":"batch","data":[]}]}"#,
        r#"{"kind":"item","data":{"type":"message","role":"user","text":"t"}} trailing"#,
        r#"{"kind":"item","data":{"type":"message""#,
        r#"[]"#,
        "",
    ];
    for line in other {
        let derived = serde_json::from_slice::<Record>(line.as_bytes());
        assert!(same(&decode::record(line.as_bytes()), &derived), "{line}");
        if let Ok(fast) = decode::fast_only(line.as_bytes()) {
            assert!(
                same(&Ok(fast), &derived),
                "fast path accepted {line} differently"
            );
        }
    }
}

/// Small enough that reads end mid-record and records span shares, which
/// finish out of order on several threads.
fn tiny() -> Decoding {
    Decoding {
        block: 7,
        min_share: 50,
        threads: 4,
    }
}

fn line_at_a_time() -> Decoding {
    Decoding {
        block: 1 << 20,
        min_share: usize::MAX,
        threads: 1,
    }
}

fn scanned(path: &std::path::Path, decoding: &Decoding) -> Result<(Vec<SessionRecord>, u64, bool)> {
    let mut records = Vec::new();
    let scan = scan_with(&File::open(path)?, decoding, |record| {
        record.flatten(&mut records)
    })?;
    Ok((records, scan.valid_end, scan.terminated))
}

fn varied_journal() -> (tempfile::TempDir, std::path::PathBuf) {
    let (dir, store, path, meta) = setup();
    let mut writer = store.create(&path, &meta).unwrap();
    for n in 0..300 {
        let text = "é\"\\\n".repeat(n % 37);
        writer.append(&Item::user(format!("{n} {text}"))).unwrap();
        if n % 7 == 0 {
            writer
                .append_records(&[
                    SessionRecord::Item(Item::assistant(text.clone())),
                    SessionRecord::Usage(Usage::default().into()),
                ])
                .unwrap();
        }
        if n % 50 == 49 {
            writer.append_compaction(&[Item::user(text)]).unwrap();
        }
    }
    drop(writer);
    (dir, path)
}

#[test]
fn windows_decoded_in_parallel_read_exactly_what_one_line_at_a_time_does() {
    let (_dir, path) = varied_journal();
    let whole = std::fs::read(&path).unwrap();
    let expected = scanned(&path, &line_at_a_time()).unwrap();
    assert_eq!(expected.0.len(), 300 + 43 * 2 + 6);
    assert_eq!(scanned(&path, &tiny()).unwrap(), expected);
    // A complete final record without its newline, then a torn one.
    std::fs::write(&path, &whole[..whole.len() - 1]).unwrap();
    let unterminated = scanned(&path, &line_at_a_time()).unwrap();
    assert!(!unterminated.2);
    assert_eq!(scanned(&path, &tiny()).unwrap(), unterminated);
    std::fs::write(&path, [&whole[..], br#"{"kind":"item","data":{"#].concat()).unwrap();
    assert_eq!(scanned(&path, &tiny()).unwrap(), expected);
}

#[test]
fn records_encoded_on_several_threads_are_the_lines_one_thread_writes_in_order() {
    let (_dir, path) = varied_journal();
    let records = load(&path).unwrap().records;
    let one = encode_lines(&records, 1).unwrap().concat();
    assert_eq!(encode_lines(&records, 3).unwrap().concat(), one);
    let lines: Vec<&[u8]> = one.split_inclusive(|b| *b == b'\n').collect();
    assert_eq!(lines.len(), records.len(), "one line for every record");
    let mut decoded = Vec::new();
    for line in lines {
        decode::record(line).unwrap().flatten(&mut decoded).unwrap();
    }
    assert_eq!(decoded, records);
    assert!(encode_lines(&[], 3).unwrap().concat().is_empty());
}

#[test]
fn the_first_failure_in_file_order_is_the_one_reported_with_its_offset() {
    let (_dir, path) = varied_journal();
    let whole = std::fs::read(&path).unwrap();
    let lines: Vec<&[u8]> = whole.split_inclusive(|b| *b == b'\n').collect();
    let offset = |line: usize| lines[..line].iter().map(|l| l.len()).sum::<usize>();
    let with = |replaced: &[(usize, &[u8])]| {
        let mut lines = lines.clone();
        for (at, line) in replaced {
            lines[*at] = line;
        }
        std::fs::write(&path, lines.concat()).unwrap();
    };
    let failure = |decoding: &Decoding| format!("{:#}", scanned(&path, decoding).unwrap_err());
    let malformed: &[u8] = b"{\"kind\":\"item\"}\n";
    let empty_batch: &[u8] = b"{\"kind\":\"batch\",\"data\":[]}\n";

    with(&[(250, malformed)]);
    let reported = failure(&tiny());
    assert!(
        reported.contains(&format!("at byte {}", offset(250))),
        "{reported}"
    );
    assert_eq!(reported, failure(&line_at_a_time()));

    with(&[(40, empty_batch), (250, malformed)]);
    assert!(failure(&tiny()).contains("empty journal batch"));
    with(&[(40, malformed), (250, empty_batch)]);
    assert!(failure(&tiny()).contains(&format!("at byte {}", offset(40))));
}

#[test]
fn opening_and_loading_together_reads_once_what_open_then_load_would() {
    let (_dir, store, _, _) = setup();
    let (source_dir, source) = varied_journal();
    let whole = std::fs::read(&source).unwrap();
    for bytes in [
        whole.clone(),
        whole[..whole.len() - 1].to_vec(),
        [&whole[..], br#"{"kind":"item","data":{"#].concat(),
    ] {
        let separate = source_dir.path().join("separate.jsonl");
        let together = source_dir.path().join("together.jsonl");
        std::fs::write(&separate, &bytes).unwrap();
        std::fs::write(&together, &bytes).unwrap();
        drop(store.open(&separate).unwrap());
        let expected = load(&separate).unwrap();
        let (writer, loaded) = store.open_and_load(&together).unwrap();
        drop(writer);
        assert_eq!(loaded.records, expected.records);
        assert_eq!(loaded.items, expected.items);
        assert_eq!(loaded.usage, expected.usage);
        assert_eq!(
            std::fs::read(&together).unwrap(),
            std::fs::read(&separate).unwrap()
        );
    }
    // A malformed journal is refused before anything is truncated or terminated.
    let broken = source_dir.path().join("broken.jsonl");
    let bytes = [
        &whole[..],
        b"{\"kind\":\"future\",\"data\":null}\n{\"kind\":",
    ]
    .concat();
    std::fs::write(&broken, &bytes).unwrap();
    assert!(store.open_and_load(&broken).is_err());
    assert_eq!(std::fs::read(&broken).unwrap(), bytes);
}
