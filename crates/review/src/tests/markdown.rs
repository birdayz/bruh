//! Exact GitHub Markdown, including fenced snippets and durable execution errors.

use super::*;
use crate::model::{LensReport, Target};
use crate::pr::report_summary;
use crate::report::decide;

const HIGH: &str =
    "<sub><sub>![HIGH](https://img.shields.io/badge/HIGH-orange?style=flat)</sub></sub>";

fn finding() -> Finding {
    Finding {
        id: "F1".into(), lenses: vec!["correctness".into()], rule: "correctness/logic".into(),
        severity: "high".into(), status: "confirmed".into(), path: "src/lib.rs".into(),
        line: Some(7), title: "Reject an empty key".into(),
        body: "An empty key reaches `lookup`.\nThe request then panics instead of returning an error.".into(),
        fix: "```rust\nif key.is_empty() { return Err(Error::Empty); }\n```".into(),
        evidence: "At [lookup](https://example/src/lib.rs#L7):\n\n```rust\nlet first = key[0];\n```\n\nThe empty input reproduces the panic.".into(),
        verification: "Confirmed with an empty key.\n\n```text\nindex out of bounds\n```".into(),
        ..Finding::default()
    }
}

#[test]
fn inline_comment_keeps_issue_and_fix_visible_with_exact_markdown_and_marker() {
    let f = finding();
    let raw = serde_json::to_value(&f).unwrap();
    let files = HashMap::from([("src/lib.rs".into(), HashMap::from([(7, 1)]))]);
    let comment = inline_comment(&f, &files).unwrap();
    // Opt-in local artifact for inspecting this actual renderer with GitHub's
    // Markdown API; ordinary tests do no network work and write no preview.
    if let Some(path) = std::env::var_os("BRUH_REVIEW_COMMENT_PREVIEW") {
        std::fs::write(path, &comment.body).unwrap();
    }
    let expected = format!(
        "**{HIGH} Reject an empty key**\n\n\
An empty key reaches `lookup`.\n\
The request then panics instead of returning an error.\n\n\
**Fix:**\n\n\
```rust\n\
if key.is_empty() {{ return Err(Error::Empty); }}\n\
```\n\n\
<details>\n\
<summary>Evidence</summary>\n\n\
At [lookup](https://example/src/lib.rs#L7):\n\n\
```rust\n\
let first = key[0];\n\
```\n\n\
The empty input reproduces the panic.\n\n\
</details>\n\n\
<details>\n\
<summary>Verification</summary>\n\n\
Confirmed with an empty key.\n\n\
```text\n\
index out of bounds\n\
```\n\n\
</details>\n\n\
`correctness/logic` · lens correctness · F1\n\n\
<!-- bruh-finding rule=correctness/logic path=src/lib.rs line=7 -->"
    );
    assert_eq!(comment.body, expected);
    assert_eq!(comment.path, "src/lib.rs");
    assert_eq!(comment.line, 7);
    assert!(comment.body.find("**Fix:**").unwrap() < comment.body.find("<details>").unwrap());
    assert_eq!(
        serde_json::to_value(&f).unwrap(),
        raw,
        "rendering changed the audit data"
    );
}

#[test]
fn missing_optional_evidence_and_verification_do_not_render_empty_details() {
    let mut f = finding();
    f.evidence.clear();
    f.verification = " \n\t".into();
    f.fix = "Reject the empty key before lookup.\nReturn `Error::Empty`.".into();
    assert_eq!(
        finding_text(&f, false),
        "An empty key reaches `lookup`.\nThe request then panics instead of returning an error.\n\n\
**Fix:**\n\nReject the empty key before lookup.\nReturn `Error::Empty`.\n\n\
`correctness/logic` · lens correctness · F1"
    );
    f.verification = "Confirmed at [line 7](https://example/#L7).".into();
    assert_eq!(finding_text(&f, false).matches("<details>").count(), 1);
    assert!(finding_text(&f, false).contains("<summary>Verification</summary>\n\nConfirmed at [line 7](https://example/#L7).\n\n</details>"));
    f.evidence = "    assert!(key.is_empty());\n    lookup(key);".into();
    assert!(finding_text(&f, false).contains("<summary>Evidence</summary>\n\n    assert!(key.is_empty());\n    lookup(key);\n\n</details>"), "indented code was stripped");
}

#[test]
fn details_escape_summary_html_but_preserve_markdown_body_and_blank_lines() {
    assert_eq!(
        markdown_details(
            "Failure <repair> & \"provider\" 'x'\nnext",
            "[trace](https://example/)\n\n```text\n<error>\n```"
        ),
        "<details>\n<summary>Failure &lt;repair&gt; &amp; &quot;provider&quot; &#39;x&#39; next</summary>\n\n\
[trace](https://example/)\n\n```text\n<error>\n```\n\n</details>"
    );
}

#[test]
fn summary_errors_are_compact_but_keep_every_phase_and_embedded_fence_in_details() {
    let error = "validation: missing result\nrepair turn: provider failed <closed>\n```text\nrequest req-42\n```";
    let mut rep = Report {
        target: Target {
            head: "abc123".into(),
            ..Target::default()
        },
        blocking: "medium".into(),
        verified: false,
        verifier_error: "turn: verifier failed\nrequest verify-42".into(),
        lenses: vec![LensReport {
            name: "correctness<&>".into(),
            reviewer: "fixture/default/offline".into(),
            scope: 2,
            error: error.into(),
            ..LensReport::default()
        }],
        ..Report::default()
    };
    decide(&mut rep);
    let raw = serde_json::to_value(&rep).unwrap();
    assert_eq!(
        report_summary(&rep),
        "### bruh code review: NAK\n\n\
`abc123` · 0 open findings · blocking severity: medium\n\n\
Findings are not verified yet.\n\n\
Blocking:\n\
- verifier: **failed** (details below)\n\
- lens correctness<&>: **failed** (details below)\n\n\
<details><summary>Lenses</summary>\n\n\
| Lens | Reviewer | Files | Notes |\n\
|---|---|---|---|\n\
| correctness<&> | fixture/default/offline | 2 | **failed** |\n\n\
</details>\n\n\
Execution errors:\n\n\
<details>\n\
<summary>Failed reviewer: correctness&lt;&amp;&gt;</summary>\n\n\
````text\n\
validation: missing result\n\
repair turn: provider failed <closed>\n\
```text\n\
request req-42\n\
```\n\
````\n\n\
</details>\n\n\
<details>\n\
<summary>Failed verifier</summary>\n\n\
```text\n\
turn: verifier failed\n\
request verify-42\n\
```\n\n\
</details>\n\n\
<!-- bruh-code-review summary -->"
    );
    assert_eq!(serde_json::to_value(&rep).unwrap(), raw);
}

#[test]
fn noninline_findings_use_unindented_details_so_code_and_links_render() {
    let f = finding();
    let rep = Report {
        verdict: "NAK".into(),
        blocking: "medium".into(),
        verified: true,
        target: Target {
            head: "abc123".into(),
            ..Target::default()
        },
        findings: vec![f.clone()],
        ..Report::default()
    };
    let expected = format!(
        "### bruh code review: NAK\n\n`abc123` · 1 open findings · blocking severity: medium\n\n\
Findings not on a changed line:\n\n#### {HIGH} Reject an empty key · `src/lib.rs:7`\n\n{}\n\n\
<details><summary>Lenses</summary>\n\n| Lens | Reviewer | Files | Notes |\n|---|---|---|---|\n\n</details>\n\n\
<!-- bruh-code-review summary -->",
        finding_text(&f, false)
    );
    let body = report_summary(&rep);
    assert_eq!(body, expected);
    assert!(body.contains("\n<summary>Evidence</summary>\n\nAt [lookup]"));
    assert!(!body.contains("\n  <details>"));
}
