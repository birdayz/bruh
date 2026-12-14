//! spend_test.go. The Go tool read tokens from bruh's session journals; here the harness
//! hands them in (`Usage`), so the tests that built journals check the same sums and
//! renderings from the usage they are given.

use std::path::Path;

use crate::gofmt;
use crate::plan::new_run_id;
use crate::pr::report_summary;
use crate::report::{merge, render, verify};
use crate::spend::{Spend, Usage};
use crate::testutil::*;
use crate::{Run, write_json};

fn started_ago(secs: i64) -> String {
    gofmt::rfc3339(gofmt::now().0 - secs)
}

// The Go test summed a root journal's usage records after the review began, a batch's
// auxiliary usage and two reviewer agents' journals; these are those sums.
#[test]
fn spend_from_root_journal() {
    let usage = Usage {
        agents: 2,
        requests: 5,
        input: 1000 + 200 + 10_000 + 20_000 + 3000,
        cached_input: 800 + 9_000 + 19_000,
        cache_write: 0,
        output: 50 + 20 + 400 + 500 + 100,
        ..Usage::default()
    };
    let run = Run {
        id: "ab12".into(),
        started: started_ago(90),
        ..Run::default()
    };
    let mut s = Spend::measure(&run, Some(usage));
    // Reasoning is part of output (docs/specs/token-accounting.md): it is not added again.
    let want = Spend {
        seconds: 0,
        measured: true,
        agents: 2,
        requests: 5,
        input: 1000 + 200 + 10_000 + 20_000 + 3000,
        cached_input: 800 + 9_000 + 19_000,
        cache_write: 0,
        output: 50 + 20 + 400 + 500 + 100,
    };
    assert!((89..=120).contains(&s.seconds), "seconds {}", s.seconds);
    s.seconds = 0;
    assert_eq!(s, want);
    assert_eq!(
        s.to_string(),
        "0 s · 35k tokens (34k input, 84% cached, 1k output) · 2 agents, 5 model calls"
    );
}

// The Go test measured from a child agent's journal; a run without a start time counts
// what it is given and no time.
#[test]
fn spend_from_child_journal() {
    let s = Spend::measure(
        &Run {
            id: "ab12".into(),
            ..Run::default()
        },
        Some(Usage {
            agents: 1,
            requests: 2,
            input: 2100,
            cached_input: 1000,
            cache_write: 0,
            output: 40,
            ..Usage::default()
        }),
    );
    assert!(
        s.measured
            && s.agents == 1
            && s.requests == 2
            && s.input == 2100
            && s.output == 40
            && s.seconds == 0,
        "spend {s:?}"
    );
}

#[test]
fn spend_without_journal() {
    let s = Spend::measure(
        &Run {
            id: "ab12".into(),
            started: started_ago(3725),
            ..Run::default()
        },
        None,
    );
    assert!(
        !s.measured && s.to_string().starts_with("1 h 2 min · tokens not measured"),
        "{s:?} {s}"
    );
}

fn set_started(out: &Path, secs_ago: i64) -> Run {
    let mut r = read_run(out);
    // started has whole seconds; move it back so the elapsed time is known, not a race.
    r.started = started_ago(secs_ago);
    write_json(&out.join("run.json"), &r).unwrap();
    r
}

#[test]
fn init_and_merge_record_spend() {
    let (repo, _) = new_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (out, r) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("run")));
    assert!(
        gofmt::parse_rfc3339(&r.started).is_some() && r.session.is_none(),
        "run.json: started {:?} session {:?}",
        r.started,
        r.session
    );
    let r = set_started(&out, 30);
    // The orchestrator's request after the plan.
    merge(
        &[&out],
        &tooling(),
        &no_reviewers(),
        Some(Usage {
            requests: 1,
            input: 100,
            cached_input: 50,
            cache_write: 0,
            output: 5,
            agents: 0,
            ..Usage::default()
        }),
    )
    .unwrap();
    let mut rep = read_report(&out);
    let s = rep.spend.unwrap();
    assert!(
        s.measured && s.input == 100 && s.requests == 1,
        "report spend {s:?}"
    );
    assert!(
        (29..=90).contains(&s.seconds),
        "spend seconds {}, want about 30",
        s.seconds
    );
    rep.spend = Some(Spend { seconds: 0, ..s });
    let md = render(&rep);
    assert!(
        md.contains(
            "Spend: 0 s · 105 tokens (100 input, 50% cached, 5 output) · 0 agents, 1 model calls."
        ),
        "report.md lacks the spend:\n{md}"
    );
    assert!(
        report_summary(&rep).contains("Spend: "),
        "summary lacks the spend"
    );
    // verify measures again: the verifier's requests after merge count too.
    std::fs::write(
        out.join("verification.json"),
        format!(r#"{{"reviewed": "{}", "verdicts": []}}"#, r.target.head),
    )
    .unwrap();
    verify(
        &out,
        "",
        Some(Usage {
            requests: 2,
            input: 300,
            cached_input: 50,
            cache_write: 0,
            output: 15,
            agents: 0,
            ..Usage::default()
        }),
    )
    .unwrap();
    let s = read_report(&out).spend.unwrap();
    assert!(
        s.requests == 2 && s.input == 300 && s.output == 15,
        "report spend after verify {s:?}"
    );
}

// The Go test counted a reused reviewer's journal from the re-review's start. Here the
// harness's usage is the re-review's own: the plan records no journals, and the report
// holds exactly what merge is given.
#[test]
fn spend_counts_reused_agents() {
    let (repo, _) = new_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (first, _) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("first")));
    merge(
        &[&first],
        &tooling(),
        &no_reviewers(),
        Some(Usage {
            agents: 2,
            requests: 2,
            input: 150_000,
            cached_input: 0,
            cache_write: 0,
            output: 1500,
            ..Usage::default()
        }),
    )
    .unwrap();
    let mut o = opts(repo.path(), commit("HEAD"), &tmp.path().join("second"));
    o.previous = Some(first.join("report.json"));
    let (second, r2) = init(o);
    assert!(
        r2.session.is_none() && r2.reused.is_empty(),
        "the plan records journals: {:?} {:?}",
        r2.session,
        r2.reused
    );
    let usage = Usage {
        agents: 1,
        requests: 2,
        input: 5000,
        cached_input: 3000,
        cache_write: 0,
        output: 50,
        ..Usage::default()
    };
    merge(&[&second], &tooling(), &no_reviewers(), Some(usage)).unwrap();
    let s = read_report(&second).spend.unwrap();
    assert!(
        s.measured
            && s.agents == 1
            && s.requests == 2
            && s.input == 5000
            && s.cached_input == 3000
            && s.output == 50,
        "re-review spend {s:?}, want the usage it was given only"
    );
}

// A new review's id is none that a review among the caller's agents, or the review it
// follows, already used: agent names carry it.
#[test]
fn run_id_avoids_taken_ids() {
    let prev = tempfile::tempdir().unwrap();
    write_json(
        &prev.path().join("run.json"),
        &Run {
            id: "cd34".into(),
            ..Run::default()
        },
    )
    .unwrap();
    let agents = vec!["orchestrator".to_string(), "crab12-tests".to_string()];
    for _ in 0..3000 {
        let id = new_run_id(&agents, Some(&prev.path().join("report.json"))).unwrap();
        assert!(
            id != "ab12" && id != "cd34" && id.len() == 4,
            "new_run_id gave {id:?}"
        );
    }
    let mut all = vec!["orchestrator".to_string()];
    all.extend((0..1 << 16).map(|i| format!("cr{i:04x}-tests")));
    let r = new_run_id(&all, None);
    assert!(r.is_err(), "every id is taken, yet new_run_id gave {r:?}");
}
