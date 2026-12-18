//! From reviewer results to a verdict: merge them into `report.json`, apply the verifier's
//! verdicts, decide ACK or NAK, and render `report.md`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use crate::gofmt::{join, join_path, path_str};
use crate::model::{
    CarriedFrom, Finding, LensReport, Report, Run, Severity, findings_to_verify, short,
};
use crate::outcome::{AgentResult, load_outcome};
use crate::prompt::verifier_prompt;
use crate::spend::{Spend, Usage};
use crate::validate::{validate_lens_result, validate_verification};
use crate::{Error, Result, Tooling, read_file, read_json, write_file, write_json};

/// What [`merge`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merged {
    pub report: Report,
    /// The findings the verifier must check, by id; none means the report is final.
    pub to_verify: Vec<String>,
    /// `prompts/verifier.md` in the first run directory, when there is something to verify.
    pub verifier_prompt: Option<String>,
}

/// Combines the reviewers' results of one or more run directories into `report.json` in
/// the first, and writes the verifier's prompt there when findings need verifying.
///
/// `reviewers` records who ran each reviewer: a reviewer's name from the plan
/// (`correctness.1`) or its agent name, to `<provider/model effort>`; `all` covers every
/// reviewer not named. Several run directories must review the same target; a reviewer
/// name that appears in more than one is reported as `<name>@<run id>`.
pub fn merge<P: AsRef<Path>>(
    run_dirs: &[P],
    tooling: &Tooling,
    reviewers: &BTreeMap<String, String>,
    usage: Option<Usage>,
) -> Result<Merged> {
    let mut runs: Vec<(PathBuf, Run)> = Vec::new();
    for d in run_dirs {
        let dir = d.as_ref().to_path_buf();
        let run: Run = read_json(&dir.join("run.json"))?;
        runs.push((dir, run));
    }
    let Some((first_dir, first)) = runs.first() else {
        return Err(Error::from("nothing to merge: no run directory"));
    };
    let reviewed = first.target.reviewed();
    for (dir, run) in &runs[1..] {
        if run.target.reviewed() != reviewed {
            return Err(Error::from(format!(
                "{} reviews {}, not {reviewed}: merge only results of one target",
                dir.display(),
                run.target.reviewed()
            )));
        }
    }
    let (first_dir, first) = (first_dir.clone(), first.clone());
    assign_reviewers(&mut runs, reviewers)?;
    let mut warnings = first.warnings.clone();
    for (_, run) in &runs[1..] {
        for w in &run.warnings {
            if !warnings.contains(w) {
                warnings.push(w.clone());
            }
        }
    }
    let mut rep = Report {
        version: 1,
        target: first.target.clone(),
        intent: first.intent.clone(),
        blocking: first.blocking.clone(),
        lens_blocking: first.lens_blocking.clone(),
        warnings,
        ..Report::default()
    };
    // runs holding each reviewer name
    let mut names: HashMap<&str, usize> = HashMap::new();
    for (_, run) in &runs {
        let own: std::collections::BTreeSet<&str> =
            run.reviewers.iter().map(|a| a.name.as_str()).collect();
        for n in own {
            *names.entry(n).or_default() += 1;
        }
    }
    // Only a finding reported word for word by two chunks or replicas is merged here.
    // Distinct findings at one place stay distinct: telling that two descriptions are the
    // same defect is the verifier's job (duplicate), and folding them here would drop one
    // unseen behind the other.
    let mut identical: HashMap<String, usize> = HashMap::new();
    for (dir, run) in &runs {
        for a in &run.reviewers {
            let name = if names[a.name.as_str()] > 1 {
                format!("{}@{}", a.name, run.id)
            } else {
                a.name.clone()
            };
            let mut lr = LensReport {
                name,
                reviewer: a.reviewer.clone(),
                scope: a.scope.len() as i64,
                ..LensReport::default()
            };
            match load_outcome(dir, &a.name) {
                Ok(Some(outcome)) => {
                    if outcome.agent != a.agent {
                        lr.error = format!(
                            "execution outcome belongs to {}, not {}",
                            outcome.agent, a.agent
                        );
                    } else if !outcome.valid {
                        lr.error = outcome.failure();
                        if lr.error.is_empty() {
                            lr.error = "reviewer execution failed without a diagnostic".to_string();
                        }
                    }
                    lr.outcome = Some(outcome);
                }
                Ok(None) => {} // File-only runs from before native outcomes.
                Err(error) => lr.error = format!("invalid execution outcome: {error}"),
            }
            if !lr.error.is_empty() {
                lr.missing = a.scope.clone();
                rep.lenses.push(lr);
                continue;
            }
            let Ok(data) = std::fs::read(join_path(dir, &a.result)) else {
                lr.error = "no result file: the reviewer did not finish".to_string();
                lr.missing = a.scope.clone();
                rep.lenses.push(lr);
                continue;
            };
            let res = match validate_lens_result(&data, run, a) {
                Ok(res) => res,
                Err(errs) => {
                    lr.error = format!("invalid result: {}", errs.join("; "));
                    lr.missing = a.scope.clone();
                    rep.lenses.push(lr);
                    continue;
                }
            };
            lr.summary = res.summary.clone();
            lr.findings = res.findings.len() as i64;
            for nr in &res.scope.not_reviewed {
                // Unchanged since the previous review, which covered it: carried, not missing,
                // and never shown as reviewed in this round.
                if a.carry.contains(&nr.path) {
                    if !lr.carried.contains(&nr.path) {
                        lr.carried.push(nr.path.clone());
                    }
                    continue;
                }
                lr.skipped.push(format!("{} ({})", nr.path, nr.reason));
                lr.missing.push(nr.path.clone());
            }
            if !lr.carried.is_empty() {
                lr.carried_from = Some(CarriedFrom {
                    run: run.previous_run.clone(),
                    head: run.delta_base.clone(),
                    report: run.previous.clone(),
                });
            }
            lr.complete = lr.missing.is_empty();
            rep.lenses.push(lr);
            for input in res.findings {
                let key = serde_json::to_string(&input).unwrap_or_default();
                if let Some(&j) = identical.get(&key) {
                    if !rep.findings[j].lenses.contains(&a.lens) {
                        rep.findings[j].lenses.push(a.lens.clone());
                    }
                    continue;
                }
                identical.insert(key, rep.findings.len());
                rep.findings.push(Finding {
                    lenses: vec![a.lens.clone()],
                    rule: input.rule,
                    severity: input.severity.to_lowercase(),
                    status: "unverified".to_string(),
                    path: input.path,
                    start_line: input.start_line,
                    line: input.line,
                    title: input.title,
                    body: input.body,
                    evidence: input.evidence,
                    fix: input.fix,
                    ..Finding::default()
                });
            }
        }
    }
    rep.findings.sort_by(|a, b| {
        b.severity()
            .cmp(&a.severity())
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.unwrap_or(0).cmp(&b.line.unwrap_or(0)))
    });
    for (i, f) in rep.findings.iter_mut().enumerate() {
        f.id = format!("F{}", i + 1);
    }
    let to_verify = findings_to_verify(&first, &rep);
    rep.verified = to_verify.is_empty();
    decide(&mut rep);
    rep.spend = Some(Spend::measure(&first, usage));
    for (dir, run) in &runs {
        write_json(&dir.join("run.json"), run)?;
    }
    let mut prompt_path = None;
    if !to_verify.is_empty() {
        let prompt = verifier_prompt(&path_str(&first_dir), tooling, &runs[0].1, &rep, &to_verify);
        let path = first_dir.join("prompts").join("verifier.md");
        write_file(&path, prompt.as_bytes())?;
        prompt_path = Some(path_str(&path));
    }
    write_json(&first_dir.join("report.json"), &rep)?;
    Ok(Merged {
        report: rep,
        to_verify,
        verifier_prompt: prompt_path,
    })
}

/// Records who ran each reviewer. A name is a reviewer's name in the plan (correctness.1)
/// or its agent name (cr51d6-correctness-1); all covers every reviewer not named.
fn assign_reviewers(
    runs: &mut [(PathBuf, Run)],
    reviewers: &BTreeMap<String, String>,
) -> Result<()> {
    let mut named: Vec<HashMap<usize, &str>> = vec![HashMap::new(); runs.len()];
    for (name, r) in reviewers {
        if name == "all" {
            continue;
        }
        let mut found = false;
        for (k, (_, run)) in runs.iter().enumerate() {
            if let Some(i) = run
                .reviewers
                .iter()
                .rposition(|a| &a.name == name || &a.agent == name)
            {
                named[k].insert(i, r);
                found = true;
            }
        }
        if !found {
            return Err(Error::from(format!(
                "--reviewer {name}: no such reviewer in this run; give a reviewer or agent name from init's plan"
            )));
        }
    }
    let all = reviewers.get("all").map(String::as_str).unwrap_or("");
    for (k, (_, run)) in runs.iter_mut().enumerate() {
        for (i, a) in run.reviewers.iter_mut().enumerate() {
            if let Some(r) = named[k].get(&i) {
                a.reviewer = r.to_string();
            } else if !all.is_empty() {
                a.reviewer = all.to_string();
            }
        }
    }
    Ok(())
}

/// Records reviewers on one run, as the status comment does before rendering.
pub(crate) fn assign_run_reviewers(
    run: &mut Run,
    reviewers: &BTreeMap<String, String>,
) -> Result<()> {
    let mut runs = [(PathBuf::new(), std::mem::take(run))];
    let r = assign_reviewers(&mut runs, reviewers);
    let [(_, back)] = runs;
    *run = back;
    r
}

/// Applies the verifier's `verification.json` to `report.json` and decides the review.
/// `verifier` is who verified: `<provider/model effort>`.
pub fn verify(run_dir: &Path, verifier: &str, usage: Option<Usage>) -> Result<Report> {
    let run: Run = read_json(&run_dir.join("run.json"))?;
    let mut rep: Report = read_json(&run_dir.join("report.json"))
        .map_err(|e| Error::from(format!("report.json: {e} (run merge first)")))?;
    let data = read_file(&run_dir.join("verification.json")).map_err(|e| {
        Error::from(format!(
            "verification.json: {e} (the verifier has not written it)"
        ))
    })?;
    let v = validate_verification(&data, &run, &rep).map_err(|errs| {
        Error::from(format!(
            "verification.json is invalid:\n  {}",
            errs.join("\n  ")
        ))
    })?;
    let by_id: HashMap<&str, _> = v.verdicts.iter().map(|fv| (fv.id.as_str(), fv)).collect();
    for f in &mut rep.findings {
        match by_id.get(f.id.as_str()) {
            None => {
                f.status = "unverified".to_string();
                f.duplicate_of.clear();
                f.verification.clear();
            }
            Some(fv) => {
                f.status = fv.status.clone();
                f.verification = fv.evidence.clone();
                f.duplicate_of = fv.duplicate_of.clone().unwrap_or_default();
            }
        }
    }
    rep.verified = true;
    rep.verifier = verifier.to_string();
    decide(&mut rep);
    rep.spend = Some(Spend::measure(&run, usage));
    write_json(&run_dir.join("report.json"), &rep)?;
    Ok(rep)
}

/// Keep the verifier's execution evidence in the durable report, including when
/// its turn failed and there is no valid verification file to apply.
pub fn record_verifier_outcome(
    run_dir: &Path,
    outcome: &AgentResult,
    error: Option<&str>,
    usage: Option<Usage>,
) -> Result<Report> {
    let run: Run = read_json(&run_dir.join("run.json"))?;
    let mut rep: Report = read_json(&run_dir.join("report.json"))?;
    rep.verifier_outcome = Some(outcome.clone());
    rep.verifier_error = error.map(str::to_string).unwrap_or_else(|| {
        if outcome.valid {
            String::new()
        } else {
            outcome.failure()
        }
    });
    if !outcome.valid && rep.verifier_error.is_empty() {
        rep.verifier_error = "verifier execution failed without a diagnostic".to_string();
    }
    if !rep.verifier_error.is_empty() {
        rep.verified = false;
    }
    rep.spend = Some(Spend::measure(&run, usage));
    decide(&mut rep);
    write_json(&run_dir.join("report.json"), &rep)?;
    Ok(rep)
}

/// Computes the verdict. A model never states it.
pub fn decide(rep: &mut Report) {
    let blocking = Severity::parse(&rep.blocking).unwrap_or(Severity::Medium);
    let mut reasons = Vec::new();
    if !rep.verifier_error.is_empty() {
        reasons.push(format!("verifier: {}", rep.verifier_error));
    }
    for l in &rep.lenses {
        if !l.error.is_empty() {
            reasons.push(format!("lens {}: {}", l.name, l.error));
        } else if !l.complete {
            reasons.push(format!(
                "lens {} did not review {} of its files",
                l.name,
                l.missing.len()
            ));
        }
    }
    let threshold = |f: &Finding| {
        let lens = f.rule.split_once('/').map_or(f.rule.as_str(), |(l, _)| l);
        rep.lens_blocking
            .get(lens)
            .and_then(|s| Severity::parse(s).ok())
            .unwrap_or(blocking)
    };
    for f in &rep.findings {
        if f.open() && f.severity() >= threshold(f) {
            reasons.push(format!(
                "{} [{}] {} {} at {}",
                f.id,
                f.severity,
                f.status,
                f.rule,
                f.location()
            ));
        }
    }
    rep.verdict = if reasons.is_empty() { "ACK" } else { "NAK" }.to_string();
    rep.reasons = reasons;
}

/// ` (tests: high, …)` after the blocking severity, when lenses have their own.
pub(crate) fn lens_blocking_note(by_lens: &BTreeMap<String, String>) -> String {
    if by_lens.is_empty() {
        return String::new();
    }
    let each: Vec<String> = by_lens.iter().map(|(l, s)| format!("{l}: {s}")).collect();
    format!(" ({})", each.join(", "))
}

/// The last line of `report.md`: `bruh-code-review: ACK|NAK <reviewed>`.
pub fn verdict_line(rep: &Report) -> String {
    format!(
        "bruh-code-review: {} {}",
        rep.verdict,
        rep.target.reviewed()
    )
}

/// `report.md`: the human report, ending in the machine-readable verdict line.
pub fn render(rep: &Report) -> String {
    let mut b = String::new();
    b += &format!("# Code review: {}\n\n", rep.verdict);
    b += &format!(
        "{}. Blocking severity: {}{}.",
        capitalize(&rep.target.describe()),
        rep.blocking,
        lens_blocking_note(&rep.lens_blocking)
    );
    if !rep.verified {
        b += " **Findings are not verified yet.**";
    }
    b += "\n\n";
    let incomplete = !rep.verifier_error.is_empty()
        || rep
            .lenses
            .iter()
            .any(|l| !l.complete || !l.error.is_empty());
    if incomplete {
        b += "**Review incomplete.** If the session ended, this run won't resume. \
              Check the target and any prior posts before starting a fresh review.\n\n";
    }
    if let Some(spend) = &rep.spend {
        b += &format!("Spend: {spend}.\n\n");
    }
    for w in &rep.warnings {
        b += &format!("**Configuration:** {w}.\n\n");
    }
    if !rep.reasons.is_empty() {
        b += "Blocking:\n\n";
        for r in &rep.reasons {
            b += &format!("- {r}\n");
        }
        b += "\n";
    }
    b += "| Lens | Reviewer | Files | Findings | Status |\n|---|---|---|---|---|\n";
    for l in &rep.lenses {
        let mut status = if !l.error.is_empty() {
            "**failed**".to_string()
        } else if !l.skipped.is_empty() {
            format!("**{} files not reviewed**", l.skipped.len())
        } else {
            "complete".to_string()
        };
        if !l.carried.is_empty() {
            status += &format!(", {} carried", l.carried.len());
        }
        let reviewer = if l.reviewer.is_empty() {
            "(not recorded)"
        } else {
            &l.reviewer
        };
        b += &format!(
            "| {} | {reviewer} | {} | {} | {status} |\n",
            l.name, l.scope, l.findings
        );
    }
    b += "\n";
    for (title, status) in [
        ("Findings", "open"),
        ("Refuted", "refuted"),
        ("Already on the base", "preexisting"),
        ("Duplicates", "duplicate"),
    ] {
        let fs: Vec<&Finding> = rep
            .findings
            .iter()
            .filter(|f| (status == "open" && f.open()) || f.status == status)
            .collect();
        if fs.is_empty() {
            if status == "open" && !incomplete {
                b += "No findings.\n\n";
            }
            continue;
        }
        b += &format!("## {title}\n\n");
        for f in fs {
            b += &format!("### {} [{}] {}\n\n", f.id, f.severity, f.title);
            b += &format!("`{}` · {} · {}", f.rule, f.location(), f.status);
            if !f.duplicate_of.is_empty() {
                b += &format!(" of {}", f.duplicate_of);
            }
            b += &format!(" · lens {}\n\n{}\n\n", f.lenses.join(", "), f.body);
            b += &format!("Evidence: {}\n\nFix: {}\n\n", f.evidence, f.fix);
            if !f.verification.is_empty() {
                b += &format!("Verification: {}\n\n", f.verification);
            }
        }
    }
    b += "## Lenses\n\n";
    for l in &rep.lenses {
        b += &format!("**{}.** ", l.name);
        if !l.error.is_empty() {
            b += &format!("{}\n\n", l.error);
            continue;
        }
        if let Some(carried) = carried_note(l) {
            b += &format!("{carried} ");
        }
        if !l.skipped.is_empty() {
            b += &format!("Not reviewed: {}. ", l.skipped.join("; "));
        }
        b += &format!("{}\n\n", one_line(&l.summary));
        if let Some(from) = l.carried_from.as_ref().filter(|_| !l.carried.is_empty())
            && !from.report.is_empty()
        {
            b += &format!("Carried from `{}`.\n\n", from.report);
        }
        if let Some(outcome) = &l.outcome
            && outcome.resent
        {
            b += &format!("Result repaired after {}\n\n", outcome.failure());
        }
    }
    b += &verdict_line(rep);
    b += "\n";
    b
}

/// What a lens carried, in words: `Carried: N files unchanged since `<sha>`, covered by run
/// <id>; not reviewed in this round.` `None` when it carried nothing.
pub(crate) fn carried_note(l: &LensReport) -> Option<String> {
    if l.carried.is_empty() {
        return None;
    }
    let n = l.carried.len();
    let files = if n == 1 { "file" } else { "files" };
    Some(match &l.carried_from {
        Some(from) => format!(
            "Carried: {n} {files} unchanged since `{}`, covered by run {}; not reviewed in this round.",
            short(&from.head),
            if from.run.is_empty() {
                "(not recorded)"
            } else {
                &from.run
            }
        ),
        None => format!(
            "Carried: {n} {files} covered by an earlier review; not reviewed in this round."
        ),
    })
}

/// Renders a `report.json` and writes `report.md` beside it; returns the Markdown.
pub fn render_file(report_json: &Path) -> Result<String> {
    let rep: Report = read_json(report_json)?;
    let md = render(&rep);
    let dir = report_json.parent().unwrap_or(Path::new("."));
    write_file(Path::new(&join(&path_str(dir), "report.md")), md.as_bytes())?;
    Ok(md)
}

/// Strips the chunk (.N) and replica (.rN) suffixes from a reviewer name.
pub(crate) fn lens_base(name: &str) -> &str {
    let mut name = name;
    loop {
        let Some(i) = name.rfind('.').filter(|&i| i > 0) else {
            return name;
        };
        let suffix = &name[i + 1..];
        let suffix = suffix.strip_prefix('r').unwrap_or(suffix);
        if suffix.parse::<i64>().is_err() {
            return name;
        }
        name = &name[..i];
    }
}

pub(crate) fn one_line(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('|', "\\|")
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_ascii_uppercase().to_string() + c.as_str(),
        None => String::new(),
    }
}
