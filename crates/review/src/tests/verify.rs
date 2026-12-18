//! verify_test.go

use std::path::PathBuf;

use crate::model::{FindingInput, Report};
use crate::report::{merge, render, verify};
use crate::testutil::*;
use crate::validate::validate;

/// A merged run with blocking high and verify_from medium. Its findings: F1 high (core),
/// F2 high (core), F3 high (client), F4 medium, F5 low; F1-F4 go to the verifier.
pub(crate) fn verify_fixture() -> ((tempfile::TempDir, tempfile::TempDir), PathBuf, String) {
    let (repo, _) = new_repo();
    write(
        repo.path(),
        ".bruh/review/config.yaml",
        "combine_core_below_lines: 300\nblocking: high\nverify_from: medium\n",
    );
    git_t(repo.path(), &["commit", "-q", "-am", "config"]);
    let head = git_t(repo.path(), &["rev-parse", "HEAD"]);
    let tmp = tempfile::tempdir().unwrap();
    let (out, r) = init(opts(
        repo.path(),
        range("HEAD~2..HEAD"),
        &tmp.path().join("run"),
    ));
    let f = |rule: &str, sev: &str, line: i64, title: &str| -> FindingInput {
        finding(rule, sev, "pkg/client/a.go", Some(line), title)
    };
    for a in &r.reviewers {
        let fs = if a.lens == "core" {
            vec![
                f("correctness/errors", "high", 3, "Errors"),
                f("correctness/logic", "high", 4, "Logic"),
                f("correctness/callers", "medium", 2, "Callers"),
                f("maintainability/naming", "low", 4, "Naming"),
            ]
        } else {
            vec![f("client/spec", "high", 4, "Spec")]
        };
        std::fs::write(out.join(&a.result), lens_result(a, &head, &fs)).unwrap();
    }
    let merged = merge(&[&out], &tooling(), &no_reviewers(), None).unwrap();
    assert_eq!(
        merged.to_verify,
        ["F1", "F2", "F3", "F4"],
        "findings to verify"
    );
    let rep = read_report(&out);
    let got: Vec<String> = rep
        .findings
        .iter()
        .map(|f| format!("{} {} {}", f.id, f.severity, f.title))
        .collect();
    assert_eq!(
        got.join(", "),
        "F1 high Errors, F2 high Logic, F3 high Spec, F4 medium Callers, F5 low Naming",
        "fixture findings"
    );
    ((repo, tmp), out, head)
}

/// Checks that validate and verify both reject the verification with `want`, and that
/// the report is unchanged.
fn expect_refused(out: &std::path::Path, name: &str, want: &str, before: &[u8]) {
    let v = validate(&out.join("verification.json")).unwrap();
    assert!(
        !v.is_valid() && v.message().contains(want),
        "{name}: validate, want invalid and {want:?}:\n{}",
        v.message()
    );
    let err = verify(out, "", None).expect_err(name);
    assert!(
        err.to_string().contains(want),
        "{name}: verify, want {want:?}: {err}"
    );
    assert_eq!(
        std::fs::read(out.join("report.json")).unwrap(),
        before,
        "{name}: a rejected verification changed report.json"
    );
}

// A duplicate verdict must not close a blocking finding by pointing it somewhere that
// does not carry it: a cycle, a chain, a less severe finding, or one the verifier never saw.
#[test]
fn duplicate_cannot_close_a_blocking_finding() {
    let (_g, out, head) = verify_fixture();
    let before = std::fs::read(out.join("report.json")).unwrap();
    for (name, verdicts, want) in [
        (
            "cycle",
            [
                "F1 duplicate F2",
                "F2 duplicate F1",
                "F3 refuted",
                "F4 refuted",
            ],
            "F2 is itself marked duplicate",
        ),
        (
            "chain",
            [
                "F1 duplicate F2",
                "F2 duplicate F3",
                "F3 refuted",
                "F4 refuted",
            ],
            "F2 is itself marked duplicate",
        ),
        (
            "less severe",
            [
                "F1 duplicate F4",
                "F2 refuted",
                "F3 refuted",
                "F4 confirmed",
            ],
            "F4 is less severe (medium) than this finding (high)",
        ),
        (
            "not to verify",
            ["F1 duplicate F5", "F2 refuted", "F3 refuted", "F4 refuted"],
            "duplicate_of must name another of the findings to verify",
        ),
    ] {
        write_verdicts(&out, &head, &verdicts);
        expect_refused(&out, name, want, &before);
    }
}

// Every rejection of a verification file, through validate and verify; none changes the report.
#[test]
fn verification_rejections() {
    let (_g, out, head) = verify_fixture();
    let before = std::fs::read(out.join("report.json")).unwrap();
    let verdict = |id: &str, status: &str, dup: &str, evidence: &str| {
        format!(
            r#"{{"id": "{id}", "status": "{status}", "duplicate_of": {dup}, "evidence": "{evidence}"}}"#
        )
    };
    let file = |reviewed: &str, verdicts: &[String]| {
        format!(
            r#"{{"reviewed": "{reviewed}", "verdicts": [{}]}}"#,
            verdicts.join(", ")
        )
    };
    for (name, data, want) in [
        (
            "wrong reviewed",
            file("0123abc", &[verdict("F1", "confirmed", "null", "e")]),
            r#"reviewed is "0123abc"; the run reviews"#,
        ),
        (
            "worktree reviewed",
            file("worktree:abc", &[verdict("F1", "confirmed", "null", "e")]),
            r#"reviewed is "worktree:abc""#,
        ),
        (
            "unknown id",
            file(&head, &[verdict("F9", "confirmed", "null", "e")]),
            "verdicts[0] (F9): no such finding",
        ),
        (
            "two verdicts",
            file(
                &head,
                &[
                    verdict("F1", "confirmed", "null", "e"),
                    verdict("F1", "refuted", "null", "e"),
                ],
            ),
            "verdicts[1] (F1): duplicate verdict for this finding",
        ),
        (
            "invalid status",
            file(&head, &[verdict("F1", "maybe", "null", "e")]),
            r#"status "maybe" must be confirmed, refuted, preexisting or duplicate"#,
        ),
        (
            "empty evidence",
            file(&head, &[verdict("F1", "refuted", "null", " ")]),
            "verdicts[0] (F1): evidence is empty",
        ),
        (
            "confirmed with dup",
            file(&head, &[verdict("F1", "confirmed", r#""F2""#, "e")]),
            "duplicate_of must be null unless status is duplicate",
        ),
        (
            "duplicate of nothing",
            file(&head, &[verdict("F1", "duplicate", "null", "e")]),
            "duplicate_of must name another of the findings to verify",
        ),
        (
            "duplicate of itself",
            file(&head, &[verdict("F1", "duplicate", r#""F1""#, "e")]),
            "duplicate_of must name another of the findings to verify",
        ),
        (
            "duplicate of unknown",
            file(&head, &[verdict("F1", "duplicate", r#""F9""#, "e")]),
            "duplicate_of must name another of the findings to verify",
        ),
        (
            "not given to verify",
            file(&head, &[verdict("F5", "refuted", "null", "e")]),
            "verdicts[0] (F5): not one of the findings to verify",
        ),
    ] {
        std::fs::write(out.join("verification.json"), data).unwrap();
        expect_refused(&out, name, want, &before);
    }
}

// Valid duplicates close only the copies; the finding they point at decides.
#[test]
fn duplicate_verdicts() {
    let (_g, out, head) = verify_fixture();
    let run_verify = |verdicts: &[&str]| -> Report {
        write_verdicts(&out, &head, verdicts);
        verify(&out, "", None).unwrap_or_else(|e| panic!("verify {verdicts:?}: {e}"));
        read_report(&out)
    };
    // Two equally severe copies and a less severe one, all of F1.
    let rep = run_verify(&[
        "F1 confirmed",
        "F2 duplicate F1",
        "F3 duplicate F1",
        "F4 duplicate F1",
    ]);
    for f in &rep.findings[1..4] {
        assert!(
            f.status == "duplicate" && f.duplicate_of == "F1" && !f.open(),
            "{}: status {} of {:?}",
            f.id,
            f.status,
            f.duplicate_of
        );
    }
    assert!(
        rep.verdict == "NAK"
            && rep.reasons.len() == 1
            && rep.reasons[0].starts_with("F1 [high] confirmed"),
        "confirmed F1 with duplicates: {} {:?}",
        rep.verdict,
        rep.reasons
    );
    let rep = run_verify(&[
        "F1 refuted",
        "F2 duplicate F1",
        "F3 duplicate F1",
        "F4 duplicate F1",
    ]);
    assert_eq!(
        rep.verdict, "ACK",
        "refuted F1 with duplicates: {:?}",
        rep.reasons
    );
    let md = render(&rep);
    assert!(
        md.contains("## Duplicates") && md.contains("duplicate of F1"),
        "report.md does not show the duplicates:\n{md}"
    );
}
