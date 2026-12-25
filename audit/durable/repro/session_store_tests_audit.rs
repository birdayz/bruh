//! AUDIT (throwaway reproduction, not part of the repository).
//!
//! 1. Checks the codec assumptions of the Lean model `Bruh.Durable.Journal`
//!    against the real journal: for every byte prefix of a real journal,
//!    replay yields exactly the batches whose line is complete, and reopening
//!    leaves exactly those lines.
//! 2. Reproduces the working-index race between "this journal is settled,
//!    forget it" and a turn that starts in between.

use std::path::Path;

use bruh_core::durable::{Durable, Fact, Outcome, StartedTask};
use bruh_core::provider::ProviderId;
use bruh_core::session::{Meta, SessionRecord, UsageSample};
use bruh_core::session_store::SessionStore;
use bruh_core::{Item, Usage};
use bruh_session_store::JsonlStore;

fn meta() -> Meta {
    Meta {
        provider: ProviderId::default_instance("test"),
        model: "model".into(),
        cwd: "/work".into(),
    }
}

fn result(id: &str, output: &str) -> Item {
    Item::ToolResult {
        id: id.into(),
        output: output.into(),
        output_kind: Default::default(),
        metadata: Default::default(),
        elapsed: Some(std::time::Duration::from_millis(1500)),
        is_error: false,
        presentation: None,
        synthetic: None,
        images: Vec::new(),
    }
}

fn call(id: &str, name: &str, args: &str) -> Item {
    Item::ToolCall {
        id: id.into(),
        name: name.into(),
        args: args.into(),
        opaque: None,
    }
}

/// Batches shaped like the ones an agent commits, with text that stresses the
/// encoder: newlines, quotes, backslashes, control characters, multi-byte
/// characters, numbers and nested JSON in strings.
fn batches() -> Vec<Vec<SessionRecord>> {
    use SessionRecord::{Compacted, Durable as F, Item as I, Usage as U};
    let nasty = "line one\nline two\r\n\ttab \"quoted\" back\\slash \u{0001}\u{001f} üñî 漢字 🦀 {\"a\":[1,2.5,-3e7,true,null]} }}]]\n";
    vec![
        vec![F(Fact::TurnStarted), I(Item::user(nasty)), F(Fact::InputAccepted { ids: vec!["3f6c-1".into()] })],
        vec![
            I(Item::Reasoning { text: "thinking\n…".into(), opaque: None }),
            I(Item::assistant("I will run two things.\n")),
            I(call("toolu_01", "bash", "{\"command\":\"printf 'a\\\\nb' && echo \\\"x\\\"\"}")),
            I(call("toolu_02", "read", "{\"path\":\"/tmp/ü\"}")),
            U(UsageSample::from(Usage::default())),
        ],
        vec![F(Fact::CallsStarted { ids: vec!["toolu_01".into(), "toolu_02".into()] })],
        vec![I(result("toolu_01", nasty))],
        vec![
            I(result("toolu_02", "")),
            F(Fact::TaskStarted(StartedTask {
                id: "owner:1".into(),
                tool: "bash".into(),
                args: "{\"command\":\"sleep 1\",\"background\":true}".into(),
                call: Some("toolu_01".into()),
                journal: "/home/u/.bruh/sessions/a.jsonl".into(),
            })),
        ],
        vec![F(Fact::Resumed { attempt: 2 })],
        vec![F(Fact::RequestAccepted { from: "root".into(), id: "7".into() }), F(Fact::RequestHeld { id: "7".into(), task: "owner:1".into() })],
        vec![F(Fact::TaskNotified { ids: vec!["owner:1".into()] }), F(Fact::TaskSettled { ids: vec!["owner:1".into()] }), F(Fact::Replied { id: "7".into() })],
        vec![Compacted(vec![Item::user("summary \"so far\"\n"), Item::assistant("ok")])],
        vec![I(Item::assistant("done ✓")), U(UsageSample::from(Usage::default()))],
        vec![F(Fact::TurnEnded(Outcome::Failed { reason: "kept\ncrashing".into() }))],
        vec![F(Fact::TurnEnded(Outcome::Done))],
    ]
}

fn len(path: &Path) -> usize {
    std::fs::metadata(path).unwrap().len() as usize
}

#[test]
fn audit_every_prefix_of_a_journal_replays_whole_batches() {
    let home = tempfile::tempdir().unwrap();
    let store = JsonlStore::new(home.path()).unwrap();
    let sessions = home.path().canonicalize().unwrap().join("sessions");
    let path = sessions.join("a.jsonl");
    let mut writer = store.create(&path, &meta()).unwrap();
    let batches = batches();
    // ends[i] is the file length before batch i; ends[n] the final length.
    let mut ends = vec![len(&path)];
    for batch in &batches {
        writer.append_records(batch).unwrap();
        ends.push(len(&path));
    }
    drop(writer);
    let full = std::fs::read(&path).unwrap();
    assert_eq!(full.len(), *ends.last().unwrap());

    // enc_no_nl: every committed line holds exactly one newline, its last byte.
    for window in ends.windows(2) {
        let line = &full[window[0]..window[1]];
        assert_eq!(line.iter().filter(|b| **b == b'\n').count(), 1);
        assert_eq!(line.last(), Some(&b'\n'));
    }

    let cut_path = sessions.join("cut.jsonl");
    let mut checked = 0;
    let mut reopened = 0;
    for cut in ends[0]..=full.len() {
        // The batches whose line is complete at this cut, with or without its
        // newline (a line's newline is its last byte).
        let k = (0..batches.len()).filter(|i| ends[i + 1] - 1 <= cut).count();
        let expected: Vec<SessionRecord> = batches[..k].iter().flatten().cloned().collect();

        // Read-only replay (`load`): never modifies the file.
        std::fs::write(&cut_path, &full[..cut]).unwrap();
        let loaded = bruh_session_store::load(&cut_path)
            .unwrap_or_else(|e| panic!("cut {cut}: load failed: {e:#}"));
        assert_eq!(loaded.records, expected, "cut {cut}: replayed records");
        assert_eq!(std::fs::read(&cut_path).unwrap(), &full[..cut]);
        checked += 1;

        // Reopening for writing: leaves exactly the complete lines, and the
        // journal continues from there. (Every cut in the last three batches
        // and a sample elsewhere: each reopen syncs.)
        if cut >= ends[batches.len() - 3] || cut % 17 == 0 {
            let (mut writer, loaded) = store
                .open_and_load(&cut_path)
                .unwrap_or_else(|e| panic!("cut {cut}: open failed: {e:#}"));
            assert_eq!(loaded.records, expected, "cut {cut}: reopened records");
            assert_eq!(std::fs::read(&cut_path).unwrap(), &full[..ends[k]], "cut {cut}: file after reopen");
            // Idempotent: a second reopen changes nothing.
            drop(writer);
            let (w2, again) = store.open_and_load(&cut_path).unwrap();
            assert_eq!(again.records, expected);
            assert_eq!(std::fs::read(&cut_path).unwrap(), &full[..ends[k]]);
            writer = w2;
            // And appending after recovery lands on a clean line boundary.
            let more = SessionRecord::Item(Item::user("after"));
            writer.append_records(std::slice::from_ref(&more)).unwrap();
            drop(writer);
            let after = bruh_session_store::load(&cut_path).unwrap();
            let mut want = expected.clone();
            want.push(more);
            assert_eq!(after.records, want, "cut {cut}: records after appending");
            reopened += 1;
        }
        std::fs::remove_file(&cut_path).unwrap();
    }
    eprintln!(
        "journal of {} bytes, {} batches: {checked} prefixes replayed, {reopened} reopened and appended to",
        full.len(),
        batches.len()
    );
}

#[test]
fn audit_forgetting_a_settled_journal_races_with_a_turn_that_starts() {
    let home = tempfile::tempdir().unwrap();
    let store = JsonlStore::new(home.path()).unwrap();
    let path = home.path().canonicalize().unwrap().join("sessions").join("b.jsonl");
    // An earlier turn ran and ended; its marker is still in the index (stale:
    // for instance the process died between `TurnEnded` and the unmark).
    let mut writer = store.create(&path, &meta()).unwrap();
    writer
        .append_records(&[
            SessionRecord::Durable(Fact::TurnStarted),
            SessionRecord::Item(Item::user("hi")),
            SessionRecord::Item(Item::assistant("hello")),
            SessionRecord::Durable(Fact::TurnEnded(Outcome::Done)),
        ])
        .unwrap();
    writer.set_working(true).unwrap();
    drop(writer);
    assert_eq!(store.working().unwrap(), vec![path.clone()]);

    // The daemon's scan (`adopt_one` -> `settled`, crates/web/src/adopt.rs:159,187-203):
    // the journal folds to no work and nothing is queued, so it will forget it.
    let loaded = store.load(&path).unwrap();
    let queued = !store.durable_inbox(&path).unwrap().list().unwrap().is_empty();
    assert!(!Durable::fold(&loaded.records).needs_work_at(&path) && !queued);

    // Meanwhile another executor (a terminal on its embedded host) opens the
    // journal, starts a turn (`commit_state` -> `track_working` ->
    // `set_working(true)`: the marker is already there) and is killed.
    let (mut writer, _) = store.open_and_load(&path).unwrap();
    writer
        .append_records(&[
            SessionRecord::Durable(Fact::TurnStarted),
            SessionRecord::Item(Item::user("again")),
        ])
        .unwrap();
    writer.set_working(true).unwrap();
    drop(writer);

    // The daemon now forgets what it found settled (adopt.rs:160, 206-217).
    store.forget_working(&path).unwrap();

    // The journal says a turn is running, and no executor is pointed at it.
    assert!(Durable::fold(&store.load(&path).unwrap().records).working);
    assert!(store.working().unwrap().is_empty());
    eprintln!("working journal {} is not in the working index", path.display());
}
