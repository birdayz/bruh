//! The run directory's files: `run.json`, the reviewers' and the verifier's results, and
//! `report.json`. Field names, order and empty values are the Go tool's, so both read and
//! write the same files.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::gofmt;
use crate::json::{null_if_empty, nullable};
use crate::outcome::AgentResult;
use crate::spend::Spend;

/// Orders findings; the blocking threshold is one of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Nit,
    Low,
    Medium,
    High,
    Blocker,
}

pub(crate) const SEVERITY_NAMES: [&str; 5] = ["nit", "low", "medium", "high", "blocker"];

impl Severity {
    const ALL: [Severity; 5] = [
        Severity::Nit,
        Severity::Low,
        Severity::Medium,
        Severity::High,
        Severity::Blocker,
    ];

    pub fn name(self) -> &'static str {
        SEVERITY_NAMES[self as usize]
    }

    /// A severity name in any case, surrounding space ignored.
    pub fn parse(s: &str) -> Result<Severity, String> {
        for (i, n) in SEVERITY_NAMES.iter().enumerate() {
            if gofmt::equal_fold_ascii(s.trim(), n) {
                return Ok(Severity::ALL[i]);
            }
        }
        Err(format!(
            "unknown severity {} (want one of {})",
            gofmt::quote(s),
            SEVERITY_NAMES.join(", ")
        ))
    }
}

impl std::fmt::Display for Severity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// What a run reviews, pinned to exact commits.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Target {
    /// pr, range, commit or worktree.
    pub kind: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub pr: i64,
    /// owner/name, for pr targets.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub repo: String,
    pub base: String,
    /// A commit sha, or "worktree".
    pub head: String,
    /// Digest of the uncommitted state, for worktree targets.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tree: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

impl Target {
    /// What a verdict is about: the head sha, or the worktree digest.
    pub fn reviewed(&self) -> String {
        if self.kind == "worktree" {
            format!("worktree:{}", self.tree)
        } else {
            self.head.clone()
        }
    }

    /// The target in words, as prompts and reports name it.
    pub fn describe(&self) -> String {
        match self.kind.as_str() {
            "pr" => {
                let mut s = format!("PR #{}", self.pr);
                if !self.repo.is_empty() {
                    s += &format!(" in {}", self.repo);
                }
                if !self.title.is_empty() {
                    s += &format!(" ({})", gofmt::quote(&self.title));
                }
                s + &format!(", head {}", self.head)
            }
            "range" => format!("commits {}..{}", short(&self.base), self.head),
            "commit" => format!("commit {}", self.head),
            _ => format!(
                "the uncommitted working tree against {} (digest {})",
                short(&self.base),
                self.tree
            ),
        }
    }
}

pub(crate) fn short(sha: &str) -> &str {
    if sha.len() > 12 {
        sha.get(..12).unwrap_or(sha)
    } else {
        sha
    }
}

/// A journal position the Go tool recorded to measure spend. Kept so that run
/// directories it wrote round-trip unchanged; nothing here writes new ones.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionRef {
    pub journal: String,
    pub offset: i64,
}

/// `run.json`: the pinned target and the planned reviewers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Run {
    pub version: i64,
    /// Short and unique per run: agent names include it.
    pub id: String,
    pub repo_root: String,
    pub target: Target,
    pub intent: String,
    pub blocking: String,
    /// Per lens, a blocking severity that replaces `blocking` for its findings.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lens_blocking: BTreeMap<String, String>,
    /// The lowest severity the verifier checks; empty means every finding.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub verify_from: String,
    pub diff_lines: i64,
    #[serde(deserialize_with = "nullable")]
    pub changed: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "nullable")]
    pub ignored: Vec<String>,
    #[serde(rename = "lenses", deserialize_with = "nullable")]
    pub reviewers: Vec<Assignment>,
    /// The previous report, for a delta review.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub previous: String,
    /// The previous report's run id, when its `run.json` was beside it: the run a delta
    /// review's carried coverage comes from.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub previous_run: String,
    /// Every rule a reviewer may cite, for progress displays.
    pub rule_titles: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub delta_base: String,
    /// RFC 3339, when the plan was made.
    pub started: String,
    /// Configuration problems the plan found, such as a lens glob that matches no file;
    /// every rendering of the report repeats them.
    #[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "nullable")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionRef>,
    #[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "nullable")]
    pub reused: Vec<SessionRef>,
    /// A run planned for posting: the PR's open bruh review threads its reviewers were given
    /// to re-check (RFC 0023). `None` when the plan did not list them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<Vec<RecheckThread>>,
}

/// An open bruh review thread a posting run re-checks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecheckThread {
    /// The thread's GraphQL id.
    pub id: String,
    pub rule: String,
    pub path: String,
    pub line: Option<i64>,
    pub severity: String,
    pub title: String,
    /// The reviewer whose prompt lists it; empty when no reviewer has its rule.
    pub reviewer: String,
}

/// One reviewer's job: a lens, possibly one chunk of its files, possibly one replica.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Assignment {
    /// The lens name, with .N for a chunk and .rN for a replica.
    pub name: String,
    pub lens: String,
    /// core or repo.
    pub source: String,
    /// Lens files the reviewer reads.
    #[serde(serialize_with = "null_if_empty", deserialize_with = "nullable")]
    pub files: Vec<String>,
    /// Suggested agent name, unique to this run.
    pub agent: String,
    pub reason: String,
    /// Changed paths this reviewer must review.
    #[serde(deserialize_with = "nullable")]
    pub scope: Vec<String>,
    /// In a delta review, the scope paths whose coverage carries over: unchanged since
    /// `delta_base` and covered by the previous report's lens of the same name. One the
    /// reviewer lists as not reviewed still counts as covered (carried).
    #[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "nullable")]
    pub carry: Vec<String>,
    /// Rule ids it may cite.
    #[serde(serialize_with = "null_if_empty", deserialize_with = "nullable")]
    pub rules: Vec<String>,
    /// `prompts/<name>.md`, relative to the run directory.
    pub prompt: String,
    /// `results/<name>.json`, relative to the run directory.
    pub result: String,
    /// Who reviewed: <provider/model effort>.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reviewer: String,
}

/// What one reviewer writes (`schemas/lens-result.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LensResult {
    pub lens: String,
    pub reviewed: String,
    pub scope: ResultScope,
    pub summary: String,
    pub findings: Vec<FindingInput>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultScope {
    pub reviewed: Vec<String>,
    pub not_reviewed: Vec<NotReviewed>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotReviewed {
    pub path: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingInput {
    pub rule: String,
    pub severity: String,
    pub path: String,
    pub start_line: Option<i64>,
    pub line: Option<i64>,
    pub title: String,
    pub body: String,
    pub evidence: String,
    pub fix: String,
}

/// What the verifier writes (`schemas/verification.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    pub reviewed: String,
    pub verdicts: Vec<FindingVerdict>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingVerdict {
    pub id: String,
    /// confirmed, refuted, preexisting or duplicate.
    pub status: String,
    pub duplicate_of: Option<String>,
    pub evidence: String,
}

/// `report.json`, the merged result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Report {
    pub version: i64,
    pub target: Target,
    pub intent: String,
    pub verdict: String,
    pub blocking: String,
    /// Per lens, a blocking severity that replaces `blocking` for its findings.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lens_blocking: BTreeMap<String, String>,
    #[serde(deserialize_with = "nullable")]
    pub reasons: Vec<String>,
    #[serde(deserialize_with = "nullable")]
    pub lenses: Vec<LensReport>,
    #[serde(deserialize_with = "nullable")]
    pub findings: Vec<Finding>,
    pub verified: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub verifier: String,
    /// A verifier failure is retained in the report, not just the execute wrapper.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub verifier_error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier_outcome: Option<AgentResult>,
    /// From run.json.
    #[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "nullable")]
    pub warnings: Vec<String>,
    /// Spend from the plan to the verdict, recorded by merge and verify.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spend: Option<Spend>,
}

/// One reviewer's row in the report.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LensReport {
    pub name: String,
    pub reviewer: String,
    pub summary: String,
    pub scope: i64,
    /// How many findings this reviewer reported.
    pub findings: i64,
    #[serde(serialize_with = "null_if_empty", deserialize_with = "nullable")]
    pub missing: Vec<String>,
    #[serde(serialize_with = "null_if_empty", deserialize_with = "nullable")]
    pub skipped: Vec<String>,
    /// Scope files the reviewer did not review whose coverage carried over from the
    /// previous report (a delta review): neither missing nor reviewed in this round.
    #[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "nullable")]
    pub carried: Vec<String>,
    /// The run `carried` comes from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub carried_from: Option<CarriedFrom>,
    pub complete: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// Native execution evidence, including repairs and the original failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<AgentResult>,
}

/// The previous review a lens's carried coverage comes from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CarriedFrom {
    /// The previous run's id.
    pub run: String,
    /// The commit it reviewed: this run's delta base.
    pub head: String,
    /// Its `report.json`.
    pub report: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Finding {
    pub id: String,
    #[serde(deserialize_with = "nullable")]
    pub lenses: Vec<String>,
    pub rule: String,
    pub severity: String,
    /// unverified, confirmed, refuted, preexisting or duplicate.
    pub status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub duplicate_of: String,
    pub path: String,
    pub start_line: Option<i64>,
    pub line: Option<i64>,
    pub title: String,
    pub body: String,
    pub evidence: String,
    pub fix: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub verification: String,
}

impl Finding {
    /// The finding's severity; an unknown value (validated earlier) is never under-rated.
    pub fn severity(&self) -> Severity {
        Severity::parse(&self.severity).unwrap_or(Severity::Blocker)
    }

    /// Whether the finding can still block: not refuted, not already on the base, not a
    /// duplicate.
    pub fn open(&self) -> bool {
        self.status == "unverified" || self.status == "confirmed"
    }

    /// path:line, path:start-line, the path, or "(no file)".
    pub fn location(&self) -> String {
        match (self.path.as_str(), self.start_line, self.line) {
            ("", _, _) => "(no file)".to_string(),
            (p, _, None) => p.to_string(),
            (p, Some(s), Some(l)) if s != l => format!("{p}:{s}-{l}"),
            (p, _, Some(l)) => format!("{p}:{l}"),
        }
    }
}

/// The findings the verifier gets: those at verify_from and above.
pub(crate) fn findings_to_verify(run: &Run, rep: &Report) -> Vec<String> {
    // run directories from before verify_from: every finding
    let verify_from = Severity::parse(&run.verify_from).unwrap_or(Severity::Nit);
    rep.findings
        .iter()
        .filter(|f| f.severity() >= verify_from)
        .map(|f| f.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Go writes a reviewer's empty file and rule lists, and a lens report's empty missing
    // and skipped lists, as null.
    #[test]
    fn empty_lists_go_wrote_as_null() {
        let a = serde_json::to_value(Assignment::default()).unwrap();
        assert!(
            a["files"].is_null() && a["rules"].is_null() && a["scope"] == serde_json::json!([])
        );
        let l = serde_json::to_value(LensReport::default()).unwrap();
        assert!(l["missing"].is_null() && l["skipped"].is_null());
        let back: Assignment = serde_json::from_value(a).unwrap();
        assert_eq!(back, Assignment::default());
    }
}
