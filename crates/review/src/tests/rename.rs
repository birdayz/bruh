//! Rename accounting, atomic planning and the diff commands reviewers actually run.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use crate::lens::{Config, load_lenses};
use crate::model::{LensResult, NotReviewed, Report, Run, Target};
use crate::plan::{plan, plan_assignments};
use crate::prompt::{reviewer_prompt, verifier_prompt};
use crate::report::merge;
use crate::shell_quote;
use crate::target::{FileChange, TargetSpec, changed_files, parse_numstat, pin_target};
use crate::testutil::*;
use crate::validate::validate;

fn change(old: Option<&str>, path: &str, lines: i64) -> FileChange {
    FileChange {
        path: path.into(),
        old_path: old.map(String::from),
        lines,
    }
}

fn text() -> String {
    (0..3500)
        .map(|n| format!("line {n:04}: retained content\n"))
        .collect()
}

fn rename_repo(old: &str, new: &str, before: &[u8], after: &[u8]) -> (tempfile::TempDir, Target) {
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    git_t(root, &["init", "-q", "-b", "main"]);
    // Both accounting and prompt commands must opt in, independent of git config.
    git_t(root, &["config", "diff.renames", "false"]);
    git_t(root, &["config", "core.quotePath", "true"]);
    std::fs::create_dir_all(root.join(old).parent().unwrap()).unwrap();
    std::fs::write(root.join(old), before).unwrap();
    git_t(root, &["add", "."]);
    git_t(root, &["commit", "-q", "-m", "base"]);
    std::fs::create_dir_all(root.join(new).parent().unwrap()).unwrap();
    git_t(root, &["mv", old, new]);
    std::fs::write(root.join(new), after).unwrap();
    git_t(root, &["add", "."]);
    git_t(root, &["commit", "-q", "-m", "move"]);
    let (target, _) = pin_target(root, &commit("HEAD"), "gh").unwrap();
    (repo, target)
}

fn diff_from_prompt(root: &Path, prompt: &str, prefix: &str) -> String {
    let command = prompt
        .lines()
        .find_map(|l| l.strip_prefix(prefix))
        .unwrap()
        .trim_end_matches('`');
    assert!(command.contains("--find-renames"), "{command}");
    let out = Command::new("sh")
        .args(["-c", command])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{command}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn numstat_rename_records_preserve_paths_and_binary_deltas() {
    let out = "3\t1\tordinary\tname.go\0\
               0\t0\t\0old dir/naïve.go\0new dir/新.go\0\
               2\t1\t\0old\tname\n.go\0new's name.go\0\
               -\t-\t\0old binary\0new binary\0\
               -\t-\tother.bin\0";
    assert_eq!(
        parse_numstat(out).unwrap(),
        [
            change(None, "ordinary\tname.go", 4),
            change(Some("old dir/naïve.go"), "new dir/新.go", 0),
            change(Some("old\tname\n.go"), "new's name.go", 3),
            change(Some("old binary"), "new binary", 0),
            change(None, "other.bin", 0),
        ]
    );
    for truncated in ["0\t0\t\0", "0\t0\t\0old\0"] {
        assert!(
            parse_numstat(truncated)
                .unwrap_err()
                .contains("rename path")
        );
    }
}

#[test]
fn pure_rename_has_zero_cost_but_keeps_both_paths_in_every_core_lens() {
    let (old, new) = ("legacy/old name.go", "modern/new name.go");
    let before = text();
    let (repo, target) = rename_repo(old, new, before.as_bytes(), before.as_bytes());
    let expected = [change(Some(old), new, 0)];
    for spec in [
        commit("HEAD"),
        range(&format!("{}..{}", target.base, target.head)),
        TargetSpec::Worktree {
            base: Some(target.base.clone()),
        },
    ] {
        let (pinned, _) = pin_target(repo.path(), &spec, "gh").unwrap();
        assert_eq!(changed_files(repo.path(), &pinned).unwrap(), expected);
    }
    let tmp = tempfile::tempdir().unwrap();
    let (out, run) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("run")));
    assert_eq!(run.diff_lines, 0);
    assert_eq!(run.changed, [old, new]);
    assert!(run.ignored.is_empty());
    assert_eq!(
        names(&run.reviewers),
        ["correctness", "intent", "maintainability", "tests"]
    );
    for a in &run.reviewers {
        assert_eq!(a.scope, [old, new]);
        let prompt = std::fs::read_to_string(out.join(&a.prompt)).unwrap();
        for path in [old, new] {
            assert!(
                prompt.contains(&shell_quote(path)),
                "missing path {path}: {prompt}"
            );
        }
        let patch = diff_from_prompt(repo.path(), &prompt, "- Your diff: `");
        assert!(patch.contains("similarity index 100%"), "{patch}");
        assert!(
            patch.contains("rename from ") && patch.contains("rename to "),
            "{patch}"
        );
        assert!(
            !patch.contains("@@"),
            "a pure move became a full-file patch: {patch}"
        );
    }
}

#[test]
fn edited_rename_quotes_spaces_unicode_tabs_and_apostrophes_and_shows_only_the_delta() {
    let (old, new) = ("legacy/naïve\tfile's name.go", "modern/新 file'名前.go");
    let before = text();
    let after = before.replacen(
        "line 0042: retained content",
        "line 0042: edited content",
        1,
    );
    let (repo, target) = rename_repo(old, new, before.as_bytes(), after.as_bytes());
    let files = changed_files(repo.path(), &target).unwrap();
    assert_eq!(files, [change(Some(old), new, 2)]);
    let tmp = tempfile::tempdir().unwrap();
    let (out, mut run) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("run")));
    assert_eq!(run.diff_lines, 2);
    let prompt = std::fs::read_to_string(out.join(&run.reviewers[0].prompt)).unwrap();
    assert!(prompt.contains(&shell_quote(old)) && prompt.contains(&shell_quote(new)));
    let patch = diff_from_prompt(repo.path(), &prompt, "- Your diff: `");
    assert!(
        patch.contains("rename from ") && patch.contains("rename to "),
        "{patch}"
    );
    assert!(
        patch.contains("-line 0042: retained content\n+line 0042: edited content"),
        "{patch}"
    );
    assert_eq!(
        patch
            .lines()
            .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
            .count(),
        1
    );
    assert_eq!(
        patch
            .lines()
            .filter(|l| l.starts_with('-') && !l.starts_with("---"))
            .count(),
        1
    );

    let verifier = verifier_prompt("out", &tooling(), &run, &Report::default(), &[]);
    let patch = diff_from_prompt(repo.path(), &verifier, "- The diff: `");
    assert!(
        patch.contains("rename from ") && patch.contains("rename to "),
        "{patch}"
    );
    run.delta_base = target.base.clone();
    let prompt = reviewer_prompt(
        "out",
        &tooling(),
        &run,
        &run.reviewers[0],
        &[],
        Some(&Report::default()),
        &files,
    );
    assert!(prompt.contains(&format!(
        "git diff {} {} --find-renames",
        target.base, target.head
    )));
}

#[test]
fn edited_binary_rename_stays_zero_cost_and_in_scope() {
    let before: Vec<u8> = (0..8192).map(|n| (n % 256) as u8).collect();
    let mut after = before.clone();
    after[4096] = b'x';
    let (repo, target) = rename_repo("old.bin", "new.bin", &before, &after);
    assert_eq!(
        changed_files(repo.path(), &target).unwrap(),
        [change(Some("old.bin"), "new.bin", 0)]
    );
    let tmp = tempfile::tempdir().unwrap();
    let (out, run) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("run")));
    assert_eq!(run.diff_lines, 0);
    for a in &run.reviewers {
        assert_eq!(a.scope, ["old.bin", "new.bin"]);
        let prompt = std::fs::read_to_string(out.join(&a.prompt)).unwrap();
        let patch = diff_from_prompt(repo.path(), &prompt, "- Your diff: `");
        assert!(
            patch.contains("rename from ") && patch.contains("Binary files"),
            "{patch}"
        );
    }
}

fn add_lens(root: &Path, name: &str, applies: &str) {
    write(
        root,
        &format!(".bruh/review/{name}.md"),
        &format!(
            "---\nlens: {name}\napplies: [\"{applies}\"]\n---\n### {name}/check — Check the move\nCheck: check it.\n"
        ),
    );
}

#[test]
fn rename_ignore_rules_apply_per_endpoint_and_repo_lenses_match_either_retained_name() {
    let (old, new) = ("old/pkg/file.go", "new/pkg/file.go");
    let before = text();
    let after = before.replacen("line 0042", "edited 0042", 1);
    let (repo, _) = rename_repo(old, new, before.as_bytes(), after.as_bytes());
    add_lens(repo.path(), "old-side", "old/**");
    add_lens(repo.path(), "new-side", "new/**");
    let tmp = tempfile::tempdir().unwrap();
    for (n, ignore, scope, lenses) in [
        (
            "neither",
            Vec::new(),
            vec![old, new],
            vec!["new-side", "old-side"],
        ),
        ("old", vec![old], vec![new], vec!["new-side"]),
        ("new", vec![new], vec![old], vec!["old-side"]),
    ] {
        write(
            repo.path(),
            ".bruh/review/config.yaml",
            &format!("ignore: {}\n", serde_json::to_string(&ignore).unwrap()),
        );
        let (out, run) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join(n)));
        assert_eq!(run.changed, [old, new]);
        assert_eq!(run.ignored, ignore);
        assert_eq!(run.diff_lines, 2);
        let actual: Vec<&str> = run
            .reviewers
            .iter()
            .filter(|a| a.source == "repo")
            .map(|a| a.lens.as_str())
            .collect();
        assert_eq!(actual, lenses);
        assert_eq!(run.reviewers.len(), 4 + lenses.len());
        for a in &run.reviewers {
            assert_eq!(a.scope, scope, "{n}: {}", a.name);
            let prompt = std::fs::read_to_string(out.join(&a.prompt)).unwrap();
            let patch = diff_from_prompt(repo.path(), &prompt, "- Your diff: `");
            assert!(
                patch.contains("rename from ") && patch.contains("rename to "),
                "{n}: {patch}"
            );
        }
    }
    // An explicitly requested lens still reviews the change even when its matched side is ignored.
    let mut o = opts(repo.path(), commit("HEAD"), &tmp.path().join("forced"));
    o.lenses = vec!["new-side".into()];
    let (_, run) = init(o);
    let forced = run.reviewers.iter().find(|a| a.lens == "new-side").unwrap();
    assert_eq!(forced.scope, [old]);
    assert_eq!(forced.reason, "requested for the whole change");

    write(
        repo.path(),
        ".bruh/review/config.yaml",
        "ignore: [\"old/**\", \"new/**\"]\n",
    );
    let err = plan(&opts(repo.path(), commit("HEAD"), &tmp.path().join("both"))).unwrap_err();
    assert!(err.to_string().contains("nothing to review"), "{err}");
}

#[test]
fn large_scopes_stay_whole_per_lens_and_replica_with_every_rule_and_rename_endpoint() {
    let cfg = Config {
        chunk_lines: 1,
        replicas: 2,
        ..Config::default()
    };
    let tmp = tempfile::tempdir().unwrap();
    add_lens(tmp.path(), "old-side", "old/**");
    let (core, repo) = load_lenses(&tooling(), tmp.path(), &cfg).unwrap();
    let files = [
        change(None, "first.go", 25000),
        change(Some("old/edited.go"), "new/edited.go", 40000),
        change(Some("old/pure.go"), "new/pure.go", 0),
        change(None, "last.go", 1),
    ];
    let assignments = plan_assignments(&core, &repo, &cfg, &files);
    assert_eq!(assignments.len(), 10);
    for lens in &core {
        let own: Vec<_> = assignments.iter().filter(|a| a.lens == lens.name).collect();
        assert_eq!(own.len(), 2);
        assert_eq!(own[0].name, format!("{}.r1", lens.name));
        assert_eq!(own[1].name, format!("{}.r2", lens.name));
        for a in own {
            assert_eq!(
                a.scope,
                [
                    "first.go",
                    "old/edited.go",
                    "new/edited.go",
                    "old/pure.go",
                    "new/pure.go",
                    "last.go"
                ]
            );
            assert_eq!(
                a.rules,
                lens.rules.iter().map(|r| r.id.clone()).collect::<Vec<_>>()
            );
        }
    }
    let own: Vec<_> = assignments
        .iter()
        .filter(|a| a.lens == "old-side")
        .collect();
    assert_eq!(own.len(), 2);
    for a in own {
        assert_eq!(
            a.scope,
            [
                "old/edited.go",
                "new/edited.go",
                "old/pure.go",
                "new/pure.go"
            ]
        );
        assert_eq!(a.rules, ["old-side/check"]);
    }
    // The explicit legacy combine option still uses the content delta, counted once.
    let cfg = Config {
        combine_core_below_lines: 65002,
        ..cfg
    };
    let combined = plan_assignments(&core, &repo, &cfg, &files);
    assert_eq!(
        combined.len(),
        4,
        "65,001 changed lines combine only when explicitly requested"
    );
    let rules: BTreeSet<_> = core
        .iter()
        .flat_map(|l| &l.rules)
        .map(|r| r.id.clone())
        .collect();
    for a in combined.iter().filter(|a| a.lens == "core") {
        assert_eq!(a.scope.len(), 6);
        assert_eq!(a.rules.iter().cloned().collect::<BTreeSet<_>>(), rules);
    }
}

#[test]
fn legacy_chunk_configuration_warns_and_keeps_whole_lens_scopes_through_merge() {
    let (repo, _) = new_repo();
    write(repo.path(), ".bruh/review/config.yaml", "chunk_lines: 1\n");
    let tmp = tempfile::tempdir().unwrap();
    let (out, run) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("run")));
    let warning = "config chunk_lines is obsolete and ignored; each lens reviews its entire scope";
    assert_eq!(run.warnings, [warning]);
    assert_eq!(
        names(&run.reviewers),
        [
            "correctness",
            "intent",
            "maintainability",
            "tests",
            "client"
        ]
    );
    for a in &run.reviewers {
        if a.source == "core" {
            assert_eq!(a.scope, run.changed);
        } else {
            assert_eq!(a.scope, ["pkg/client/a.go"]);
        }
        std::fs::write(
            out.join(&a.result),
            lens_result(a, &run.target.reviewed(), &[]),
        )
        .unwrap();
    }
    let merged = merge(&[&out], &tooling(), &no_reviewers(), None).unwrap();
    assert_eq!(merged.report.verdict, "ACK");
    assert_eq!(merged.report.warnings, [warning]);
    assert!(crate::report::render(&merged.report).contains(warning));
}

#[test]
fn rename_coverage_requires_both_nonignored_endpoints_and_skips_still_block() {
    let before = text();
    let (repo, _) = rename_repo("old.go", "new.go", before.as_bytes(), before.as_bytes());
    let tmp = tempfile::tempdir().unwrap();
    let (out, run): (_, Run) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("run")));
    for a in &run.reviewers {
        std::fs::write(
            out.join(&a.result),
            lens_result(a, &run.target.reviewed(), &[]),
        )
        .unwrap();
    }
    let a = &run.reviewers[0];
    let path = out.join(&a.result);
    let mut result: LensResult =
        serde_json::from_slice(&lens_result(a, &run.target.reviewed(), &[])).unwrap();
    result.scope.reviewed = vec!["new.go".into()];
    std::fs::write(&path, serde_json::to_vec(&result).unwrap()).unwrap();
    let v = validate(&path).unwrap();
    assert!(
        !v.is_valid() && v.message().contains("old.go"),
        "{}",
        v.message()
    );
    let merged = merge(&[&out], &tooling(), &no_reviewers(), None).unwrap();
    assert_eq!(merged.report.verdict, "NAK");
    assert!(!merged.report.lenses[0].complete);

    result.scope.not_reviewed.push(NotReviewed {
        path: "old.go".into(),
        reason: "move not checked".into(),
    });
    std::fs::write(&path, serde_json::to_vec(&result).unwrap()).unwrap();
    assert!(validate(&path).unwrap().is_valid());
    let merged = merge(&[&out], &tooling(), &no_reviewers(), None).unwrap();
    assert_eq!(merged.report.verdict, "NAK");
    assert_eq!(merged.report.lenses[0].missing, ["old.go"]);

    std::fs::write(&path, lens_result(a, &run.target.reviewed(), &[])).unwrap();
    assert!(validate(&path).unwrap().is_valid());
    let merged = merge(&[&out], &tooling(), &no_reviewers(), None).unwrap();
    assert_eq!(merged.report.verdict, "ACK");
    assert!(
        merged
            .report
            .lenses
            .iter()
            .all(|l| l.complete && l.scope == 2)
    );
}
