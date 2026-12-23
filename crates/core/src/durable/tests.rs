use super::*;
use crate::Item;

fn fact(f: Fact) -> SessionRecord {
    SessionRecord::Durable(f)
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
fn only_a_started_effectful_call_is_lost() {
    for effect in [
        Effect::ReadOnly,
        Effect::Idempotent,
        Effect::Effectful,
        Effect::Detached,
    ] {
        assert_eq!(Recover::of(false, effect), Recover::Run);
    }
    assert_eq!(Recover::of(true, Effect::Effectful), Recover::Lost);
    assert_eq!(Recover::of(true, Effect::ReadOnly), Recover::Run);
    assert_eq!(Recover::of(true, Effect::Idempotent), Recover::Run);
    assert_eq!(Recover::of(true, Effect::Detached), Recover::Run);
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
        Fact::InputAccepted {
            ids: vec!["i".into()],
        },
    ] {
        let json = serde_json::to_string(&f).unwrap();
        assert_eq!(serde_json::from_str::<Fact>(&json).unwrap(), f, "{json}");
    }
}
