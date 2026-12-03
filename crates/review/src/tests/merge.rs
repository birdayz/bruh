//! merge_test.go

use std::path::PathBuf;

use crate::model::{FindingInput, Run};
use crate::report::{merge, render_file, verify};
use crate::testutil::*;

/// An initialized run with two replicas of each lens.
fn replica_run() -> (tempfile::TempDir, tempfile::TempDir, PathBuf, String, Run) {
    let (repo, head) = new_repo();
    let tmp = tempfile::tempdir().unwrap();
    let mut o = opts(repo.path(), commit("HEAD"), &tmp.path().join("run"));
    o.replicas = Some(2);
    let (out, r) = init(o);
    assert_eq!(
        names(&r.reviewers).join(" "),
        "core.r1 core.r2 client.r1 client.r2",
        "reviewers"
    );
    (repo, tmp, out, head, r)
}

// Two replicas report different defects at one rule and line, and one finding word for
// word. The two stay apart for the verifier; only the identical copy is merged.
#[test]
fn merge_keeps_distinct_findings_at_one_place() {
    let (_repo, _tmp, out, head, r) = replica_run();
    let at = |sev: &str, title: &str| FindingInput {
        body: format!("body of {title}"),
        ..finding("correctness/logic", sev, "pkg/client/a.go", Some(4), title)
    };
    let same = finding(
        "maintainability/naming",
        "low",
        "pkg/client/a.go",
        Some(3),
        "Same",
    );
    for a in &r.reviewers {
        let fs = match a.name.as_str() {
            "core.r1" => vec![at("high", "False alarm"), same.clone()],
            "core.r2" => vec![at("high", "Real bug"), same.clone()],
            _ => Vec::new(),
        };
        std::fs::write(out.join(&a.result), lens_result(a, &head, &fs)).unwrap();
    }
    let merged = merge(&[&out], &tooling(), &no_reviewers(), None).unwrap();
    let rep = read_report(&out);
    let got: Vec<String> = rep
        .findings
        .iter()
        .map(|f| format!("{} {} {} {}", f.id, f.severity, f.title, f.lenses.join(",")))
        .collect();
    assert_eq!(
        got.join("|"),
        "F1 high False alarm core|F2 high Real bug core|F3 low Same core",
        "merged findings"
    );
    assert_eq!(merged.to_verify, ["F1", "F2"], "findings to verify");
    // The verifier refutes the false alarm; the real bug still blocks.
    write_verdicts(&out, &head, &["F1 refuted", "F2 confirmed"]);
    verify(&out, "", None).unwrap();
    let rep = read_report(&out);
    assert!(
        rep.verdict == "NAK"
            && rep.reasons.len() == 1
            && rep.reasons[0].starts_with("F2 [high] confirmed"),
        "verdict {} {:?}",
        rep.verdict,
        rep.reasons
    );
}

// Each reviewer's row in report.md counts its own findings, not its lens's.
#[test]
fn lens_table_counts_each_reviewer() {
    let (_repo, _tmp, out, head, r) = replica_run();
    let f = |line: i64| {
        finding(
            "correctness/logic",
            "low",
            "pkg/client/a.go",
            Some(line),
            "t",
        )
    };
    for a in &r.reviewers {
        let fs = match a.name.as_str() {
            "core.r1" => vec![f(1)],
            "core.r2" => vec![f(2), f(3), f(4)],
            "client.r2" => vec![finding(
                "client/spec",
                "low",
                "pkg/client/a.go",
                Some(4),
                "t",
            )],
            _ => Vec::new(),
        };
        std::fs::write(out.join(&a.result), lens_result(a, &head, &fs)).unwrap();
    }
    merge(&[&out], &tooling(), &reviewers(&[("all", "m")]), None).unwrap();
    let md = render_file(&out.join("report.json")).unwrap();
    for row in [
        "| core.r1 | m | 3 | 1 | complete |",
        "| core.r2 | m | 3 | 3 | complete |",
        "| client.r1 | m | 1 | 0 | complete |",
        "| client.r2 | m | 1 | 1 | complete |",
    ] {
        assert!(
            md.contains(&format!("{row}\n")),
            "report.md lacks {row:?}:\n{md}"
        );
    }
}

// A reviewer is named by its name in the plan or its suggested agent name.
#[test]
fn merge_reviewer_by_name_or_agent() {
    let (_repo, _tmp, out, head, r) = replica_run();
    for a in &r.reviewers {
        std::fs::write(out.join(&a.result), lens_result(a, &head, &[])).unwrap();
    }
    let agent = format!("cr{}-core-r2", r.id);
    assert_eq!(r.reviewers[1].agent, agent, "agent of core.r2");
    merge(
        &[&out],
        &tooling(),
        &reviewers(&[("core.r1", "a/one"), (&agent, "b/two"), ("all", "c/rest")]),
        None,
    )
    .unwrap();
    let rep = read_report(&out);
    let got: Vec<String> = rep
        .lenses
        .iter()
        .map(|l| format!("{}={}", l.name, l.reviewer))
        .collect();
    assert_eq!(
        got.join(" "),
        "core.r1=a/one core.r2=b/two client.r1=c/rest client.r2=c/rest",
        "reviewers"
    );
    let err = merge(
        &[&out],
        &tooling(),
        &reviewers(&[("cr0000-core-r1", "x")]),
        None,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("no such reviewer"),
        "unknown reviewer: {err}"
    );
}

// Not in the Go tool: result sets of two plans for one target merge into one report, in
// the first run directory; a reviewer name both plans have is told apart by run id.
#[test]
fn merge_several_result_sets() {
    let (repo, head) = new_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (one, r1) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("one")));
    let mut o = opts(repo.path(), commit("HEAD"), &tmp.path().join("two"));
    o.lenses = vec!["client".into()];
    let (two, r2) = init(o);
    for (dir, r) in [(&one, &r1), (&two, &r2)] {
        for a in &r.reviewers {
            let fs = if a.lens == "client" {
                vec![finding(
                    "client/spec",
                    "high",
                    "pkg/client/a.go",
                    Some(4),
                    "Wrong",
                )]
            } else {
                Vec::new()
            };
            std::fs::write(dir.join(&a.result), lens_result(a, &head, &fs)).unwrap();
        }
    }
    let merged = merge(&[&one, &two], &tooling(), &reviewers(&[("all", "m")]), None).unwrap();
    let rep = &merged.report;
    let got: Vec<&str> = rep.lenses.iter().map(|l| l.name.as_str()).collect();
    let (a, b) = (&r1.id, &r2.id);
    assert_eq!(
        got,
        [
            format!("core@{a}"),
            format!("client@{a}"),
            format!("core@{b}"),
            format!("client@{b}")
        ]
    );
    assert_eq!(
        rep.findings.len(),
        1,
        "the identical finding of both client reviewers is one: {:?}",
        rep.findings
    );
    assert_eq!(merged.to_verify, ["F1"]);
    assert!(
        one.join("report.json").exists()
            && one.join("prompts/verifier.md").exists()
            && !two.join("report.json").exists()
    );
    assert!(
        read_run(&two).reviewers.iter().all(|a| a.reviewer == "m"),
        "the second run records its reviewers too"
    );

    // A result set of another target is refused.
    let (other_repo, _) = new_repo();
    let (three, _) = init(opts(
        other_repo.path(),
        worktree("HEAD~1"),
        &tmp.path().join("three"),
    ));
    let err = merge(&[&one, &three], &tooling(), &no_reviewers(), None).unwrap_err();
    assert!(
        err.to_string().contains("merge only results of one target"),
        "{err}"
    );
}
