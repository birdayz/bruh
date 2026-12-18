//! Writing guidance is shared without weakening scope, evidence or verification.

use serde_json::Value;

use crate::model::{Assignment, Finding, Report, Run, Target};
use crate::prompt::{reviewer_prompt, verifier_prompt};
use crate::target::FileChange;
use crate::testutil::tooling;

fn fixture() -> (Run, Vec<FileChange>) {
    let assignment = Assignment {
        name: "correctness".into(),
        lens: "correctness".into(),
        scope: vec!["src/cache.rs".into(), "src/caller.rs".into()],
        rules: vec!["correctness/logic".into(), "correctness/callers".into()],
        result: "results/correctness.json".into(),
        ..Assignment::default()
    };
    let files = assignment
        .scope
        .iter()
        .map(|path| FileChange {
            path: path.clone(),
            old_path: None,
            lines: 10,
        })
        .collect();
    (
        Run {
            target: Target {
                kind: "range".into(),
                base: "abc123".into(),
                head: "def456".into(),
                ..Target::default()
            },
            reviewers: vec![assignment],
            ..Run::default()
        },
        files,
    )
}

fn assert_writing_guidance(prompt: &str) {
    let writing = prompt
        .split_once("\n## Writing\n\n")
        .unwrap()
        .1
        .split_once("\n## Result\n")
        .unwrap()
        .0;
    let writing = writing.split_whitespace().collect::<Vec<_>>().join(" ");
    for required in [
        "Lead with the concrete failure, its trigger and impact.",
        "Keep titles short; make summaries, evidence and actionable fixes compact.",
        "Critique the code, never the author.",
        "No abuse, praise, walkthroughs, filler hedging or process narration.",
        "State genuine uncertainty, missing evidence and failed or incomplete verification explicitly; never imply more certainty than the evidence supports.",
        "Keep all evidence needed to verify each finding: file:line, references, relevant snippets and links.",
        "Never drop findings, change severity or reduce coverage for brevity.",
    ] {
        assert!(
            writing.contains(required),
            "missing {required:?}: {writing}"
        );
    }
}

fn example(prompt: &str) -> Value {
    let result = prompt.split_once("\n## Result\n\n").unwrap().1;
    let json = result
        .split_once("```json\n")
        .unwrap()
        .1
        .split_once("\n```")
        .unwrap()
        .0;
    serde_json::from_str(json).unwrap()
}

#[test]
fn reviewer_prose_is_direct_and_compact_without_weakening_review_or_coverage() {
    let (run, files) = fixture();
    let a = &run.reviewers[0];
    let prompt = reviewer_prompt("out", &tooling(), &run, a, &[], None, &files);
    assert_writing_guidance(&prompt);
    for path in &a.scope {
        assert!(prompt.contains(&format!("- `{path}`\n")));
    }
    for rule in &a.rules {
        assert!(prompt.contains(rule));
    }
    for unchanged in [
        "sweep your whole scope for every other instance",
        "one finding per instance",
        "If you could not confirm something, say so in the body\n  and lower the severity; do not guess.",
        "Severity is the rule's default unless the concrete impact is clearly higher or lower",
        "`scope.reviewed` plus `scope.not_reviewed` must list every file in your scope",
        "A file with nothing in it to review, such as a binary, is reviewed once you have seen that: list it under `scope.reviewed`.",
        "No finding is a valid result. Do not pad the report.",
    ] {
        assert!(prompt.contains(unchanged), "lost {unchanged:?}");
    }
    let json = example(&prompt);
    assert_eq!(
        json["summary"],
        "Compact result: the failure and impact, or no findings."
    );
    assert_eq!(
        json["findings"][0]["title"],
        "Short title naming the failure"
    );
    assert_eq!(
        json["findings"][0]["body"],
        "Concrete failure, trigger and impact."
    );
    assert_eq!(
        json["findings"][0]["evidence"],
        "file:line, references and facts needed to verify the failure."
    );
    assert_eq!(json["findings"][0]["fix"], "One actionable correction.");
    assert_eq!(json["findings"][0]["severity"], "high");
    assert_eq!(json["findings"][0]["rule"], a.rules[0]);
    assert!(!prompt.contains("Two or three sentences: what you checked"));
}

#[test]
fn verifier_prose_is_direct_without_rerating_dropping_or_truncating_findings() {
    let (run, _) = fixture();
    let body = "Retry discards the pending write when the connection closes.\n\n```rust\ncache.clear();\nretry();\n```\n\n[Contract](docs/retry.md#pending-writes)";
    let evidence =
        "src/cache.rs:18 clears the pending write before retry; src/caller.rs:42 requires it.\n"
            .repeat(80);
    let fix = "Keep pending writes until the retry succeeds.";
    let report = Report {
        findings: vec![
            Finding {
                id: "F1".into(),
                severity: "high".into(),
                rule: "correctness/logic".into(),
                path: "src/cache.rs".into(),
                line: Some(18),
                title: "Retry discards pending writes".into(),
                body: body.into(),
                evidence: evidence.clone(),
                fix: fix.into(),
                ..Finding::default()
            },
            Finding {
                id: "F2".into(),
                severity: "medium".into(),
                rule: "correctness/callers".into(),
                path: "src/caller.rs".into(),
                line: Some(42),
                title: "Caller retries without pending data".into(),
                body: "The caller retries an empty write set after the cache clears it.".into(),
                evidence: "src/caller.rs:42 retries without rebuilding the write set.".into(),
                fix: "Pass the pending data through retry.".into(),
                ..Finding::default()
            },
        ],
        ..Report::default()
    };
    let prompt = verifier_prompt(
        "out",
        &tooling(),
        &run,
        &report,
        &["F1".into(), "F2".into()],
    );
    assert_writing_guidance(&prompt);
    for finding in &report.findings {
        assert!(prompt.contains(&format!("### {} — [{}]", finding.id, finding.severity)));
        for text in [
            &finding.title,
            &finding.body,
            &finding.evidence,
            &finding.fix,
        ] {
            assert!(
                prompt.contains(text),
                "finding text was rewritten or truncated"
            );
        }
    }
    assert!(prompt.contains("the finding is confirmed even if you would weigh it differently"));
    assert!(prompt.contains("one that is at least as severe and is not itself a duplicate"));
    assert!(prompt.contains(
        "Leave a finding out only if you genuinely cannot decide; it then stays unverified."
    ));
    let json = example(&prompt);
    assert_eq!(
        json["verdicts"][0]["evidence"],
        "Concrete facts that confirm or refute the failure, with file:line."
    );
}

#[test]
fn both_prompts_judge_findings_against_the_base() {
    let (run, files) = fixture();
    let reviewer = reviewer_prompt(
        "/out",
        &tooling(),
        &run,
        &run.reviewers[0],
        &[],
        None,
        &files,
    );
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let reviewer = flat(&reviewer);
    assert!(
        reviewer.contains("The base, before the change: `abc123`"),
        "{reviewer}"
    );
    assert!(
        reviewer.contains("Report only defects this change introduces"),
        "{reviewer}"
    );
    assert!(
        reviewer.contains("do not ask a change to fix what it did not break"),
        "{reviewer}"
    );
    let report = Report {
        findings: vec![Finding {
            id: "F1".into(),
            severity: "high".into(),
            rule: "correctness/logic".into(),
            ..Finding::default()
        }],
        ..Report::default()
    };
    let verifier = flat(&verifier_prompt(
        "/out",
        &tooling(),
        &run,
        &report,
        &["F1".into()],
    ));
    assert!(
        verifier.contains("The base, before the change: `abc123`"),
        "{verifier}"
    );
    assert!(
        verifier.contains("**preexisting**: the defect is real, but the base already has it"),
        "{verifier}"
    );
}
