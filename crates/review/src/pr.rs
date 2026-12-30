//! A pull request kept tidy (RFC 0023): one summary comment edited in place, a `bruh/review`
//! commit status as the gate, bruh's open review threads as the live finding list, a review
//! only for new inline findings, and nothing hidden. A rate limit can leave the status as it
//! was, so the run's verdict, not the status, is authoritative.
//!
//! Only items carrying bruh's markers are edited, deleted or resolved: issue comments whose
//! last line is the summary marker, and threads whose first comment carries a finding
//! marker in a review whose body ends with bruh's review marker. A thread in which a person
//! answered is left alone. PRs reviewed before RFC 0023 are not migrated: their old items
//! carry none of these markers, so nothing here touches them.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::github::{
    ADD_COMMENT_MUTATION, ADD_REVIEW_MUTATION, AddedComment, AddedReview, CallError, Client,
    CommitStatus, DELETE_COMMENT_MUTATION, FINISH_THREAD_MUTATION, FinishedThread, GitHub, PrFile,
    PullRequest, ReviewComment, ReviewRequest, Thread, UPDATE_COMMENT_MUTATION, UpdatedComment,
    Want, badge, build_review, commentable, env_repository, fenced_text, finding_text, github,
    inline_comment, is_bruh_review, markdown_details, neutralize, parse_finding_marker,
    read_comment, read_pull_request, repo_for, review_marker,
};
use crate::json::{nullable, to_vec_indent};
use crate::model::{Finding, Report, Run, short};
use crate::report::{carried_note, one_line};
use crate::spend::Usage;
use crate::status::{StatusFile, live_body};
use crate::target::{hex, local_patches};
use crate::{Error, Result, gofmt, read_file, read_json, write_json};

/// Ends the summary comment.
pub(crate) const SUMMARY_MARKER: &str = "<!-- bruh-code-review summary -->";
/// In the summary while a run works on it: which run, and when it last wrote.
pub(crate) const LIVE_PREFIX: &str = "<!-- bruh-code-review live run=";
/// Ends each line of the summary's history.
const HISTORY_PREFIX: &str = "<!-- bruh-code-review history run=";
/// Ends bruh's `Fixed in <sha>.` reply, so it is not taken for a person's.
const FIXED_MARKER: &str = "<!-- bruh-code-review fixed -->";

/// The commit status bruh sets on the reviewed head.
pub const STATUS_CONTEXT: &str = "bruh/review";

/// How long another run's live checklist holds the summary, and how long a waiting run
/// waits before it first looks again: on GitHub it then backs off to four times that, on
/// GitLab it keeps looking at that interval, at most 15 s apart. A run refreshes its hold
/// well within `limit`, so that is how long it may go without before it counts as gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hold {
    pub limit: Duration,
    pub poll: Duration,
}

impl Default for Hold {
    fn default() -> Self {
        Hold {
            limit: Duration::from_secs(2 * 60 * 60),
            poll: Duration::from_secs(30),
        }
    }
}

/// GitLab's waiting runs look no less often than this.
const GITLAB_POLL: Duration = Duration::from_secs(15);

/// The answer to creating or editing an issue comment.
#[derive(Default, Debug)]
pub(crate) struct Comment {
    pub id: i64,
    /// GitHub's GraphQL id; empty on GitLab.
    pub node_id: String,
    pub html_url: String,
}

impl From<IssueComment> for Comment {
    fn from(c: IssueComment) -> Comment {
        Comment {
            id: c.id,
            node_id: c.node_id,
            html_url: c.html_url,
        }
    }
}

/// An issue comment of a pull request.
#[derive(Deserialize, Default, Debug, Clone)]
#[serde(default)]
pub(crate) struct IssueComment {
    #[serde(rename = "databaseId", deserialize_with = "nullable")]
    pub id: i64,
    #[serde(rename = "id", deserialize_with = "nullable")]
    pub node_id: String,
    #[serde(deserialize_with = "nullable")]
    pub body: String,
    #[serde(rename = "url", deserialize_with = "nullable")]
    pub html_url: String,
}

fn last_line(body: &str) -> &str {
    body.trim_end()
        .rsplit('\n')
        .next()
        .unwrap_or_default()
        .trim()
}

/// bruh's summary: its last line is the summary marker.
pub(crate) fn is_summary(body: &str) -> bool {
    last_line(body) == SUMMARY_MARKER
}

/// The run holding the summary and when it last wrote (Unix seconds).
pub(crate) fn holder(body: &str) -> Option<(String, i64)> {
    let start = body.find(LIVE_PREFIX)? + LIVE_PREFIX.len();
    let rest = &body[start..];
    let rest = &rest[..rest.find("-->")?];
    let mut words = rest.split_whitespace();
    let run = words.next()?.to_string();
    let since = words
        .find_map(|w| w.strip_prefix("since="))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Some((run, since))
}

pub(crate) fn live_marker(run: &str) -> String {
    format!("{LIVE_PREFIX}{run} since={} -->", gofmt::now().0)
}

/// The summary's history lines, in order.
pub(crate) fn history(body: &str) -> Vec<String> {
    body.lines()
        .filter(|l| l.contains(HISTORY_PREFIX))
        .map(str::to_string)
        .collect()
}

/// `lines` with `line` in place of the run's earlier line, or appended.
fn with_history(mut lines: Vec<String>, run: &str, line: String) -> Vec<String> {
    let own = format!("{HISTORY_PREFIX}{run} -->");
    match lines.iter().position(|l| l.contains(&own)) {
        Some(i) => lines[i] = line,
        None => lines.push(line),
    }
    lines
}

fn history_line(run: &str, when: &str, sha: &str, what: &str) -> String {
    format!(
        "- {when} · `{}` · {what} {HISTORY_PREFIX}{run} -->",
        short(sha)
    )
}

/// `2026-10-23 12:00 UTC` from an RFC 3339 time.
fn when(rfc3339: &str) -> String {
    match rfc3339.get(..16) {
        Some(s) if s.len() == 16 => format!("{} UTC", s.replacen('T', " ", 1)),
        _ => rfc3339.to_string(),
    }
}

fn now_when() -> String {
    when(&gofmt::rfc3339(gofmt::now().0))
}

/// The summary: the oldest of bruh's summary comments (later ones are duplicates).
pub(crate) fn summary_of(comments: &[IssueComment]) -> Option<&IssueComment> {
    comments
        .iter()
        .filter(|c| is_summary(&c.body))
        .min_by_key(|c| c.id)
}

/// The other run whose hold on `body` is still good.
pub(crate) fn other_holder(body: &str, run: &str, hold: Hold) -> Option<String> {
    holder(body)
        .filter(|(other, since)| {
            other != run && gofmt::now().0 - since < hold.limit.as_secs() as i64
        })
        .map(|(other, _)| other)
}

/// Polls the comment `node` until no other run holds it, or it is gone.
pub(crate) async fn await_release(
    g: &Client,
    node: &str,
    run: &str,
    hold: Hold,
    other: &str,
    out: &mut String,
) -> Result<()> {
    *out += &format!("waiting for run {other}, which holds the summary\n");
    let mut delay = hold.poll;
    loop {
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(hold.poll * 4);
        let comment = read_comment(g, node).await?;
        if comment
            .filter(|c| is_summary(&c.body))
            .and_then(|c| other_holder(&c.body, run, hold))
            .is_none()
        {
            return Ok(());
        }
    }
}

/// Waits while another run's live checklist holds the summary, then returns the PR as read
/// when nothing did; `first` is a read already made. A hold not refreshed within
/// `hold.limit` is a gone run's, and is ignored.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn await_summary(
    g: &Client,
    repo: &str,
    pr: i64,
    run: &str,
    hold: Hold,
    want: Want,
    first: Option<PullRequest>,
    out: &mut String,
) -> Result<PullRequest> {
    let mut data = match first {
        Some(data) => data,
        None => read_pull_request(g, repo, pr, want).await?,
    };
    loop {
        let held = summary_of(&data.comments)
            .and_then(|c| Some((c.node_id.clone(), other_holder(&c.body, run, hold)?)));
        let Some((node, other)) = held else {
            return Ok(data);
        };
        await_release(g, &node, run, hold, &other, out).await?;
        data = read_pull_request(g, repo, pr, want).await?;
    }
}

/// The comment a mutation says it wrote: without its id and URL it did not.
fn written(comment: IssueComment) -> Result<Comment> {
    if comment.node_id.is_empty() || comment.html_url.is_empty() {
        return Err(Error::from("GitHub answered without the comment it wrote"));
    }
    Ok(comment.into())
}

/// Edits the comment `node`; `None` when it was deleted.
pub(crate) async fn edit_comment(g: &Client, node: &str, body: &str) -> Result<Option<Comment>> {
    let vars = json!({"id": node, "body": body});
    match g
        .graphql::<UpdatedComment>(UPDATE_COMMENT_MUTATION, vars)
        .await
    {
        Ok(d) => written(d.update_issue_comment.issue_comment).map(Some),
        Err(e) if e.is_not_found() => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(crate) async fn add_comment(g: &Client, subject: &str, body: &str) -> Result<Comment> {
    let vars = json!({"subject": subject, "body": body});
    let d: AddedComment = g.graphql(ADD_COMMENT_MUTATION, vars).await?;
    written(d.add_comment.comment_edge.node)
}

/// Edits the summary `node`, or creates it on `subject` when there is none (or it was
/// deleted).
pub(crate) async fn put_summary(
    g: &Client,
    subject: &str,
    node: Option<&str>,
    body: &str,
) -> Result<Comment> {
    if let Some(node) = node
        && let Some(comment) = edit_comment(g, node, body).await?
    {
        return Ok(comment);
    }
    add_comment(g, subject, body).await
}

/// Sets the `bruh/review` commit status on `sha`, the one thing GraphQL cannot do. A rate
/// limit only warns: the commit keeps the status it had, possibly an earlier run's `success`.
pub(crate) async fn set_status(
    g: &Client,
    repo: &str,
    sha: &str,
    state: &str,
    description: &str,
    url: &str,
    out: &mut String,
) -> Result<()> {
    // GitHub takes at most 140 characters.
    let description: String = description.chars().take(140).collect();
    let mut body = json!({"state": state, "description": description, "context": STATUS_CONTEXT});
    if !url.is_empty() {
        body["target_url"] = json!(url);
    }
    let path = format!("/repos/{repo}/statuses/{sha}");
    let set: CommitStatus = match g.json(Method::POST, &path, Some(&body)).await {
        Ok(set) => set,
        Err(e) if e.is_limited() => {
            *out += &format!(
                "warning: the {STATUS_CONTEXT} status {state} is not set: {}\n",
                Error::from(e)
            );
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    if set.state != state || set.context != STATUS_CONTEXT {
        return Err(Error::from(format!(
            "GitHub set the status {:?} {:?}, not {STATUS_CONTEXT:?} {state:?}",
            set.context, set.state
        )));
    }
    Ok(())
}

/// The status a decided report gives its head.
fn verdict_status(rep: &Report) -> (&'static str, String) {
    if rep.verdict == "ACK" {
        ("success", "ACK: nothing blocking".to_string())
    } else {
        let n = rep.reasons.len();
        let noun = if n == 1 { "reason" } else { "reasons" };
        ("failure", format!("NAK: {n} blocking {noun}"))
    }
}

/// A review thread an earlier bruh review started.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BruhThread {
    pub id: String,
    /// The first comment, which bruh posted: its node id and link.
    pub comment: String,
    pub url: String,
    pub resolved: bool,
    pub outdated: bool,
    pub can_resolve: bool,
    pub can_reply: bool,
    pub rule: String,
    pub path: String,
    /// Where it is now, else where it was posted.
    pub line: Option<i64>,
    pub severity: String,
    pub title: String,
    /// Someone other than bruh answered: a conversation, which bruh leaves alone.
    pub replied: bool,
    /// bruh already replied `Fixed in …` (and the resolve may have failed).
    pub fixed_reply: bool,
}

fn heading() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"^\*\*<sub><sub>!\[([A-Z]+)\]\([^)]*\)</sub></sub> (.*?)( \(unverified\))?\*\*$",
        )
        .unwrap()
    })
}

/// The threads bruh started, from the threads query: the first comment carries a finding
/// marker and its review is bruh's. Threads a person started are not listed, nor are those
/// under a comment that only quotes bruh's markers, nor those of reviews from before
/// RFC 0023 (no finding marker).
pub(crate) fn bruh_threads(nodes: Vec<Thread>) -> Vec<BruhThread> {
    let mut out = Vec::new();
    for t in nodes {
        let Some(first) = t.comments.nodes.first() else {
            continue;
        };
        if !is_bruh_review(&first.pull_request_review.body) {
            continue;
        }
        let Some(marked) = parse_finding_marker(&first.body) else {
            continue;
        };
        let (severity, title) = match heading().captures(first.body.lines().next().unwrap_or("")) {
            Some(c) => (c[1].to_lowercase(), c[2].to_string()),
            None => (String::new(), String::new()),
        };
        let later = &t.comments.nodes[1..];
        let replied = later.iter().any(|c| last_line(&c.body) != FIXED_MARKER)
            || t.comments.total_count > t.comments.nodes.len() as i64;
        out.push(BruhThread {
            id: t.id,
            comment: first.id.clone(),
            url: first.url.clone(),
            resolved: t.is_resolved,
            outdated: t.is_outdated,
            can_resolve: t.viewer_can_resolve,
            can_reply: t.viewer_can_reply,
            rule: marked.rule,
            path: if marked.path.is_empty() {
                t.path.clone()
            } else {
                marked.path
            },
            line: t.line.or(marked.line).or(t.original_line),
            severity,
            title,
            replied,
            fixed_reply: later.iter().any(|c| last_line(&c.body) == FIXED_MARKER),
        });
    }
    out
}

pub(crate) async fn list_threads(g: &Client, repo: &str, pr: i64) -> Result<Vec<BruhThread>> {
    let data = read_pull_request(g, repo, pr, Want::THREADS).await?;
    Ok(bruh_threads(data.threads))
}

/// Of the lines the findings name, those a review can comment on: from the local diff of the
/// merge base with the head, as GitHub diffs a PR, and from the API only when those commits
/// are not here. A patch can be huge, so only those lines are indexed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn commentable_lines(
    g: &Client,
    repo: &str,
    pr: i64,
    root: Option<&Path>,
    base: &str,
    head: &str,
    findings: &[&Finding],
) -> Result<HashMap<String, HashMap<i64, i64>>> {
    let mut wanted: HashMap<&str, HashSet<i64>> = HashMap::new();
    for f in findings {
        if let Some(line) = f.line {
            let lines = wanted.entry(&f.path).or_default();
            lines.insert(line);
            lines.extend(f.start_line);
        }
    }
    if wanted.is_empty() {
        return Ok(HashMap::new());
    }
    let paths: Vec<&str> = wanted.keys().copied().collect();
    let patches = match local_patches(root, base, head, &paths) {
        Some(patches) => patches,
        None => g
            .get_all::<PrFile>(&format!("/repos/{repo}/pulls/{pr}/files?per_page=100"))
            .await?
            .into_iter()
            .map(|f| (f.filename, f.patch))
            .collect(),
    };
    Ok(patches
        .into_iter()
        .filter_map(|(path, patch)| {
            let lines = wanted.get(path.as_str())?;
            let found = commentable(&patch, |l| lines.contains(&l));
            Some((path, found))
        })
        .collect())
}

/// The same finding: same rule, same file, within ten lines.
pub(crate) fn same_finding(f: &Finding, rule: &str, path: &str, line: Option<i64>) -> bool {
    f.rule == rule
        && f.path == path
        && match (f.line, line) {
            (Some(a), Some(b)) => (a - b).abs() <= 10,
            (None, None) => true,
            _ => false,
        }
}

fn reports(f: &Finding, t: &BruhThread) -> bool {
    same_finding(f, &t.rule, &t.path, t.line)
}

/// The open bruh threads and the report's open findings, sorted.
#[derive(Default, Debug)]
pub(crate) struct Sorted<'a> {
    /// Re-checked and not reported again: resolve, with `Fixed in <sha>.`
    pub fixed: Vec<&'a BruhThread>,
    /// Reported again and refuted by the verifier: not a defect, so resolve, with a reply that
    /// says so (not `Fixed in`: nothing was fixed).
    pub refuted: Vec<&'a BruhThread>,
    /// Reported again and found already on the base: real, but not this change's, so resolve
    /// with a reply that says so.
    pub preexisting: Vec<&'a BruhThread>,
    /// Reported again: the thread stays open, the finding is not posted again.
    pub still_open: Vec<&'a BruhThread>,
    /// A person answered: left alone, whatever the run found.
    pub replied: Vec<&'a BruhThread>,
    /// Not given to a reviewer that finished (no reviewer has its rule, or it failed), and
    /// not reported again: open, untouched.
    pub unchecked: Vec<&'a BruhThread>,
    /// Open findings no open thread holds.
    pub new: Vec<&'a Finding>,
}

/// Whether `run` gave thread `t` to a reviewer that finished and reviewed its file.
fn rechecked(t: &BruhThread, run: Option<&Run>, rep: &Report) -> bool {
    let Some(given) = run
        .and_then(|r| r.threads.as_ref())
        .and_then(|ts| ts.iter().find(|g| g.id == t.id))
    else {
        return false;
    };
    if given.reviewer.is_empty() {
        return false;
    }
    let id = run.map(|r| r.id.as_str()).unwrap_or_default();
    rep.lenses.iter().any(|l| {
        (l.name == given.reviewer || l.name == format!("{}@{id}", given.reviewer))
            && l.error.is_empty()
            && !l.missing.contains(&t.path)
            && !l.carried.contains(&t.path)
    })
}

fn resolves_to<'a>(f: &'a Finding, by_id: &HashMap<&str, &'a Finding>) -> &'a Finding {
    let mut cur = f;
    for _ in 0..8 {
        if cur.status != "duplicate" || cur.duplicate_of.is_empty() {
            break;
        }
        let Some(&next) = by_id.get(cur.duplicate_of.as_str()) else {
            break;
        };
        cur = next;
    }
    cur
}

pub(crate) fn sort_findings<'a>(
    rep: &'a Report,
    run: Option<&Run>,
    threads: &'a [BruhThread],
) -> Sorted<'a> {
    let open: Vec<&BruhThread> = threads.iter().filter(|t| !t.resolved).collect();
    let by_id: HashMap<&str, &Finding> = rep
        .findings
        .iter()
        .filter(|f| !f.id.is_empty())
        .map(|f| (f.id.as_str(), f))
        .collect();
    let findings: Vec<&Finding> = rep.findings.iter().filter(|f| f.open()).collect();
    let dismissed = |f: &Finding| matches!(f.status.as_str(), "refuted" | "preexisting");
    let not_refuted: Vec<&Finding> = rep
        .findings
        .iter()
        .filter(|f| !dismissed(resolves_to(f, &by_id)))
        .collect();
    let preexisting: Vec<&Finding> = rep
        .findings
        .iter()
        .filter(|f| resolves_to(f, &by_id).status == "preexisting")
        .collect();
    let refuted: Vec<&Finding> = rep
        .findings
        .iter()
        .filter(|f| resolves_to(f, &by_id).status == "refuted")
        .collect();
    let mut s = Sorted::default();
    for t in &open {
        if t.replied {
            s.replied.push(t);
        } else if not_refuted.iter().any(|f| reports(f, t)) {
            s.still_open.push(t);
        } else if refuted.iter().any(|f| reports(f, t)) && rechecked(t, run, rep) {
            s.refuted.push(t);
        } else if preexisting.iter().any(|f| reports(f, t)) && rechecked(t, run, rep) {
            s.preexisting.push(t);
        } else if rechecked(t, run, rep) {
            s.fixed.push(t);
        } else {
            s.unchecked.push(t);
        }
    }
    s.new = findings
        .into_iter()
        .filter(|f| {
            !open.iter().any(|t| {
                reports(f, t)
                    || (!f.id.is_empty()
                        && rep.findings.iter().any(|d| {
                            d.status == "duplicate"
                                && resolves_to(d, &by_id).id == f.id
                                && reports(d, t)
                        }))
            })
        })
        .collect();
    s
}

/// What the summary shows when a run ends.
pub(crate) struct Ending<'a> {
    /// After "bruh code review: ": the verdict, or what happened.
    pub heading: String,
    pub head: &'a str,
    pub report: Option<&'a Report>,
    /// bruh's open threads now.
    pub open: Vec<&'a BruhThread>,
    /// Findings with no thread: not on a changed line.
    pub outside: Vec<&'a Finding>,
    /// Paragraphs after the first line.
    pub notes: Vec<String>,
    pub history: Vec<String>,
}

pub(crate) fn render_summary(e: &Ending) -> String {
    let mut b = format!("### bruh code review: {}\n\n", e.heading);
    let open = e.open.len() + e.outside.len();
    b += &format!("`{}` · {open} open findings", short(e.head));
    if let Some(rep) = e.report {
        b += &format!(
            " · blocking severity: {}{}",
            rep.blocking,
            crate::report::lens_blocking_note(&rep.lens_blocking)
        );
    }
    b += "\n\n";
    for n in &e.notes {
        b += &format!("{n}\n\n");
    }
    if let Some(rep) = e.report {
        if let Some(spend) = &rep.spend {
            b += &format!("Spend: {spend}\n\n");
        }
        for w in &rep.warnings {
            b += &format!("**Configuration:** {w}\n\n");
        }
        if !rep.verified {
            b += "Findings are not verified yet.\n\n";
        }
        if !rep.reasons.is_empty() {
            b += "Blocking:\n";
            for r in &rep.reasons {
                let concise =
                    if let Some(lens) = rep.lenses.iter().find(|l| {
                        !l.error.is_empty() && *r == format!("lens {}: {}", l.name, l.error)
                    }) {
                        format!("lens {}: **failed** (details below)", one_line(&lens.name))
                    } else if !rep.verifier_error.is_empty()
                        && *r == format!("verifier: {}", rep.verifier_error)
                    {
                        "verifier: **failed** (details below)".to_string()
                    } else {
                        r.clone()
                    };
                b += &format!("- {concise}\n");
            }
            b += "\n";
        }
    }
    if !e.open.is_empty() {
        b += "Open findings:\n\n";
        for t in &e.open {
            let title = if t.title.is_empty() {
                t.rule.clone()
            } else {
                t.title.clone()
            };
            let at = match t.line {
                Some(l) => format!("{}:{l}", t.path),
                None => t.path.clone(),
            };
            let sev = if t.severity.is_empty() {
                String::new()
            } else {
                format!("{} ", badge(&t.severity))
            };
            b += &format!(
                "- {sev}{title} · `{}` · `{at}` · [thread]({})",
                t.rule, t.url
            );
            if t.replied {
                b += " · in conversation";
            }
            b += "\n";
        }
        b += "\n";
    }
    if !e.outside.is_empty() {
        b += "Findings not on a changed line:\n\n";
        for f in &e.outside {
            b += &format!(
                "#### {} {} · `{}`\n\n{}\n\n",
                badge(&f.severity),
                f.title,
                f.location(),
                finding_text(f, false)
            );
        }
    }
    if let Some(rep) = e.report {
        b += "<details><summary>Lenses</summary>\n\n| Lens | Reviewer | Files | Notes |\n|---|---|---|---|\n";
        for l in &rep.lenses {
            let mut note = if !l.error.is_empty() {
                "**failed**".to_string()
            } else if !l.skipped.is_empty() {
                format!("Not reviewed: {}. {}", l.skipped.join("; "), l.summary)
            } else {
                l.summary.clone()
            };
            if l.error.is_empty()
                && let Some(carried) = carried_note(l)
            {
                note = format!("{carried} {note}");
            }
            b += &format!(
                "| {} | {} | {} | {} |\n",
                l.name,
                l.reviewer,
                l.scope,
                one_line(&note)
            );
        }
        b += "\n</details>\n\n";
        if rep.lenses.iter().any(|l| !l.error.is_empty()) || !rep.verifier_error.is_empty() {
            b += "Execution errors:\n\n";
            for l in &rep.lenses {
                if !l.error.is_empty() {
                    b += &markdown_details(
                        &format!("Failed reviewer: {}", l.name),
                        &fenced_text(&l.error),
                    );
                    b += "\n\n";
                }
            }
            if !rep.verifier_error.is_empty() {
                b += &markdown_details("Failed verifier", &fenced_text(&rep.verifier_error));
                b += "\n\n";
            }
        }
        for (title, status) in [
            ("Refuted", "refuted"),
            ("Already on the base", "preexisting"),
        ] {
            let listed: Vec<&Finding> =
                rep.findings.iter().filter(|f| f.status == status).collect();
            if listed.is_empty() {
                continue;
            }
            b += &format!("<details><summary>{title} ({})</summary>\n\n", listed.len());
            for f in listed {
                b += &format!(
                    "- {} [{}] {} at `{}`: {}\n",
                    f.id,
                    f.severity,
                    f.title,
                    f.location(),
                    one_line(&f.verification)
                );
            }
            b += "\n</details>\n\n";
        }
    }
    b += &history_section(&e.history);
    b += SUMMARY_MARKER;
    neutralize(&b)
}

pub(crate) fn history_section(lines: &[String]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    format!("History:\n\n{}\n\n", lines.join("\n"))
}

/// What to post, and where.
#[derive(Clone, Debug, Default)]
pub struct PostOptions {
    pub report: PathBuf,
    /// owner/name; else the report's, CI's (`GITHUB_REPOSITORY`) or the origin remote's.
    pub repo: Option<String>,
    /// The repository whose origin remote names it; the current directory's when `None`.
    pub repo_root: Option<PathBuf>,
    /// Post even if the PR head moved past the reviewed commit: the summary and the status
    /// of the reviewed commit only, since its lines no longer match the PR's diff.
    pub allow_stale: bool,
    /// Write what would be posted to the output; change nothing on GitHub.
    pub dry_run: bool,
    /// GitHub's address and token; [`GitHub::from_env`] when `None`.
    pub github: Option<GitHub>,
    /// GitLab's address and token; [`crate::GitLab::resolve`] when `None`.
    pub gitlab: Option<crate::GitLab>,
    /// The review's token accounting, for the summary while posting.
    pub usage: Option<Usage>,
    /// How long another run's summary holds this one off.
    pub hold: Hold,
}

/// What [`post`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostOutcome {
    /// The review of new inline findings, when there were any (or the one already posted).
    pub review_url: Option<String>,
    /// The summary comment; `None` for a dry run.
    pub summary_url: Option<String>,
}

/// Where a post goes and what it posts.
struct Target<'a> {
    g: Client,
    repo: String,
    pr: i64,
    rep: &'a Report,
    run: Option<Run>,
    run_id: String,
    dir: PathBuf,
    digest: String,
}

/// Posts `report.json` to its PR: the summary, the `bruh/review` status and, when there are
/// new inline findings, one review of them; fixed threads are resolved. Progress lines go to
/// `out` as they happen. A PR head that moved past the reviewed commit is refused with an
/// error that [`Error::is_stale`], having posted nothing.
pub async fn post(opts: &PostOptions, out: &mut String) -> Result<PostOutcome> {
    let data = read_file(&opts.report)?;
    let rep: Report = serde_json::from_slice(&data)
        .map_err(|e| Error::from(format!("{}: {e}", opts.report.display())))?;
    if rep.target.kind != "pr" {
        return Err(Error::from(format!(
            "only a PR review can be posted; this report reviews {}",
            rep.target.describe()
        )));
    }
    let digest = hex(&Sha256::digest(&data))[..16].to_string();
    let dir = opts
        .report
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let run: Option<Run> = read_json(&dir.join("run.json")).ok();
    let run_id = run
        .as_ref()
        .map(|r| r.id.clone())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| format!("report-{digest}"));
    let is_gl = opts.gitlab.is_some()
        || (opts.github.is_none()
            && crate::gitlab::is_gitlab_repo_or_remote(
                opts.repo.as_deref().or(Some(rep.target.repo.as_str())),
                opts.repo_root.as_deref(),
            ));
    if is_gl {
        return post_gitlab(opts, &rep, run, &run_id, &dir, &digest, out).await;
    }
    let repo = repo_for(
        opts.repo.as_deref(),
        &rep,
        env_repository(opts.github.as_ref()).as_deref(),
        opts.repo_root.as_deref(),
    )?;
    let t = Target {
        g: github(opts.github.as_ref())?,
        repo,
        pr: rep.target.pr,
        rep: &rep,
        run,
        run_id,
        dir,
        digest,
    };
    let data = match read_pull_request(&t.g, &t.repo, t.pr, Want::ALL).await {
        Ok(data) => data,
        // A run that holds the summary releases it, as for any later failure.
        Err(e) => {
            if !opts.dry_run && status_file(&t.dir).is_some_and(|st| !st.done) {
                ended_badly(
                    &t.g,
                    &t.repo,
                    t.pr,
                    &t.run_id,
                    &rep.target.head,
                    &t.dir,
                    &e.to_string(),
                    out,
                )
                .await;
            }
            return Err(e);
        }
    };
    let head = data.head.clone();
    let current = head == rep.target.head;
    if !current && !opts.allow_stale {
        let why = format!(
            "stale: the PR head is {head}, but the review is of {}; if that is a local commit, push it and post again; otherwise review again, or pass --allow-stale",
            rep.target.head
        );
        if !opts.dry_run {
            release_stale(&t, data, out).await;
        }
        return Err(Error::stale(why));
    }
    if opts.dry_run {
        return dry_run(&t, opts, current, data, out).await;
    }
    match post_run(&t, opts, current, data, out).await {
        Ok(o) => Ok(o),
        Err(e) => {
            ended_badly(
                &t.g,
                &t.repo,
                t.pr,
                &t.run_id,
                &rep.target.head,
                &t.dir,
                &e.to_string(),
                out,
            )
            .await;
            Err(e)
        }
    }
}

/// A finished run's status file, if it has one: the summary it holds.
fn status_file(dir: &Path) -> Option<StatusFile> {
    read_json(&dir.join("status.json")).ok()
}

async fn post_run(
    t: &Target<'_>,
    opts: &PostOptions,
    current: bool,
    data: PullRequest,
    out: &mut String,
) -> Result<PostOutcome> {
    let rep = t.rep;
    let (g, repo, pr) = (&t.g, t.repo.as_str(), t.pr);
    // Serialize with other runs on this PR: wait out another run's live checklist, then
    // hold the summary (creating it, so the review can link it).
    let data = await_summary(
        g,
        repo,
        pr,
        &t.run_id,
        opts.hold,
        Want::ALL,
        Some(data),
        out,
    )
    .await?;
    let summary = summary_of(&data.comments).cloned();
    let mut lines = summary
        .as_ref()
        .map(|c| history(&c.body))
        .unwrap_or_default();
    let live = match &t.run {
        Some(run) => live_body(&t.dir, run, opts.usage, &lines, "posting"),
        None => posting_body(&rep.target.head, &t.run_id, &lines),
    };
    let node = summary.as_ref().map(|c| c.node_id.as_str());
    let held = put_summary(g, &data.id, node, &live).await?;
    let summary_url = held.html_url.clone();
    let pending = data.reviews.iter().any(|r| r.state == "PENDING");
    let threads = bruh_threads(data.threads);
    delete_duplicates(g, &data.comments, &held.node_id, out).await;

    let sorted = sort_findings(rep, t.run.as_ref(), &threads);
    if t.run.as_ref().is_none_or(|r| r.threads.is_none()) {
        *out += "note: this run was not planned for posting, so no open thread was re-checked or resolved\n";
    }
    let marker = review_marker(&rep.target.head, &t.digest);
    let already = data.reviews.iter().find(|r| r.body.contains(&marker));
    let mut files = HashMap::new();
    if current && already.is_none() && !sorted.new.is_empty() {
        let root = opts.repo_root.as_deref();
        files =
            commentable_lines(g, repo, pr, root, &data.base, &rep.target.head, &sorted.new).await?;
    }
    let mut inline: Vec<ReviewComment> = Vec::new();
    let mut outside: Vec<&Finding> = Vec::new();
    for f in &sorted.new {
        match inline_comment(f, &files) {
            Some(c) => inline.push(c),
            None => outside.push(f),
        }
    }
    let mut review_url = already.map(|r| r.url.clone());
    let mut posted = 0;
    if let Some(r) = already {
        *out += &format!("already posted: {}\n", r.url);
    } else if !inline.is_empty() {
        let req = build_review(rep, &t.digest, &summary_url, inline);
        match add_review(g, &data.id, &req).await {
            Ok(url) => {
                *out += &format!("posted: {url}\n");
                posted = req.comments.len();
                review_url = Some(url);
            }
            // GitHub rejected an inline position: the new findings go in the summary.
            Err(e) if e.is_unprocessable() => {
                *out += &format!(
                    "warning: GitHub rejected the inline comments, so the summary lists them: {}\n",
                    Error::from(e)
                );
                for f in &sorted.new {
                    if !outside.contains(f) {
                        outside.push(f);
                    }
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    let mut resolved = 0;
    if current {
        let head = short(&rep.target.head);
        let base = short(&rep.target.base);
        for (threads, reply) in [
            (&sorted.fixed, format!("Fixed in {head}.")),
            (
                &sorted.refuted,
                format!("Not a defect: the verifier refuted it on {head}."),
            ),
            (
                &sorted.preexisting,
                format!(
                    "Not introduced by this change: the verifier found it already on the base {base}."
                ),
            ),
        ] {
            resolved += resolve_fixed(g, threads, &reply, pending, out).await?;
        }
    }
    let still = sorted.still_open.len()
        + sorted.replied.len()
        + sorted.unchecked.len()
        + (sorted.fixed.len() + sorted.refuted.len() + sorted.preexisting.len() - resolved);
    if !sorted.replied.is_empty() {
        *out += &format!(
            "left {} bruh threads with a reply alone\n",
            sorted.replied.len()
        );
    }
    let after = if posted > 0 || resolved > 0 {
        list_threads(g, repo, pr).await?
    } else {
        threads.clone()
    };
    let what = format!(
        "{} · {posted} new, {resolved} fixed, {still} still open",
        rep.verdict
    );
    lines = with_history(
        lines,
        &t.run_id,
        history_line(&t.run_id, &now_when(), &rep.target.head, &what),
    );
    let mut notes = Vec::new();
    if !current {
        notes.push(format!(
            "This review is of `{}`; the PR has moved on, so nothing was posted inline.",
            short(&rep.target.head)
        ));
    }
    let body = render_summary(&Ending {
        heading: rep.verdict.clone(),
        head: &rep.target.head,
        report: Some(rep),
        open: after.iter().filter(|t| !t.resolved).collect(),
        outside,
        notes,
        history: lines,
    });
    let done = finish_summary(t, &data.id, &held.node_id, &body).await?;
    let (state, description) = verdict_status(rep);
    set_status(
        g,
        repo,
        &rep.target.head,
        state,
        &description,
        &done.html_url,
        out,
    )
    .await?;
    *out += &format!("summary: {}\n", done.html_url);
    Ok(PostOutcome {
        review_url,
        summary_url: Some(done.html_url),
    })
}

/// Writes the final summary and marks the run's status file done, so no later progress
/// update overwrites it.
async fn finish_summary(t: &Target<'_>, subject: &str, node: &str, body: &str) -> Result<Comment> {
    let _lock = if t.dir.join("status.json").exists() {
        Some(crate::status::lock(&t.dir).await?)
    } else {
        None
    };
    let done = put_summary(&t.g, subject, Some(node), body).await?;
    if let Some(mut st) = status_file(&t.dir) {
        st.comment_id = done.id;
        st.node_id = done.node_id.clone();
        st.url = done.html_url.clone();
        st.done = true;
        write_json(&t.dir.join("status.json"), &st)?;
    }
    Ok(done)
}

/// Posts a review with its inline comments and returns its URL.
async fn add_review(g: &Client, subject: &str, req: &ReviewRequest) -> Result<String, CallError> {
    let threads: Vec<Value> = req
        .comments
        .iter()
        .map(|c| {
            let mut t = json!({"path": c.path, "line": c.line, "side": c.side, "body": c.body});
            if c.start_line > 0 {
                t["startLine"] = json!(c.start_line);
                t["startSide"] = json!(c.start_side);
            }
            t
        })
        .collect();
    let input = json!({"pullRequestId": subject, "commitOID": req.commit_id, "event": req.event,
        "body": req.body, "threads": threads});
    let d: AddedReview = g
        .graphql(ADD_REVIEW_MUTATION, json!({"input": input}))
        .await?;
    let url = d.add_pull_request_review.pull_request_review.url;
    if url.is_empty() {
        return Err(CallError::Other("GitHub posted no review".into()));
    }
    Ok(url)
}

/// GitHub adds a reply to the viewer's unsubmitted review, where nobody sees it, so a thread
/// that still needs one is left open while there is such a review.
fn held_back(t: &BruhThread, pending: bool) -> bool {
    pending && !t.fixed_reply && t.can_reply
}

/// Replies `reply` in each thread and resolves it, both in one request; returns how many
/// were resolved. The two succeed or fail on their own: a failed reply is reported even when
/// the thread closed, and only an unresolved thread is left for the next run. Only a rate
/// limit is fatal.
async fn resolve_fixed(
    g: &Client,
    fixed: &[&BruhThread],
    reply: &str,
    pending: bool,
    out: &mut String,
) -> Result<usize> {
    let mut resolved = 0;
    for t in fixed {
        if !t.can_resolve {
            *out += &format!("warning: this token may not resolve thread {}\n", t.id);
            continue;
        }
        if held_back(t, pending) {
            *out += &format!(
                "warning: you have a pending review on this PR, so thread {} stays open: submit or discard it\n",
                t.id
            );
            continue;
        }
        let replies = !t.fixed_reply && t.can_reply;
        let body = format!("{reply}\n\n{FIXED_MARKER}");
        let vars = json!({"id": t.id, "body": body, "reply": replies});
        let answer = match g
            .graphql_answer::<FinishedThread>(FINISH_THREAD_MUTATION, vars)
            .await
        {
            Ok(answer) => answer,
            Err(e) if e.is_limited() => return Err(e.into()),
            Err(e) => {
                *out += &format!(
                    "warning: could not resolve thread {}: {}\n",
                    t.id,
                    Error::from(e)
                );
                continue;
            }
        };
        let why: Vec<&str> = answer.errors.iter().map(|e| e.message.as_str()).collect();
        let why = why.join("; ");
        let data = answer.data.unwrap_or_default();
        let sent = data
            .add_pull_request_review_thread_reply
            .and_then(|r| r.comment)
            .is_some_and(|c| c.state == "SUBMITTED");
        if replies && !sent {
            *out += &format!("warning: could not reply in thread {}: {why}\n", t.id);
        }
        if data
            .resolve_review_thread
            .is_some_and(|r| r.thread.is_resolved)
        {
            resolved += 1;
        } else {
            *out += &format!("warning: could not resolve thread {}: {why}\n", t.id);
        }
    }
    if resolved > 0 {
        *out += &format!("resolved {resolved} bruh threads: {reply}\n");
    }
    Ok(resolved)
}

/// The summary while a bare report (no run directory) is posted.
fn posting_body(head: &str, run: &str, history: &[String]) -> String {
    format!(
        "### bruh code review: posting\n\n`{}` · posting the review\n\n{}{}\n{SUMMARY_MARKER}",
        short(head),
        history_section(history),
        live_marker(run)
    )
}

/// Deletes bruh summaries other than `keep`, the oldest: duplicates two runs made racing to
/// create it. Failures are reported, not fatal.
async fn delete_duplicates(g: &Client, comments: &[IssueComment], keep: &str, out: &mut String) {
    for c in comments
        .iter()
        .filter(|c| c.node_id != keep && is_summary(&c.body))
    {
        let vars = json!({"id": c.node_id});
        match g.graphql::<Value>(DELETE_COMMENT_MUTATION, vars).await {
            Ok(_) => *out += &format!("deleted duplicate summary {}\n", c.html_url),
            Err(e) => {
                *out += &format!(
                    "warning: could not delete duplicate summary {}: {}\n",
                    c.id,
                    Error::from(e)
                )
            }
        }
    }
}

/// An issue comment as REST answers it: failure cleanup only.
#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub(crate) struct RestComment {
    #[serde(deserialize_with = "nullable")]
    pub id: i64,
    #[serde(deserialize_with = "nullable")]
    pub body: String,
    #[serde(deserialize_with = "nullable")]
    pub html_url: String,
}

fn held_by(body: &str, run: &str) -> bool {
    holder(body).is_some_and(|(r, _)| r == run)
}

/// The summary of a failed run; `threads` is `None` when they could not be listed.
fn failed_summary(
    old: &str,
    run: &str,
    head: &str,
    error: &str,
    threads: Option<&[BruhThread]>,
) -> String {
    let lines = with_history(
        history(old),
        run,
        history_line(run, &now_when(), head, "failed"),
    );
    let mut notes = vec![format!("The review failed: {}", one_line(error))];
    if threads.is_none() {
        notes.push("The open threads could not be listed.".into());
    }
    render_summary(&Ending {
        heading: "failed".into(),
        head,
        report: None,
        open: threads
            .unwrap_or_default()
            .iter()
            .filter(|t| !t.resolved)
            .collect(),
        outside: Vec::new(),
        notes,
        history: lines,
    })
}

/// Writes the failure into the summary `run` holds; its URL, or `None` when not ours.
async fn release_failed(
    g: &Client,
    repo: &str,
    pr: i64,
    run: &str,
    head: &str,
    error: &str,
) -> Result<Option<String>> {
    let data = read_pull_request(g, repo, pr, Want::COMMENTS).await?;
    let Some(summary) = summary_of(&data.comments).filter(|c| held_by(&c.body, run)) else {
        return Ok(None);
    };
    let threads = list_threads(g, repo, pr).await.ok();
    let body = failed_summary(&summary.body, run, head, error, threads.as_deref());
    let done = put_summary(g, &data.id, Some(&summary.node_id), &body).await?;
    Ok(Some(done.html_url))
}

/// Rewrites the summary `run` holds through REST, which has its own quota, for when GraphQL
/// does not answer; its URL, or `None` when not ours.
async fn edit_held_over_rest(
    g: &Client,
    repo: &str,
    pr: i64,
    run: &str,
    body: impl FnOnce(&str) -> String,
) -> Result<Option<String>> {
    let comments: Vec<RestComment> = g
        .get_all(&format!("/repos/{repo}/issues/{pr}/comments?per_page=100"))
        .await?;
    let summary = comments
        .iter()
        .filter(|c| is_summary(&c.body))
        .min_by_key(|c| c.id)
        .filter(|c| held_by(&c.body, run));
    let Some(summary) = summary else {
        return Ok(None);
    };
    let body = json!({"body": body(&summary.body)});
    let path = format!("/repos/{repo}/issues/comments/{}", summary.id);
    let done: RestComment = g.json(Method::PATCH, &path, Some(&body)).await?;
    Ok(Some(done.html_url))
}

/// Marks the run's status file done, so no later progress update overwrites the outcome.
fn mark_done(dir: &Path) -> Result<()> {
    if let Some(mut st) = status_file(dir) {
        st.done = true;
        write_json(&dir.join("status.json"), &st)?;
    }
    Ok(())
}

/// A run that failed after it took the summary: the status is `error`, the summary says
/// what failed and lists the open threads, and the hold is released. Best effort.
#[allow(clippy::too_many_arguments)]
async fn ended_badly(
    g: &Client,
    repo: &str,
    pr: i64,
    run: &str,
    head: &str,
    dir: &Path,
    error: &str,
    out: &mut String,
) {
    let result: Result<()> = async {
        let released = match release_failed(g, repo, pr, run, head, error).await {
            Ok(url) => url,
            // A spent GraphQL quota must not strand the hold.
            Err(_) => {
                let body = |old: &str| failed_summary(old, run, head, error, None);
                edit_held_over_rest(g, repo, pr, run, body).await?
            }
        };
        let Some(url) = released else {
            return Ok(()); // not ours: nothing to release
        };
        mark_done(dir)?;
        set_status(g, repo, head, "error", "review failed", &url, out).await
    }
    .await;
    if let Err(e) = result {
        *out += &format!("warning: could not report the failure on the PR: {e}\n");
    }
}

/// A run refused as stale releases the summary it holds: the summary says the review was
/// not posted. No review, no thread change, no status.
async fn release_stale(t: &Target<'_>, data: PullRequest, out: &mut String) {
    let head = &t.rep.target.head;
    let result: Result<()> = async {
        let Some(summary) = summary_of(&data.comments).filter(|c| held_by(&c.body, &t.run_id))
        else {
            return Ok(());
        };
        let threads = bruh_threads(data.threads);
        let not_posted = |old: &str| {
            let lines = with_history(
                history(old),
                &t.run_id,
                history_line(&t.run_id, &now_when(), head, "not posted: the PR moved on"),
            );
            render_summary(&Ending {
                heading: "not posted".into(),
                head,
                report: None,
                open: threads.iter().filter(|t| !t.resolved).collect(),
                outside: Vec::new(),
                notes: vec![format!(
                    "The review of `{}` was not posted: the PR head is now `{}`.",
                    short(head),
                    short(&data.head)
                )],
                history: lines,
            })
        };
        let body = not_posted(&summary.body);
        let Err(e) = finish_summary(t, &data.id, &summary.node_id, &body).await else {
            return Ok(());
        };
        match edit_held_over_rest(&t.g, &t.repo, t.pr, &t.run_id, not_posted).await? {
            Some(_) => mark_done(&t.dir),
            None => Err(e),
        }
    }
    .await;
    if let Err(e) = result {
        *out += &format!("warning: could not release the summary: {e}\n");
    }
}

/// What a post would do, as JSON on `out`; nothing changes on GitHub.
async fn dry_run(
    t: &Target<'_>,
    opts: &PostOptions,
    current: bool,
    data: PullRequest,
    out: &mut String,
) -> Result<PostOutcome> {
    let (g, repo, pr) = (&t.g, t.repo.as_str(), t.pr);
    let rep = t.rep;
    let marker = review_marker(&rep.target.head, &t.digest);
    let already = data.reviews.iter().find(|r| r.body.contains(&marker));
    if let Some(r) = already {
        *out += &format!("already posted: {}\n", r.url);
    }
    let pending = data.reviews.iter().any(|r| r.state == "PENDING");
    let threads = bruh_threads(data.threads);
    let sorted = sort_findings(rep, t.run.as_ref(), &threads);
    let mut files = HashMap::new();
    if current && already.is_none() && !sorted.new.is_empty() {
        let root = opts.repo_root.as_deref();
        files =
            commentable_lines(g, repo, pr, root, &data.base, &rep.target.head, &sorted.new).await?;
    }
    let inline: Vec<ReviewComment> = sorted
        .new
        .iter()
        .filter_map(|f| inline_comment(f, &files))
        .collect();
    let review = (!inline.is_empty()).then(|| build_review(rep, &t.digest, "<summary>", inline));
    let ids = |v: &[&BruhThread]| v.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
    let resolves = |v: &[&BruhThread]| {
        v.iter()
            .filter(|t| current && !held_back(t, pending))
            .map(|t| t.id.clone())
            .collect::<Vec<_>>()
    };
    let mut still_open = ids(&sorted.still_open);
    still_open.extend(
        [&sorted.fixed, &sorted.refuted, &sorted.preexisting]
            .into_iter()
            .flatten()
            .filter(|t| current && held_back(t, pending))
            .map(|t| t.id.clone()),
    );
    let plan = json!({
        "review": review,
        "resolve": resolves(&sorted.fixed),
        "resolve_refuted": resolves(&sorted.refuted),
        "resolve_preexisting": resolves(&sorted.preexisting),
        "still_open": still_open,
        "replied": ids(&sorted.replied),
        "unchecked": ids(&sorted.unchecked),
    });
    *out += &String::from_utf8_lossy(&to_vec_indent(&plan));
    Ok(PostOutcome::default())
}

/// Marks a failed run on its PR (see [`post`]): `error` status, the summary says what
/// failed. Does nothing for a run that never took the summary.
pub async fn fail(opts: &crate::StatusOptions, error: &str, out: &mut String) -> Result<()> {
    let run: Run = read_json(&opts.run_dir.join("run.json"))?;
    let Some(st) = status_file(&opts.run_dir) else {
        return Ok(());
    };
    if st.done {
        return Ok(());
    }
    let rep = Report {
        target: run.target.clone(),
        ..Report::default()
    };
    let is_gl = opts.gitlab.is_some()
        || (opts.github.is_none()
            && crate::gitlab::is_gitlab_repo_or_remote(
                opts.repo.as_deref().or(Some(run.target.repo.as_str())),
                opts.repo_root.as_deref(),
            ));
    if is_gl {
        let loc = crate::gitlab::locator_for(
            opts.repo.as_deref(),
            Some(run.target.repo.as_str()),
            opts.gitlab.as_ref(),
            opts.repo_root.as_deref(),
        )?;
        let g = crate::gitlab::gitlab_client(opts.gitlab.as_ref(), &loc)?;
        ended_badly_gitlab(
            &g,
            &loc.project,
            run.target.pr,
            &run.id,
            &run.target.head,
            &opts.run_dir,
            error,
            out,
        )
        .await;
        return Ok(());
    }
    let repo = repo_for(
        opts.repo.as_deref(),
        &rep,
        env_repository(opts.github.as_ref()).as_deref(),
        opts.repo_root.as_deref(),
    )?;
    let g = github(opts.github.as_ref())?;
    ended_badly(
        &g,
        &repo,
        run.target.pr,
        &run.id,
        &run.target.head,
        &opts.run_dir,
        error,
        out,
    )
    .await;
    Ok(())
}

pub(crate) async fn await_summary_gitlab(
    g: &crate::gitlab::GitLabClient,
    project: &str,
    mr: i64,
    web_url: &str,
    run: &str,
    hold: Hold,
    out: &mut String,
) -> Result<Vec<IssueComment>> {
    let mut waited = false;
    loop {
        let comments = crate::gitlab::list_mr_comments(g, project, mr, web_url).await?;
        let held = summary_of(&comments)
            .and_then(|c| holder(&c.body))
            .filter(|(other, since)| {
                other != run && gofmt::now().0 - since < hold.limit.as_secs() as i64
            });
        let Some((other, _)) = held else {
            return Ok(comments);
        };
        if !waited {
            *out += &format!("waiting for run {other}, which holds the summary\n");
            waited = true;
        }
        tokio::time::sleep(hold.poll.min(GITLAB_POLL)).await;
    }
}

async fn finish_summary_gitlab(
    g: &crate::gitlab::GitLabClient,
    project: &str,
    mr: i64,
    web_url: &str,
    dir: &Path,
    id: i64,
    body: &str,
) -> Result<Comment> {
    let _lock = if dir.join("status.json").exists() {
        Some(crate::status::lock(dir).await?)
    } else {
        None
    };
    let done = crate::gitlab::put_mr_summary(g, project, mr, id, body, web_url).await?;
    if let Some(mut st) = status_file(dir) {
        st.comment_id = done.id;
        st.url = done.html_url.clone();
        st.done = true;
        write_json(&dir.join("status.json"), &st)?;
    }
    Ok(done)
}

async fn delete_duplicates_gitlab(
    g: &crate::gitlab::GitLabClient,
    project: &str,
    mr: i64,
    comments: &[IssueComment],
    keep: i64,
    out: &mut String,
) {
    for c in comments
        .iter()
        .filter(|c| c.id != keep && is_summary(&c.body))
    {
        match crate::gitlab::delete_mr_note(g, project, mr, c.id).await {
            Ok(_) => *out += &format!("deleted duplicate summary {}\n", c.html_url),
            Err(e) => {
                *out += &format!(
                    "warning: could not delete duplicate summary {}: {e}\n",
                    c.id
                )
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn ended_badly_gitlab(
    g: &crate::gitlab::GitLabClient,
    project: &str,
    mr: i64,
    run: &str,
    head: &str,
    dir: &Path,
    error: &str,
    out: &mut String,
) {
    let result: Result<()> = async {
        let mr_info = crate::gitlab::get_mr(g, project, mr)
            .await
            .unwrap_or_default();
        let comments = crate::gitlab::list_mr_comments(g, project, mr, &mr_info.web_url).await?;
        let Some(summary) =
            summary_of(&comments).filter(|c| holder(&c.body).is_some_and(|(r, _)| r == run))
        else {
            return Ok(());
        };
        let threads = crate::gitlab::list_mr_threads(g, project, mr, &mr_info.web_url)
            .await
            .unwrap_or_default();
        let lines = with_history(
            history(&summary.body),
            run,
            history_line(run, &now_when(), head, "failed"),
        );
        let body = render_summary(&Ending {
            heading: "failed".into(),
            head,
            report: None,
            open: threads.iter().filter(|t| !t.resolved).collect(),
            outside: Vec::new(),
            notes: vec![format!("The review failed: {}", one_line(error))],
            history: lines,
        });
        let done =
            crate::gitlab::put_mr_summary(g, project, mr, summary.id, &body, &mr_info.web_url)
                .await?;
        if let Some(mut st) = status_file(dir) {
            st.done = true;
            write_json(&dir.join("status.json"), &st)?;
        }
        crate::gitlab::set_mr_status(g, project, head, "error", "review failed", &done.html_url)
            .await
    }
    .await;
    if let Err(e) = result {
        *out += &format!("warning: could not report the failure on the MR: {e}\n");
    }
}

#[allow(clippy::too_many_arguments)]
async fn release_stale_gitlab(
    g: &crate::gitlab::GitLabClient,
    project: &str,
    mr: i64,
    web_url: &str,
    run_id: &str,
    head: &str,
    now_head: &str,
    dir: &Path,
    out: &mut String,
) {
    let result: Result<()> = async {
        let comments = crate::gitlab::list_mr_comments(g, project, mr, web_url).await?;
        let Some(summary) =
            summary_of(&comments).filter(|c| holder(&c.body).is_some_and(|(r, _)| r == run_id))
        else {
            return Ok(());
        };
        let threads = crate::gitlab::list_mr_threads(g, project, mr, web_url)
            .await
            .unwrap_or_default();
        let lines = with_history(
            history(&summary.body),
            run_id,
            history_line(run_id, &now_when(), head, "not posted: the PR moved on"),
        );
        let body = render_summary(&Ending {
            heading: "not posted".into(),
            head,
            report: None,
            open: threads.iter().filter(|t| !t.resolved).collect(),
            outside: Vec::new(),
            notes: vec![format!(
                "The review of `{}` was not posted: the PR head is now `{}`.",
                short(head),
                short(now_head)
            )],
            history: lines,
        });
        finish_summary_gitlab(g, project, mr, web_url, dir, summary.id, &body)
            .await
            .map(|_| ())
    }
    .await;
    if let Err(e) = result {
        *out += &format!("warning: could not release the summary: {e}\n");
    }
}

async fn post_gitlab(
    opts: &PostOptions,
    rep: &Report,
    run: Option<Run>,
    run_id: &str,
    dir: &Path,
    digest: &str,
    out: &mut String,
) -> Result<PostOutcome> {
    let loc = crate::gitlab::locator_for(
        opts.repo.as_deref(),
        Some(rep.target.repo.as_str()),
        opts.gitlab.as_ref(),
        opts.repo_root.as_deref(),
    )?;
    let g = crate::gitlab::gitlab_client(opts.gitlab.as_ref(), &loc)?;
    let project = &loc.project;
    let mr_iid = rep.target.pr;
    let mr = crate::gitlab::get_mr(&g, project, mr_iid).await?;
    let head = mr.head_sha().to_string();
    let current = head == rep.target.head;
    if !current && !opts.allow_stale {
        let why = format!(
            "stale: the PR head is {head}, but the review is of {}; if that is a local commit, push it and post again; otherwise review again, or pass --allow-stale",
            rep.target.head
        );
        if !opts.dry_run {
            release_stale_gitlab(
                &g,
                project,
                mr_iid,
                &mr.web_url,
                run_id,
                &rep.target.head,
                &head,
                dir,
                out,
            )
            .await;
        }
        return Err(Error::stale(why));
    }
    if opts.dry_run {
        return dry_run_gitlab(
            &g,
            project,
            mr_iid,
            &mr,
            rep,
            run.as_ref(),
            digest,
            current,
            out,
        )
        .await;
    }
    let res = post_run_gitlab(
        &g,
        project,
        mr_iid,
        &mr,
        rep,
        run.as_ref(),
        run_id,
        dir,
        digest,
        opts,
        current,
        out,
    )
    .await;
    if let Err(e) = &res {
        ended_badly_gitlab(
            &g,
            project,
            mr_iid,
            run_id,
            &rep.target.head,
            dir,
            &e.to_string(),
            out,
        )
        .await;
    }
    res
}

#[allow(clippy::too_many_arguments)]
async fn post_run_gitlab(
    g: &crate::gitlab::GitLabClient,
    project: &str,
    mr_iid: i64,
    mr: &crate::gitlab::MergeRequest,
    rep: &Report,
    run: Option<&Run>,
    run_id: &str,
    dir: &Path,
    digest: &str,
    opts: &PostOptions,
    current: bool,
    out: &mut String,
) -> Result<PostOutcome> {
    let comments =
        await_summary_gitlab(g, project, mr_iid, &mr.web_url, run_id, opts.hold, out).await?;
    let summary = summary_of(&comments).cloned();
    let mut lines = summary
        .as_ref()
        .map(|c| history(&c.body))
        .unwrap_or_default();
    let live = match run {
        Some(r) => live_body(dir, r, opts.usage, &lines, "posting"),
        None => posting_body(&rep.target.head, run_id, &lines),
    };
    let held = crate::gitlab::put_mr_summary(
        g,
        project,
        mr_iid,
        summary.as_ref().map_or(0, |c| c.id),
        &live,
        &mr.web_url,
    )
    .await?;
    let summary_url = held.html_url.clone();
    let threads = crate::gitlab::list_mr_threads(g, project, mr_iid, &mr.web_url).await?;
    delete_duplicates_gitlab(g, project, mr_iid, &comments, held.id, out).await;

    let sorted = sort_findings(rep, run, &threads);
    if run.is_none_or(|r| r.threads.is_none()) {
        *out += "note: this run was not planned for posting, so no open thread was re-checked or resolved\n";
    }
    let already = crate::gitlab::find_already_posted_note(&comments, &rep.target.head, digest);
    let mut files = HashMap::new();
    if current && already.is_none() && !sorted.new.is_empty() {
        files = crate::gitlab::list_mr_diffs(g, project, mr_iid).await?;
    }
    let mut outside: Vec<&Finding> = Vec::new();
    let mut review_url = already.map(|r| r.html_url.clone());
    let mut posted = 0;
    if let Some(r) = already {
        *out += &format!("already posted: {}\n", r.html_url);
        for f in &sorted.new {
            let commentable = f
                .line
                .and_then(|l| files.get(&f.path).and_then(|m| m.lines.get(&l)))
                .is_some();
            if !commentable && !threads.iter().any(|t| !t.resolved && reports(f, t)) {
                outside.push(f);
            }
        }
    } else if current {
        for f in &sorted.new {
            match crate::gitlab::post_mr_finding_discussion(g, project, mr, f, &files, digest).await
            {
                Some(Ok(_url)) => {
                    posted += 1;
                }
                Some(Err(e)) => {
                    *out += &format!(
                        "warning: GitLab rejected inline comment on {}, listing in summary: {e}\n",
                        f.location()
                    );
                    outside.push(f);
                }
                None => outside.push(f),
            }
        }
        if posted > 0 {
            let url = crate::gitlab::post_mr_review_note(
                g,
                project,
                mr,
                rep,
                digest,
                &summary_url,
                posted,
            )
            .await?;
            *out += &format!("posted: {url}\n");
            review_url = Some(url);
        }
    } else {
        for f in &sorted.new {
            outside.push(f);
        }
    }

    let mut resolved = 0;
    if current {
        let head = short(&rep.target.head);
        resolved = crate::gitlab::resolve_mr_threads(
            g,
            project,
            mr_iid,
            &sorted.fixed,
            &format!("Fixed in {head}."),
            out,
        )
        .await;
        resolved += crate::gitlab::resolve_mr_threads(
            g,
            project,
            mr_iid,
            &sorted.refuted,
            &format!("Not a defect: the verifier refuted it on {head}."),
            out,
        )
        .await;
        let base = short(&rep.target.base);
        resolved += crate::gitlab::resolve_mr_threads(
            g,
            project,
            mr_iid,
            &sorted.preexisting,
            &format!(
                "Not introduced by this change: the verifier found it already on the base {base}."
            ),
            out,
        )
        .await;
    }
    let still = sorted.still_open.len()
        + sorted.replied.len()
        + sorted.unchecked.len()
        + (sorted.fixed.len() + sorted.refuted.len() + sorted.preexisting.len() - resolved);
    if !sorted.replied.is_empty() {
        *out += &format!(
            "left {} bruh threads with a reply alone\n",
            sorted.replied.len()
        );
    }
    let after = if posted > 0 || resolved > 0 {
        crate::gitlab::list_mr_threads(g, project, mr_iid, &mr.web_url).await?
    } else {
        threads.clone()
    };
    let what = format!(
        "{} · {posted} new, {resolved} fixed, {still} still open",
        rep.verdict
    );
    lines = with_history(
        lines,
        run_id,
        history_line(run_id, &now_when(), &rep.target.head, &what),
    );
    let mut notes = Vec::new();
    if !current {
        notes.push(format!(
            "This review is of `{}`; the PR has moved on, so nothing was posted inline.",
            short(&rep.target.head)
        ));
    }
    let body = render_summary(&Ending {
        heading: rep.verdict.clone(),
        head: &rep.target.head,
        report: Some(rep),
        open: after.iter().filter(|t| !t.resolved).collect(),
        outside,
        notes,
        history: lines,
    });
    let done = finish_summary_gitlab(g, project, mr_iid, &mr.web_url, dir, held.id, &body).await?;
    let (state, description) = verdict_status(rep);
    crate::gitlab::set_mr_status(
        g,
        project,
        &rep.target.head,
        state,
        &description,
        &done.html_url,
    )
    .await?;
    *out += &format!("summary: {}\n", done.html_url);
    Ok(PostOutcome {
        review_url,
        summary_url: Some(done.html_url),
    })
}

#[allow(clippy::too_many_arguments)]
async fn dry_run_gitlab(
    g: &crate::gitlab::GitLabClient,
    project: &str,
    mr_iid: i64,
    mr: &crate::gitlab::MergeRequest,
    rep: &Report,
    run: Option<&Run>,
    digest: &str,
    current: bool,
    out: &mut String,
) -> Result<PostOutcome> {
    let comments = crate::gitlab::list_mr_comments(g, project, mr_iid, &mr.web_url).await?;
    let already = crate::gitlab::find_already_posted_note(&comments, &rep.target.head, digest);
    if let Some(r) = already {
        *out += &format!("already posted: {}\n", r.html_url);
    }
    let threads = crate::gitlab::list_mr_threads(g, project, mr_iid, &mr.web_url).await?;
    let sorted = sort_findings(rep, run, &threads);
    let mut files = HashMap::new();
    if current && already.is_none() {
        let diffs = crate::gitlab::list_mr_diffs(g, project, mr_iid).await?;
        for (path, dm) in diffs {
            let mut hunks = HashMap::new();
            for &line in dm.lines.keys() {
                hunks.insert(line, 1);
            }
            files.insert(path, hunks);
        }
    }
    let inline: Vec<ReviewComment> = sorted
        .new
        .iter()
        .filter_map(|f| inline_comment(f, &files))
        .collect();
    let review = (!inline.is_empty()).then(|| build_review(rep, digest, "<summary>", inline));
    let ids = |v: &[&BruhThread]| v.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
    let plan = json!({
        "review": review,
        "resolve": if current { ids(&sorted.fixed) } else { Vec::new() },
        "resolve_refuted": if current { ids(&sorted.refuted) } else { Vec::new() },
        "resolve_preexisting": if current { ids(&sorted.preexisting) } else { Vec::new() },
        "still_open": ids(&sorted.still_open),
        "replied": ids(&sorted.replied),
        "unchecked": ids(&sorted.unchecked),
    });
    *out += &String::from_utf8_lossy(&to_vec_indent(&plan));
    Ok(PostOutcome::default())
}

/// The summary a decided report would get on a PR with no bruh threads.
#[cfg(test)]
pub(crate) fn report_summary(rep: &Report) -> String {
    render_summary(&Ending {
        heading: rep.verdict.clone(),
        head: &rep.target.head,
        report: Some(rep),
        open: Vec::new(),
        outside: rep.findings.iter().filter(|f| f.open()).collect(),
        notes: Vec::new(),
        history: Vec::new(),
    })
}
