use super::*;
use crate::{JsonlStore, LocalStore};
use bruh_core::session::{ExecutionTrace, Meta};
use bruh_core::session_store::{SessionQuery, SessionStore};
use bruh_core::tool::ActivityKind;

fn meta() -> Meta {
    Meta {
        provider: bruh_core::provider::ProviderId::new("fixture", "default"),
        model: "model".into(),
        cwd: "/project".into(),
    }
}

fn call(execution: &str, ordinal: u64, kind: ActivityKind, name: Option<&str>) -> LoggedCall {
    let tool = name.unwrap_or("read");
    LoggedCall::admitted(execution, ordinal, tool, &format!("{{\"n\":{ordinal}}}")).settled(
        vec![CallGroup {
            kind,
            name: name.map(str::to_owned),
        }],
        &format!("result {ordinal}"),
        ordinal.is_multiple_of(7),
        None,
        Some(ordinal),
    )
}

fn each_backend(test: impl Fn(&dyn SessionStore, &Path)) {
    for sqlite in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store: Box<dyn SessionStore> = if sqlite {
            Box::new(LocalStore::new(dir.path()).unwrap())
        } else {
            Box::new(JsonlStore::new(dir.path()).unwrap())
        };
        test(store.as_ref(), dir.path());
    }
}

#[test]
fn every_call_pages_back_in_order_and_by_group_from_either_backend() {
    each_backend(|store, home| {
        let path = home.join("sessions/s.jsonl");
        let writer = store.create(&path, &meta()).unwrap();
        let log = writer.call_log().expect("a local journal keeps a call log");
        // Settled out of order, in two batches, beside another execution.
        let mut calls: Vec<_> = (0..300)
            .rev()
            .map(|n| {
                let kind = if n % 3 == 0 {
                    ActivityKind::Command
                } else {
                    ActivityKind::Explore
                };
                call("toolu_1", n, kind, None)
            })
            .collect();
        calls.push(call("other|id", 0, ActivityKind::Tool, Some("zigbee.list")));
        calls.push(call("other|id", 1, ActivityKind::Tool, Some("zigbee.set")));
        let (first, second) = calls.split_at(120);
        log.append(first).unwrap();
        log.append(second).unwrap();

        // A reader without the lease sees the same log.
        let reader = store.call_log(writer.path()).unwrap();
        let mut seen = Vec::new();
        let mut offset = 0;
        loop {
            let page = reader.page("toolu_1", None, offset, 1000).unwrap().unwrap();
            assert_eq!(page.total, 300);
            assert!(page.calls.len() <= CALL_PAGE_LIMIT);
            if page.calls.is_empty() {
                break;
            }
            offset += page.calls.len();
            seen.extend(page.calls);
        }
        assert_eq!(
            seen.iter().map(|c| c.ordinal).collect::<Vec<_>>(),
            (0..300).collect::<Vec<_>>()
        );
        assert_eq!(seen[5].arguments, "{\"n\":5}");
        assert_eq!(seen[5].result, "result 5");
        assert!(seen[7].is_error);

        let commands = CallFilter {
            kind: ActivityKind::Command,
            name: None,
        };
        let page = reader
            .page("toolu_1", Some(&commands), 10, 5)
            .unwrap()
            .unwrap();
        assert_eq!(page.total, 100);
        // Every call the log holds of it, whatever the selection.
        assert_eq!(page.recorded, 300);
        assert_eq!(
            page.calls.iter().map(|c| c.ordinal).collect::<Vec<_>>(),
            [30, 33, 36, 39, 42]
        );
        let zigbee = CallFilter {
            kind: ActivityKind::Tool,
            name: Some("zigbee.set".into()),
        };
        let page = reader
            .page("other|id", Some(&zigbee), 0, 10)
            .unwrap()
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.calls[0].name, "zigbee.set");

        assert!(reader.page("never", None, 0, 10).unwrap().is_none());
        // The log is not a session.
        let listed = store.list(&SessionQuery::default()).unwrap().sessions;
        assert_eq!(listed.len(), 1);
    });
}

#[test]
fn a_journal_without_a_log_has_none() {
    each_backend(|store, home| {
        let path = home.join("sessions/s.jsonl");
        drop(store.create(&path, &meta()).unwrap());
        let reader = store.call_log(&path).unwrap();
        assert!(reader.page("toolu_1", None, 0, 10).unwrap().is_none());
    });
}

#[test]
fn past_its_bound_a_log_keeps_calls_bare_then_only_counts_them() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("s.jsonl");
    let one = serde_json::to_vec(&call("x", 0, ActivityKind::Explore, None))
        .unwrap()
        .len() as u64;
    let log = Calls::bounded(&journal, one * 3);
    let calls: Vec<_> = (0..20)
        .map(|n| call("x", n, ActivityKind::Explore, None))
        .collect();
    log.append(&calls).unwrap();
    let page = log.page("x", None, 0, 100).unwrap().unwrap();
    assert!(page.unrecorded > 0);
    assert_eq!(page.total + page.unrecorded, 20);
    assert!(!page.calls[0].bare && page.calls[0].result == "result 0");
    let bare = page.calls.last().unwrap();
    assert!(bare.bare && bare.arguments.is_empty() && bare.result.is_empty());
    assert_eq!(
        bare.result_bytes,
        format!("result {}", bare.ordinal).len() as u64
    );
    assert_eq!(bare.elapsed_ms, Some(bare.ordinal));

    // The bound is the session's: a second execution starts bare or counted.
    log.append(&[call("y", 0, ActivityKind::Explore, None)])
        .unwrap();
    let page = log.page("y", None, 0, 10).unwrap().unwrap();
    assert_eq!(page.total + page.unrecorded, 1);
    assert!(page.calls.iter().all(|c| c.bare));
}

#[test]
fn an_execution_that_begins_drops_the_calls_of_an_earlier_one_with_its_id() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("s.jsonl");
    let log = Calls::beside(&journal);
    // A script of 3 calls, then another under the same call id with 1.
    log.begin("x").unwrap();
    log.append(&[
        call("x", 0, ActivityKind::Explore, None),
        call("x", 1, ActivityKind::Explore, None),
        call("x", 2, ActivityKind::Explore, None),
    ])
    .unwrap();
    log.append(&[call("other", 0, ActivityKind::Explore, None)])
        .unwrap();
    log.begin("x").unwrap();
    log.append(&[call("x", 0, ActivityKind::Command, None)])
        .unwrap();
    let page = log.page("x", None, 0, 10).unwrap().unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.calls[0].groups[0].kind, ActivityKind::Command);
    // A writer opened later (a restart) appends, the begin being the reset.
    Calls::beside(&journal)
        .append(&[call("x", 1, ActivityKind::Command, None)])
        .unwrap();
    assert_eq!(log.page("x", None, 0, 10).unwrap().unwrap().total, 2);
    assert_eq!(log.page("other", None, 0, 10).unwrap().unwrap().total, 1);
}

#[test]
fn a_begin_gives_back_the_bound_its_dropped_calls_held() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("s.jsonl");
    let one = serde_json::to_vec(&call("x", 0, ActivityKind::Explore, None))
        .unwrap()
        .len() as u64;
    // Room for three calls, all used by one execution on this writer.
    let log = Calls::bounded(&journal, one * 3 + 2);
    let calls: Vec<_> = (0..3)
        .map(|n| call("x", n, ActivityKind::Explore, None))
        .collect();
    log.append(&calls).unwrap();
    // It runs again: its calls are dropped, and so is what they counted.
    log.begin("x").unwrap();
    log.append(&[call("x", 0, ActivityKind::Explore, None)])
        .unwrap();
    let page = log.page("x", None, 0, 10).unwrap().unwrap();
    assert_eq!((page.total, page.unrecorded, page.recorded), (1, 0, 1));
    assert!(!page.calls[0].bare && page.calls[0].result == "result 0");
}

#[test]
fn a_torn_last_line_is_not_a_call() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("s.jsonl");
    let log = Calls::beside(&journal);
    log.append(&[call("x", 0, ActivityKind::Explore, None)])
        .unwrap();
    let file = dir.path().join("s.calls/c-x.ndjson");
    let mut torn = OpenOptions::new().append(true).open(&file).unwrap();
    torn.write_all(b"{\"execution\":\"x\",\"ordinal\":1")
        .unwrap();
    let page = log.page("x", None, 0, 10).unwrap().unwrap();
    assert_eq!(page.total, 1);
}

fn execution(call_id: &str) -> SessionRecord {
    SessionRecord::Execution(ExecutionTrace {
        call_id: call_id.into(),
        calls: Vec::new(),
        omitted: Default::default(),
        presentation: None,
    })
}

#[test]
fn a_fork_copies_the_calls_of_its_prefix_and_removal_takes_them_away() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.jsonl");
    let destination = dir.path().join("fork.jsonl");
    Calls::beside(&source)
        .append(&[
            call("kept", 0, ActivityKind::Explore, None),
            call("after", 0, ActivityKind::Explore, None),
        ])
        .unwrap();
    copy_calls(
        &source,
        &destination,
        &[execution("kept"), execution("unlogged")],
    )
    .unwrap();
    let fork = Calls::beside(&destination);
    assert_eq!(fork.page("kept", None, 0, 10).unwrap().unwrap().total, 1);
    assert!(fork.page("after", None, 0, 10).unwrap().is_none());
    assert!(fork.page("unlogged", None, 0, 10).unwrap().is_none());
    // The source keeps its own.
    assert!(
        Calls::beside(&source)
            .page("after", None, 0, 10)
            .unwrap()
            .is_some()
    );

    remove_calls(&destination).unwrap();
    assert!(!dir.path().join("fork.calls").exists());
    assert!(fork.page("kept", None, 0, 10).unwrap().is_none());
    remove_calls(&destination).unwrap();
}
