//! `bruh review` as shipped: the real binary on a temporary repository, its
//! reviewer and verifier played by the mock provider through `bash` calls.
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A repository whose last commit adds `two`; one reviewer covers it.
fn repository() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    let dir = repo.path();
    git(dir, &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.join(".bruh/review")).unwrap();
    std::fs::write(
        dir.join(".bruh/review/config.yaml"),
        "combine_core_below_lines: 1000\n",
    )
    .unwrap();
    std::fs::write(dir.join("src/lib.rs"), "pub fn one() -> u32 {\n    1\n}\n").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "one"]);
    std::fs::write(
        dir.join("src/lib.rs"),
        "pub fn one() -> u32 {\n    1\n}\n\npub fn two() -> u32 {\n    3\n}\n",
    )
    .unwrap();
    git(dir, &["commit", "-q", "-am", "add two"]);
    repo
}

/// A mock step in which `agent` writes `content` into the run directory at
/// `file`, through `bash`: the run directory and the reviewed commit are only
/// known at run time.
fn writes(agent: &str, file: &str, content: Value) -> Value {
    let template = content.to_string().replace("HEAD_SHA", "'\"$head\"'");
    let command = format!(
        "run=$(ls -d \"$HOME\"/.bruh/review/runs/*/ | head -1); head=$(git rev-parse HEAD); \
         printf '%s' '{template}' > \"${{run}}{file}\""
    );
    json!({
        "agent": agent,
        "calls": [{ "id": "w", "name": "bash", "args": json!({ "command": command }).to_string() }],
    })
}

fn result(findings: Value) -> Value {
    json!({
        "lens": "core",
        "reviewed": "HEAD_SHA",
        "scope": { "reviewed": ["src/lib.rs"], "not_reviewed": [] },
        "summary": "The change adds two.",
        "findings": findings,
    })
}

async fn review(home: &Path, repo: &Path, steps: Value, args: &[&str]) -> Output {
    review_in(home, repo, steps, args, &[]).await
}

async fn review_in(
    home: &Path,
    repo: &Path,
    steps: Value,
    args: &[&str],
    env: &[(&str, &Path)],
) -> Output {
    let script = home.join("provider.json");
    std::fs::write(&script, json!({ "steps": steps }).to_string()).unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"));
    command
        .env_remove("GITHUB_ACTIONS")
        .env_remove("GITHUB_STEP_SUMMARY")
        .env_remove("GITLAB_CI")
        .env_remove("CI_PROJECT_PATH")
        .env_remove("CI_MERGE_REQUEST_IID");
    for (key, value) in env {
        command.env(key, value);
    }
    let child = command
        .arg("review")
        .args(args)
        .args(["--provider", "mock/default", "--no-context-files"])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env(bruh_core::mock::SCRIPT_ENV, &script)
        .current_dir(repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("bruh review timed out")
        .unwrap()
}

/// The run directory `bruh review` named on stderr.
fn run_dir(output: &Output) -> PathBuf {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr
        .lines()
        .find_map(|line| line.strip_prefix("run "))
        .unwrap_or_else(|| panic!("no run directory on stderr:\n{stderr}"));
    PathBuf::from(line)
}

#[tokio::test]
async fn a_clean_change_prints_its_report_and_exits_zero() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let head = git(repo.path(), &["rev-parse", "HEAD"]);
    let output = review(
        home.path(),
        repo.path(),
        json!([
            writes("cr*-core", "results/core.json", result(json!([]))),
            { "agent": "cr*-core", "text": "Wrote results/core.json." },
        ]),
        &["HEAD"],
    )
    .await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stdout}\n{stderr}");
    assert!(stdout.starts_with("# Code review: ACK"), "{stdout}");
    assert!(
        stdout
            .trim_end()
            .ends_with(&format!("bruh-code-review: ACK {head}")),
        "{stdout}"
    );
    let run = run_dir(&output);
    assert!(
        run.starts_with(home.path().join(".bruh/review/runs")),
        "{run:?}"
    );
    for file in [
        "run.json",
        "prompts/core.md",
        "results/core.json",
        "report.json",
    ] {
        assert!(run.join(file).is_file(), "{file} in {run:?}");
    }
    assert_eq!(
        std::fs::read_to_string(run.join("report.md")).unwrap(),
        stdout
    );
    // Reviewers validate with this binary, and the lenses it wrote.
    let prompt = std::fs::read_to_string(run.join("prompts/core.md")).unwrap();
    assert!(
        prompt.contains(&format!("'{}' review validate", env!("CARGO_BIN_EXE_bruh"))),
        "{prompt}"
    );
    assert!(
        prompt.contains(
            &home
                .path()
                .join(".bruh/review/resources")
                .display()
                .to_string()
        )
    );
    let report: Value =
        serde_json::from_slice(&std::fs::read(run.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["lenses"][0]["reviewer"], "mock/default/mock-1");
    assert_eq!(report["spend"]["agents"], 1);
    // What a reviewer runs on its result.
    let validated = std::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args(["review", "validate"])
        .arg(run.join("results/core.json"))
        .output()
        .unwrap();
    assert_eq!(validated.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&validated.stdout),
        "ok: 0 findings\n"
    );
}

#[tokio::test]
async fn a_confirmed_finding_exits_four_and_validate_rejects_a_bad_file() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let finding = json!([{
        "rule": "correctness/logic",
        "severity": "high",
        "path": "src/lib.rs",
        "start_line": null,
        "line": 6,
        "title": "two returns 3",
        "body": "A function named two returns 3.",
        "evidence": "Line 6: `3`.",
        "fix": "Return 2.",
    }]);
    let verification = json!({
        "reviewed": "HEAD_SHA",
        "verdicts": [{ "id": "F1", "status": "confirmed", "duplicate_of": null, "evidence": "Line 6 returns 3." }],
    });
    let output = review(
        home.path(),
        repo.path(),
        json!([
            writes("cr*-core", "results/core.json", result(finding)),
            { "agent": "cr*-core", "text": "One finding." },
            writes("cr*-verifier", "verification.json", verification),
            { "agent": "cr*-verifier", "text": "Confirmed." },
        ]),
        &["HEAD"],
    )
    .await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(4), "{stdout}\n{stderr}");
    assert!(stdout.starts_with("# Code review: NAK"), "{stdout}");
    assert!(stdout.contains("two returns 3"), "{stdout}");
    let run = run_dir(&output);
    let report: Value =
        serde_json::from_slice(&std::fs::read(run.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["verified"], true);
    assert_eq!(report["findings"][0]["status"], "confirmed");
    // A result that is not this run's lens is invalid: exit 1 with what to fix.
    let bad = run.join("results/core.json");
    let mut text: Value = serde_json::from_slice(&std::fs::read(&bad).unwrap()).unwrap();
    text["lens"] = json!("other");
    std::fs::write(&bad, text.to_string()).unwrap();
    let validated = std::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args(["review", "validate"])
        .arg(&bad)
        .output()
        .unwrap();
    assert_eq!(validated.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&validated.stdout).starts_with("invalid: 1 problems"));
}

#[tokio::test]
async fn usage_errors_exit_one() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let output = review(home.path(), repo.path(), json!([]), &["a", "b"]).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage: bruh review"));
}

#[tokio::test]
async fn in_github_actions_the_report_also_goes_to_the_step_summary() {
    let home = tempfile::tempdir().unwrap();
    let repo = repository();
    let summary = home.path().join("summary.md");
    std::fs::write(&summary, "earlier step\n").unwrap();
    let output = review_in(
        home.path(),
        repo.path(),
        json!([
            writes("cr*-core", "results/core.json", result(json!([]))),
            { "agent": "cr*-core", "text": "Done." },
        ]),
        &["HEAD"],
        &[
            ("GITHUB_ACTIONS", Path::new("true")),
            ("GITHUB_REPOSITORY", Path::new("birdayz/bruh")),
            ("GITHUB_STEP_SUMMARY", &summary),
        ],
    )
    .await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    let written = std::fs::read_to_string(&summary).unwrap();
    assert!(
        written.starts_with("earlier step\n# Code review: ACK"),
        "{written}"
    );
    assert!(written.contains(stdout.trim_end()));
}
