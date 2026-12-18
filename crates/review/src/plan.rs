//! Planning a review: which reviewers run, what each covers, and their prompts.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use bruh_core::provider::ProviderId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::gofmt::{self, path_str, quote};
use crate::lens::{Config, Lens, glob_regex, load_config, load_lenses, match_any};
use crate::model::{Assignment, RecheckThread, Report, Run, Target};
use crate::prompt::{earlier_findings, owns_finding, rechecked_threads, reviewer_prompt};
use crate::report::lens_base;
use crate::target::{FileChange, TargetSpec, changed_files, git, hex, pin_target_with, rev_parse};
use crate::{
    Error, Result, Tooling, io_error, mkdir_all, read_file, read_json, write_file, write_json,
};

/// A provider, model and effort for an agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChoice {
    pub provider: ProviderId,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl ModelChoice {
    /// `<provider-type/instance/model effort>`, as `run.json` and the report name a reviewer.
    pub fn label(&self) -> String {
        match &self.effort {
            Some(e) if !e.is_empty() => format!("{}/{} {e}", self.provider, self.model),
            _ => format!("{}/{}", self.provider, self.model),
        }
    }
}

/// One planned reviewer: an agent reads `prompt` and writes `result`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedReviewer {
    /// The reviewer's name in run.json and the report: the lens, with .rN for a replica.
    pub name: String,
    pub lens: String,
    /// The changed paths it reviews.
    pub scope: Vec<String>,
    /// Absolute path of its prompt.
    pub prompt: String,
    /// Absolute path of the result file it writes.
    pub result: String,
    /// Suggested agent name, unique to this run.
    pub agent: String,
    /// Who reviews; `None` leaves the choice to whoever runs the plan.
    pub model: Option<ModelChoice>,
}

/// A review's plan: what [`plan`] wrote to the run directory. Only the models may change
/// between planning and running it; [`Plan::check`] refuses anything else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub run_dir: String,
    /// The run's id; agent names include it.
    pub id: String,
    pub target: Target,
    pub reviewers: Vec<PlannedReviewer>,
    /// Suggested name for the verifier agent.
    pub verifier_agent: String,
    pub verifier: Option<ModelChoice>,
    pub warnings: Vec<String>,
    /// sha256 over everything but the models, the prompts' contents included.
    pub digest: String,
}

#[derive(Serialize)]
struct DigestInput<'a> {
    run_dir: &'a str,
    id: &'a str,
    target: &'a Target,
    reviewers: Vec<DigestReviewer<'a>>,
    verifier_agent: &'a str,
    warnings: &'a [String],
}

#[derive(Serialize)]
struct DigestReviewer<'a> {
    name: &'a str,
    lens: &'a str,
    scope: &'a [String],
    prompt: &'a str,
    prompt_sha256: String,
    result: &'a str,
    agent: &'a str,
}

impl Plan {
    /// The plan of an existing run directory, every model set to `model`.
    pub fn from_run_dir(run_dir: &Path, model: Option<ModelChoice>) -> Result<Plan> {
        let dir = gofmt::abs(run_dir).map_err(|e| io_error("abs", run_dir, &e))?;
        let run: Run = read_json(&dir.join("run.json"))?;
        Plan::from_run(&dir, &run, model)
    }

    fn from_run(dir: &Path, run: &Run, model: Option<ModelChoice>) -> Result<Plan> {
        let mut plan = Plan {
            run_dir: path_str(dir),
            id: run.id.clone(),
            target: run.target.clone(),
            reviewers: run
                .reviewers
                .iter()
                .map(|a| PlannedReviewer {
                    name: a.name.clone(),
                    lens: a.lens.clone(),
                    scope: a.scope.clone(),
                    prompt: path_str(&gofmt::join_path(dir, &a.prompt)),
                    result: path_str(&gofmt::join_path(dir, &a.result)),
                    agent: a.agent.clone(),
                    model: model.clone(),
                })
                .collect(),
            verifier_agent: agent_name(&run.id, "verifier"),
            verifier: model,
            warnings: run.warnings.clone(),
            digest: String::new(),
        };
        plan.digest = plan.compute_digest()?;
        Ok(plan)
    }

    fn compute_digest(&self) -> Result<String> {
        let mut reviewers = Vec::new();
        for r in &self.reviewers {
            let prompt = read_file(Path::new(&r.prompt))?;
            reviewers.push(DigestReviewer {
                name: &r.name,
                lens: &r.lens,
                scope: &r.scope,
                prompt: &r.prompt,
                prompt_sha256: hex(&Sha256::digest(&prompt)),
                result: &r.result,
                agent: &r.agent,
            });
        }
        let input = DigestInput {
            run_dir: &self.run_dir,
            id: &self.id,
            target: &self.target,
            reviewers,
            verifier_agent: &self.verifier_agent,
            warnings: &self.warnings,
        };
        let data = serde_json::to_vec(&input).map_err(|e| Error::from(e.to_string()))?;
        Ok(hex(&Sha256::digest(&data)))
    }

    /// Refuses a plan whose lenses, scopes or prompts changed since it was made.
    pub fn check(&self) -> Result<()> {
        if self.compute_digest()? != self.digest {
            return Err(Error::from(
                "the plan does not match its digest: only the reviewers' and the verifier's models may change",
            ));
        }
        Ok(())
    }

    /// Who reviewed what, as merge records it: reviewer name to `<provider/model effort>`.
    pub fn reviewer_labels(&self) -> BTreeMap<String, String> {
        self.reviewers
            .iter()
            .filter_map(|r| Some((r.name.clone(), r.model.as_ref()?.label())))
            .collect()
    }
}

/// What to review and how.
#[derive(Clone, Debug)]
pub struct PlanOptions {
    pub repo_root: PathBuf,
    pub target: TargetSpec,
    /// The run directory, new or empty; a new temporary directory when `None`.
    pub out: Option<PathBuf>,
    /// What the change claims to do, in addition to the PR or commit text.
    pub intent: Option<String>,
    /// An earlier report.json: review what changed since, and re-check its open findings.
    pub previous: Option<PathBuf>,
    /// Repository lenses to run on the whole change whatever their applies globs match.
    pub lenses: Vec<String>,
    /// Independent reviewers per lens, 1 to 5; the config's (default 1) when `None`.
    pub replicas: Option<i64>,
    /// Every reviewer's and the verifier's model; by default the caller's.
    pub model: Option<ModelChoice>,
    /// Agents in the caller's agent tree: the run's id differs from any review's id among
    /// them, since agent names carry it.
    pub taken_agent_names: Vec<String>,
    pub tooling: Tooling,
    /// Plan a run that will be posted: list the PR's open bruh review threads once the
    /// target is pinned, and give each to the reviewer that re-checks it (RFC 0023).
    pub recheck: Option<Recheck>,
    /// The `gh` program that resolves a PR; `gh` on the PATH when `None`.
    pub gh: Option<PathBuf>,
    /// GitLab's address and token when resolving a GitLab MR; read from the environment or
    /// `glab` config when `None`.
    pub gitlab: Option<crate::GitLab>,
}

/// Where a posting run's plan reads the PR's open threads.
#[derive(Clone, Debug, Default)]
pub struct Recheck {
    /// GitHub's address and token; [`GitHub::from_env`](crate::GitHub::from_env) when `None`.
    pub github: Option<crate::GitHub>,
    /// GitLab's address and token; [`GitLab::resolve`](crate::GitLab::resolve) when `None`.
    pub gitlab: Option<crate::GitLab>,
    /// owner/name; else the pinned PR's, CI's or the origin remote's.
    pub repo: Option<String>,
}

impl PlanOptions {
    pub fn new(repo_root: impl Into<PathBuf>, target: TargetSpec, tooling: Tooling) -> PlanOptions {
        PlanOptions {
            repo_root: repo_root.into(),
            target,
            out: None,
            intent: None,
            previous: None,
            lenses: Vec::new(),
            replicas: None,
            model: None,
            taken_agent_names: Vec::new(),
            tooling,
            recheck: None,
            gh: None,
            gitlab: None,
        }
    }
}

/// Pins the target, loads the configuration and lenses, plans the reviewers, and writes
/// `run.json` and one prompt per reviewer into the run directory.
pub fn plan(opts: &PlanOptions) -> Result<Plan> {
    let replicas = opts.replicas.unwrap_or(0);
    if !(0..=5).contains(&replicas) {
        return Err(Error::from("--replicas must be 1 to 5"));
    }
    let root = gofmt::abs(&opts.repo_root).map_err(|e| io_error("abs", &opts.repo_root, &e))?;
    let out = match &opts.out {
        Some(o) => gofmt::abs(o).map_err(|e| io_error("abs", o, &e))?,
        None => temp_run_dir()?,
    };
    if std::fs::read_dir(&out).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(Error::from(format!(
            "{} is not empty; use a new run directory",
            out.display()
        )));
    }
    let run = init(opts, &root, &out, replicas)?;
    Plan::from_run(&out, &run, opts.model.clone())
}

/// A new directory like Go's os.MkdirTemp("", "bruh-review-").
fn temp_run_dir() -> Result<PathBuf> {
    let base = std::env::temp_dir();
    for _ in 0..10_000 {
        let mut b = [0u8; 4];
        getrandom::fill(&mut b).map_err(|e| Error::from(e.to_string()))?;
        let dir = base.join(format!("bruh-review-{}", u32::from_le_bytes(b)));
        // private, as Go's os.MkdirTemp makes it
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        match b.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io_error("mkdirtemp", &dir, &e)),
        }
    }
    Err(Error::from("mkdirtemp: too many attempts"))
}

fn init(o: &PlanOptions, root: &Path, out: &Path, replicas: i64) -> Result<Run> {
    let mut cfg = load_config(root)?;
    if replicas > 0 {
        cfg.replicas = replicas;
    }
    let (core, repo) = load_lenses(&o.tooling, root, &cfg)?;
    if !o.lenses.is_empty() {
        cfg.force = BTreeSet::new();
        let have: Vec<&str> = repo.iter().map(|l| l.name.as_str()).collect();
        for name in &o.lenses {
            if !have.contains(&name.as_str()) {
                return Err(Error::from(format!(
                    "--lens {name}: not a repository lens (have: {})",
                    have.join(", ")
                )));
            }
            cfg.force.insert(name.clone());
        }
    }
    let gh = o.gh.as_deref().map_or("gh".to_string(), path_str);
    let gl = o
        .gitlab
        .as_ref()
        .or_else(|| o.recheck.as_ref().and_then(|r| r.gitlab.as_ref()));
    let (target, mut intent) = pin_target_with(root, &o.target, &gh, gl)?;
    if let Some(i) = o.intent.as_deref().filter(|i| !i.is_empty()) {
        intent = format!("{i}\n\n{intent}").trim().to_string();
    }
    let files = changed_files(root, &target)?;
    let id = new_run_id(&o.taken_agent_names, o.previous.as_deref())?;
    let mut run = Run {
        version: 1,
        id,
        repo_root: path_str(root),
        target,
        intent,
        blocking: cfg.blocking.name().to_string(),
        lens_blocking: cfg
            .lens_blocking
            .iter()
            .map(|(l, s)| (l.clone(), s.name().to_string()))
            .collect(),
        verify_from: cfg.verify_from.name().to_string(),
        started: gofmt::rfc3339(gofmt::now().0),
        ..Run::default()
    };
    let mut kept = Vec::new();
    for f in &files {
        let mut keep = false;
        for path in f.paths() {
            run.changed.push(path.clone());
            if match_any(&cfg.ignore, path).is_some() {
                run.ignored.push(path.clone());
            } else {
                keep = true;
            }
        }
        if keep {
            run.diff_lines += f.lines;
            kept.push(f.clone());
        }
    }
    let mut prev = None;
    if let Some(previous) = &o.previous {
        let p: Report = read_json(previous).map_err(|e| format!("--previous: {e}"))?;
        if p.target.kind == "worktree" || run.target.kind == "worktree" {
            return Err(Error::from(
                "a delta review needs commits on both sides; the previous or current target is a working tree",
            ));
        }
        run.previous = path_str(&gofmt::abs(previous).unwrap_or_else(|_| previous.clone()));
        // Pinned to a full sha: it goes into the reviewers' commands.
        run.delta_base = rev_parse(root, &p.target.head)
            .map_err(|e| format!("--previous: reviewed head: {e}"))?;
        prev = Some(p);
    }
    let mut titles = BTreeMap::new();
    for l in core.iter().chain(&repo) {
        for r in &l.rules {
            titles.insert(r.id.clone(), r.title.clone());
        }
    }
    run.rule_titles = Some(titles);
    run.warnings = stale_globs(root, &run.target.head, &repo);
    if cfg.chunk_lines_configured {
        run.warnings.push(
            "config chunk_lines is obsolete and ignored; each lens reviews its entire scope".into(),
        );
    }
    run.reviewers = plan_assignments(&core, &repo, &cfg, &kept);
    if run.reviewers.is_empty() {
        return Err(Error::from(
            "nothing to review: no changed files outside the ignore globs",
        ));
    }
    if let Some(r) = &o.recheck {
        run.threads = Some(open_threads(r, root, &run)?);
    }
    if let (Some(p), Some(previous)) = (&prev, &o.previous) {
        plan_carry(root, &mut run, p, previous)?;
    }
    let mut by_agent: HashMap<String, String> = HashMap::new();
    for a in &mut run.reviewers {
        a.agent = agent_name(&run.id, &a.name);
        if let Some(other) = by_agent.get(&a.agent) {
            return Err(Error::from(format!(
                "reviewers {other} and {} would share the agent name {}; rename a repository lens",
                a.name, a.agent
            )));
        }
        by_agent.insert(a.agent.clone(), a.name.clone());
    }
    for sub in ["prompts", "results"] {
        let d = out.join(sub);
        mkdir_all(&d)?;
    }
    let mut lens_by_name: HashMap<&str, Vec<Lens>> = HashMap::new();
    for l in &core {
        lens_by_name.insert(&l.name, vec![l.clone()]);
        lens_by_name.entry("core").or_default().push(l.clone());
    }
    for l in &repo {
        lens_by_name.insert(&l.name, vec![l.clone()]);
    }
    let out_str = path_str(out);
    for a in &run.reviewers {
        if Path::new(&a.prompt).parent() != Some(Path::new("prompts"))
            || Path::new(&a.result).parent() != Some(Path::new("results"))
        {
            return Err(Error::from(format!(
                "reviewer {}: its files would be outside the run directory",
                quote(&a.name)
            )));
        }
        let lenses = lens_by_name
            .get(a.lens.as_str())
            .map(Vec::as_slice)
            .unwrap_or_default();
        let text = reviewer_prompt(&out_str, &o.tooling, &run, a, lenses, prev.as_ref(), &files);
        write_file(&out.join(&a.prompt), text.as_bytes())?;
    }
    write_json(&out.join("run.json"), &run)?;
    Ok(run)
}

/// The PR's open bruh threads, each assigned to the reviewer whose prompt lists it.
fn open_threads(r: &Recheck, root: &Path, run: &Run) -> Result<Vec<RecheckThread>> {
    if run.target.kind != "pr" {
        return Err(Error::from(format!(
            "a review to post needs a PR; this one reviews {}",
            run.target.describe()
        )));
    }
    let rep = Report {
        target: run.target.clone(),
        ..Report::default()
    };
    let pr = run.target.pr;
    let is_gl = r.gitlab.is_some()
        || (r.github.is_none()
            && crate::gitlab::is_gitlab_repo_or_remote(
                r.repo.as_deref().or(Some(run.target.repo.as_str())),
                Some(root),
            ));
    let threads = if is_gl {
        let loc = crate::gitlab::locator_for(
            r.repo.as_deref(),
            Some(run.target.repo.as_str()),
            r.gitlab.as_ref(),
            Some(root),
        )?;
        let g = crate::gitlab::gitlab_client(r.gitlab.as_ref(), &loc)?;
        let list = async move {
            let mr = crate::gitlab::get_mr(&g, &loc.project, pr).await?;
            crate::gitlab::list_mr_threads(&g, &loc.project, pr, &mr.web_url).await
        };
        match tokio::runtime::Handle::try_current() {
            Ok(h) => tokio::task::block_in_place(|| h.block_on(list)),
            Err(_) => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| Error::from(e.to_string()))?
                .block_on(list),
        }
        .map_err(|e| Error::from(format!("listing the PR's open review threads: {e}")))?
    } else {
        let repo = crate::github::repo_for(
            r.repo.as_deref(),
            &rep,
            crate::github::env_repository(r.github.as_ref()).as_deref(),
            Some(root),
        )?;
        let g = crate::github::github(r.github.as_ref())?;
        let list = async move { crate::pr::list_threads(&g, &repo, pr).await };
        // plan is synchronous; the harness runs it on a blocking thread of its runtime.
        match tokio::runtime::Handle::try_current() {
            Ok(h) => h.block_on(list),
            Err(_) => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| Error::from(e.to_string()))?
                .block_on(list),
        }
        .map_err(|e| Error::from(format!("listing the PR's open review threads: {e}")))?
    };
    Ok(threads
        .into_iter()
        .filter(|t| !t.resolved)
        .map(|t| {
            let reviewer = run
                .reviewers
                .iter()
                .find(|a| a.rules.contains(&t.rule) && owns_finding(run, a, &t.path))
                .map(|a| a.name.clone())
                .unwrap_or_default();
            RecheckThread {
                id: t.id,
                rule: t.rule,
                path: t.path,
                line: t.line,
                severity: t.severity,
                title: t.title,
                reviewer,
            }
        })
        .collect())
}

/// A delta review's carried coverage: gives each reviewer, as `carry`, the scope files whose
/// tree entry is the same at `delta_base` and the reviewed head, that the previous report's
/// lens of the same name covered, and that hold no earlier open finding or open thread this
/// reviewer re-checks. Nothing carries without the previous run's `run.json`.
pub(crate) fn plan_carry(root: &Path, run: &mut Run, prev: &Report, previous: &Path) -> Result<()> {
    let dir = previous.parent().unwrap_or(Path::new("."));
    let Ok(prev_run) = read_json::<Run>(&dir.join("run.json")) else {
        return Ok(());
    };
    // A run.json that is not the report's run would lend it the wrong scopes.
    if rev_parse(root, &prev_run.target.head).ok().as_ref() != Some(&run.delta_base) {
        return Ok(());
    }
    run.previous_run = prev_run.id.clone();
    let covered = previous_coverage(prev, &prev_run);
    if covered.is_empty() {
        return Ok(());
    }
    let changed = changed_between(root, &run.delta_base, &run.target.head).map_err(|e| {
        format!(
            "--previous: comparing {} with the reviewed head: {e}",
            run.delta_base
        )
    })?;
    let carries: Vec<Vec<String>> = run
        .reviewers
        .iter()
        .map(|a| {
            let Some(covered) = covered.get(&a.lens) else {
                return Vec::new();
            };
            let held: HashSet<&str> = earlier_findings(run, a, prev)
                .map(|f| f.path.as_str())
                .chain(rechecked_threads(run, a).map(|t| t.path.as_str()))
                .collect();
            a.scope
                .iter()
                .filter(|p| {
                    covered.contains(*p) && !changed.contains(*p) && !held.contains(p.as_str())
                })
                .cloned()
                .collect()
        })
        .collect();
    for (a, carry) in run.reviewers.iter_mut().zip(carries) {
        a.carry = carry;
    }
    Ok(())
}

/// What each lens of the previous report covered: the files every one of its reviewers
/// (replicas included) had in scope and did not leave missing, carried ones included. A
/// lens with a failed reviewer, or one whose scope `prev_run` does not record (a reviewer
/// of another run merged into the report), covered nothing.
fn previous_coverage(prev: &Report, prev_run: &Run) -> HashMap<String, BTreeSet<String>> {
    let mut lenses: HashMap<String, Option<BTreeSet<String>>> = HashMap::new();
    let mut narrow =
        |lens: &str, files: Option<BTreeSet<String>>| match lenses.entry(lens.to_string()) {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(files);
            }
            std::collections::hash_map::Entry::Occupied(mut e) => {
                let have = e.get_mut();
                match (have.as_mut(), files) {
                    (Some(h), Some(f)) => h.retain(|p| f.contains(p)),
                    _ => *have = None,
                }
            }
        };
    for l in &prev.lenses {
        // `<name>@<run id>` when the report merged runs that share reviewer names.
        let (name, own) = match l.name.rsplit_once('@') {
            Some((name, id)) => (name, id == prev_run.id),
            None => (l.name.as_str(), true),
        };
        let a = prev_run.reviewers.iter().find(|a| own && a.name == name);
        match a {
            Some(a) if l.error.is_empty() => narrow(
                &a.lens,
                Some(
                    a.scope
                        .iter()
                        .filter(|p| !l.missing.contains(p))
                        .cloned()
                        .collect(),
                ),
            ),
            Some(a) => narrow(&a.lens, None),
            None => narrow(lens_base(name), None),
        }
    }
    for a in &prev_run.reviewers {
        let merged = format!("{}@{}", a.name, prev_run.id);
        if !prev
            .lenses
            .iter()
            .any(|l| l.name == a.name || l.name == merged)
        {
            narrow(&a.lens, None);
        }
    }
    lenses
        .into_iter()
        .filter_map(|(lens, files)| Some((lens, files?)))
        .collect()
}

/// The paths whose tree entry differs between two commits: blob, mode or type, added or
/// deleted. Renames are not followed: a renamed file differs under both names.
fn changed_between(
    root: &Path,
    from: &str,
    to: &str,
) -> std::result::Result<HashSet<String>, String> {
    let out = git(
        Some(root),
        &["diff-tree", "-r", "-z", "--no-renames", from, to],
    )?;
    let mut changed = HashSet::new();
    // :<old mode> <new mode> <old id> <new id> <status> NUL <path> NUL
    let mut records = out.split('\0');
    while let Some(meta) = records.next() {
        if meta.is_empty() {
            continue;
        }
        match (meta.starts_with(':'), records.next()) {
            (true, Some(path)) => changed.insert(path.to_string()),
            _ => return Err(format!("git diff-tree: unexpected record {}", quote(meta))),
        };
    }
    Ok(changed)
}

/// Decides which reviewers run and what each one covers.
pub(crate) fn plan_assignments(
    core: &[Lens],
    repo: &[Lens],
    cfg: &Config,
    files: &[FileChange],
) -> Vec<Assignment> {
    let files: Vec<&FileChange> = files
        .iter()
        .filter(|f| f.paths().any(|p| match_any(&cfg.ignore, p).is_none()))
        .collect();
    let scope: Vec<String> = files
        .iter()
        .flat_map(|f| f.paths())
        .filter(|p| match_any(&cfg.ignore, p).is_none())
        .cloned()
        .collect();
    let total: i64 = files.iter().map(|f| f.lines).sum();
    let mut out = Vec::new();
    let mut add = |name: &str, lenses: &[&Lens], reason: String, paths: &[String]| {
        let mut rule_files = Vec::new();
        let mut rules = Vec::new();
        let mut source = "core";
        for l in lenses {
            rule_files.extend(l.files.iter().map(|f| f.path.clone()));
            rules.extend(l.rules.iter().map(|r| r.id.clone()));
            if l.source == "repo" {
                source = "repo";
            }
        }
        for r in 1..=cfg.replicas.max(1) {
            let n = if cfg.replicas > 1 {
                format!("{name}.r{r}")
            } else {
                name.to_string()
            };
            out.push(Assignment {
                prompt: format!("prompts/{n}.md"),
                result: format!("results/{n}.json"),
                name: n,
                lens: name.to_string(),
                source: source.to_string(),
                files: rule_files.clone(),
                reason: reason.clone(),
                scope: paths.to_vec(),
                rules: rules.clone(),
                ..Assignment::default()
            });
        }
    };
    if scope.is_empty() {
        return Vec::new();
    }
    if total < cfg.combine_core_below_lines {
        let all: Vec<&Lens> = core.iter().collect();
        add(
            "core",
            &all,
            format!("always; {total} changed lines, so the core lenses run as one reviewer"),
            &scope,
        );
    } else {
        for l in core {
            add(&l.name, &[l], "always".to_string(), &scope);
        }
    }
    for l in repo {
        if cfg.force.contains(&l.name) {
            add(
                &l.name,
                &[l],
                "requested for the whole change".to_string(),
                &scope,
            );
            continue;
        }
        let mut matched = Vec::new();
        let mut matched_files = 0;
        let mut globs = BTreeSet::new();
        for f in &files {
            let mut applies = false;
            for p in f.paths().filter(|p| match_any(&cfg.ignore, p).is_none()) {
                if let Some(g) = match_any(&l.applies, p) {
                    applies = true;
                    globs.insert(g);
                }
            }
            if applies {
                matched_files += 1;
                matched.extend(
                    f.paths()
                        .filter(|p| match_any(&cfg.ignore, p).is_none())
                        .cloned(),
                );
            }
        }
        if matched.is_empty() {
            continue;
        }
        let gs: Vec<&str> = globs.into_iter().collect();
        add(
            &l.name,
            &[l],
            format!("{matched_files} changed files match {}", gs.join(", ")),
            &matched,
        );
    }
    out
}

/// The repository lens globs that match no file in the reviewed tree. A mistyped glob
/// would otherwise drop its lens without a word, so every plan and report says so.
fn stale_globs(root: &Path, head: &str, repo: &[Lens]) -> Vec<String> {
    let Ok(out) = git(Some(root), &["ls-tree", "-r", "--name-only", "-z", head]) else {
        return Vec::new();
    };
    let files: Vec<&str> = out.trim_end_matches('\0').split('\0').collect();
    let mut warnings = Vec::new();
    for l in repo {
        for g in &l.applies {
            let Ok(re) = glob_regex(g) else { continue };
            if !files.iter().any(|f| re.is_match(f)) {
                warnings.push(format!(
                    "lens {}: applies glob {} matches no file in the reviewed tree",
                    l.name,
                    quote(g)
                ));
            }
        }
    }
    warnings
}

/// A short random id that no review among the caller's agents has used, nor the previous
/// review a re-review follows: agent names include it.
pub(crate) fn new_run_id(agent_names: &[String], previous: Option<&Path>) -> Result<String> {
    let mut taken: HashSet<String> = HashSet::new();
    for name in agent_names {
        if name.len() > 7
            && name.starts_with("cr")
            && name.as_bytes()[6] == b'-'
            && let Some(id) = name.get(2..6)
        {
            taken.insert(id.to_string());
        }
    }
    if let Some(previous) = previous {
        let dir = previous.parent().unwrap_or(Path::new("."));
        if let Ok(prev) = read_json::<Run>(&dir.join("run.json")) {
            taken.insert(prev.id);
        }
    }
    for _ in 0..1000 {
        let mut b = [0u8; 2];
        getrandom::fill(&mut b).map_err(|e| Error::from(e.to_string()))?;
        let id = hex(&b);
        if !taken.contains(&id) {
            return Ok(id);
        }
    }
    Err(Error::from(format!(
        "no free review id: {} are taken in this agent tree",
        taken.len()
    )))
}

/// Unique per run, so reviews running side by side in one agent tree do not collide.
pub(crate) fn agent_name(id: &str, role: &str) -> String {
    format!("cr{id}-{}", role.replace('.', "-"))
}
