//! The deterministic half of a bruh code review ([RFC 0021], [RFC 0022]): pin the target,
//! plan the reviewers and write their prompts, validate their results, merge them, apply
//! the verifier's verdicts, decide ACK or NAK, render `report.md`, and post it to its pull
//! request, kept tidy (RFC 0023): one summary comment, a commit status, threads as the
//! finding list. Reviewing and verifying are the agents' work; nothing here calls a model.
//!
//! Ported from the Go tool that lived in `skills/bruh-code-review/tool/` until RFC 0022
//! removed it: the run directory, its files, the prompts, the validation messages, the verdict, the report and the GitHub
//! posts are the same, so existing runs and the eval keep working. The core lenses and the
//! result schemas are compiled in; repository lenses stay in `<repo>/.bruh/review/`.
//!
//! A run directory:
//!
//! ```text
//! run.json                 the plan: target, reviewers, rules (Run)
//! prompts/<reviewer>.md    one self-contained task per reviewer
//! results/<reviewer>.json  what each reviewer writes (LensResult)
//! outcomes/<name>.json     durable agent execution and validation attempts (AgentResult)
//! prompts/verifier.md      written by merge when findings need verifying
//! verification.json        what the verifier writes (Verification)
//! report.json, report.md   the merged report and its rendering (Report)
//! status.json              the PR summary the run holds while it works
//! ```
//!
//! [RFC 0021]: ../../docs/rfcs/0021-code-review.md
//! [RFC 0022]: ../../docs/rfcs/0022-review-in-the-harness.md

mod github;
mod gitlab;
mod gofmt;
mod json;
mod lens;
mod model;
mod outcome;
mod plan;
mod pr;
mod prompt;
mod report;
mod spend;
mod status;
mod target;
mod validate;

#[cfg(test)]
mod tests;
#[cfg(any(test, feature = "testutil"))]
#[doc(hidden)]
pub mod testutil;

use std::path::{Path, PathBuf};

pub use github::{GRAPHQL_DOCUMENTS, GitHub};
pub use gitlab::GitLab;
pub use lens::{CORE_LENSES, SCHEMAS};
pub use model::{
    Assignment, CarriedFrom, Finding, FindingInput, FindingVerdict, LensReport, LensResult,
    NotReviewed, RecheckThread, Report, ResultScope, Run, SessionRef, Severity, Target,
    Verification,
};
pub use outcome::{AgentAttempt, AgentPhase, AgentResult, load_outcome, save_outcome};
pub use plan::{ModelChoice, Plan, PlanOptions, PlannedReviewer, Recheck, plan};
pub use pr::{Hold, PostOptions, PostOutcome, STATUS_CONTEXT, fail, post};
pub use report::{
    Merged, decide, merge, record_verifier_outcome, render, render_file, verdict_line, verify,
};
pub use spend::{Spend, Usage};
pub use status::{StatusOptions, status};
pub use target::{TargetSpec, repo_root};
pub use validate::{Validation, validate};

/// A review operation's failure, with the Go tool's message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    message: String,
    stale: bool,
}

impl Error {
    pub(crate) fn stale(message: impl Into<String>) -> Error {
        Error {
            message: message.into(),
            stale: true,
        }
    }

    /// The PR moved past the reviewed commit, so nothing was posted (the Go tool's exit 3).
    pub fn is_stale(&self) -> bool {
        self.stale
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<String> for Error {
    fn from(message: String) -> Error {
        Error {
            message,
            stale: false,
        }
    }
}

impl From<&str> for Error {
    fn from(message: &str) -> Error {
        Error::from(message.to_string())
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// An I/O failure in Go's words: `open <path>: no such file or directory`.
pub(crate) fn io_error(op: &str, path: &Path, e: &std::io::Error) -> Error {
    Error::from(format!("{op} {}: {}", path.display(), io_text(e)))
}

pub(crate) fn io_text(e: &std::io::Error) -> String {
    let text = e.to_string();
    let text = match text.find(" (os error ") {
        Some(i) => text[..i].to_string(),
        None => text,
    };
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_lowercase().chain(chars).collect(),
        None => text,
    }
}

pub(crate) fn read_file(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|e| {
        io_error(
            if e.kind() == std::io::ErrorKind::IsADirectory {
                "read"
            } else {
                "open"
            },
            path,
            &e,
        )
    })
}

/// Writes a file as Go's `os.WriteFile(path, data, 0o644)`.
pub(crate) fn write_file(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o644);
    o.open(path)
        .map_err(|e| io_error("open", path, &e))?
        .write_all(data)
        .map_err(|e| io_error("write", path, &e))
}

/// Creates a directory and its parents as Go's `os.MkdirAll(path, 0o755)`.
pub(crate) fn mkdir_all(path: &Path) -> Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o755);
    b.create(path).map_err(|e| io_error("mkdir", path, &e))
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let data = read_file(path)?;
    serde_json::from_slice(&data).map_err(|e| Error::from(e.to_string()))
}

pub(crate) fn write_json<T: serde::Serialize>(path: &Path, v: &T) -> Result<()> {
    write_file(path, &json::to_vec_indent(v))
}

/// What prompts point reviewers at. The core lenses and schemas are compiled in; a prompt
/// cites a core lens as `<skill_dir>/lenses/<file>` and the result schema as
/// `<skill_dir>/schemas/<file>` ([`write_resources`] puts them there), and tells the
/// reviewer to check its result with `<launcher> validate <file>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tooling {
    pub skill_dir: PathBuf,
    /// The validating command as shell words.
    pub launcher: String,
}

impl Tooling {
    /// The Go tool's layout: `<skill_dir>/bruh-review validate <file>`.
    pub fn skill(skill_dir: &Path) -> Tooling {
        let skill_dir = gofmt::abs(skill_dir).unwrap_or_else(|_| gofmt::clean(skill_dir));
        let launcher = shell_quote(&gofmt::path_str(&skill_dir.join("bruh-review")));
        Tooling {
            skill_dir,
            launcher,
        }
    }

    pub(crate) fn schema(&self, name: &str) -> String {
        gofmt::path_str(&self.skill_dir.join("schemas").join(name))
    }

    pub(crate) fn core_lens_path(&self, file: &str) -> String {
        gofmt::path_str(&self.skill_dir.join("lenses").join(file))
    }
}

/// Writes the compiled-in core lenses and schemas to `<dir>/lenses/` and `<dir>/schemas/`,
/// where prompts made with `Tooling { skill_dir: dir, .. }` point.
pub fn write_resources(dir: &Path) -> Result<()> {
    for (sub, files) in [("lenses", CORE_LENSES), ("schemas", SCHEMAS)] {
        let d = dir.join(sub);
        mkdir_all(&d)?;
        for (name, text) in files {
            write_file(&d.join(name), text.as_bytes())?;
        }
    }
    Ok(())
}

/// Makes `s` one shell word whatever it contains. Paths come from the reviewed change and
/// from the caller, and reviewers paste these commands into a shell.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}
