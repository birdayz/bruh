//! A delta review's carried coverage: docs/specs/review.md, "Re-reviews and carried
//! coverage". Every repository here is built offline with git.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::model::{
    Assignment, CarriedFrom, FindingInput, LensReport, LensResult, NotReviewed, RecheckThread,
    Report, Run, Target, short,
};
use crate::plan::plan_carry;
use crate::pr::{BruhThread, report_summary, sort_findings};
use crate::report::{merge, render};
use crate::testutil::*;

/// Every file of the change: distinct, several lines long, so that a rename is found.
fn text(name: &str, version: u32) -> String {
    format!(
        "package x\n\n// {name}\nfunc F() int {{ return {version} }}\n\nvar a = \"{name} a\"\nvar b = \"{name} b\"\nvar c = \"{name} c\"\nvar d = \"{name} d\"\n"
    )
}

fn commit_all(dir: &Path, message: &str) -> String {
    git_t(dir, &["add", "-A"]);
    git_t(dir, &["commit", "-q", "-m", message]);
    git_t(dir, &["rev-parse", "HEAD"])
}

/// A repository and its commits: `base`, then round 1's head `h1` and round 2's `h2`.
struct Repo {
    dir: tempfile::TempDir,
    base: String,
    h1: String,
    h2: String,
}

impl Repo {
    fn path(&self) -> &Path {
        self.dir.path()
    }
}

/// `base` has every file. `h1` changes keep.go, edit.go, old.go, mode.sh, found.go and
/// pkg/client/c.go and deletes gone.go. `h2` then edits edit.go again, renames old.go to
/// new.go, makes mode.sh executable and adds added.go; keep.go, found.go, pkg/client/c.go
/// and the deleted gone.go are the same at h1 and h2.
fn carry_repo() -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    git_t(d, &["init", "-q", "-b", "main"]);
    write(
        d,
        ".bruh/review/config.yaml",
        "combine_core_below_lines: 300\n",
    );
    write(
        d,
        ".bruh/review/client.md",
        "---\nlens: client\napplies: [\"pkg/client/**\"]\n---\nClient rules.\n\n### client/spec — Matches the spec\nSeverity: high\nCheck: it matches.\n",
    );
    for f in [
        "keep.go",
        "edit.go",
        "old.go",
        "gone.go",
        "mode.sh",
        "found.go",
        "pkg/client/c.go",
    ] {
        write(d, f, &text(f, 0));
    }
    let base = commit_all(d, "base");
    for f in [
        "keep.go",
        "edit.go",
        "old.go",
        "mode.sh",
        "found.go",
        "pkg/client/c.go",
    ] {
        write(d, f, &text(f, 1));
    }
    git_t(d, &["rm", "-q", "gone.go"]);
    let h1 = commit_all(d, "round 1");
    write(d, "edit.go", &text("edit.go", 2));
    write(d, "added.go", &text("added.go", 2));
    git_t(d, &["mv", "old.go", "new.go"]);
    // executable on disk too, so a later `add -A` keeps the mode
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(d.join("mode.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }
    git_t(d, &["add", "-A"]);
    git_t(d, &["update-index", "--chmod=+x", "mode.sh"]);
    git_t(d, &["commit", "-q", "-m", "round 2"]);
    let h2 = git_t(d, &["rev-parse", "HEAD"]);
    Repo { dir, base, h1, h2 }
}

/// Plans a round in `<tmp>/<name>`.
fn round(
    repo: &Path,
    tmp: &Path,
    name: &str,
    target: &str,
    previous: Option<&Path>,
    configure: impl FnOnce(&mut crate::PlanOptions),
) -> (PathBuf, Run) {
    let mut o = opts(repo, range(target), &tmp.join(name));
    o.previous = previous.map(|p| p.join("report.json"));
    configure(&mut o);
    init(o)
}

/// A valid result that lists `skip` (those in scope) as not reviewed.
fn write_result(out: &Path, a: &Assignment, head: &str, skip: &[&str], findings: &[FindingInput]) {
    let mut r: LensResult = serde_json::from_slice(&lens_result(a, head, findings)).unwrap();
    r.scope.reviewed.retain(|p| !skip.contains(&p.as_str()));
    r.scope.not_reviewed = a
        .scope
        .iter()
        .filter(|p| skip.contains(&p.as_str()))
        .map(|p| NotReviewed {
            path: p.clone(),
            reason: "unchanged since the earlier review".into(),
        })
        .collect();
    std::fs::write(out.join(&a.result), serde_json::to_vec(&r).unwrap()).unwrap();
}

fn reviewer<'a>(run: &'a Run, name: &str) -> &'a Assignment {
    run.reviewers
        .iter()
        .find(|a| a.name == name)
        .unwrap_or_else(|| panic!("no reviewer {name} in {:?}", names(&run.reviewers)))
}

fn lens<'a>(rep: &'a Report, name: &str) -> &'a LensReport {
    rep.lenses.iter().find(|l| l.name == name).unwrap()
}

fn strs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// Round 1 on base..h1, every reviewer complete; the core reviewer leaves an open low
/// finding on found.go.
fn first_round(repo: &Repo, tmp: &Path) -> (PathBuf, Run) {
    let (out, run) = round(
        repo.path(),
        tmp,
        "r1",
        &format!("{}..{}", repo.base, repo.h1),
        None,
        |_| {},
    );
    for a in &run.reviewers {
        let fs = if a.lens == "core" {
            vec![finding(
                &a.rules[0],
                "low",
                "found.go",
                Some(4),
                "Earlier defect",
            )]
        } else {
            Vec::new()
        };
        write_result(&out, a, &repo.h1, &[], &fs);
    }
    let merged = merge(&[&out], &tooling(), &no_reviewers(), None).unwrap();
    assert!(
        merged
            .report
            .lenses
            .iter()
            .all(|l| l.complete && l.carried.is_empty())
    );
    (out, run)
}

// Only files unchanged since the delta base that the previous lens covered carry: not a
// file edited, renamed (either name), made executable or added since; not one with an
// earlier open finding to re-check; not one new to a lens's scope. A lens that reviews the
// rest is complete, and its carried files are reported as carried, never as reviewed.
#[test]
fn unchanged_covered_files_carry_and_nothing_else_does() {
    let repo = carry_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (first, r1) = first_round(&repo, tmp.path());
    let (out, run) = round(
        repo.path(),
        tmp.path(),
        "r2",
        &format!("{}..{}", repo.base, repo.h2),
        Some(&first),
        // client on the whole change: keep.go and the rest are new to its scope
        |o| o.lenses = vec!["client".into()],
    );
    assert_eq!(run.delta_base, repo.h1);
    assert_eq!(run.previous_run, r1.id);
    let core = reviewer(&run, "core");
    let client = reviewer(&run, "client");
    let scope: BTreeSet<&str> = strs(&core.scope).into_iter().collect();
    for p in [
        "added.go",
        "edit.go",
        "found.go",
        "gone.go",
        "keep.go",
        "mode.sh",
        "new.go",
        "old.go",
        "pkg/client/c.go",
    ] {
        assert!(scope.contains(p), "{p} not in the core scope {scope:?}");
    }
    assert_eq!(strs(&core.carry), ["gone.go", "keep.go", "pkg/client/c.go"]);
    assert_eq!(
        client.scope, core.scope,
        "client was asked for the whole change"
    );
    assert_eq!(strs(&client.carry), ["pkg/client/c.go"]);

    // Every reviewer lists every file as not reviewed: only the carry is covered.
    for a in &run.reviewers {
        let all: Vec<&str> = strs(&a.scope);
        write_result(&out, a, &repo.h2, &all, &[]);
    }
    let rep = merge(&[&out], &tooling(), &no_reviewers(), None)
        .unwrap()
        .report;
    let l = lens(&rep, "core");
    assert_eq!(strs(&l.carried), strs(&core.carry));
    let missing: BTreeSet<&str> = strs(&l.missing).into_iter().collect();
    let want: BTreeSet<&str> = [
        "added.go", "edit.go", "found.go", "mode.sh", "new.go", "old.go",
    ]
    .into();
    assert_eq!(missing, want);
    assert_eq!(
        l.skipped.len(),
        6,
        "carried files are not listed as skipped: {:?}",
        l.skipped
    );
    assert!(!l.complete);
    assert_eq!(
        l.carried_from,
        Some(CarriedFrom {
            run: r1.id.clone(),
            head: repo.h1.clone(),
            report: crate::gofmt::path_str(&first.join("report.json")),
        })
    );
    assert_eq!(rep.verdict, "NAK");
    assert!(
        rep.reasons
            .contains(&"lens core did not review 6 of its files".to_string()),
        "{:?}",
        rep.reasons
    );

    // Reviewing the rest makes the lens complete; a carried file is still not reviewed.
    let carry: Vec<&str> = strs(&core.carry);
    write_result(&out, core, &repo.h2, &carry, &[]);
    write_result(&out, client, &repo.h2, &["pkg/client/c.go"], &[]);
    let rep = merge(&[&out], &tooling(), &no_reviewers(), None)
        .unwrap()
        .report;
    assert_eq!(rep.verdict, "ACK", "{:?}", rep.reasons);
    for (name, want) in [("core", &core.carry), ("client", &client.carry)] {
        let l = lens(&rep, name);
        assert!(
            l.complete && l.missing.is_empty() && l.skipped.is_empty(),
            "{l:?}"
        );
        assert_eq!(&l.carried, want);
    }
}

// A rebase onto a new base keeps an unchanged file's blob: it still carries, though the
// delta base is no ancestor of the reviewed head.
#[test]
fn a_rebase_that_leaves_a_file_alone_still_carries() {
    let repo = carry_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (first, _) = first_round(&repo, tmp.path());
    let d = repo.path();
    git_t(d, &["checkout", "-q", "-b", "pr", &repo.h1]);
    git_t(d, &["checkout", "-q", "-B", "main", &repo.base]);
    write(d, "unrelated.txt", "main moved on\n");
    let base2 = commit_all(d, "main moves on");
    git_t(d, &["checkout", "-q", "pr"]);
    git_t(d, &["rebase", "-q", "main"]);
    write(d, "edit.go", &text("edit.go", 3));
    let head = commit_all(d, "round 2 after the rebase");
    assert!(
        std::process::Command::new("git")
            .args(["merge-base", "--is-ancestor", &repo.h1, &head])
            .current_dir(d)
            .status()
            .is_ok_and(|s| !s.success()),
        "the delta base is still an ancestor"
    );
    let (_, run) = round(
        d,
        tmp.path(),
        "r2",
        &format!("{base2}..{head}"),
        Some(&first),
        |_| {},
    );
    // keep.go, found.go (held: its earlier finding is open), mode.sh, old.go and
    // pkg/client/c.go have h1's blobs; edit.go does not.
    assert_eq!(
        strs(&reviewer(&run, "core").carry),
        ["gone.go", "keep.go", "mode.sh", "old.go", "pkg/client/c.go"]
    );
    assert_eq!(strs(&reviewer(&run, "client").carry), ["pkg/client/c.go"]);
}

// What the previous lens left missing, or a previous lens that failed, carries nothing;
// with replicas, every reviewer of the lens must have covered the file.
#[test]
fn a_previous_lens_must_have_covered_the_file_without_error() {
    let repo = carry_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (first, r1) = round(
        repo.path(),
        tmp.path(),
        "r1",
        &format!("{}..{}", repo.base, repo.h1),
        None,
        |o| o.replicas = Some(2),
    );
    assert_eq!(
        names(&r1.reviewers).join(" "),
        "core.r1 core.r2 client.r1 client.r2"
    );
    for a in &r1.reviewers {
        match a.name.as_str() {
            "core.r2" => write_result(&first, a, &repo.h1, &["keep.go"], &[]),
            // client.r2 writes a result for another commit: invalid, so its lens failed
            "client.r2" => write_result(&first, a, &repo.base, &[], &[]),
            _ => write_result(&first, a, &repo.h1, &[], &[]),
        }
    }
    let rep1 = merge(&[&first], &tooling(), &no_reviewers(), None)
        .unwrap()
        .report;
    assert_eq!(lens(&rep1, "core.r2").missing, ["keep.go"]);
    assert!(!lens(&rep1, "client.r2").error.is_empty());

    let (_, run) = round(
        repo.path(),
        tmp.path(),
        "r2",
        &format!("{}..{}", repo.base, repo.h2),
        Some(&first),
        |_| {},
    );
    assert_eq!(
        strs(&reviewer(&run, "core").carry),
        ["found.go", "gone.go", "pkg/client/c.go"]
    );
    assert!(
        reviewer(&run, "client").carry.is_empty(),
        "the client lens failed in round 1"
    );
}

// Carried coverage chains: a file carried in round 2 is covered there, so round 3 carries
// it again; a file round 2 left missing does not carry, though it is unchanged since.
#[test]
fn carry_over_chains_across_rounds() {
    let repo = carry_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (first, _) = first_round(&repo, tmp.path());
    let (second, r2) = round(
        repo.path(),
        tmp.path(),
        "r2",
        &format!("{}..{}", repo.base, repo.h2),
        Some(&first),
        |_| {},
    );
    let core = reviewer(&r2, "core");
    let mut skip: Vec<&str> = strs(&core.carry);
    skip.push("added.go");
    write_result(&second, core, &repo.h2, &skip, &[]);
    let client = reviewer(&r2, "client");
    write_result(&second, client, &repo.h2, &strs(&client.carry), &[]);
    let rep2 = merge(&[&second], &tooling(), &no_reviewers(), None)
        .unwrap()
        .report;
    assert_eq!(lens(&rep2, "core").missing, ["added.go"]);
    assert_eq!(
        strs(&lens(&rep2, "core").carried),
        ["gone.go", "keep.go", "pkg/client/c.go"]
    );

    write(repo.path(), "edit.go", &text("edit.go", 3));
    let h3 = commit_all(repo.path(), "round 3");
    let (third, r3) = round(
        repo.path(),
        tmp.path(),
        "r3",
        &format!("{}..{h3}", repo.base),
        Some(&second),
        |_| {},
    );
    assert_eq!(r3.delta_base, repo.h2);
    assert_eq!(r3.previous_run, r2.id);
    // found.go's earlier finding was not reported again: reviewed in round 2, it carries now.
    assert_eq!(
        strs(&reviewer(&r3, "core").carry),
        [
            "found.go",
            "gone.go",
            "keep.go",
            "mode.sh",
            "old.go",
            "new.go",
            "pkg/client/c.go"
        ]
    );
    assert_eq!(strs(&reviewer(&r3, "client").carry), ["pkg/client/c.go"]);
    for a in &r3.reviewers {
        write_result(&third, a, &h3, &strs(&a.scope), &[]);
    }
    let rep3 = merge(&[&third], &tooling(), &no_reviewers(), None)
        .unwrap()
        .report;
    assert_eq!(lens(&rep3, "core").missing, ["added.go", "edit.go"]);
    assert_eq!(
        lens(&rep3, "core")
            .carried_from
            .as_ref()
            .map(|c| c.run.as_str()),
        Some(r2.id.as_str())
    );
}

// A full review carries nothing; neither does a re-review whose previous report has no
// run.json beside it, nor a lens that fails in this round.
#[test]
fn full_reviews_missing_run_files_and_failed_lenses_carry_nothing() {
    let repo = carry_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (first, _) = first_round(&repo, tmp.path());
    let target = format!("{}..{}", repo.base, repo.h2);

    let (full, run) = round(repo.path(), tmp.path(), "full", &target, None, |_| {});
    assert!(run.reviewers.iter().all(|a| a.carry.is_empty()) && run.previous_run.is_empty());
    for a in &run.reviewers {
        write_result(&full, a, &repo.h2, &["keep.go", "pkg/client/c.go"], &[]);
    }
    let rep = merge(&[&full], &tooling(), &no_reviewers(), None)
        .unwrap()
        .report;
    assert!(
        rep.lenses
            .iter()
            .all(|l| l.carried.is_empty() && l.carried_from.is_none() && !l.complete)
    );
    assert_eq!(lens(&rep, "core").missing, ["keep.go", "pkg/client/c.go"]);
    let json = std::fs::read_to_string(full.join("report.json")).unwrap();
    assert!(
        !json.contains("carried"),
        "a full review's report.json changed shape"
    );
    let prompt = std::fs::read_to_string(full.join("prompts/core.md")).unwrap();
    assert!(prompt.contains("Review every one; account for each in `scope`:"));
    assert!(!prompt.contains("carries over"));

    // the previous report alone, without its run.json
    let alone = tmp.path().join("alone");
    std::fs::create_dir_all(&alone).unwrap();
    std::fs::copy(first.join("report.json"), alone.join("report.json")).unwrap();
    let (_, run) = round(
        repo.path(),
        tmp.path(),
        "alone-r2",
        &target,
        Some(&alone),
        |_| {},
    );
    assert_eq!(run.delta_base, repo.h1);
    assert!(run.reviewers.iter().all(|a| a.carry.is_empty()) && run.previous_run.is_empty());

    // a lens that fails in this round has its whole scope missing
    let (out, run) = round(repo.path(), tmp.path(), "r2", &target, Some(&first), |_| {});
    let core = reviewer(&run, "core");
    assert!(!core.carry.is_empty());
    write_result(&out, core, &repo.h1, &strs(&core.carry), &[]); // the wrong commit
    let client = reviewer(&run, "client");
    write_result(&out, client, &repo.h2, &strs(&client.carry), &[]);
    let rep = merge(&[&out], &tooling(), &no_reviewers(), None)
        .unwrap()
        .report;
    let l = lens(&rep, "core");
    assert!(
        !l.error.is_empty() && l.carried.is_empty() && l.missing == core.scope,
        "{l:?}"
    );
    assert_eq!(rep.verdict, "NAK");
}

// A file with an open thread this reviewer re-checks does not carry, like one with an
// earlier open finding.
#[test]
fn an_open_thread_on_a_file_keeps_it_from_carrying() {
    let repo = carry_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (first, _) = first_round(&repo, tmp.path());
    let (_, mut run) = round(
        repo.path(),
        tmp.path(),
        "r2",
        &format!("{}..{}", repo.base, repo.h2),
        Some(&first),
        |_| {},
    );
    let rule = reviewer(&run, "core").rules[0].clone();
    run.threads = Some(vec![RecheckThread {
        id: "T1".into(),
        rule,
        path: "keep.go".into(),
        reviewer: "core".into(),
        ..RecheckThread::default()
    }]);
    let prev: Report = crate::read_json(&first.join("report.json")).unwrap();
    plan_carry(repo.path(), &mut run, &prev, &first.join("report.json")).unwrap();
    assert_eq!(
        strs(&reviewer(&run, "core").carry),
        ["gone.go", "pkg/client/c.go"]
    );
    assert_eq!(strs(&reviewer(&run, "client").carry), ["pkg/client/c.go"]);
}

// The re-review prompt lists the carried files apart and tells the reviewer their
// coverage carries, so it spends its effort on the delta.
#[test]
fn re_review_prompt_lists_carried_files_apart() {
    let repo = carry_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (first, _) = first_round(&repo, tmp.path());
    let (out, run) = round(
        repo.path(),
        tmp.path(),
        "r2",
        &format!("{}..{}", repo.base, repo.h2),
        Some(&first),
        |_| {},
    );
    let since = short(&repo.h1);
    let core = std::fs::read_to_string(out.join("prompts/core.md")).unwrap();
    let flat = core.split_whitespace().collect::<Vec<_>>().join(" ");
    let (review, carried) = core
        .split_once(&format!("These 3 are unchanged since `{since}`"))
        .unwrap_or_else(|| panic!("no carried list:\n{core}"));
    for p in [
        "added.go", "edit.go", "found.go", "mode.sh", "new.go", "old.go",
    ] {
        assert!(
            review.contains(&format!("- `{p}`\n")),
            "{p} is not to review:\n{core}"
        );
        assert!(
            !carried
                .split("\n## ")
                .next()
                .unwrap()
                .contains(&format!("- `{p}`\n"))
        );
    }
    for p in ["gone.go", "keep.go", "pkg/client/c.go"] {
        assert!(
            !review.contains(&format!("- `{p}`\n")),
            "{p} is listed to review"
        );
        assert!(
            carried.contains(&format!("- `{p}`\n")),
            "{p} is not listed as carried"
        );
    }
    for want in [
        format!("Your scope is these {} changed files; account for each in `scope`.", reviewer(&run, "core").scope.len()),
        "Review every one of these 6, which changed since the earlier review or are new to your lens:".into(),
        "Their coverage carries over: you need not review them again, so spend your effort on the delta".into(),
        format!("List each one you do not review under `scope.not_reviewed` with the reason `unchanged since {since}`; it is reported as carried, not as reviewed."),
        "## This is a re-review".into(),
        "Earlier defect".into(),
    ] {
        assert!(flat.contains(&want), "core prompt lacks {want:?}:\n{core}");
    }
    let client = std::fs::read_to_string(out.join("prompts/client.md")).unwrap();
    let client = client.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        client.contains(&format!("account for each in `scope`. All of them are unchanged since `{since}`, and the earlier review's `client` lens covered them there.")),
        "{client}"
    );
}

/// A merged delta review: core carried two files and left one missing; client is complete.
fn carried_report() -> Report {
    let from = CarriedFrom {
        run: "a0f5".into(),
        head: "1d5de2d1406506bdb24cc636d06edf719273c8ac".into(),
        report: "/runs/1/report.json".into(),
    };
    let mut rep = Report {
        version: 1,
        target: Target {
            kind: "pr".into(),
            pr: 7,
            base: "b".into(),
            head: "26406a5c1aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            ..Target::default()
        },
        blocking: "medium".into(),
        verified: true,
        lenses: vec![
            LensReport {
                name: "core".into(),
                reviewer: "m".into(),
                summary: "Checked the delta.".into(),
                scope: 4,
                missing: vec!["c.go".into()],
                skipped: vec!["c.go (ran out of time)".into()],
                carried: vec!["a.go".into(), "b.go".into()],
                carried_from: Some(from.clone()),
                ..LensReport::default()
            },
            LensReport {
                name: "client".into(),
                reviewer: "m".into(),
                summary: "No findings.".into(),
                scope: 1,
                carried: vec!["pkg/client/c.go".into()],
                carried_from: Some(from),
                complete: true,
                ..LensReport::default()
            },
        ],
        ..Report::default()
    };
    crate::report::decide(&mut rep);
    rep
}

// report.md and the PR summary say per lens how many files carried and from which run and
// commit, and never count a carried file as reviewed.
#[test]
fn reports_show_carried_files_per_lens() {
    let rep = carried_report();
    assert_eq!(rep.reasons, ["lens core did not review 1 of its files"]);
    let md = render(&rep);
    for want in [
        "| core | m | 4 | 0 | **1 files not reviewed**, 2 carried |\n",
        "| client | m | 1 | 0 | complete, 1 carried |\n",
        "**core.** Carried: 2 files unchanged since `1d5de2d14065`, covered by run a0f5; not reviewed in this round. Not reviewed: c.go (ran out of time). Checked the delta.\n\nCarried from `/runs/1/report.json`.\n\n",
        "**client.** Carried: 1 file unchanged since `1d5de2d14065`, covered by run a0f5; not reviewed in this round. No findings.\n\n",
    ] {
        assert!(md.contains(want), "report.md lacks {want:?}:\n{md}");
    }
    let summary = report_summary(&rep);
    for want in [
        "| core | m | 4 | Carried: 2 files unchanged since `1d5de2d14065`, covered by run a0f5; not reviewed in this round. Not reviewed: c.go (ran out of time). Checked the delta. |\n",
        "| client | m | 1 | Carried: 1 file unchanged since `1d5de2d14065`, covered by run a0f5; not reviewed in this round. No findings. |\n",
    ] {
        assert!(summary.contains(want), "summary lacks {want:?}:\n{summary}");
    }
    let json = serde_json::to_value(&rep).unwrap();
    assert_eq!(
        json["lenses"][0]["carried"],
        serde_json::json!(["a.go", "b.go"])
    );
    assert_eq!(json["lenses"][0]["carried_from"]["run"], "a0f5");
    let back: Report = serde_json::from_value(json).unwrap();
    assert_eq!(back, rep);
}

// A thread on a carried file was not re-checked by this run: it stays open, never "fixed".
#[test]
fn a_thread_on_a_carried_file_is_not_resolved() {
    let rep = carried_report();
    let run = Run {
        id: "b1cc".into(),
        threads: Some(
            ["a.go", "d.go"]
                .iter()
                .map(|p| RecheckThread {
                    id: format!("T-{p}"),
                    rule: "correctness/logic".into(),
                    path: (*p).into(),
                    reviewer: "core".into(),
                    ..RecheckThread::default()
                })
                .collect(),
        ),
        ..Run::default()
    };
    let threads: Vec<BruhThread> = ["a.go", "d.go"]
        .iter()
        .map(|p| BruhThread {
            id: format!("T-{p}"),
            rule: "correctness/logic".into(),
            path: (*p).into(),
            line: Some(3),
            ..BruhThread::default()
        })
        .collect();
    let sorted = sort_findings(&rep, Some(&run), &threads);
    let ids = |ts: &[&BruhThread]| ts.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&sorted.fixed), ["T-d.go"]);
    assert_eq!(ids(&sorted.unchecked), ["T-a.go"]);
}
