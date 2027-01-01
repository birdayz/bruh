//! `bruh review [target] [--post]`: the headless entry point to code review
//! (RFC 0022). This module reads the command line and the CI environment; the
//! review itself is `bruh_review`'s.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};

/// What `bruh review` was asked for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReviewArgs {
    /// A PR number or URL, `<base>..<head>`, a commit or `worktree`; `None`
    /// lets CI or the repository decide.
    pub target: Option<String>,
    pub post: bool,
}

/// Parses the words after `review`.
pub fn parse(words: &[String], post: bool) -> Result<ReviewArgs> {
    match words {
        [] => Ok(ReviewArgs { target: None, post }),
        [target] => Ok(ReviewArgs {
            target: Some(target.clone()),
            post,
        }),
        _ => bail!("usage: bruh review [target] [--post]"),
    }
}

/// A CI run's view of the change and where to post, read from its environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ci {
    /// `owner/name`.
    pub repo: String,
    /// The pull request the event is about, if it is about one.
    pub pr: Option<u64>,
    pub api: String,
    /// Where GitHub shows the job's summary; the report is appended to it.
    pub step_summary: Option<PathBuf>,
    /// The token's presence only; its value never leaves the environment.
    pub token: bool,
}

/// GitHub Actions or GitLab CI, detected from their documented environments.
/// `None` outside CI.
pub fn detect(env: &BTreeMap<String, String>) -> Result<Option<Ci>> {
    if env.get("GITHUB_ACTIONS").map(String::as_str) == Some("true") {
        let repo = env
            .get("GITHUB_REPOSITORY")
            .filter(|r| r.contains('/'))
            .cloned()
            .context("GITHUB_ACTIONS is set but GITHUB_REPOSITORY is not owner/name")?;
        let pr = match env.get("GITHUB_EVENT_PATH") {
            Some(path) => pr_of_event(
                &std::fs::read_to_string(path)
                    .with_context(|| format!("read the event at {path}"))?,
            )?,
            None => None,
        };
        return Ok(Some(Ci {
            repo,
            pr,
            api: env
                .get("GITHUB_API_URL")
                .cloned()
                .unwrap_or_else(|| "https://api.github.com".into()),
            step_summary: env.get("GITHUB_STEP_SUMMARY").map(PathBuf::from),
            token: env.contains_key("GITHUB_TOKEN") || env.contains_key("GH_TOKEN"),
        }));
    }
    if env.get("GITLAB_CI").map(String::as_str) == Some("true") {
        let repo = env
            .get("CI_PROJECT_PATH")
            .filter(|r| r.contains('/'))
            .cloned()
            .context("GITLAB_CI is set but CI_PROJECT_PATH is not group/project")?;
        let pr = env
            .get("CI_MERGE_REQUEST_IID")
            .and_then(|s| s.parse::<u64>().ok());
        let api = env
            .get("CI_API_V4_URL")
            .cloned()
            .or_else(|| {
                env.get("CI_SERVER_URL")
                    .map(|s| format!("{}/api/v4", s.trim_end_matches('/')))
            })
            .unwrap_or_else(|| "https://gitlab.com/api/v4".into());
        return Ok(Some(Ci {
            repo,
            pr,
            api,
            step_summary: None,
            token: env.contains_key("GITLAB_TOKEN")
                || env.contains_key("GLAB_TOKEN")
                || env.contains_key("CI_JOB_TOKEN"),
        }));
    }
    Ok(None)
}

/// The pull request number of a GitHub event payload: `pull_request.number`
/// for pull_request events, `issue.number` for a comment on a PR.
fn pr_of_event(event: &str) -> Result<Option<u64>> {
    let event: serde_json::Value = serde_json::from_str(event).context("parse the GitHub event")?;
    if let Some(n) = event
        .pointer("/pull_request/number")
        .and_then(|n| n.as_u64())
    {
        return Ok(Some(n));
    }
    if event.pointer("/issue/pull_request").is_some() {
        return Ok(event.pointer("/issue/number").and_then(|n| n.as_u64()));
    }
    Ok(None)
}

/// The target to review: the one given, else the CI event's pull request, else
/// `None`, which the review resolves from the repository (the current branch's
/// PR, the working tree if dirty, else `HEAD`).
pub fn target(args: &ReviewArgs, ci: Option<&Ci>) -> Option<String> {
    args.target
        .clone()
        .or_else(|| ci.and_then(|c| c.pr).map(|n| format!("pr:{n}")))
}

/// Refuses `--post` where it cannot work, before any model is called.
pub fn check_post(args: &ReviewArgs, ci: Option<&Ci>, target: Option<&str>) -> Result<()> {
    if !args.post {
        return Ok(());
    }
    if let Some(ci) = ci {
        if !ci.token {
            bail!(
                "--post in CI needs GITHUB_TOKEN / GH_TOKEN (GitHub) or GITLAB_TOKEN / GLAB_TOKEN (GitLab)"
            );
        }
        if target.is_none() {
            bail!("--post needs a pull/merge request; this CI event is not about one");
        }
    }
    Ok(())
}

/// The exit status for a verdict: 0 ACK, 4 NAK (RFC 0022). Errors are 1 and a
/// PR that moved past the reviewed commit is 3; those come from the review.
pub fn exit_code(ack: bool) -> u8 {
    if ack { 0 } else { 4 }
}

/// A PR that moved past the reviewed commit: nothing was posted.
const STALE: u8 = 3;

/// `bruh review validate <file>`: what reviewers run on their result. Prints the
/// validation message; exits 0 when the file is valid, 1 otherwise.
pub fn validate(file: &std::path::Path) -> Result<()> {
    match bruh_review::validate(file) {
        Ok(validation) => {
            print!("{}", validation.message());
            if validation.is_valid() {
                Ok(())
            } else {
                Err(crate::lifecycle::Exit(1).into())
            }
        }
        Err(error) => {
            eprintln!("{error}");
            Err(crate::lifecycle::Exit(1).into())
        }
    }
}

/// `bruh review [target] [--post]`: the harness built as headless mode builds
/// it, then the same review `review.execute` runs, natively, as the root — no
/// script and no model turn. The command line's model is every reviewer's.
pub async fn run(
    opts: crate::Opts,
    args: ReviewArgs,
    process: &Arc<crate::configuration::plugins::ProcessPlugins>,
) -> Result<()> {
    use bruh_core::tool::ToolCtx;

    let env: BTreeMap<String, String> = std::env::vars().collect();
    let ci = detect(&env)?;
    let target = target(&args, ci.as_ref());
    check_post(&args, ci.as_ref(), target.as_deref())?;
    let cwd = std::env::current_dir()?;

    let config = bruh_config::load(&bruh_config::default_path())?;
    let mut opts = opts;
    if let Some(selection) = &config.selection
        && !opts.provider_explicit
    {
        opts.provider = selection.provider.clone();
        if !opts.model_explicit {
            opts.model = Some(selection.model.clone());
            if !opts.effort_explicit {
                opts.effort = selection.effort.clone();
            }
        }
    }
    let config = crate::with_stored_keys(process, &config);
    let registry = crate::providers(process, &config)?;
    let session_plugins = crate::configuration::plugins::session::SessionPlugins::new(
        process.clone(),
        Arc::new(config.clone()),
        None,
    );
    let Some(provider) = registry.get(&opts.provider) else {
        bail!(
            "unknown provider `{}` (have: {})",
            opts.provider,
            registry
                .names()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
    };
    crate::ensure_ready(process, &config, &*provider)?;
    let vault_hub = crate::secrets::build_vault_hub(&config.secrets, opts.no_secrets);
    let secrets =
        (!opts.no_secrets && config.secrets.enabled && !vault_hub.is_empty()).then(|| {
            Arc::new(bruh_secrets::SecretBroker::with_default_ttl(
                vault_hub,
                std::time::Duration::from_secs(config.secrets.default_ttl_secs),
            ))
        });
    let bash = crate::elevation()
        .map_or_else(
            bruh_core::tools::Bash::default,
            bruh_core::tools::Bash::with_elevation,
        )
        .with_lazy_user_path();
    let toolbox = crate::secrets::builtin_registry(bash, secrets.as_ref());
    if bruh_core::mock::active() {
        bruh_core::mock::register_tools(&toolbox)?;
    }
    let components = crate::configuration::Components::new(config.clone()).await?;
    toolbox.set_exposure_policy(components.tool_exposure.clone());
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let agents = crate::agents::agents(
        crate::agents::Factory {
            providers: registry.clone(),
            session_plugins: session_plugins.clone(),
            // Not `system_prompt(prompt.integrity)`: reviewers judge a change
            // rather than make one (docs/specs/context.md, prompt shape).
            system: bruh_core::SYSTEM_PROMPT.to_string(),
            retry: components.retry.clone(),
            compactor: components.compactor.clone(),
            context: (!opts.no_context_files).then(|| home.clone()),
            skills: Arc::new(std::sync::OnceLock::new()),
            computers: None,
            scratch_home: crate::default_sessions_dir()
                .parent()
                .map(std::path::Path::to_path_buf),
        },
        &toolbox,
        components.agent_limits.clone(),
    );
    let non_interactive_denier = secrets.as_ref().map(|broker| {
        agents.add_agent_tools(Arc::new(bruh_secrets::SecretTools::new(broker.clone())));
        crate::secrets::spawn_non_interactive_denier(
            broker.clone(),
            "cannot request secret approval in non-interactive review mode",
        )
    });
    // The reviewers' creator: it never takes a turn, but its selection is
    // what every reviewer and the verifier run on.
    let mut root = bruh_core::Agent::new(provider, toolbox, ToolCtx { cwd: cwd.clone() })
        .with_managed_retry(components.retry.clone())?;
    root = session_plugins.install(root, &registry, true, false, None, None)?;
    if let Some(model) = &opts.model {
        root.switch_model(model)?;
    }
    if let Some(effort) = &opts.effort {
        let effort = crate::startup_effort(&root, effort, opts.effort_explicit, |message| {
            eprintln!("{message}");
        })
        .await?;
        root.set_effort(effort)?;
    }
    agents.attach_root(root.inbox(), None);
    let review_env = crate::agents::review_env()?;
    let caller = agents.caller(bruh_agents::ROOT);
    let executed = bruh_review_harness::execute(
        &caller,
        &cwd,
        bruh_review_harness::Input::Request(bruh_review_harness::PlanRequest {
            target,
            ..Default::default()
        }),
        bruh_review_harness::ExecuteOptions {
            verify: true,
            post: args.post,
        },
        &review_env,
    )
    .await;
    if let Some(denier) = non_interactive_denier {
        denier.abort();
    }
    agents.shutdown(bruh_core::process::GRACE).await;
    drop(root);
    let decided = match executed {
        Ok(bruh_review_harness::Executed::Decided(decided)) => decided,
        Ok(bruh_review_harness::Executed::Reviewed(_)) => unreachable!("verify is on"),
        Err(error) if error.is_stale() => {
            eprintln!("{error}");
            return Err(crate::lifecycle::Exit(STALE).into());
        }
        Err(error) => bail!("{error}"),
    };
    {
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(decided.report_md.as_bytes())?;
        stdout.flush()?;
    }
    eprintln!("run {}", decided.run);
    if let Some(summary) = ci.as_ref().and_then(|ci| ci.step_summary.as_ref()) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(summary)
            .with_context(|| format!("open {}", summary.display()))?;
        writeln!(file, "{}", decided.report_md)?;
    }
    if !decided.log.is_empty() {
        eprint!("{}", decided.log);
    }
    if let Some(url) = &decided.summary_url {
        eprintln!("summary {url}");
    }
    if let Some(url) = &decided.review_url {
        eprintln!("posted {url}");
    }
    if let Some(error) = &decided.post_error {
        eprintln!("not posted: {error}");
        return Err(crate::lifecycle::Exit(if decided.stale { STALE } else { 1 }).into());
    }
    match exit_code(decided.verdict == "ACK") {
        0 => Ok(()),
        status => Err(crate::lifecycle::Exit(status).into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn outside_ci_nothing_is_detected() {
        assert_eq!(detect(&env(&[("CI", "true")])).unwrap(), None);
    }

    #[test]
    fn a_pull_request_event_names_its_pr() {
        let dir = tempfile::tempdir().unwrap();
        let event = dir.path().join("event.json");
        std::fs::write(
            &event,
            r#"{"action":"synchronize","pull_request":{"number":988}}"#,
        )
        .unwrap();
        let ci = detect(&env(&[
            ("GITHUB_ACTIONS", "true"),
            ("GITHUB_REPOSITORY", "octo-org/example"),
            ("GITHUB_EVENT_PATH", event.to_str().unwrap()),
            ("GITHUB_TOKEN", "x"),
            ("GITHUB_STEP_SUMMARY", "/tmp/summary"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(
            ci,
            Ci {
                repo: "octo-org/example".into(),
                pr: Some(988),
                api: "https://api.github.com".into(),
                step_summary: Some("/tmp/summary".into()),
                token: true,
            }
        );
        let args = parse(&[], true).unwrap();
        let target = target(&args, Some(&ci));
        assert_eq!(target.as_deref(), Some("pr:988"));
        check_post(&args, Some(&ci), target.as_deref()).unwrap();
    }

    #[test]
    fn a_comment_on_a_pr_names_the_pr_and_a_push_names_none() {
        assert_eq!(
            pr_of_event(r#"{"issue":{"number":7,"pull_request":{"url":"u"}},"comment":{}}"#)
                .unwrap(),
            Some(7)
        );
        assert_eq!(
            pr_of_event(r#"{"issue":{"number":7},"comment":{}}"#).unwrap(),
            None
        );
        assert_eq!(
            pr_of_event(r#"{"ref":"refs/heads/master","commits":[]}"#).unwrap(),
            None
        );
    }

    #[test]
    fn a_given_target_wins_over_the_event() {
        let ci = Ci {
            repo: "o/r".into(),
            pr: Some(1),
            api: "a".into(),
            step_summary: None,
            token: true,
        };
        let args = parse(&["main..HEAD".into()], false).unwrap();
        assert_eq!(target(&args, Some(&ci)).as_deref(), Some("main..HEAD"));
        assert_eq!(target(&parse(&[], false).unwrap(), None), None);
    }

    #[test]
    fn post_is_refused_where_it_cannot_work() {
        let no_token = Ci {
            repo: "o/r".into(),
            pr: Some(1),
            api: "a".into(),
            step_summary: None,
            token: false,
        };
        let args = parse(&[], true).unwrap();
        assert!(
            check_post(&args, Some(&no_token), Some("pr:1"))
                .unwrap_err()
                .to_string()
                .contains("GITHUB_TOKEN")
        );
        let push = Ci {
            token: true,
            pr: None,
            ..no_token
        };
        assert!(
            check_post(&args, Some(&push), None)
                .unwrap_err()
                .to_string()
                .contains("not about one")
        );
        check_post(&parse(&[], false).unwrap(), Some(&push), None).unwrap();
    }

    #[test]
    fn usage_and_exit_codes() {
        assert!(parse(&["a".into(), "b".into()], false).is_err());
        assert_eq!(exit_code(true), 0);
        assert_eq!(exit_code(false), 4);
    }

    #[test]
    fn ci_without_a_repository_is_an_error() {
        assert!(detect(&env(&[("GITHUB_ACTIONS", "true")])).is_err());
        assert!(detect(&env(&[("GITLAB_CI", "true")])).is_err());
    }

    #[test]
    fn gitlab_ci_merge_request_event_names_its_mr() {
        let ci = detect(&env(&[
            ("GITLAB_CI", "true"),
            ("CI_PROJECT_PATH", "example-group/device-demo"),
            ("CI_MERGE_REQUEST_IID", "42"),
            ("CI_API_V4_URL", "https://gitlab.example.com/api/v4"),
            ("GITLAB_TOKEN", "secret"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(
            ci,
            Ci {
                repo: "example-group/device-demo".into(),
                pr: Some(42),
                api: "https://gitlab.example.com/api/v4".into(),
                step_summary: None,
                token: true,
            }
        );
        let args = parse(&[], true).unwrap();
        let target = target(&args, Some(&ci));
        assert_eq!(target.as_deref(), Some("pr:42"));
        check_post(&args, Some(&ci), target.as_deref()).unwrap();
    }
}
