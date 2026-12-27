use super::*;
use crate::Item;

fn fact(f: Fact) -> SessionRecord {
    SessionRecord::Durable(f)
}

#[test]
fn a_terminal_payload_stays_owed_until_acknowledged() {
    let payload = TerminalReply {
        key: "reply-delivery".into(),
        id: "41".into(),
        requester: "root".into(),
        requester_journal: "root.jsonl".into(),
        outcome: Err("stopped after partial work".into()),
    };
    let mut records = vec![
        fact(Fact::ReplyPrepared(payload.clone())),
        fact(Fact::TurnEnded(Outcome::Done)),
        SessionRecord::Item(Item::assistant("unrelated later final")),
    ];
    let restored = Durable::fold(&records);
    assert_eq!(restored.owed["41"], "root");
    assert_eq!(restored.replies["41"], payload);
    records.push(fact(Fact::Replied { id: "41".into() }));
    let restored = Durable::fold(&records);
    assert!(restored.owed.is_empty() && restored.replies.is_empty());
}

#[test]
fn a_journal_without_facts_is_not_working() {
    let records = vec![
        SessionRecord::Item(Item::user("hi")),
        SessionRecord::Item(Item::assistant("hello")),
    ];
    assert_eq!(Durable::fold(&records), Durable::default());
}

#[test]
fn a_started_turn_works_until_it_ends() {
    let mut records = vec![
        fact(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
    ];
    assert!(Durable::fold(&records).working);
    records.push(fact(Fact::CallsStarted {
        ids: vec!["c1".into()],
    }));
    let state = Durable::fold(&records);
    assert!(state.started.contains("c1"));
    records.push(fact(Fact::TurnEnded(Outcome::Done)));
    let state = Durable::fold(&records);
    assert!(!state.working);
    assert!(state.started.is_empty());
    assert_eq!(state.last, Some(Outcome::Done));
}

#[test]
fn resumes_without_progress_are_counted_and_progress_resets_them() {
    let mut records = vec![fact(Fact::TurnStarted)];
    for attempt in 1..MAX_ATTEMPTS {
        records.push(fact(Fact::Resumed { attempt }));
        assert!(Durable::fold(&records).may_resume());
    }
    records.push(fact(Fact::Resumed {
        attempt: MAX_ATTEMPTS,
    }));
    assert!(!Durable::fold(&records).may_resume());
    records.push(SessionRecord::Item(Item::user("input is not progress")));
    assert!(!Durable::fold(&records).may_resume());
    records.push(SessionRecord::Item(Item::assistant("progress")));
    assert!(Durable::fold(&records).may_resume());
}

#[test]
fn a_reply_is_owed_until_it_is_delivered() {
    let mut records = vec![
        fact(Fact::TurnStarted),
        fact(Fact::RequestAccepted {
            from: "root".into(),
            id: "r1".into(),
        }),
        fact(Fact::TurnEnded(Outcome::Done)),
    ];
    let state = Durable::fold(&records);
    assert!(!state.working && state.needs_work());
    records.push(fact(Fact::Replied { id: "r1".into() }));
    assert!(!Durable::fold(&records).needs_work());
}

#[test]
fn a_held_request_stays_owed_and_held_until_it_is_replied() {
    let held = |id: &str| {
        fact(Fact::RequestHeld {
            id: id.into(),
            task: "t:1".into(),
        })
    };
    let mut records = vec![
        fact(Fact::TurnStarted),
        fact(Fact::RequestAccepted {
            from: "root".into(),
            id: "r1".into(),
        }),
        fact(Fact::TurnEnded(Outcome::Done)),
        held("r1"),
        // Only an owed request can be held.
        held("r2"),
    ];
    let state = Durable::fold(&records);
    assert!(state.needs_work());
    assert_eq!(
        state.held,
        std::collections::BTreeMap::from([("r1".into(), "t:1".into())])
    );
    records.push(fact(Fact::Replied { id: "r1".into() }));
    let state = Durable::fold(&records);
    assert!(state.held.is_empty() && !state.needs_work());
}

#[test]
fn accepted_inputs_accumulate_across_turns() {
    let records = vec![
        fact(Fact::TurnStarted),
        fact(Fact::InputAccepted {
            ids: vec!["a".into()],
        }),
        fact(Fact::TurnEnded(Outcome::Stopped)),
        fact(Fact::TurnStarted),
        fact(Fact::InputAccepted {
            ids: vec!["b".into()],
        }),
    ];
    let state = Durable::fold(&records);
    assert_eq!(state.accepted, BTreeSet::from(["a".into(), "b".into()]));
}

#[test]
fn a_started_call_is_rerun_only_when_safe() {
    for effect in [
        Effect::ReadOnly,
        Effect::Idempotent,
        Effect::Effectful,
        Effect::Detached,
    ] {
        assert_eq!(Recover::of(false, effect, false), Recover::Run);
    }
    assert_eq!(Recover::of(true, Effect::Effectful, true), Recover::Lost);
    assert_eq!(Recover::of(true, Effect::ReadOnly, false), Recover::Run);
    assert_eq!(Recover::of(true, Effect::Idempotent, false), Recover::Run);
    assert_eq!(Recover::of(true, Effect::Detached, true), Recover::Run);
}

/// Issue #96: no spool proves a detached call never ran *here*, not that it
/// never ran: it may have run on a computer the agent was attached to.
#[test]
fn a_started_detached_call_without_its_spool_is_lost() {
    assert_eq!(Recover::of(true, Effect::Detached, false), Recover::Lost);
}

/// Issue #97: recovery starting a cut-off call again is not progress.
#[test]
fn only_starting_a_new_call_resets_the_attempts() {
    let started = |ids: &[&str]| {
        SessionRecord::Durable(Fact::CallsStarted {
            ids: ids.iter().map(|id| id.to_string()).collect(),
        })
    };
    let mut state = Durable::fold(&[
        SessionRecord::Durable(Fact::TurnStarted),
        started(&["a"]),
        SessionRecord::Durable(Fact::Resumed { attempt: 2 }),
    ]);
    state.apply(&started(&["a"]));
    assert_eq!(state.attempts, 2, "a rerun is not progress");
    state.apply(&started(&["a", "b"]));
    assert_eq!(state.attempts, 0, "a call not started before is");
}

#[test]
fn the_last_attachment_is_where_calls_run() {
    let attached = |computer: &str| {
        SessionRecord::Durable(Fact::Attached {
            computer: computer.into(),
        })
    };
    assert_eq!(Durable::fold(&[]).computer, None);
    let state = Durable::fold(&[
        attached("devbox"),
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Durable(Fact::TurnEnded(Outcome::Done)),
    ]);
    assert_eq!(
        state.computer.as_deref(),
        Some("devbox"),
        "it outlives turns"
    );
    let state = Durable::fold(&[attached("devbox"), attached("local")]);
    assert_eq!(state.computer.as_deref(), Some("local"));
}

#[test]
fn facts_round_trip_through_json() {
    for f in [
        Fact::TurnStarted,
        Fact::CallsStarted {
            ids: vec!["x".into()],
        },
        Fact::TurnEnded(Outcome::Failed {
            reason: "kept crashing".into(),
        }),
        Fact::TurnEnded(Outcome::Done),
        Fact::Resumed { attempt: 2 },
        Fact::Attached {
            computer: "devbox".into(),
        },
        Fact::Suspended,
        Fact::InputAccepted {
            ids: vec!["i".into()],
        },
    ] {
        let json = serde_json::to_string(&f).unwrap();
        assert_eq!(serde_json::from_str::<Fact>(&json).unwrap(), f, "{json}");
    }
}
