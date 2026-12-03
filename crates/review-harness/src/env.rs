//! Where a review's files live and what its prompts point at, and how a target
//! is written.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use bruh_review::{Error, GitHub, GitLab, Hold, Result, TargetSpec, Tooling};
use sha2::{Digest, Sha256};

/// What every review in this process shares.
#[derive(Clone, Debug)]
pub struct Env {
    /// What prompts point reviewers at: the resource directory and the
    /// validating command.
    pub tooling: Tooling,
    /// Each plan gets a new run directory here.
    pub runs: PathBuf,
    /// GitHub's address and token; read from the environment when `None`.
    pub github: Option<GitHub>,
    /// GitLab's address and token; read from the environment or `glab` config when `None`.
    pub gitlab: Option<GitLab>,
    /// Where [`resources`] puts `tooling.skill_dir` the first time a review is
    /// planned; `None` when the caller wrote it already.
    pub resources: Option<PathBuf>,
    /// The `gh` program that resolves a PR target; `gh` on the PATH when `None`.
    pub gh: Option<PathBuf>,
    /// How long a posting run waits for another run that holds the PR's summary.
    pub hold: Hold,
}

impl Env {
    /// bruh's own layout under `state` (`~/.bruh`): the compiled-in lenses and
    /// schemas in `review/resources/<digest>/`, written once per content version
    /// when a review is first planned, runs in `review/runs/`, and
    /// `<bruh> review validate <file>` as the validating command, `bruh` being
    /// the running binary. Nothing is written until a review is planned.
    pub fn local(state: &Path, bruh: &Path) -> Env {
        let base = state.join("review");
        let resources = base.join("resources");
        Env {
            tooling: Tooling {
                skill_dir: resources.join(resource_version()),
                launcher: format!(
                    "{} review",
                    bruh_review::shell_quote(&bruh.display().to_string())
                ),
            },
            runs: base.join("runs"),
            github: None,
            gitlab: None,
            resources: Some(resources),
            gh: None,
            hold: Hold::default(),
        }
    }

    /// Write the resources prompts point at, unless they are there.
    pub(crate) fn prepare(&self) -> Result<()> {
        if let Some(base) = &self.resources {
            resources(base)?;
        }
        Ok(())
    }

    /// A new, empty run directory.
    pub(crate) fn new_run_dir(&self) -> Result<PathBuf> {
        std::fs::create_dir_all(&self.runs)
            .map_err(|e| Error::from(format!("mkdir {}: {e}", self.runs.display())))?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        for attempt in 0..1000u32 {
            let dir = self.runs.join(format!(
                "{}-{:09}-{}{}",
                now.as_secs(),
                now.subsec_nanos(),
                std::process::id(),
                if attempt == 0 {
                    String::new()
                } else {
                    format!("-{attempt}")
                }
            ));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(Error::from(format!("mkdir {}: {e}", dir.display()))),
            }
        }
        Err(Error::from("no new run directory: too many attempts"))
    }
}

fn resources_complete(dir: &Path) -> bool {
    if dir.join(".ready").is_file() {
        return true;
    }
    bruh_review::CORE_LENSES
        .iter()
        .all(|(name, _)| dir.join("lenses").join(name).is_file())
        && bruh_review::SCHEMAS
            .iter()
            .all(|(name, _)| dir.join("schemas").join(name).is_file())
}

/// The compiled-in core lenses and schemas in `<base>/<digest>/`, written there
/// unless that version already is. Concurrent writers each write a private copy
/// and rename it into place; the first rename wins and the rest are discarded.
pub fn resources(base: &Path) -> Result<PathBuf> {
    static PREPARE_LOCK: Mutex<()> = Mutex::new(());
    static NEXT_STAGING: AtomicU64 = AtomicU64::new(0);

    let _guard = PREPARE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let digest = resource_version();
    let dir = base.join(&digest);
    if resources_complete(&dir) {
        return Ok(dir);
    }
    std::fs::create_dir_all(base)
        .map_err(|e| Error::from(format!("mkdir {}: {e}", base.display())))?;
    let seq = NEXT_STAGING.fetch_add(1, Ordering::Relaxed);
    let staging = base.join(format!(".{digest}-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    bruh_review::write_resources(&staging)?;
    std::fs::write(staging.join(".ready"), b"").map_err(|e| {
        let _ = std::fs::remove_dir_all(&staging);
        Error::from(format!("write {}: {e}", staging.join(".ready").display()))
    })?;
    if std::fs::rename(&staging, &dir).is_err() {
        if !resources_complete(&dir) {
            // Clean up any partial directory left behind by a prior failed run and retry.
            let stale = base.join(format!(".{digest}-stale-{}-{seq}", std::process::id()));
            if std::fs::rename(&dir, &stale).is_ok() {
                let _ = std::fs::remove_dir_all(&stale);
                if std::fs::rename(&staging, &dir).is_ok() {
                    return Ok(dir);
                }
            }
        }
        // Another process put the same version there first.
        let _ = std::fs::remove_dir_all(&staging);
        if !resources_complete(&dir) {
            return Err(Error::from(format!(
                "could not write review resources to {}",
                dir.display()
            )));
        }
    }
    Ok(dir)
}

/// The compiled-in lenses' and schemas' content version.
fn resource_version() -> String {
    let mut hash = Sha256::new();
    for (kind, files) in [
        ("lenses", bruh_review::CORE_LENSES),
        ("schemas", bruh_review::SCHEMAS),
    ] {
        for (name, text) in files {
            for part in [kind, name, text] {
                hash.update((part.len() as u64).to_le_bytes());
                hash.update(part.as_bytes());
            }
        }
    }
    hash.finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A target as people write it: `pr:123`, `mr:123`, `#123`, `!123`, `123` or a PR/MR URL;
/// `<base>..<head>`; `worktree` or `worktree:<base>`; anything else names a commit.
pub fn parse_target(text: &str) -> Result<TargetSpec> {
    let text = text.trim();
    if text.is_empty() {
        return Err(Error::from(
            "an empty target; give a PR, a range, a commit or worktree",
        ));
    }
    let number = |n: &str| n.parse::<i64>().ok().filter(|n| *n > 0);
    if let Some(n) = text
        .strip_prefix("pr:")
        .or_else(|| text.strip_prefix("mr:"))
        .or_else(|| text.strip_prefix('#'))
        .or_else(|| text.strip_prefix('!'))
    {
        return number(n)
            .map(|number| TargetSpec::Pr { number, repo: None })
            .ok_or_else(|| Error::from(format!("{text} is not a PR number")));
    }
    if let Some(number) = number(text).filter(|_| text.bytes().all(|b| b.is_ascii_digit())) {
        return Ok(TargetSpec::Pr { number, repo: None });
    }
    if let Some(rest) = text
        .strip_prefix("https://")
        .or_else(|| text.strip_prefix("http://"))
        && let Some((host, path)) = rest.split_once('/')
    {
        let scheme = if text.starts_with("https://") {
            "https"
        } else {
            "http"
        };
        let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
        if let [owner, name, "pull", n, ..] = parts.as_slice()
            && let Some(number) = number(n)
        {
            return Ok(TargetSpec::Pr {
                number,
                repo: Some(format!("{owner}/{name}")),
            });
        }
        // GitLab MR URL: `https://<host>/<group>/<project>/-/merge_requests/<iid>[/...]`
        // or `https://<host>/<group>/<project>/merge_requests/<iid>[/...]`
        if let Some(pos) = parts.iter().position(|&p| p == "merge_requests")
            && let Some(&n_str) = parts.get(pos + 1)
            && let Some(number) = number(n_str)
        {
            let proj_end = if pos > 0 && parts[pos - 1] == "-" {
                pos - 1
            } else {
                pos
            };
            if proj_end >= 2 {
                let project = parts[..proj_end].join("/");
                return Ok(TargetSpec::Pr {
                    number,
                    repo: Some(format!("{scheme}://{host}/{project}")),
                });
            }
        }
        return Err(Error::from(format!("{text} is not a pull request URL")));
    }
    if text == "worktree" {
        return Ok(TargetSpec::Worktree { base: None });
    }
    if let Some(base) = text.strip_prefix("worktree:") {
        return Ok(TargetSpec::Worktree {
            base: Some(base.to_string()),
        });
    }
    if text.contains("..") {
        return Ok(TargetSpec::Range {
            range: text.to_string(),
        });
    }
    Ok(TargetSpec::Commit {
        commit: text.to_string(),
    })
}

/// What to review when nothing is named: the current branch's PR/MR, else the
/// working tree if it has changes, else `HEAD`.
pub fn default_target(repo_root: &Path) -> TargetSpec {
    let pr = Command::new("gh")
        .args(["pr", "view", "--json", "number", "-q", ".number"])
        .current_dir(repo_root)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| {
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse::<i64>()
                .ok()
        })
        .or_else(|| {
            Command::new("glab")
                .args(["mr", "view", "-F", "json"])
                .current_dir(repo_root)
                .stderr(std::process::Stdio::null())
                .output()
                .ok()
                .filter(|out| out.status.success())
                .and_then(|out| serde_json::from_slice::<serde_json::Value>(&out.stdout).ok())
                .and_then(|v| v.get("iid")?.as_i64())
        });
    if let Some(number) = pr {
        return TargetSpec::Pr { number, repo: None };
    }
    let dirty = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(repo_root)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .is_some_and(|out| !out.stdout.is_empty());
    if dirty {
        TargetSpec::Worktree { base: None }
    } else {
        TargetSpec::Commit {
            commit: "HEAD".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_as_people_write_them() {
        let pr = |number| TargetSpec::Pr { number, repo: None };
        assert_eq!(parse_target("pr:123").unwrap(), pr(123));
        assert_eq!(parse_target("mr:123").unwrap(), pr(123));
        assert_eq!(parse_target("#7").unwrap(), pr(7));
        assert_eq!(parse_target("!42").unwrap(), pr(42));
        assert_eq!(parse_target("42").unwrap(), pr(42));
        assert_eq!(
            parse_target("https://github.com/birdayz/bruh/pull/9/files").unwrap(),
            TargetSpec::Pr {
                number: 9,
                repo: Some("birdayz/bruh".into())
            }
        );
        assert_eq!(
            parse_target(
                "https://gitlab.example.com/example-group/device-demo/-/merge_requests/42/diffs"
            )
            .unwrap(),
            TargetSpec::Pr {
                number: 42,
                repo: Some("https://gitlab.example.com/example-group/device-demo".into())
            }
        );
        assert_eq!(
            parse_target("main..HEAD").unwrap(),
            TargetSpec::Range {
                range: "main..HEAD".into()
            }
        );
        assert_eq!(
            parse_target("worktree").unwrap(),
            TargetSpec::Worktree { base: None }
        );
        assert_eq!(
            parse_target("worktree:origin/main").unwrap(),
            TargetSpec::Worktree {
                base: Some("origin/main".into())
            }
        );
        assert_eq!(
            parse_target("abc123").unwrap(),
            TargetSpec::Commit {
                commit: "abc123".into()
            }
        );
        for bad in ["", "pr:x", "#0", "https://example.com/x"] {
            assert!(parse_target(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_local_env_writes_nothing_until_a_review_is_planned() {
        let dir = tempfile::tempdir().unwrap();
        let env = Env::local(dir.path(), Path::new("/bin/bruh"));
        assert!(!dir.path().join("review").exists());
        assert_eq!(env.tooling.launcher, "'/bin/bruh' review");
        env.prepare().unwrap();
        assert!(env.tooling.skill_dir.join("lenses").is_dir());
        assert_eq!(
            resources(&dir.path().join("review/resources")).unwrap(),
            env.tooling.skill_dir
        );
    }

    #[test]
    fn resources_are_written_once_per_version() {
        let dir = tempfile::tempdir().unwrap();
        let first = resources(dir.path()).unwrap();
        assert!(first.join("schemas").join("lens-result.json").is_file());
        let marker = first.join("marker");
        std::fs::write(&marker, "kept").unwrap();
        assert_eq!(resources(dir.path()).unwrap(), first);
        assert!(marker.exists(), "an existing version is not rewritten");
    }

    #[test]
    fn concurrent_resources_calls_install_complete_copy() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| s.spawn(|| resources(dir.path()).unwrap()))
                .collect();
            let paths: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            for p in &paths {
                assert_eq!(p, &paths[0]);
                assert!(p.join(".ready").is_file());
                for (name, _) in bruh_review::CORE_LENSES {
                    assert!(p.join("lenses").join(name).is_file());
                }
                for (name, _) in bruh_review::SCHEMAS {
                    assert!(p.join("schemas").join(name).is_file());
                }
            }
        });
    }
}
