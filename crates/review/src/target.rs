//! Pinning what a review covers to exact commits, and what changed: through the system
//! `git` (and `gh` for a pull request), as the Go tool did.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::gofmt;
use crate::model::Target;
use crate::{Error, Result, read_file, shell_quote};

/// Runs a command in `dir` (the current directory when `None`) and returns its stdout.
pub(crate) fn run_cmd(dir: Option<&Path>, name: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new(name);
    cmd.args(args);
    if let Some(dir) = dir.filter(|d| !d.as_os_str().is_empty()) {
        cmd.current_dir(dir);
    }
    let fail = |msg: String| format!("{name} {}: {msg}", args.join(" "));
    let out = cmd.output().map_err(|e| {
        fail(format!(
            "exec: {}: {}",
            gofmt::quote(name),
            crate::io_text(&e)
        ))
    })?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(fail(if msg.is_empty() {
            exit_text(&out.status)
        } else {
            msg
        }));
    }
    Ok(out.stdout)
}

/// Go's `*exec.ExitError` text: `exit status 1`, `signal: killed`.
fn exit_text(status: &std::process::ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit status {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            let name = match sig {
                1 => "hangup".to_string(),
                2 => "interrupt".to_string(),
                3 => "quit".to_string(),
                6 => "aborted".to_string(),
                9 => "killed".to_string(),
                11 => "segmentation fault".to_string(),
                13 => "broken pipe".to_string(),
                15 => "terminated".to_string(),
                n => format!("signal {n}"),
            };
            let core = if status.core_dumped() {
                " (core dumped)"
            } else {
                ""
            };
            return format!("signal: {name}{core}");
        }
    }
    status.to_string()
}

pub(crate) fn git_bytes(dir: Option<&Path>, args: &[&str]) -> Result<Vec<u8>, String> {
    run_cmd(dir, "git", args)
}

pub(crate) fn git(dir: Option<&Path>, args: &[&str]) -> Result<String, String> {
    git_bytes(dir, args).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// The repository containing `dir`: its top-level directory.
pub fn repo_root(dir: &Path) -> Result<PathBuf> {
    match git(Some(dir), &["rev-parse", "--show-toplevel"]) {
        Ok(out) => Ok(PathBuf::from(out.trim())),
        Err(_) => Err(Error::from("not inside a git repository; pass --repo-root")),
    }
}

/// The full sha of a commit.
pub(crate) fn rev_parse(dir: &Path, rev: &str) -> Result<String, String> {
    match git(
        Some(dir),
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
    ) {
        Ok(out) => Ok(out.trim().to_string()),
        Err(_) => Err(format!("{rev} is not a commit in {}", dir.display())),
    }
}

fn has_commit(dir: &Path, sha: &str) -> bool {
    git(Some(dir), &["cat-file", "-e", &format!("{sha}^{{commit}}")]).is_ok()
}

/// What the caller asked to review, before pinning.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TargetSpec {
    /// A pull request, by number; `repo` is owner/name when it is not this repository's.
    Pr {
        number: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repo: Option<String>,
    },
    /// `<base>..<head>`.
    Range { range: String },
    /// One commit, against its parent.
    Commit { commit: String },
    /// The uncommitted working tree, against `base` (default HEAD).
    Worktree {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
    },
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct PrView {
    number: i64,
    head_ref_oid: String,
    #[serde(default)]
    head_ref_name: String,
    base_ref_oid: String,
    base_ref_name: String,
    title: String,
    body: String,
    url: String,
}

fn pr_url() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"github\.com/([^/]+/[^/]+)/pull/[0-9]+").unwrap())
}

/// Resolves the spec to exact commits, fetching a PR's commits if needed. Returns the
/// target and what the PR or commits say the change does.
#[cfg(test)]
pub(crate) fn pin_target(
    root: &Path,
    spec: &TargetSpec,
    gh: &str,
) -> Result<(Target, String), String> {
    pin_target_with(root, spec, gh, None)
}

pub(crate) fn pin_target_with(
    root: &Path,
    spec: &TargetSpec,
    gh: &str,
    gitlab: Option<&crate::GitLab>,
) -> Result<(Target, String), String> {
    let empty = match spec {
        TargetSpec::Pr { number, .. } => *number == 0,
        TargetSpec::Range { range } => range.is_empty(),
        TargetSpec::Commit { commit } => commit.is_empty(),
        TargetSpec::Worktree { .. } => false,
    };
    if empty {
        return Err("give exactly one target: --pr <n>, --range <base>..<head>, --commit <sha> or --worktree".to_string());
    }
    match spec {
        TargetSpec::Pr { number, repo } => {
            if gh == "gh"
                && (gitlab.is_some()
                    || crate::gitlab::is_gitlab_repo_or_remote(repo.as_deref(), Some(root)))
            {
                return crate::gitlab::pin_gitlab_mr(root, *number, repo.as_deref(), gitlab);
            }
            let n = number.to_string();
            let mut args = vec![
                "pr",
                "view",
                &n,
                "--json",
                "number,headRefOid,headRefName,baseRefOid,baseRefName,title,body,url",
            ];
            if let Some(r) = repo.as_deref().filter(|r| !r.is_empty()) {
                args.extend(["-R", r]);
            }
            let out = run_cmd(Some(root), gh, &args)?;
            let pr: PrView =
                serde_json::from_slice(&out).map_err(|e| format!("gh pr view: {e}"))?;
            let mut repo = repo.clone().unwrap_or_default();
            if repo.is_empty()
                && let Some(c) = pr_url().captures(&pr.url)
            {
                repo = c[1].to_string();
            }
            // On the PR's own branch, the checkout is what is reviewed: GitHub may not
            // have seen a push yet, and a local commit is the one the author means.
            // Anywhere else (another branch, CI's detached merge commit) the PR's head is.
            let branch =
                git(Some(root), &["symbolic-ref", "--short", "-q", "HEAD"]).unwrap_or_default();
            let mut pr = pr;
            if !pr.head_ref_name.is_empty() && branch.trim() == pr.head_ref_name {
                pr.head_ref_oid = git(Some(root), &["rev-parse", "HEAD"])?.trim().to_string();
            }
            if !has_commit(root, &pr.head_ref_oid) {
                git(
                    Some(root),
                    &[
                        "fetch",
                        "--no-tags",
                        "--quiet",
                        "origin",
                        &format!("pull/{number}/head"),
                    ],
                )
                .map_err(|e| {
                    format!("PR head {} is not available locally: {e}", pr.head_ref_oid)
                })?;
            }
            if !has_commit(root, &pr.base_ref_oid) {
                git(
                    Some(root),
                    &["fetch", "--no-tags", "--quiet", "origin", &pr.base_ref_name],
                )
                .map_err(|e| {
                    format!("PR base {} is not available locally: {e}", pr.base_ref_oid)
                })?;
            }
            let base = git(
                Some(root),
                &["merge-base", &pr.base_ref_oid, &pr.head_ref_oid],
            )?;
            let intent = format!("{}\n\n{}", pr.title, pr.body).trim().to_string();
            let target = Target {
                kind: "pr".into(),
                pr: pr.number,
                repo,
                base: base.trim().to_string(),
                head: pr.head_ref_oid,
                title: pr.title,
                ..Target::default()
            };
            Ok((target, intent))
        }
        TargetSpec::Range { range } => {
            let (a, b) = match range.split_once("..") {
                Some((a, b)) if !a.is_empty() && !b.is_empty() && !b.starts_with('.') => (a, b),
                _ => return Err("--range wants <base>..<head>".to_string()),
            };
            let head = rev_parse(root, b)?;
            rev_parse(root, a)?;
            let base = git(Some(root), &["merge-base", a, &head])?
                .trim()
                .to_string();
            let intent = git(
                Some(root),
                &["log", "--format=%s%n%n%b", &format!("{base}..{head}")],
            )
            .unwrap_or_default();
            Ok((
                Target {
                    kind: "range".into(),
                    base,
                    head,
                    ..Target::default()
                },
                intent.trim().to_string(),
            ))
        }
        TargetSpec::Commit { commit } => {
            let head = rev_parse(root, commit)?;
            let base = rev_parse(root, &format!("{head}^"))
                .map_err(|_| format!("{head} has no parent to compare against"))?;
            let intent =
                git(Some(root), &["log", "-1", "--format=%s%n%n%b", &head]).unwrap_or_default();
            Ok((
                Target {
                    kind: "commit".into(),
                    base,
                    head,
                    ..Target::default()
                },
                intent.trim().to_string(),
            ))
        }
        TargetSpec::Worktree { base } => {
            let base_rev = base.as_deref().filter(|b| !b.is_empty()).unwrap_or("HEAD");
            let base = rev_parse(root, base_rev)?;
            let tree = worktree_digest(root, &base)?;
            Ok((
                Target {
                    kind: "worktree".into(),
                    base,
                    head: "worktree".into(),
                    tree,
                    ..Target::default()
                },
                String::new(),
            ))
        }
    }
}

/// Untracked files, as the raw bytes git names them.
fn untracked(root: &Path) -> Result<Vec<Vec<u8>>, String> {
    let out = git_bytes(
        Some(root),
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?;
    Ok(out
        .split(|&b| b == 0)
        .filter(|f| !f.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

/// A file git named by raw bytes, under `root`.
fn read_raw(root: &Path, name: &[u8]) -> Result<Vec<u8>, String> {
    #[cfg(unix)]
    let name = std::ffi::OsStr::from_bytes(name);
    #[cfg(not(unix))]
    let name = String::from_utf8_lossy(name).into_owned();
    read_file(&root.join(name)).map_err(|e| e.to_string())
}

/// Identifies the exact uncommitted state: tracked changes and untracked files.
pub(crate) fn worktree_digest(root: &Path, base: &str) -> Result<String, String> {
    let diff = git_bytes(Some(root), &["diff", "--binary", base])?;
    let mut h = Sha256::new();
    h.update(&diff);
    for f in untracked(root)? {
        let data = read_raw(root, &f)?;
        h.update([0]);
        h.update(&f);
        h.update(format!("\x00{}\x00", data.len()));
        h.update(&data);
    }
    Ok(hex(&h.finalize())[..16].to_string())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// One changed file and its content delta, including both names of a rename.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileChange {
    pub path: String,
    pub old_path: Option<String>,
    pub lines: i64,
}

impl FileChange {
    /// Both endpoints of a rename, or the sole path of any other change.
    pub(crate) fn paths(&self) -> impl Iterator<Item = &String> {
        self.old_path.iter().chain(std::iter::once(&self.path))
    }
}

fn diff_args(t: &Target) -> Vec<&str> {
    if t.kind == "worktree" {
        vec![&t.base]
    } else {
        vec![&t.base, &t.head]
    }
}

/// Changed paths with their diff sizes; untracked files count as added.
pub(crate) fn changed_files(root: &Path, t: &Target) -> Result<Vec<FileChange>, String> {
    let mut args = vec!["diff", "--numstat", "-z", "--find-renames"];
    args.extend(diff_args(t));
    let out = git(Some(root), &args)?;
    let mut files = parse_numstat(&out)?;
    if t.kind == "worktree" {
        for f in untracked(root)? {
            let data = read_raw(root, &f)?;
            let lines = data.iter().filter(|&&b| b == b'\n').count() as i64 + 1;
            let path = String::from_utf8_lossy(&f).into_owned();
            files.push(FileChange {
                path,
                old_path: None,
                lines,
            });
        }
    }
    Ok(files)
}

/// Parses NUL-delimited numstat records; renames have an empty path field followed by
/// separate old and new path records, not a display name such as `old => new`.
pub(crate) fn parse_numstat(out: &str) -> Result<Vec<FileChange>, String> {
    let mut files = Vec::new();
    let mut records = out.split('\0');
    while let Some(rec) = records.next() {
        let fields: Vec<&str> = rec.splitn(3, '\t').collect();
        if rec.is_empty() || fields.len() != 3 {
            continue;
        }
        let (old_path, path) = if fields[2].is_empty() {
            let old = records
                .next()
                .filter(|p| !p.is_empty())
                .ok_or("git diff --numstat: missing old rename path")?;
            let new = records
                .next()
                .filter(|p| !p.is_empty())
                .ok_or("git diff --numstat: missing new rename path")?;
            (Some(old.to_string()), new)
        } else {
            (None, fields[2])
        };
        // "-" for a binary file: 0
        let added: i64 = fields[0].parse().unwrap_or(0);
        let deleted: i64 = fields[1].parse().unwrap_or(0);
        files.push(FileChange {
            path: path.to_string(),
            old_path,
            lines: added + deleted,
        });
    }
    Ok(files)
}

/// The patch of each of `paths` that the change from the merge base of `base` and `head`
/// touches, rename aware, with GitHub's three lines of context; `None` when those commits
/// are not in the repository at `root`.
pub(crate) fn local_patches(
    root: Option<&Path>,
    base: &str,
    head: &str,
    paths: &[&str],
) -> Option<Vec<(String, String)>> {
    let base = git(root, &["merge-base", base, head]).ok()?;
    let base = base.trim();
    let renames = git(
        root,
        &[
            "diff",
            "--numstat",
            "-z",
            "--find-renames",
            "--no-relative",
            base,
            head,
        ],
    )
    .ok()?;
    let changes = parse_numstat(&renames).ok()?;
    let mut patches = Vec::new();
    for change in changes.iter().filter(|c| paths.contains(&c.path.as_str())) {
        let specs: Vec<String> = change
            .paths()
            .map(|p| format!(":(top,literal){p}"))
            .collect();
        let mut args = vec![
            "-c",
            "diff.suppressBlankEmpty=false",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-relative",
            "--find-renames",
            "--diff-algorithm=myers",
            "--indent-heuristic",
            "--unified=3",
            "--inter-hunk-context=0",
            base,
            head,
            "--",
        ];
        args.extend(specs.iter().map(String::as_str));
        patches.push((change.path.clone(), git(root, &args).ok()?));
    }
    Some(patches)
}

/// The command a reviewer runs to read its scope, with both names of each rename.
pub(crate) fn diff_command(t: &Target, paths: &[String]) -> String {
    let mut cmd = format!("git diff {} --find-renames", diff_args(t).join(" "));
    if !paths.is_empty() {
        cmd.push_str(" --");
        for p in paths {
            cmd.push(' ');
            cmd.push_str(&shell_quote(p));
        }
    }
    cmd
}

#[cfg(test)]
#[path = "tests/rename.rs"]
mod rename;

#[cfg(test)]
mod tests {
    use super::*;

    // Go refused a spec without a target; the enum's empty values are refused the same way.
    #[test]
    fn empty_target_is_refused() {
        for spec in [
            TargetSpec::Pr {
                number: 0,
                repo: None,
            },
            TargetSpec::Range {
                range: String::new(),
            },
            TargetSpec::Commit {
                commit: String::new(),
            },
        ] {
            let err = pin_target(Path::new("/nonexistent"), &spec, "gh").unwrap_err();
            assert!(
                err.starts_with("give exactly one target"),
                "{spec:?}: {err}"
            );
        }
    }
}
