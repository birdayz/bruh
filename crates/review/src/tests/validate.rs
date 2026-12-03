//! validate_test.go

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::model::Assignment;
use crate::report::{merge, render, verify};
use crate::tests::verify::verify_fixture;
use crate::testutil::*;
use crate::validate::validate;

/// An initialized run whose core reviewer found nothing, and a valid client result with
/// one finding, as a JSON value to break.
fn result_fixture() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    PathBuf,
    Assignment,
    Value,
) {
    let (repo, head) = new_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (out, r) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("run")));
    let (core, client) = (r.reviewers[0].clone(), r.reviewers[1].clone());
    std::fs::write(out.join(&core.result), lens_result(&core, &head, &[])).unwrap();
    let mut f = finding("client/spec", "high", "pkg/client/a.go", Some(4), "t");
    f.start_line = Some(3);
    let valid = serde_json::from_slice(&lens_result(&client, &head, &[f])).unwrap();
    (repo, tmp, out, client, valid)
}

fn scope_of(m: &mut Value) -> &mut Value {
    &mut m["scope"]
}

fn finding_of(m: &mut Value) -> &mut Value {
    &mut m["findings"][0]
}

fn remove(v: &mut Value, key: &str) {
    v.as_object_mut().unwrap().remove(key);
}

/// Writes a client result and checks that validate rejects it with `want`, and that merge
/// records the lens as not reviewed and the verdict as NAK.
fn expect_rejected(out: &Path, client: &Assignment, name: &str, data: &str, want: &str) {
    let path = out.join(&client.result);
    std::fs::write(&path, data).unwrap();
    let v = validate(&path).unwrap();
    assert!(
        !v.is_valid() && v.message().contains(want),
        "{name}: validate, want invalid and {want:?}:\n{}",
        v.message()
    );
    merge(&[out], &tooling(), &no_reviewers(), None)
        .unwrap_or_else(|e| panic!("{name}: merge failed: {e}"));
    let rep = read_report(out);
    let l = &rep.lenses[1];
    assert!(
        rep.verdict == "NAK"
            && !l.complete
            && l.error.contains(want)
            && l.missing.len() == client.scope.len()
            && rep.findings.is_empty(),
        "{name}: merge took the result: verdict {}, lens {l:?}, {} findings",
        rep.verdict,
        rep.findings.len()
    );
}

type Mutation = fn(&mut Value);

// Strict decoding: every object level rejects omitted and unknown fields, wrong types and
// null where the schema has no null, and the file holds one JSON object and nothing else.
#[test]
fn lens_result_shape_rejections() {
    let (_repo, _tmp, out, client, valid) = result_fixture();
    std::fs::write(out.join(&client.result), valid.to_string()).unwrap();
    assert!(
        validate(&out.join(&client.result)).unwrap().is_valid(),
        "the fixture's valid result does not validate"
    );
    let cases: Vec<(&str, Mutation, &str)> = vec![
        (
            "missing summary",
            |m| remove(m, "summary"),
            r#"result: missing field "summary""#,
        ),
        (
            "missing findings",
            |m| remove(m, "findings"),
            r#"result: missing field "findings""#,
        ),
        (
            "unknown top-level field",
            |m| m["confidence"] = json!(1),
            r#"result: unknown field "confidence""#,
        ),
        (
            "missing scope.not_reviewed",
            |m| remove(scope_of(m), "not_reviewed"),
            r#"scope: missing field "not_reviewed""#,
        ),
        (
            "unknown scope field",
            |m| scope_of(m)["read"] = json!([]),
            r#"scope: unknown field "read""#,
        ),
        (
            "not_reviewed without reason",
            |m| scope_of(m)["not_reviewed"] = json!([{"path": "pkg/client/a.go"}]),
            r#"scope.not_reviewed[0]: missing field "reason""#,
        ),
        (
            "unknown not_reviewed field",
            |m| {
                scope_of(m)["not_reviewed"] =
                    json!([{"path": "pkg/client/a.go", "reason": "r", "why": "w"}])
            },
            r#"scope.not_reviewed[0]: unknown field "why""#,
        ),
        (
            "finding without fix",
            |m| remove(finding_of(m), "fix"),
            r#"findings[0]: missing field "fix""#,
        ),
        (
            "finding without start_line",
            |m| remove(finding_of(m), "start_line"),
            r#"findings[0]: missing field "start_line""#,
        ),
        (
            "unknown finding field",
            |m| finding_of(m)["confidence"] = json!("high"),
            r#"findings[0]: unknown field "confidence""#,
        ),
        (
            "line as a string",
            |m| finding_of(m)["line"] = json!("4"),
            "findings[0].line: must be an integer",
        ),
        (
            "fractional line",
            |m| finding_of(m)["line"] = json!(4.5),
            "findings[0].line: must be an integer",
        ),
        (
            "boolean start_line",
            |m| finding_of(m)["start_line"] = json!(true),
            "findings[0].start_line: must be an integer",
        ),
        (
            "null severity",
            |m| finding_of(m)["severity"] = Value::Null,
            "findings[0].severity: must be a string",
        ),
        (
            "null title",
            |m| finding_of(m)["title"] = Value::Null,
            "findings[0].title: must be a string",
        ),
        (
            "null scope",
            |m| m["scope"] = Value::Null,
            "scope: must be an object",
        ),
        (
            "null scope.reviewed",
            |m| scope_of(m)["reviewed"] = Value::Null,
            "scope.reviewed: must be an array",
        ),
        (
            "null not_reviewed",
            |m| scope_of(m)["not_reviewed"] = Value::Null,
            "scope.not_reviewed: must be an array",
        ),
        (
            "null summary",
            |m| m["summary"] = Value::Null,
            "summary: must be a string",
        ),
        (
            "null lens",
            |m| m["lens"] = Value::Null,
            "lens: must be a string",
        ),
        (
            "findings as an object",
            |m| m["findings"] = json!({}),
            "findings: must be an array",
        ),
        (
            "finding as a string",
            |m| m["findings"] = json!(["x"]),
            "findings[0]: must be an object",
        ),
        (
            "reviewed path as a number",
            |m| scope_of(m)["reviewed"] = json!([1]),
            "scope.reviewed[0]: must be a string",
        ),
    ];
    for (name, mutate, want) in cases {
        let mut m = valid.clone();
        mutate(&mut m);
        expect_rejected(
            &out,
            &client,
            name,
            &m.to_string(),
            &format!("schema: {want}"),
        );
    }
    let good = valid.to_string();
    for (name, data, want) in [
        (
            "trailing object",
            format!("{good}\n{{}}"),
            "trailing data after the JSON object",
        ),
        (
            "trailing text",
            format!("{good} x"),
            "trailing data after the JSON object",
        ),
        (
            "trailing brace",
            format!("{good}}}"),
            "trailing data after the JSON object",
        ),
        (
            "trailing bracket",
            format!("{good}\n]"),
            "trailing data after the JSON object",
        ),
        ("not JSON", "findings: none".to_string(), "not valid JSON"),
        ("empty", String::new(), "not valid JSON"),
        (
            "truncated",
            good[..good.len() - 1].to_string(),
            "not valid JSON",
        ),
        (
            "an array",
            format!("[{good}]"),
            "schema: result: must be an object",
        ),
    ] {
        expect_rejected(&out, &client, name, &data, want);
    }
}

#[test]
fn verification_shape_rejections() {
    let (_g, out, head) = verify_fixture();
    let before = std::fs::read(out.join("report.json")).unwrap();
    let verdict =
        || json!({"id": "F1", "status": "confirmed", "duplicate_of": null, "evidence": "e"});
    let with = |f: fn(&mut Value)| {
        let mut v = verdict();
        f(&mut v);
        json!({"reviewed": head, "verdicts": [v]})
    };
    for (name, data, want) in [
        (
            "missing verdicts",
            json!({"reviewed": head}),
            r#"result: missing field "verdicts""#,
        ),
        (
            "null verdicts",
            json!({"reviewed": head, "verdicts": null}),
            "verdicts: must be an array",
        ),
        (
            "unknown field",
            json!({"reviewed": head, "verdicts": [], "summary": "s"}),
            r#"result: unknown field "summary""#,
        ),
        (
            "missing duplicate_of",
            with(|v| remove(v, "duplicate_of")),
            r#"verdicts[0]: missing field "duplicate_of""#,
        ),
        (
            "unknown verdict field",
            with(|v| v["severity"] = json!("low")),
            r#"verdicts[0]: unknown field "severity""#,
        ),
        (
            "null status",
            with(|v| v["status"] = Value::Null),
            "verdicts[0].status: must be a string",
        ),
        (
            "numeric duplicate_of",
            with(|v| v["duplicate_of"] = json!(2)),
            "verdicts[0].duplicate_of: must be a string",
        ),
        (
            "null reviewed",
            json!({"reviewed": null, "verdicts": []}),
            "reviewed: must be a string",
        ),
    ] {
        std::fs::write(out.join("verification.json"), data.to_string()).unwrap();
        let v = validate(&out.join("verification.json")).unwrap();
        assert!(
            !v.is_valid() && v.message().contains(&format!("schema: {want}")),
            "{name}: validate, want {want:?}:\n{}",
            v.message()
        );
        let err = verify(&out, "", None).unwrap_err();
        assert!(err.to_string().contains(want), "{name}: verify: {err}");
    }
    std::fs::write(
        out.join("verification.json"),
        format!(r#"{{"reviewed": "{head}", "verdicts": []}} {{}}"#),
    )
    .unwrap();
    assert!(
        verify(&out, "", None).is_err(),
        "trailing data: verify accepted it"
    );
    assert_eq!(
        std::fs::read(out.join("report.json")).unwrap(),
        before,
        "a rejected verification changed report.json"
    );
}

// The semantic checks after decoding: the result is this reviewer's, of this target, and
// every finding is complete and points at a real place in the reviewed version.
#[test]
fn lens_result_content_rejections() {
    let (_repo, _tmp, out, client, valid) = result_fixture();
    let cases: Vec<(&str, Mutation, &str)> = vec![
        (
            "another reviewer's result",
            |m| m["lens"] = json!("core"),
            r#"lens is "core"; this file belongs to "client""#,
        ),
        (
            "another target",
            |m| m["reviewed"] = json!("0123abcd"),
            r#"reviewed is "0123abcd"; the run reviews"#,
        ),
        (
            "empty summary",
            |m| m["summary"] = json!(" \n"),
            "summary is empty",
        ),
        (
            "not reviewed without a reason",
            |m| {
                scope_of(m)["reviewed"] = json!([]);
                scope_of(m)["not_reviewed"] = json!([{"path": "pkg/client/a.go", "reason": " "}]);
            },
            "scope.not_reviewed[0] (pkg/client/a.go): give a reason",
        ),
        (
            "file left out",
            |m| scope_of(m)["reviewed"] = json!([]),
            "scope: 1 files in your scope are in neither",
        ),
        (
            "empty title",
            |m| finding_of(m)["title"] = json!(""),
            "findings[0]: title is empty",
        ),
        (
            "empty body",
            |m| finding_of(m)["body"] = json!(" "),
            "findings[0]: body is empty",
        ),
        (
            "empty evidence",
            |m| finding_of(m)["evidence"] = json!(""),
            "findings[0]: evidence is empty",
        ),
        (
            "empty fix",
            |m| finding_of(m)["fix"] = json!(""),
            "findings[0]: fix is empty",
        ),
        (
            "unknown severity",
            |m| finding_of(m)["severity"] = json!("critical"),
            r#"findings[0]: severity "critical" must be one of"#,
        ),
        (
            "capitalized severity",
            |m| finding_of(m)["severity"] = json!("High"),
            r#"findings[0]: severity "High" must be one of"#,
        ),
        (
            "two-line title",
            |m| finding_of(m)["title"] = json!("one\ntwo"),
            "findings[0]: title must be one line",
        ),
        (
            "rule of another lens",
            |m| finding_of(m)["rule"] = json!("correctness/logic"),
            r#"findings[0]: rule "correctness/logic" is not one of your lens's rules"#,
        ),
        (
            "path not in the reviewed version",
            |m| finding_of(m)["path"] = json!("pkg/client/nope.go"),
            "findings[0]: path pkg/client/nope.go does not exist in the reviewed version",
        ),
        (
            "lines without a path",
            |m| finding_of(m)["path"] = json!(""),
            "findings[0]: a finding without a path cannot have lines",
        ),
        (
            "start_line without line",
            |m| finding_of(m)["line"] = Value::Null,
            "findings[0]: start_line without line",
        ),
        (
            "line zero",
            |m| {
                finding_of(m)["start_line"] = Value::Null;
                finding_of(m)["line"] = json!(0);
            },
            "findings[0]: line must be >= 1",
        ),
        (
            "start after line",
            |m| finding_of(m)["start_line"] = json!(5),
            "findings[0]: start_line must be between 1 and line",
        ),
        (
            "start_line zero",
            |m| finding_of(m)["start_line"] = json!(0),
            "findings[0]: start_line must be between 1 and line",
        ),
        (
            "line past the end",
            |m| finding_of(m)["line"] = json!(5),
            "findings[0]: line 5 is past the end of pkg/client/a.go (4 lines",
        ),
    ];
    for (name, mutate, want) in cases {
        let mut m = valid.clone();
        mutate(&mut m);
        expect_rejected(&out, &client, name, &m.to_string(), want);
    }
}

// A result file that exists but fails validation is not a review: merge reports the lens
// as not reviewed and the verdict is NAK. Here the result is a clean, schema-valid review
// of another commit, which would otherwise let the run ACK.
#[test]
fn invalid_result_blocks() {
    let (_repo, _tmp, out, client, valid) = result_fixture();
    let r = read_run(&out);
    let mut stale = valid;
    stale["reviewed"] = json!(r.target.base);
    stale["findings"] = json!([]);
    std::fs::write(out.join(&client.result), stale.to_string()).unwrap();
    let merged = merge(&[&out], &tooling(), &no_reviewers(), None).unwrap();
    let rep = read_report(&out);
    let l = &rep.lenses[1];
    assert!(
        l.name == "client"
            && !l.complete
            && l.error.starts_with("invalid result: reviewed is")
            && l.missing.len() == client.scope.len(),
        "lens of an invalid result: {l:?}"
    );
    assert!(
        rep.verdict == "NAK"
            && rep.reasons.len() == 1
            && rep.reasons[0].starts_with("lens client: invalid result"),
        "verdict {}, reasons {:?}",
        rep.verdict,
        rep.reasons
    );
    // The Go tool printed each failed lens after merging; the report carries it.
    assert!(
        merged.report.lenses[1].error.starts_with("invalid result")
            && render(&rep).contains("| client | (not recorded) | 1 | 0 | **failed** |"),
        "merge result or report.md does not show the failed lens:\n{}",
        render(&rep)
    );
    // The same result for the reviewed commit is a clean review, and the run ACKs.
    stale["reviewed"] = json!(r.target.head);
    std::fs::write(out.join(&client.result), stale.to_string()).unwrap();
    merge(&[&out], &tooling(), &no_reviewers(), None).unwrap();
    let rep = read_report(&out);
    assert_eq!(rep.verdict, "ACK", "valid results: {:?}", rep.reasons);
}

// Not in the Go tool's tests: a finding's path is joined to the repository as Go's
// filepath.Join does, so an absolute path does not escape it and a path through ".."
// resolves inside it.
#[test]
fn worktree_finding_paths_join_as_go() {
    let (repo, _) = new_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (out, r) = init(opts(
        repo.path(),
        worktree("HEAD~1"),
        &tmp.path().join("run"),
    ));
    let client = r.reviewers.iter().find(|a| a.name == "client").unwrap();
    let reviewed = r.target.reviewed();
    let absolute = repo
        .path()
        .join("pkg/client/a.go")
        .to_string_lossy()
        .into_owned();
    for (path, want) in [
        (
            absolute.as_str(),
            Some("does not exist in the reviewed version"),
        ),
        ("pkg/x/../client/a.go", None),
    ] {
        let f = finding("client/spec", "high", path, Some(4), "t");
        std::fs::write(
            out.join(&client.result),
            lens_result(client, &reviewed, &[f]),
        )
        .unwrap();
        let v = validate(&out.join(&client.result)).unwrap();
        match want {
            Some(want) => assert!(v.message().contains(want), "{path}: {}", v.message()),
            None => assert!(v.is_valid(), "{path}: {}", v.message()),
        }
    }
}
