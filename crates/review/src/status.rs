//! The live checklist: while a run works, the PR's summary comment (RFC 0023) shows its
//! progress, drawn from the run directory's state. Whoever drives the review updates it
//! after each step; the first update sets the `bruh/review` commit status to `pending`, and
//! [`post`](crate::post) replaces the checklist with the outcome.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::github::{
    GitHub, PullRequest, Want, env_repository, fenced_text, github, markdown_details, neutralize,
    read_comment, repo_for,
};
use crate::gofmt;
use crate::lens::{Config, load_config, load_lenses};
use crate::model::{Report, Run, SEVERITY_NAMES, short};
use crate::outcome::load_outcome;
use crate::pr::{
    Hold, SUMMARY_MARKER, add_comment, await_release, await_summary, edit_comment, history,
    history_section, is_summary, live_marker, other_holder, set_status, summary_of,
};
use crate::report::{assign_run_reviewers, lens_base};
use crate::spend::{Spend, Usage};
use crate::target::hex;
use crate::validate::validate_lens_result;
use crate::{Error, Result, Tooling, read_json, write_json};

/// Go's zero time, which a status.json without a start time reads as.
const ZERO_TIME: &str = "0001-01-01T00:00:00Z";

/// The shortest time between two progress edits of the summary, in seconds.
const PROGRESS_INTERVAL: i64 = 60;

/// `status.json`: the summary the run holds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct StatusFile {
    pub comment_id: i64,
    /// The summary's GraphQL id, on GitHub.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub node_id: String,
    /// When the summary was last written, Unix seconds.
    #[serde(skip_serializing_if = "is_zero")]
    pub edited: i64,
    /// Digest of the checklist last written, times and spend left out.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub essence: String,
    pub url: String,
    pub repo: String,
    /// RFC 3339 with nanoseconds, as Go writes a time. Missing or null reads as Go's zero
    /// time; anything else that is not a time makes the whole file unreadable, as in Go.
    pub started: Option<String>,
    /// No further attempt to set `pending` is needed: it is set, or a rate limit refused it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    /// The run posted (or failed): the summary shows its outcome, not the checklist.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// Which run's checklist to show in the summary.
#[derive(Clone, Debug, Default)]
pub struct StatusOptions {
    pub run_dir: PathBuf,
    /// owner/name; else the run's, CI's (`GITHUB_REPOSITORY`) or the origin remote's.
    pub repo: Option<String>,
    /// The repository whose origin remote names it; the current directory's when `None`.
    pub repo_root: Option<PathBuf>,
    /// Who runs each reviewer, recorded in run.json first: reviewer or agent name, or all,
    /// to `<provider/model effort>`.
    pub reviewers: BTreeMap<String, String>,
    /// GitHub's address and token; [`GitHub::from_env`] when `None`.
    pub github: Option<GitHub>,
    /// GitLab's address and token; [`crate::GitLab::resolve`] when `None`.
    pub gitlab: Option<crate::GitLab>,
    /// The review's token accounting so far.
    pub usage: Option<Usage>,
    /// How long another run's summary holds this one off.
    pub hold: Hold,
}

/// One lens's reviewers, including explicitly requested replicas.
struct LensProgress {
    name: String,
    reviewers: Vec<String>,
    files: usize,
    done: usize,
    failed: usize,
    total: usize,
    problems: Vec<String>,
    rules: Vec<String>,
    /// rule -> severity -> open findings
    counts: HashMap<String, HashMap<String, i64>>,
    refuted: HashMap<String, i64>,
}

fn severity_counts(m: Option<&HashMap<String, i64>>) -> String {
    let mut parts = Vec::new();
    for name in SEVERITY_NAMES.iter().rev() {
        if let Some(&n) = m.and_then(|m| m.get(*name)).filter(|&&n| n > 0) {
            parts.push(format!("{n} {name}"));
        }
    }
    parts.join(", ")
}

fn lens_progress_of(dir: &Path, run: &Run, rep: Option<&Report>) -> Vec<LensProgress> {
    let mut order: Vec<LensProgress> = Vec::new();
    for a in &run.reviewers {
        let i = match order.iter().position(|p| p.name == a.lens) {
            Some(i) => i,
            None => {
                order.push(LensProgress {
                    name: a.lens.clone(),
                    reviewers: Vec::new(),
                    files: 0,
                    done: 0,
                    failed: 0,
                    total: 0,
                    problems: Vec::new(),
                    rules: a.rules.clone(),
                    counts: HashMap::new(),
                    refuted: HashMap::new(),
                });
                order.len() - 1
            }
        };
        let p = &mut order[i];
        p.total += 1;
        p.files += a.scope.len();
        if !a.reviewer.is_empty() && !p.reviewers.contains(&a.reviewer) {
            p.reviewers.push(a.reviewer.clone());
        }
        let completed = match load_outcome(dir, &a.name) {
            Ok(Some(outcome)) if outcome.agent != a.agent || !outcome.valid => {
                p.failed += 1;
                let why = if outcome.agent != a.agent {
                    format!(
                        "execution outcome belongs to {}, not {}",
                        outcome.agent, a.agent
                    )
                } else {
                    outcome.failure()
                };
                p.problems.push(format!("{}: {why}", a.name));
                continue;
            }
            Ok(outcome) => outcome.is_some(),
            Err(error) => {
                p.failed += 1;
                p.problems
                    .push(format!("{}: invalid execution outcome: {error}", a.name));
                continue;
            }
        };
        let Ok(data) = std::fs::read(gofmt::join_path(dir, &a.result)) else {
            if completed {
                p.failed += 1;
                p.problems
                    .push(format!("{}: result file missing after completion", a.name));
            }
            continue;
        };
        let Ok(res) = validate_lens_result(&data, run, a) else {
            if completed {
                p.failed += 1;
            }
            p.problems.push(format!(
                "{}: {}",
                a.name,
                if completed {
                    "invalid result after completion"
                } else {
                    "result being corrected"
                }
            ));
            continue;
        };
        p.done += 1;
        if rep.is_none() {
            for f in res.findings {
                *p.counts
                    .entry(f.rule)
                    .or_default()
                    .entry(f.severity.to_lowercase())
                    .or_default() += 1;
            }
        }
    }
    if let Some(rep) = rep {
        for l in &rep.lenses {
            if let Some(p) = order.iter_mut().find(|p| p.name == lens_base(&l.name))
                && !l.error.is_empty()
            {
                let problem = format!("{}: {}", l.name, l.error);
                if !p.problems.contains(&problem) {
                    p.problems.push(problem);
                }
            }
        }
        for f in &rep.findings {
            for lens in &f.lenses {
                let Some(p) = order.iter_mut().find(|p| &p.name == lens) else {
                    continue;
                };
                if f.open() {
                    *p.counts
                        .entry(f.rule.clone())
                        .or_default()
                        .entry(f.severity.clone())
                        .or_default() += 1;
                } else if f.status == "refuted" {
                    *p.refuted.entry(f.rule.clone()).or_default() += 1;
                }
            }
        }
    }
    order
}

fn check(done: bool) -> &'static str {
    if done { "- [x] " } else { "- [ ] " }
}

/// The summary while the run works: its checklist from the run directory as it is now, the
/// history, and the run's hold. `step` names what it is doing when it is past the verdict.
pub(crate) fn live_body(
    dir: &Path,
    run: &Run,
    usage: Option<Usage>,
    history: &[String],
    step: &str,
) -> String {
    let st: StatusFile = read_json(&dir.join("status.json")).unwrap_or_default();
    framed(render_status(dir, run, &st, usage, step), &run.id, history)
}

/// A checklist with the history and the run's hold under it.
fn framed(mut b: String, run: &str, history: &[String]) -> String {
    b += &history_section(history);
    b += &live_marker(run);
    b += "\n";
    b += SUMMARY_MARKER;
    neutralize(&b)
}

/// The checklist, drawn from the run directory as it is now.
fn render_status(
    dir: &Path,
    run: &Run,
    st: &StatusFile,
    usage: Option<Usage>,
    step: &str,
) -> String {
    let rep: Option<Report> = read_json(&dir.join("report.json")).ok();
    let lenses = lens_progress_of(dir, run, rep.as_ref());
    let reviewers_done: usize = lenses.iter().map(|l| l.done).sum();
    let reviewers_failed: usize = lenses.iter().map(|l| l.failed).sum();
    let reviewers_total: usize = lenses.iter().map(|l| l.total).sum();
    let verified = rep.as_ref().is_some_and(|r| r.verified);
    let posting = !step.is_empty();
    let started = st
        .started
        .as_deref()
        .and_then(gofmt::parse_rfc3339)
        .unwrap_or(0);

    let mut b = String::new();
    match &rep {
        Some(r) if verified || !r.verifier_error.is_empty() => {
            b += &format!("### bruh code review: {}\n\n", r.verdict)
        }
        Some(_) => b += "### bruh code review: verifying\n\n",
        None => b += "### bruh code review: reviewing\n\n",
    }
    b += &format!(
        "`{}` · {} files, {} changed lines · blocks at {} and above · started {}",
        short(&run.target.head),
        run.changed.len() as i64 - run.ignored.len() as i64,
        run.diff_lines,
        run.blocking,
        gofmt::hh_mm_utc(started)
    );
    b += &format!(" · updated {}", gofmt::hh_mm_utc(gofmt::now().0));
    b += "\n\n";
    match &rep {
        Some(r) if verified => {
            if let Some(spend) = &r.spend {
                b += &format!("Spend: {spend}\n\n");
            }
        }
        _ => b += &format!("Spend so far: {}\n\n", Spend::measure(run, usage)),
    }
    b += &format!(
        "{}Plan: {} lenses, {reviewers_total} reviewers\n",
        check(true),
        lenses.len()
    );
    b += &format!(
        "{}Review: {reviewers_done} of {reviewers_total} reviewers done{}\n",
        check(reviewers_done == reviewers_total),
        if reviewers_failed == 0 {
            String::new()
        } else {
            format!("; {reviewers_failed} failed")
        }
    );
    match &rep {
        Some(r) if !r.verifier_error.is_empty() => {
            b += &format!("{}Verify: **failed** (details below)\n", check(false));
        }
        Some(r) if verified => {
            let count = |s: &str| r.findings.iter().filter(|f| f.status == s).count();
            b += &format!(
                "{}Verify: {} confirmed, {} refuted, {} already on the base, {} duplicates\n",
                check(true),
                count("confirmed"),
                count("refuted"),
                count("preexisting"),
                count("duplicate")
            );
        }
        Some(r) => {
            b += &format!(
                "{}Verify: checking {} findings against the code\n",
                check(false),
                r.findings.len()
            )
        }
        None => b += &format!("{}Verify findings against the code\n", check(false)),
    }
    match &rep {
        Some(r) if verified => b += &format!("{}Verdict: **{}**\n", check(true), r.verdict),
        _ => b += &format!("{}Verdict\n", check(false)),
    }
    if posting {
        b += &format!("{}Post: {step}\n\n", check(false));
    } else {
        b += &format!("{}Post the review\n\n", check(false));
    }

    for l in &lenses {
        let state = if l.done == l.total && l.problems.is_empty() {
            let mut all: HashMap<String, i64> = HashMap::new();
            for c in l.counts.values() {
                for (s, k) in c {
                    *all.entry(s.clone()).or_default() += k;
                }
            }
            if all.values().sum::<i64>() == 0 {
                "no findings".to_string()
            } else {
                severity_counts(Some(&all))
            }
        } else if !l.problems.is_empty() {
            format!("{} reviewer issues", l.problems.len())
        } else if l.done > 0 {
            format!("reviewing, {} of {} reviewers done", l.done, l.total)
        } else {
            "reviewing".to_string()
        };
        let mut who = l.reviewers.join(", ");
        if !who.is_empty() {
            who = format!(" · {who}");
        }
        let summary = format!("{}{who} · {} files · {state}", l.name, l.files);
        let mut notes = String::new();
        let mut rules = l.rules.clone();
        rules.sort();
        let titles = run.rule_titles.as_ref();
        for id in &rules {
            let mut line = format!("{}`{id}`", check(l.done == l.total));
            if let Some(t) = titles.and_then(|t| t.get(id)).filter(|t| !t.is_empty()) {
                line += &format!(" {t}");
            }
            let c = severity_counts(l.counts.get(id));
            if !c.is_empty() {
                line += &format!(": **{c}**");
            }
            if let Some(&n) = l.refuted.get(id).filter(|&&n| n > 0) {
                line += &format!(" ({n} refuted)");
            }
            notes += &line;
            notes += "\n";
        }
        if !l.problems.is_empty() {
            notes += "\n";
            notes += &fenced_text(&l.problems.join("\n\n"));
        }
        b += &markdown_details(&summary, notes.trim_end_matches('\n'));
        b += "\n\n";
    }
    if let Some(rep) = &rep
        && !rep.verifier_error.is_empty()
    {
        b += &markdown_details("Failed verifier", &fenced_text(&rep.verifier_error));
        b += "\n\n";
    }
    b
}

/// The run directories a caller found locked.
#[cfg(test)]
pub(crate) static CONTENDED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Serializes status updates of one run: concurrent edits must not let an older rendering
/// overwrite a newer one.
pub(crate) async fn lock(dir: &Path) -> Result<Lock> {
    let lock = dir.join(".status.lock");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o644);
        if o.open(&lock).is_ok() {
            return Ok(Lock(lock));
        }
        #[cfg(test)]
        CONTENDED.lock().unwrap().push(dir.to_path_buf());
        let stale = std::fs::metadata(&lock)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > Duration::from_secs(120)));
        if stale {
            let _ = std::fs::remove_file(&lock); // a crashed holder
            continue;
        }
        if Instant::now() > deadline {
            return Err(Error::from(format!(
                "timed out waiting for {}",
                lock.display()
            )));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Shows the run's checklist in the PR's summary comment, creating the summary when there is
/// none, and returns its URL; `status: <url>` goes to `out`. While another run's live
/// checklist holds the summary it waits (see [`Hold`]). A finished run's summary is left
/// as it is. On GitHub the summary is read and edited only when due: not within 60 s of the
/// last edit, nor for an unchanged checklist, until a quarter of the hold limit has passed.
/// Only a due edit waits for another holder. A `pending` status still to be set is tried
/// by any call.
pub async fn status(opts: &StatusOptions, out: &mut String) -> Result<String> {
    // Waiting for another run happens before the run's own lock, which a long wait would
    // otherwise make look abandoned.
    let run: Run = read_json(&opts.run_dir.join("run.json"))?;
    if run.target.kind == "pr" {
        if !is_gitlab_status(opts, &run) {
            return update_github(opts, &run, out).await;
        }
        let (g, project) = gitlab_client_for(opts, &run)?;
        let mr_info = crate::gitlab::get_mr(&g, &project, run.target.pr)
            .await
            .unwrap_or_default();
        crate::pr::await_summary_gitlab(
            &g,
            &project,
            run.target.pr,
            &mr_info.web_url,
            &run.id,
            opts.hold,
            out,
        )
        .await?;
    }
    let _lock = lock(&opts.run_dir).await?;
    update_gitlab(opts, out).await
}

fn is_gitlab_status(o: &StatusOptions, run: &Run) -> bool {
    o.gitlab.is_some()
        || (o.github.is_none()
            && crate::gitlab::is_gitlab_repo_or_remote(
                o.repo.as_deref().or(Some(run.target.repo.as_str())),
                o.repo_root.as_deref(),
            ))
}

fn gitlab_client_for(
    o: &StatusOptions,
    run: &Run,
) -> Result<(crate::gitlab::GitLabClient, String)> {
    let loc = crate::gitlab::locator_for(
        o.repo.as_deref(),
        Some(run.target.repo.as_str()),
        o.gitlab.as_ref(),
        o.repo_root.as_deref(),
    )?;
    let g = crate::gitlab::gitlab_client(o.gitlab.as_ref(), &loc)?;
    Ok((g, loc.project))
}

fn client_for(o: &StatusOptions, run: &Run) -> Result<(crate::github::Client, String)> {
    let rep = Report {
        target: run.target.clone(),
        ..Report::default()
    };
    let repo = repo_for(
        o.repo.as_deref(),
        &rep,
        env_repository(o.github.as_ref()).as_deref(),
        o.repo_root.as_deref(),
    )?;
    Ok((github(o.github.as_ref())?, repo))
}

/// The held lock, released however its holder ends: returned, cancelled or panicked.
pub(crate) struct Lock(PathBuf);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The run and its status file, ready to draw the checklist from.
fn open_run(o: &StatusOptions) -> Result<(Run, StatusFile)> {
    let dir = &o.run_dir;
    let mut run: Run = read_json(&dir.join("run.json"))?;
    if run.target.kind != "pr" {
        return Err(Error::from(format!(
            "a PR summary needs a PR; this run reviews {}",
            run.target.describe()
        )));
    }
    if !o.reviewers.is_empty() {
        assign_run_reviewers(&mut run, &o.reviewers)?;
        write_json(&dir.join("run.json"), &run)?;
    }
    if run.rule_titles.as_ref().is_none_or(BTreeMap::is_empty) {
        fill_rule_titles(&mut run);
    }
    let (now_secs, now_nanos) = gofmt::now();
    let fresh = || StatusFile {
        started: Some(gofmt::rfc3339_nano(now_secs, now_nanos)),
        ..StatusFile::default()
    };
    let st = match read_json::<StatusFile>(&dir.join("status.json")) {
        Ok(mut st) if st.started.is_none() => {
            st.started = Some(ZERO_TIME.to_string());
            st
        }
        Ok(st)
            if st
                .started
                .as_deref()
                .and_then(gofmt::parse_rfc3339)
                .is_some() =>
        {
            st
        }
        _ => fresh(),
    };
    Ok((run, st))
}

/// The checklist without what changes on its own: the update time and the spend.
fn essence(checklist: &str) -> String {
    let mut h = Sha256::new();
    for line in checklist.lines().filter(|l| !l.starts_with("Spend")) {
        h.update(line.split(" · updated ").next().unwrap_or_default());
        h.update("\n");
    }
    hex(&h.finalize())[..16].to_string()
}

/// Reads the PR once no other run holds its summary.
async fn read_unheld(
    o: &StatusOptions,
    g: &crate::github::Client,
    repo: &str,
    run: &Run,
    out: &mut String,
) -> Result<PullRequest> {
    await_summary(
        g,
        repo,
        run.target.pr,
        &run.id,
        o.hold,
        Want::COMMENTS,
        None,
        out,
    )
    .await
}

/// The summary's node id, when the cached one belongs to `repo`.
fn cached_node(st: &StatusFile, repo: &str) -> String {
    if st.repo == repo {
        st.node_id.clone()
    } else {
        String::new()
    }
}

/// The first update reads the PR and takes the summary. A later one looks only at that
/// comment, and only when it has something to write: it skips the edit within
/// [`PROGRESS_INTERVAL`] of the last one, and, until the hold is a quarter of its limit old,
/// for an unchanged checklist or a nearly spent rate limit. A `pending` status still to be
/// set is set whether or not the comment is edited.
async fn update_github(o: &StatusOptions, run: &Run, out: &mut String) -> Result<String> {
    let dir = &o.run_dir;
    let path = dir.join("status.json");
    let (g, repo) = client_for(o, run)?;
    let peek: StatusFile = read_json(&path).unwrap_or_default();
    // A read of the PR, with the summary the cache held when it was made.
    let mut read = None;
    let node = cached_node(&peek, &repo);
    if node.is_empty() && !peek.done {
        read = Some((node, read_unheld(o, &g, &repo, run, out).await?));
    }
    let url = loop {
        let held = lock(dir).await?;
        let (run, mut st) = open_run(o)?;
        if st.done {
            break st.url;
        }
        if st.repo != repo {
            st = StatusFile {
                started: st.started,
                repo: repo.clone(),
                ..StatusFile::default()
            };
        }
        let now = gofmt::now().0;
        let refresh = now - st.edited >= o.hold.limit.as_secs() as i64 / 4;
        let checklist = render_status(dir, &run, &st, o.usage, "");
        let digest = essence(&checklist);
        // Another call may have cached a summary since.
        let data = read
            .take()
            .filter(|(node, _)| *node == st.node_id)
            .map(|(_, data)| data);
        let write = match data {
            Some(data) => Some((summary_of(&data.comments).cloned(), data.id)),
            None if st.node_id.is_empty() => {
                drop(held);
                let data = read_unheld(o, &g, &repo, &run, out).await?;
                read = Some((String::new(), data));
                continue;
            }
            None if !refresh && (now - st.edited < PROGRESS_INTERVAL || digest == st.essence) => {
                None
            }
            None => {
                let comment = read_comment(&g, &st.node_id)
                    .await?
                    .filter(|c| is_summary(&c.body));
                let other = comment
                    .as_ref()
                    .and_then(|c| other_holder(&c.body, &run.id, o.hold));
                if comment.is_none() || other.is_some() {
                    drop(held);
                    if let Some(other) = other {
                        await_release(&g, &st.node_id, &run.id, o.hold, &other, out).await?;
                    }
                    let data = read_unheld(o, &g, &repo, &run, out).await?;
                    read = Some((st.node_id, data));
                    continue;
                }
                (!g.few_points_left() || refresh).then(|| (comment, String::new()))
            }
        };
        if let Some((summary, subject)) = write {
            let lines = summary
                .as_ref()
                .map(|c| history(&c.body))
                .unwrap_or_default();
            write_json(&path, &st)?; // keeps the start time the checklist shows
            let body = framed(checklist, &run.id, &lines);
            let comment = match &summary {
                Some(c) => edit_comment(&g, &c.node_id, &body).await?,
                None => Some(add_comment(&g, &subject, &body).await?),
            };
            let Some(comment) = comment else {
                drop(held);
                let data = read_unheld(o, &g, &repo, &run, out).await?;
                read = Some((st.node_id, data));
                continue;
            };
            st.comment_id = comment.id;
            st.node_id = comment.node_id;
            st.url = comment.html_url;
            st.edited = gofmt::now().0;
            st.essence = digest;
            write_json(&path, &st)?;
        }
        if !st.pending {
            let head = &run.target.head;
            set_status(&g, &repo, head, "pending", "reviewing", &st.url, out).await?;
            st.pending = true;
            write_json(&path, &st)?;
        }
        break st.url;
    };
    *out += &format!("status: {url}\n");
    Ok(url)
}

async fn update_gitlab(o: &StatusOptions, out: &mut String) -> Result<String> {
    let dir = &o.run_dir;
    let path = dir.join("status.json");
    let (run, mut st) = open_run(o)?;
    if st.done {
        *out += &format!("status: {}\n", st.url);
        return Ok(st.url);
    }
    let (g, project) = gitlab_client_for(o, &run)?;
    st.repo = project.clone();
    let pr = run.target.pr;
    let mr_info = crate::gitlab::get_mr(&g, &project, pr).await?;
    let comments =
        crate::pr::await_summary_gitlab(&g, &project, pr, &mr_info.web_url, &run.id, o.hold, out)
            .await?;
    let summary = summary_of(&comments);
    let lines = summary.map(|c| history(&c.body)).unwrap_or_default();
    write_json(&path, &st)?;
    let body = live_body(dir, &run, o.usage, &lines, "");
    let comment = crate::gitlab::put_mr_summary(
        &g,
        &project,
        pr,
        summary.map_or(0, |c| c.id),
        &body,
        &mr_info.web_url,
    )
    .await?;
    st.comment_id = comment.id;
    st.url = comment.html_url;
    if !st.pending {
        crate::gitlab::set_mr_status(
            &g,
            &project,
            &run.target.head,
            "pending",
            "reviewing",
            &st.url,
        )
        .await?;
        st.pending = true;
    }
    write_json(&path, &st)?;
    *out += &format!("status: {}\n", st.url);
    Ok(st.url)
}

/// For run directories made before run.json recorded rule titles.
fn fill_rule_titles(run: &mut Run) {
    let root = Path::new(&run.repo_root);
    let cfg = load_config(root).unwrap_or_else(|_| Config::default());
    let tooling = Tooling {
        skill_dir: PathBuf::new(),
        launcher: String::new(),
    };
    let mut titles = BTreeMap::new();
    if let Ok((core, repo)) = load_lenses(&tooling, root, &cfg) {
        for l in core.iter().chain(&repo) {
            for r in &l.rules {
                titles.insert(r.id.clone(), r.title.clone());
            }
        }
    }
    run.rule_titles = Some(titles);
}

#[cfg(test)]
mod tests {
    use super::*;

    // The lock goes however its holder ends, a cancelled update included.
    #[tokio::test]
    async fn lock_is_released_when_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock(dir.path()).await.unwrap();
        assert!(dir.path().join(".status.lock").exists());
        drop(held);
        assert!(!dir.path().join(".status.lock").exists());
        let cancelled = tokio::time::timeout(Duration::from_millis(1), async {
            let _held = lock(dir.path()).await.unwrap();
            std::future::pending::<()>().await;
        });
        assert!(cancelled.await.is_err());
        assert!(
            !dir.path().join(".status.lock").exists(),
            "a cancelled holder left its lock"
        );
    }
}
