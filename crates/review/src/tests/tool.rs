//! tool_test.go

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::github::{commentable, neutralize};
use crate::lens::{
    CORE_LENSES, Config, Lens, LensFile, Meta, Rule, SCHEMAS, load_config, load_lenses, match_any,
    parse_frontmatter,
};
use crate::model::{
    FindingInput, FindingVerdict, LensResult, NotReviewed, ResultScope, SEVERITY_NAMES, Severity,
    Verification,
};
use crate::plan::{plan, plan_assignments};
use crate::pr::report_summary;
use crate::prompt::enabled_rules;
use crate::report::{lens_base, merge, render, render_file, verdict_line, verify};
use crate::target::{FileChange, TargetSpec, changed_files, pin_target};
use crate::testutil::*;
use crate::validate::{LENS_RESULT, Shape, VERIFICATION, validate};
use crate::{Validation, shell_quote, write_json};

fn schema(name: &str) -> Value {
    serde_json::from_str(SCHEMAS.iter().find(|(n, _)| *n == name).unwrap().1).unwrap()
}

fn field<'a>(shape: &'a Shape, name: &str) -> &'a Shape {
    match shape {
        Shape::Object(fields) => &fields.iter().find(|(n, _)| *n == name).unwrap().1,
        _ => panic!("{shape:?} is not an object"),
    }
}

fn items(shape: &Shape) -> &Shape {
    match shape {
        Shape::Array(item) => item,
        _ => panic!("{shape:?} is not an array"),
    }
}

/// The JSON keys a struct serializes, sorted.
fn struct_keys<T: Serialize + Default>() -> Vec<String> {
    let mut keys: Vec<String> = serde_json::to_value(T::default())
        .unwrap()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    keys.sort();
    keys
}

fn shape_keys(shape: &Shape) -> Vec<String> {
    let Shape::Object(fields) = shape else {
        panic!("{shape:?} is not an object")
    };
    let mut keys: Vec<String> = fields.iter().map(|(n, _)| n.to_string()).collect();
    keys.sort();
    keys
}

fn schema_keys(node: &Value) -> (Vec<String>, Vec<String>) {
    let mut keys: Vec<String> = node["properties"]
        .as_object()
        .map(|p| p.keys().cloned().collect())
        .unwrap_or_default();
    let mut required: Vec<String> = node["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap().to_string())
        .collect();
    keys.sort();
    required.sort();
    assert_eq!(
        node["additionalProperties"],
        Value::Bool(false),
        "schema object {keys:?} must set additionalProperties false"
    );
    (keys, required)
}

// The schemas are what models see; the shapes are what validation accepts and the structs
// what merge reads. They must agree.
#[test]
fn schemas_match_structs() {
    let check = |node: &Value, shape: &Shape, keys_of_struct: Vec<String>, what: &str| {
        let (keys, required) = schema_keys(node);
        assert_eq!(
            keys,
            shape_keys(shape),
            "{what}: schema properties vs shape fields"
        );
        assert_eq!(
            keys, keys_of_struct,
            "{what}: schema properties vs struct fields"
        );
        assert_eq!(
            keys, required,
            "{what}: every property must be required (strict mode)"
        );
    };
    let lens = schema("lens-result.json");
    check(
        &lens,
        &LENS_RESULT,
        struct_keys::<LensResult>(),
        "LensResult",
    );
    let props = &lens["properties"];
    let scope = &props["scope"];
    check(
        scope,
        field(&LENS_RESULT, "scope"),
        struct_keys::<ResultScope>(),
        "ResultScope",
    );
    check(
        &scope["properties"]["not_reviewed"]["items"],
        items(field(field(&LENS_RESULT, "scope"), "not_reviewed")),
        struct_keys::<NotReviewed>(),
        "NotReviewed",
    );
    check(
        &props["findings"]["items"],
        items(field(&LENS_RESULT, "findings")),
        struct_keys::<FindingInput>(),
        "FindingInput",
    );
    let ver = schema("verification.json");
    check(
        &ver,
        &VERIFICATION,
        struct_keys::<Verification>(),
        "Verification",
    );
    check(
        &ver["properties"]["verdicts"]["items"],
        items(field(&VERIFICATION, "verdicts")),
        struct_keys::<FindingVerdict>(),
        "FindingVerdict",
    );

    // Validation enforces the shapes' types, so they must be the schema's types too.
    schema_types(&lens, &LENS_RESULT, "lens-result");
    schema_types(&ver, &VERIFICATION, "verification");
    let mut enum_: Vec<&str> = props["findings"]["items"]["properties"]["severity"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect();
    enum_.sort();
    let mut names = SEVERITY_NAMES.to_vec();
    names.sort();
    assert_eq!(enum_, names, "severity enum vs tool");
}

/// Checks that each schema node's JSON type is the one its shape accepts.
fn schema_types(node: &Value, shape: &Shape, at: &str) {
    let mut got: Vec<String> = match &node["type"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().map(|s| s.as_str().unwrap().to_string()).collect(),
        _ => Vec::new(),
    };
    let (mut want, inner) = match shape {
        Shape::Nullable(inner) => (vec!["null".to_string()], *inner),
        s => (Vec::new(), s),
    };
    want.push(
        match inner {
            Shape::Object(_) => "object",
            Shape::Array(_) => "array",
            Shape::Str => "string",
            Shape::Int => "integer",
            Shape::Nullable(_) => "nullable",
        }
        .to_string(),
    );
    got.sort();
    want.sort();
    assert_eq!(got, want, "{at}: schema type vs shape");
    match inner {
        Shape::Object(fields) => {
            for (name, s) in *fields {
                if node["properties"].get(name).is_some() {
                    schema_types(&node["properties"][name], s, &format!("{at}.{name}"));
                }
            }
        }
        Shape::Array(item) if node.get("items").is_some() => {
            schema_types(&node["items"], item, &format!("{at}[]"))
        }
        _ => {}
    }
}

#[test]
fn parse_frontmatter_cases() {
    let got = parse_frontmatter("lens: x # comment\napplies: [\"a/**\", b/*.go]\nreferences:\n  - one: two\n  - 'three'\nblocking: high\n").unwrap();
    let want: std::collections::BTreeMap<String, Meta> = [
        ("lens", Meta::Str("x".into())),
        ("applies", Meta::List(vec!["a/**".into(), "b/*.go".into()])),
        (
            "references",
            Meta::List(vec!["one: two".into(), "three".into()]),
        ),
        ("blocking", Meta::Str("high".into())),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    assert_eq!(got, want);
    for bad in ["  nested: x", "- orphan", "noColon", "k: [a, b"] {
        assert!(parse_frontmatter(bad).is_err(), "{bad:?}: want an error");
    }
}

fn empty_dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
fn core_lenses_parse() {
    let (core, repo) = load_lenses(&tooling(), empty_dir().path(), &Config::default()).unwrap();
    assert!(repo.is_empty(), "repo lenses from an empty repo: {repo:?}");
    let mut names = Vec::new();
    let mut ids = BTreeSet::new();
    for l in &core {
        names.push(l.name.clone());
        for r in &l.rules {
            assert!(ids.insert(r.id.clone()), "duplicate rule id {}", r.id);
            assert!(
                r.id.starts_with(&format!("{}/", l.name)),
                "rule {} should be namespaced under {}/",
                r.id,
                l.name
            );
        }
    }
    assert_eq!(names, ["correctness", "intent", "maintainability", "tests"]);
    assert!(
        ids.len() >= 20,
        "only {} core rules parsed; a heading format broke?",
        ids.len()
    );
    assert_eq!(CORE_LENSES.len(), 4);
}

#[test]
fn glob() {
    for (glob, path, want) in [
        ("pkg/**", "pkg/a/b.go", true),
        ("pkg/**", "pkgx/a.go", false),
        ("**/*.pb.go", "a/b/c.pb.go", true),
        ("**/*.pb.go", "c.pb.go", true),
        ("pkg/*.go", "pkg/a/b.go", false),
        (
            "pkg/recordlayer/vectorindex/spfresh_*",
            "pkg/recordlayer/vectorindex/spfresh_split.go",
            true,
        ),
        ("a?c", "abc", true),
        ("a.c", "abc", false),
    ] {
        assert_eq!(
            match_any(&[glob.to_string()], path).is_some(),
            want,
            "{glob} ~ {path}"
        );
    }
}

fn fc(path: &str, lines: i64) -> FileChange {
    FileChange {
        path: path.to_string(),
        old_path: None,
        lines,
    }
}

#[test]
fn core_lenses_separate_by_default() {
    let (core, _) = load_lenses(&tooling(), empty_dir().path(), &Config::default()).unwrap();
    let got = plan_assignments(&core, &[], &Config::default(), &[fc("a.go", 5)]);
    assert_eq!(
        names(&got),
        ["correctness", "intent", "maintainability", "tests"],
        "default plan for a tiny diff"
    );
}

#[test]
fn disable_every_rule_of_a_lens() {
    let cfg = Config {
        disable: [
            "intent/claim",
            "intent/proportion",
            "intent/project-rules",
            "intent/docs",
            "tests/vacuity",
        ]
        .map(String::from)
        .to_vec(),
        ..Config::default()
    };
    let (core, _) = load_lenses(&tooling(), empty_dir().path(), &cfg).unwrap();
    let got = plan_assignments(&core, &[], &cfg, &[fc("a.go", 5)]);
    assert_eq!(
        names(&got),
        ["correctness", "maintainability", "tests"],
        "plan with intent disabled"
    );
    for a in &got {
        assert!(
            !(a.lens == "tests" && a.rules.contains(&"tests/vacuity".to_string())),
            "tests keeps a disabled rule: {:?}",
            a.rules
        );
    }
}

fn client_lens() -> Lens {
    Lens {
        name: "client".into(),
        files: vec![LensFile {
            path: "client.md".into(),
            text: String::new(),
        }],
        source: "repo".into(),
        applies: vec!["pkg/client/**".into()],
        references: Vec::new(),
        rules: vec![Rule {
            id: "client/x".into(),
            title: String::new(),
            severity: Severity::Medium,
        }],
    }
}

#[test]
fn plan_assignments_cases() {
    let (core, _) = load_lenses(&tooling(), empty_dir().path(), &Config::default()).unwrap();
    let repo = [client_lens()];
    let cfg = Config {
        combine_core_below_lines: 300,
        ..Config::default()
    };
    let got = plan_assignments(
        &core,
        &repo,
        &cfg,
        &[fc("pkg/client/a.go", 40), fc("docs/x.md", 10)],
    );
    assert_eq!(names(&got), ["core", "client"], "small diff");
    assert_eq!(got[1].scope, ["pkg/client/a.go"], "repo lens scope");
    let big = [
        fc("pkg/client/a.go", 2500),
        fc("pkg/client/b.go", 2500),
        fc("docs/x.md", 10),
    ];
    let got = plan_assignments(&core, &repo, &cfg, &big);
    let want = [
        "correctness",
        "intent",
        "maintainability",
        "tests",
        "client",
    ];
    assert_eq!(
        names(&got),
        want,
        "big diff still has one reviewer per lens"
    );
    for a in &got[..4] {
        assert_eq!(a.scope, ["pkg/client/a.go", "pkg/client/b.go", "docs/x.md"]);
    }
    assert_eq!(got[4].scope, ["pkg/client/a.go", "pkg/client/b.go"]);
}

#[test]
fn replicas() {
    let (core, _) = load_lenses(&tooling(), empty_dir().path(), &Config::default()).unwrap();
    let cfg = Config {
        combine_core_below_lines: 300,
        replicas: 2,
        ..Config::default()
    };
    let got = plan_assignments(&core, &[], &cfg, &[fc("a.go", 10)]);
    assert_eq!(names(&got), ["core.r1", "core.r2"]);
    for (name, want) in [
        ("core.r2", "core"),
        ("correctness.2.r1", "correctness"),
        ("client", "client"),
        ("a.b", "a.b"),
    ] {
        assert_eq!(lens_base(name), want, "lens_base({name})");
    }
}

#[test]
fn end_to_end_run() {
    let (repo, head) = new_repo();
    let tmp = empty_dir();
    let (out, run) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("run")));
    assert!(
        run.target.head == head && run.intent.contains("Because the spec says so"),
        "target {:?} intent {:?}",
        run.target,
        run.intent
    );
    assert_eq!(names(&run.reviewers), ["core", "client"]);
    let prompt = std::fs::read_to_string(out.join("prompts/client.md")).unwrap();
    for want in [
        "### client/spec",
        "the client spec",
        &format!("git show '{head}"),
        "results/client.json",
        "validate",
    ] {
        assert!(prompt.contains(want), "client prompt lacks {want:?}");
    }
    let (core, client) = (&run.reviewers[0], &run.reviewers[1]);

    // A reviewer that forgets a file and cites a rule it does not have is told so.
    let bad = lens_result(
        client,
        &head,
        &[finding(
            "correctness/logic",
            "high",
            "pkg/client/a.go",
            Some(99),
            "t",
        )],
    );
    let mut res: LensResult = serde_json::from_slice(&bad).unwrap();
    res.scope.reviewed = Vec::new();
    std::fs::write(out.join(&client.result), serde_json::to_vec(&res).unwrap()).unwrap();
    let v = validate(&out.join(&client.result)).unwrap();
    assert!(!v.is_valid(), "validate of a bad result: {}", v.message());
    for want in [
        "scope: 1 files",
        "not one of your lens's rules",
        "past the end",
    ] {
        assert!(
            v.message().contains(want),
            "validate output lacks {want:?}:\n{}",
            v.message()
        );
    }

    let mut good = finding(
        "client/spec",
        "high",
        "pkg/client/a.go",
        Some(4),
        "Returns the wrong value",
    );
    good.start_line = Some(3);
    std::fs::write(
        out.join(&client.result),
        lens_result(client, &head, &[good]),
    )
    .unwrap();
    std::fs::write(
        out.join(&core.result),
        lens_result(
            core,
            &head,
            &[finding("maintainability/naming", "low", "", None, "Name")],
        ),
    )
    .unwrap();
    let v = validate(&out.join(&client.result)).unwrap();
    assert!(v.is_valid(), "validate of a good result: {}", v.message());
    let merged = merge(
        &[&out],
        &tooling(),
        &reviewers(&[("all", "test/model high")]),
        None,
    )
    .unwrap();
    // Only the blocking finding is verified; the low one stays unverified by default.
    assert_eq!(merged.to_verify, ["F1"], "merge output");
    let rep = read_report(&out);
    assert!(
        rep.verdict == "NAK"
            && rep.findings[0].status == "unverified"
            && rep.lenses[0].reviewer == "test/model high",
        "unverified report: {rep:?}"
    );

    // The verifier refutes the only blocking finding: ACK, with the refutation kept.
    std::fs::write(
        out.join("verification.json"),
        format!(r#"{{"reviewed": "{head}", "verdicts": [{{"id": "F1", "status": "refuted", "duplicate_of": null, "evidence": "The spec says two."}}]}}"#),
    )
    .unwrap();
    let rep = verify(&out, "test/model", None).unwrap();
    assert_eq!(verdict_line(&rep), format!("bruh-code-review: ACK {head}"));
    let md = render_file(&out.join("report.json")).unwrap();
    assert!(
        md.ends_with(&format!("bruh-code-review: ACK {head}\n")) && md.contains("## Refuted"),
        "report.md:\n{md}"
    );
    assert_eq!(std::fs::read_to_string(out.join("report.md")).unwrap(), md);
    assert_eq!(read_report(&out).verdict, "ACK", "gate on ACK");

    // Confirming it instead blocks, and the gate says so.
    std::fs::write(
        out.join("verification.json"),
        format!(r#"{{"reviewed": "{head}", "verdicts": [{{"id": "F1", "status": "confirmed", "duplicate_of": null, "evidence": "Yes."}}]}}"#),
    )
    .unwrap();
    verify(&out, "test/model", None).unwrap();
    assert_eq!(read_report(&out).verdict, "NAK", "gate on NAK");
}

#[test]
fn missing_result_blocks() {
    let (repo, _) = new_repo();
    let tmp = empty_dir();
    let (out, _) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("run")));
    merge(&[&out], &tooling(), &no_reviewers(), None).unwrap();
    let rep = read_report(&out);
    assert!(
        rep.verdict == "NAK" && rep.reasons.len() == 2,
        "a run with no results must NAK on both missing lenses: {:?}",
        rep.reasons
    );
}

#[test]
fn worktree_target() {
    let (repo, _) = new_repo();
    let root = repo.path();
    std::fs::write(root.join("pkg/client/new.go"), "package client\n").unwrap();
    let (target, _) = pin_target(root, &TargetSpec::Worktree { base: None }, "gh").unwrap();
    let files = changed_files(root, &target).unwrap();
    assert!(
        files.len() == 1 && files[0].path == "pkg/client/new.go",
        "worktree files {files:?}"
    );
    let before = target.tree.clone();
    std::fs::write(
        root.join("pkg/client/new.go"),
        "package client // changed\n",
    )
    .unwrap();
    let (again, _) = pin_target(root, &TargetSpec::Worktree { base: None }, "gh").unwrap();
    assert_ne!(
        again.tree, before,
        "the worktree digest must change when an untracked file changes"
    );
}

#[test]
fn commentable_lines() {
    let patch =
        "@@ -1,3 +1,4 @@\n package x\n-old\n+new\n+added\n context\n@@ -10,2 +11,2 @@\n a\n+b";
    let want: HashMap<i64, i64> = [(1, 1), (2, 1), (3, 1), (4, 1), (11, 2), (12, 2)]
        .into_iter()
        .collect();
    assert_eq!(commentable(patch), want);
}

#[test]
fn neutralize_mentions() {
    for (input, want) in [
        ("ask @claude", "ask @\u{200b}claude"),
        ("`@codex` run", "`@\u{200b}codex` run"),
        ("a@b.com", "a@b.com"),
        ("@x @y", "@\u{200b}x @\u{200b}y"),
        ("(@team/owner)", "(@\u{200b}team/owner)"),
    ] {
        assert_eq!(neutralize(input), want, "neutralize({input:?})");
    }
}

#[test]
fn verify_from_defaults_to_blocking() {
    for (config, want) in [
        ("", Severity::Medium),
        ("blocking: high\n", Severity::High),
        ("blocking: high\nverify_from: nit\n", Severity::Nit),
    ] {
        let repo = empty_dir();
        write(repo.path(), ".bruh/review/config.yaml", config);
        let cfg = load_config(repo.path()).unwrap();
        assert_eq!(cfg.verify_from, want, "config {config:?}");
    }
    // A repository with no config at all.
    let cfg = load_config(empty_dir().path()).unwrap();
    assert!(
        cfg.verify_from == cfg.blocking && cfg.blocking == Severity::Medium,
        "no config: {cfg:?}"
    );
}

#[test]
fn a_lens_can_block_from_a_higher_severity() {
    let repo = empty_dir();
    write(
        repo.path(),
        ".bruh/review/config.yaml",
        "blocking: medium\nlens_blocking:\n  - tests=high\n  - maintainability: high\n",
    );
    let cfg = load_config(repo.path()).unwrap();
    assert_eq!(cfg.lens_blocking.get("tests"), Some(&Severity::High));
    assert_eq!(
        cfg.lens_blocking.get("maintainability"),
        Some(&Severity::High)
    );
    write(
        repo.path(),
        ".bruh/review/config.yaml",
        "lens_blocking: [tests]\n",
    );
    assert!(load_config(repo.path()).is_err());

    let finding = |id: &str, rule: &str, severity: &str| crate::model::Finding {
        id: id.into(),
        rule: rule.into(),
        severity: severity.into(),
        status: "confirmed".into(),
        ..Default::default()
    };
    let mut rep = crate::model::Report {
        blocking: "medium".into(),
        lens_blocking: [("tests".to_string(), "high".to_string())].into(),
        findings: vec![
            finding("F1", "tests/claim", "medium"),
            finding("F2", "correctness/logic", "medium"),
        ],
        ..Default::default()
    };
    crate::decide(&mut rep);
    assert_eq!(rep.verdict, "NAK");
    assert_eq!(rep.reasons.len(), 1, "{:?}", rep.reasons);
    assert!(rep.reasons[0].starts_with("F2 "), "{:?}", rep.reasons);
    rep.findings.pop();
    crate::decide(&mut rep);
    assert_eq!(rep.verdict, "ACK", "{:?}", rep.reasons);
    assert!(render(&rep).contains("Blocking severity: medium (tests: high)."));
}

#[test]
fn verify_from_config() {
    let (repo, _) = new_repo();
    write(
        repo.path(),
        ".bruh/review/config.yaml",
        "combine_core_below_lines: 300\nverify_from: medium\n",
    );
    let tmp = empty_dir();
    let (out, r) = init(opts(
        repo.path(),
        worktree("HEAD~1"),
        &tmp.path().join("run"),
    ));
    assert_eq!(r.verify_from, "medium");
    let reviewed = r.target.reviewed();
    for a in &r.reviewers {
        let sev = if a.name == "client" { "high" } else { "low" };
        let f = finding(
            &a.rules[0],
            sev,
            "pkg/client/a.go",
            Some(3),
            &format!("Low {}", a.name),
        );
        std::fs::write(out.join(&a.result), lens_result(a, &reviewed, &[f])).unwrap();
    }
    let merged = merge(&[&out], &tooling(), &no_reviewers(), None).unwrap();
    assert_eq!(merged.to_verify, ["F1"], "merge with verify_from medium");
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            } else {
                out.push(e.path());
            }
        }
    }
    out
}

// A lens file comes from the reviewed repository; its name must not pick where the plan writes.
#[test]
fn repository_lens_name_cannot_escape_the_run() {
    for name in [
        "../../victim",
        "a/b",
        "a.b",
        "Client",
        "-x",
        "core",
        "verifier",
        r#""x y""#,
    ] {
        let (repo, _) = new_repo();
        let lens = format!(
            "---\nlens: {name}\napplies: [\"pkg/**\"]\n---\n### pwn/x — X\nSeverity: high\nCheck: x.\n"
        );
        write(repo.path(), ".bruh/review/pwn.md", &lens);
        let parent = empty_dir();
        let out = parent.path().join("a").join("run");
        match plan(&opts(repo.path(), commit("HEAD"), &out)) {
            Ok(_) => panic!("lens {name:?}: the plan accepted it"),
            Err(e) => assert!(e.to_string().contains("lens name"), "lens {name:?}: {e}"),
        }
        let written = files_under(parent.path());
        assert!(
            written.is_empty(),
            "lens {name:?}: the plan wrote {written:?}"
        );
    }
}

// Changed file names come from the PR author; the commands a reviewer copies must treat
// each one as a single word.
#[test]
fn diff_command_quotes_every_path() {
    let (repo, _) = new_repo();
    let odd = ["x;touch pwned;#.go", "it's (here).go", "a|b&c.go"];
    for name in odd {
        write(repo.path(), name, "package x\n");
    }
    git_t(repo.path(), &["add", "."]);
    git_t(repo.path(), &["commit", "-q", "-m", "odd names"]);
    let tmp = empty_dir();
    let out = tmp.path().join("it's a run");
    let p = plan(&opts(repo.path(), commit("HEAD"), &out)).unwrap();
    assert_eq!(p.run_dir, out.to_string_lossy(), "plan run directory");
    let prompt = std::fs::read_to_string(out.join("prompts/core.md")).unwrap();
    let diff = prompt
        .lines()
        .find_map(|l| l.strip_prefix("- Your diff: `"))
        .map(|c| c.trim_end_matches('`').to_string())
        .unwrap_or_else(|| panic!("no diff command in the prompt:\n{prompt}"));
    let got = std::process::Command::new("sh")
        .args(["-c", &diff])
        .current_dir(repo.path())
        .output()
        .unwrap();
    assert!(
        got.status.success(),
        "{diff}: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    assert!(
        !repo.path().join("pwned").exists(),
        "running the diff command ran a command from a file name: {diff}"
    );
    let text = String::from_utf8_lossy(&got.stdout);
    for name in odd {
        assert!(
            text.contains(&format!("+++ b/{name}")),
            "diff lacks {name}:\n{text}"
        );
    }
    let result = out.join("results/core.json");
    assert!(
        prompt.contains(&format!(
            "validate {}`",
            shell_quote(&result.to_string_lossy())
        )),
        "prompt does not quote the result path"
    );
}

// A result the schema rejects is not a clean review, even when it decodes: null for the
// findings list or for a path must not read as "no findings" or "no file".
#[test]
fn schema_invalid_result_is_not_a_review() {
    let (repo, head) = new_repo();
    let tmp = empty_dir();
    let (out, r) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("run")));
    let (core, client) = (&r.reviewers[0], &r.reviewers[1]);
    std::fs::write(out.join(&client.result), lens_result(client, &head, &[])).unwrap();
    let core_file = out.join(&core.result);
    let scope = serde_json::to_string(&core.scope).unwrap();
    for (name, result, want) in [
        (
            "null findings",
            format!(
                r#"{{"lens": "core", "reviewed": "{head}", "scope": {{"reviewed": {scope}, "not_reviewed": []}}, "summary": "s", "findings": null}}"#
            ),
            "schema: findings: must be an array",
        ),
        (
            "null path",
            format!(
                r#"{{"lens": "core", "reviewed": "{head}", "scope": {{"reviewed": {scope}, "not_reviewed": []}}, "summary": "s", "findings": [
			{{"rule": "correctness/logic", "severity": "high", "path": null, "start_line": null, "line": null, "title": "t", "body": "b", "evidence": "e", "fix": "f"}}]}}"#
            ),
            "schema: findings[0].path: must be a string",
        ),
    ] {
        std::fs::write(&core_file, result).unwrap();
        let v = validate(&core_file).unwrap();
        assert!(
            !v.is_valid() && v.message().contains(want),
            "{name}: validate:\n{}",
            v.message()
        );
        merge(&[&out], &tooling(), &no_reviewers(), None).unwrap();
        let rep = read_report(&out);
        assert!(
            rep.verdict == "NAK" && !rep.lenses[0].complete && rep.lenses[0].error.contains(want),
            "{name}: merge took it as a review: verdict {}, lens {:?}",
            rep.verdict,
            rep.lenses[0]
        );
    }
}

// A disabled rule is gone from the reviewer's instructions, not only from the ids it may cite.
#[test]
fn disabled_rule_leaves_the_prompt() {
    let (repo, _) = new_repo();
    write(
        repo.path(),
        ".bruh/review/config.yaml",
        "disable: [tests/vacuity]\n",
    );
    let tmp = empty_dir();
    let (out, _) = init(opts(
        repo.path(),
        worktree("HEAD~1"),
        &tmp.path().join("run"),
    ));
    let prompt = std::fs::read_to_string(out.join("prompts/tests.md")).unwrap();
    for gone in ["tests/vacuity", "assertions that hold for the old code too"] {
        assert!(
            !prompt.contains(gone),
            "the tests prompt still has {gone:?}"
        );
    }
    for kept in [
        "Procedure, before applying the rules",
        "### tests/claim",
        "### tests/determinism",
        "### tests/isolation",
    ] {
        assert!(prompt.contains(kept), "the tests prompt lost {kept:?}");
    }
}

// A subheading inside a disabled rule is part of that rule; only the next rule or a
// section heading ends it.
#[test]
fn disabled_rule_keeps_its_subheadings() {
    let body = "Intro.\n\n### a/off — Disabled\nOff text.\n\n### Notes\nStill off.\n#### Deeper\nAlso off.\n\n\
                ### a/on — Enabled\nOn text.\n\n## Appendix\nKept.";
    let got = enabled_rules(
        body,
        &[Rule {
            id: "a/on".into(),
            title: String::new(),
            severity: Severity::Medium,
        }],
    );
    for gone in ["a/off", "Off text", "Notes", "Still off", "Also off"] {
        assert!(
            !got.contains(gone),
            "kept {gone:?} of the disabled rule:\n{got}"
        );
    }
    for kept in ["Intro.", "### a/on", "On text.", "## Appendix", "Kept."] {
        assert!(got.contains(kept), "lost {kept:?}:\n{got}");
    }
}

// A re-review pins the earlier review's head to a full sha, reviews the delta since it,
// and hands each reviewer the earlier open findings under its own rules.
#[test]
fn re_review_prompt() {
    let (repo, head1) = new_repo();
    let tmp = empty_dir();
    let (first, r1) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("first")));
    for a in &r1.reviewers {
        let f = if a.name == "client" {
            finding(
                "client/spec",
                "high",
                "pkg/client/a.go",
                Some(4),
                "Earlier client defect",
            )
        } else {
            finding(&a.rules[0], "low", "README.md", None, "Core finding")
        };
        std::fs::write(first.join(&a.result), lens_result(a, &head1, &[f])).unwrap();
    }
    merge(&[&first], &tooling(), &no_reviewers(), None).unwrap();
    // The earlier report names its head abbreviated, as a hand-edited or older report may.
    let mut rep = read_report(&first);
    rep.target.head = head1[..9].to_string();
    write_json(&first.join("report.json"), &rep).unwrap();
    write(
        repo.path(),
        "pkg/client/a.go",
        "package client\n\n// A returns three.\nfunc A() int { return 3 }\n",
    );
    git_t(repo.path(), &["commit", "-q", "-am", "Return three"]);
    let head2 = git_t(repo.path(), &["rev-parse", "HEAD"]);

    let mut o = opts(
        repo.path(),
        range("HEAD~2..HEAD"),
        &tmp.path().join("second"),
    );
    o.previous = Some(first.join("report.json"));
    let (second, r2) = init(o);
    assert_eq!(r2.delta_base, head1, "delta base, want the full sha");
    let client = std::fs::read_to_string(second.join("prompts/client.md")).unwrap();
    let core = std::fs::read_to_string(second.join("prompts/core.md")).unwrap();
    for want in [
        "## This is a re-review",
        &format!("git diff {head1} {head2}"),
        "Earlier client defect",
    ] {
        assert!(client.contains(want), "client prompt lacks {want:?}");
    }
    assert!(
        !core.contains("Earlier client defect"),
        "the core reviewer got a finding under a rule it does not have"
    );
}

// Obsolete size configuration must not create extra reviewers whose generated names
// collide with a repository lens's name.
#[test]
fn legacy_size_configuration_does_not_create_agent_name_clashes() {
    let (repo, _) = new_repo();
    write(repo.path(), ".bruh/review/config.yaml", "chunk_lines: 1\n");
    write(
        repo.path(),
        ".bruh/review/tests-1.md",
        "---\nlens: tests-1\napplies: [\"pkg/client/**\"]\n---\nT.\n\n### tests-1/x — X\nCheck: x.\n",
    );
    git_t(repo.path(), &["add", "."]);
    git_t(repo.path(), &["commit", "-q", "-m", "lens"]);
    let tmp = empty_dir();
    let p = plan(&opts(
        repo.path(),
        range("HEAD~2..HEAD"),
        &tmp.path().join("run"),
    ))
    .unwrap();
    assert_eq!(p.reviewers.len(), 6);
    let agents: BTreeSet<_> = p.reviewers.iter().map(|a| &a.agent).collect();
    assert_eq!(agents.len(), p.reviewers.len());
    for lens in ["tests", "tests-1"] {
        assert!(p.reviewers.iter().any(|a| a.name == lens));
    }
    assert!(
        p.warnings
            .iter()
            .any(|w| w.contains("chunk_lines is obsolete and ignored"))
    );
}

// A change no applies glob describes, such as an RFC, gets a repository lens only when
// asked for, and then on the whole change.
#[test]
fn requested_lens_reviews_the_whole_change() {
    let (repo, _) = new_repo();
    write(repo.path(), "rfcs/001-client.md", "# Client RFC\n");
    git_t(repo.path(), &["add", "."]);
    git_t(repo.path(), &["commit", "-q", "-m", "RFC"]);
    let tmp = empty_dir();
    let attempt = |n: &str, lenses: &[&str]| {
        let mut o = opts(repo.path(), commit("HEAD"), &tmp.path().join(n));
        o.lenses = lenses.iter().map(|l| l.to_string()).collect();
        plan(&o).map(|_| read_run(&tmp.path().join(n)))
    };
    let r = attempt("a", &[]).unwrap();
    assert!(
        r.reviewers.iter().all(|a| a.lens != "client"),
        "the client lens reviews an RFC no glob matches without being asked"
    );
    let r = attempt("b", &["client"]).unwrap_or_else(|e| panic!("lenses [client]: {e}"));
    let client = r.reviewers.iter().find(|a| a.lens == "client");
    assert!(
        client
            .is_some_and(|c| c.scope == ["rfcs/001-client.md"]
                && c.reason == "requested for the whole change"),
        "requested client lens: {client:?}"
    );
    let err = attempt("c", &["nosuch"]).unwrap_err();
    assert!(
        err.to_string()
            .contains("not a repository lens (have: client)"),
        "unknown lens: {err}"
    );
}

// A lens glob that matches nothing would drop its lens silently; the plan and every
// rendering of the report say so instead.
#[test]
fn stale_lens_glob_is_reported() {
    let (repo, _) = new_repo();
    write(
        repo.path(),
        ".bruh/review/typo.md",
        "---\nlens: typo\napplies: [\"pkg/clinet/**\"]\n---\nT.\n\n### typo/x — X\nCheck: x.\n",
    );
    git_t(repo.path(), &["add", "."]);
    git_t(repo.path(), &["commit", "-q", "-m", "typo lens"]);
    let tmp = empty_dir();
    let out = tmp.path().join("run");
    let p = plan(&opts(repo.path(), range("HEAD~2..HEAD"), &out)).unwrap();
    let want = r#"lens typo: applies glob "pkg/clinet/**" matches no file in the reviewed tree"#;
    assert_eq!(p.warnings, [want], "plan warnings");
    merge(&[&out], &tooling(), &no_reviewers(), None).unwrap();
    let rep = read_report(&out);
    assert_eq!(rep.warnings, [want], "report warnings");
    assert!(
        render(&rep).contains(&format!("**Configuration:** {want}"))
            && report_summary(&rep).contains(&format!("**Configuration:** {want}")),
        "report.md or the PR review lacks the warning"
    );
}

// A long intent is cut on a character boundary, and the prompt says where the whole is.
#[test]
fn long_intent_points_at_the_whole() {
    let (repo, _) = new_repo();
    let tmp = empty_dir();
    let intent = format!("x{} END OF INTENT", "ä".repeat(3000));
    let mut o = opts(repo.path(), commit("HEAD"), &tmp.path().join("run"));
    o.intent = Some(intent);
    let (out, r) = init(o);
    let data = std::fs::read(out.join("prompts/core.md")).unwrap();
    let prompt = String::from_utf8(data).expect("the prompt cuts a character in half");
    assert!(!prompt.contains("END OF INTENT"), "the intent was not cut");
    let whole = format!("the `intent` field of `{}`", out.join("run.json").display());
    assert!(
        prompt.contains("That is the first 3999 of ") && prompt.contains(&whole),
        "the prompt does not say where the whole intent is"
    );
    assert!(
        r.intent.contains("END OF INTENT"),
        "run.json does not hold the whole intent"
    );
}

#[test]
fn validation_message_is_the_go_output() {
    assert_eq!(
        Validation::Valid("ok: 2 findings".into()).message(),
        "ok: 2 findings\n"
    );
    assert_eq!(
        Validation::Invalid(vec!["a".into(), "b".into()]).message(),
        "invalid: 2 problems; fix them and run validate again:\n  - a\n  - b\n"
    );
}

// On the PR's own branch the checkout's HEAD is reviewed, even when GitHub still reports an
// older head (a push not yet visible); on any other branch the PR's head is.
#[test]
fn a_pr_on_its_own_branch_reviews_the_local_head() {
    let (tmp, first) = new_repo();
    let root = tmp.path();
    git_t(root, &["checkout", "-q", "-b", "feat"]);
    git_t(
        root,
        &[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "pushed, not yet visible",
        ],
    );
    let local = git_t(root, &["rev-parse", "HEAD"]);
    let base = git_t(root, &["rev-parse", "main~0"]);
    let gh = root.join("fake-gh");
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\ncat <<'EOF'\n{}\nEOF\n",
            serde_json::json!({"number": 7, "headRefOid": first, "headRefName": "feat",
                "baseRefOid": base, "baseRefName": "main", "title": "t", "body": "b",
                "url": "https://github.com/o/r/pull/7"})
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let spec = TargetSpec::Pr {
        number: 7,
        repo: None,
    };
    let gh = gh.to_str().unwrap();
    let (target, _) = pin_target(root, &spec, gh).unwrap();
    assert_eq!(target.head, local, "on the PR branch, the local HEAD");
    git_t(root, &["checkout", "-q", "main"]);
    let (target, _) = pin_target(root, &spec, gh).unwrap();
    assert_eq!(target.head, first, "elsewhere, the PR's head");
}
