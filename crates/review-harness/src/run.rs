//! Running a review: plan, start and await the reviewers, send an invalid
//! result back once, merge, verify, decide, render and post.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use bruh_agents::{Answer, Caller, Create, Owned, Unanswered};
use bruh_core::diagnostics::model_error;
pub use bruh_review::AgentResult;
use bruh_review::{
    AgentAttempt, AgentPhase, Error, ModelChoice, Plan, PlanOptions, PostOptions, Recheck, Report,
    Result, StatusOptions, Usage, Validation,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

use crate::env::{Env, default_target, parse_target};

/// The tools every reviewer and the verifier get.
pub const AGENT_TOOLS: [&str; 3] = ["bash", "read", "write"];

/// What to plan: `review.plan`'s arguments.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlanRequest {
    /// See [`parse_target`]; by default [`default_target`].
    pub target: Option<String>,
    pub intent: Option<String>,
    /// An earlier `report.json`, for a delta review.
    pub previous: Option<String>,
    /// Repository lenses to run on the whole change.
    pub lenses: Vec<String>,
    /// Independent reviewers per lens, 1 to 5.
    pub replicas: Option<i64>,
    /// Plan a review that will be posted to its PR: the reviewers re-check the PR's open
    /// bruh threads. `execute` with `post: true` plans so itself.
    pub post: bool,
}

/// What `execute` runs: a plan, or what to plan.
#[derive(Clone, Debug)]
pub enum Input {
    Plan(Box<Plan>),
    Request(PlanRequest),
}

impl Input {
    /// A plan has a digest; anything else is what to plan.
    pub fn from_json(value: serde_json::Value) -> Result<Input> {
        if value.get("digest").is_some() {
            serde_json::from_value(value)
                .map(|plan| Input::Plan(Box::new(plan)))
                .map_err(|e| Error::from(format!("not a review plan: {e}")))
        } else {
            serde_json::from_value(value)
                .map(Input::Request)
                .map_err(|e| Error::from(format!("bad plan options: {e}")))
        }
    }
}

/// `execute`'s second argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExecuteOptions {
    /// Run the verifier and decide; `false` returns the reviewer results for
    /// [`run_verifier`].
    pub verify: bool,
    /// Show the run in the PR's summary and post it at the end (RFC 0023).
    pub post: bool,
}

impl Default for ExecuteOptions {
    fn default() -> Self {
        ExecuteOptions {
            verify: true,
            post: false,
        }
    }
}

/// `execute` with `verify: false`: what [`run_verifier`] takes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reviewed {
    pub run: String,
    pub reviewers: Vec<AgentResult>,
    /// The plan's verifier model; the caller's when `None`.
    pub verifier: Option<ModelChoice>,
    pub verifier_agent: String,
    /// What the reviewers spent.
    pub usage: Usage,
    /// When `execute` began, Unix seconds.
    pub started: i64,
}

/// A decided review.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decided {
    pub run: String,
    pub verdict: String,
    pub report_md: String,
    pub report: Report,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier: Option<AgentResult>,
    /// Why the report is unverified although findings needed verifying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_error: Option<String>,
    /// The review of new inline findings, when posting made one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_url: Option<String>,
    /// The PR's summary comment, when posting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_url: Option<String>,
    /// Why posting failed; the review itself stands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_error: Option<String>,
    /// The PR moved past the reviewed commit, so nothing was posted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    /// Summary and posting progress, when posting.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub log: String,
}

/// What `execute` returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Executed {
    Decided(Box<Decided>),
    Reviewed(Box<Reviewed>),
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// Run blocking review work (git, the file system) off the async workers.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::from(format!("review step failed: {e}")))?
}

/// The calling agent's model: what every reviewer and the verifier default to.
pub fn caller_model(caller: &Caller) -> Result<ModelChoice> {
    let settings = caller
        .settings()
        .ok_or_else(|| Error::from("the calling agent has no model selection"))?;
    Ok(ModelChoice {
        provider: settings.provider,
        model: settings.model,
        effort: settings.effort,
    })
}

/// Plans a review of the repository containing `cwd`, every model the caller's.
pub async fn plan(caller: &Caller, cwd: &Path, request: PlanRequest, env: &Env) -> Result<Plan> {
    let model = caller_model(caller)?;
    let taken = caller.agent_names();
    let cwd = cwd.to_path_buf();
    let env = env.clone();
    blocking(move || {
        env.prepare()?;
        let root = bruh_review::repo_root(&cwd)?;
        let target = match &request.target {
            Some(text) => parse_target(text)?,
            None => default_target(&root),
        };
        let out = env.new_run_dir()?;
        let mut options = PlanOptions::new(&root, target, env.tooling.clone());
        options.out = Some(out);
        options.intent = request.intent;
        options.previous = request.previous.map(PathBuf::from);
        options.lenses = request.lenses;
        options.replicas = request.replicas;
        options.model = Some(model);
        options.taken_agent_names = taken;
        options.gh = env.gh.clone();
        options.gitlab = env.gitlab.clone();
        if request.post {
            options.recheck = Some(Recheck {
                github: env.github.clone(),
                gitlab: env.gitlab.clone(),
                repo: None,
            });
        }
        bruh_review::plan(&options)
    })
    .await
}

/// The run's repository root, from its `run.json`.
fn repo_root_of(run_dir: &Path) -> Result<PathBuf> {
    #[derive(Deserialize)]
    struct RunRoot {
        repo_root: String,
    }
    let path = run_dir.join("run.json");
    let data =
        std::fs::read(&path).map_err(|e| Error::from(format!("open {}: {e}", path.display())))?;
    let run: RunRoot = serde_json::from_slice(&data)
        .map_err(|e| Error::from(format!("{}: {e}", path.display())))?;
    Ok(PathBuf::from(run.repo_root))
}

/// The agents one review started: their answers are awaited here, with
/// best-effort deletion when the review ends, even on cancellation. A failed
/// delete may leave a reviewer in the table; dropping its ownership still
/// stops the turn. Unaccepted deletion replies can replay on reopen.
struct Crew {
    caller: Caller,
    agents: Mutex<Vec<String>>,
    answers: Mutex<Vec<Option<Answer>>>,
    owned: Mutex<Vec<Owned>>,
    /// Spend carried in from earlier steps (`run_verifier`'s reviewers).
    base: Usage,
    since: i64,
}

impl Crew {
    fn new(caller: Caller, base: Usage, since: i64) -> Self {
        Crew {
            caller,
            agents: Mutex::default(),
            answers: Mutex::default(),
            owned: Mutex::default(),
            base,
            since,
        }
    }

    /// Hold an answer to await; its slot.
    fn hold(&self, answer: Answer) -> usize {
        let mut answers = self.answers.lock().unwrap();
        answers.push(Some(answer));
        answers.len() - 1
    }

    async fn answer(&self, slot: usize) -> std::result::Result<String, Unanswered> {
        std::future::poll_fn(|cx| {
            let mut answers = self.answers.lock().unwrap();
            let answer = answers[slot].as_mut().expect("awaited once");
            let polled = std::pin::Pin::new(answer).poll(cx);
            if polled.is_ready() {
                answers[slot] = None;
            }
            polled
        })
        .await
    }

    /// What the review has spent: the carried spend, and every agent it started.
    fn usage(&self) -> Usage {
        let mut usage = self.base;
        usage.since = Some(self.since);
        for name in self.agents.lock().unwrap().iter() {
            usage.agents += 1;
            if let Some(cost) = self.caller.cost(name) {
                usage.requests += i64::from(cost.steps);
                usage.input += cost.input() as i64;
                usage.cached_input += cost.cached_input as i64;
                usage.cache_write += cost.cache_write as i64;
                usage.output += cost.output as i64;
            } else {
                // Shutdown can remove the table before the last answer arrives.
                // A missing counter is not evidence that no requests ran.
                usage.incomplete = true;
            }
        }
        usage
    }

    /// Start `name` on `model` with `Read <prompt> and follow it.`, await it,
    /// validate `result`, and send an invalid or missing result back once.
    async fn run_agent(
        &self,
        name: &str,
        agent: &str,
        model: ModelChoice,
        cwd: PathBuf,
        prompt: &str,
        result: &str,
    ) -> AgentResult {
        let mut outcome = AgentResult {
            name: name.to_string(),
            agent: agent.to_string(),
            model: model.clone(),
            result: result.to_string(),
            valid: false,
            message: String::new(),
            resent: false,
            attempts: Vec::new(),
        };
        let request = Create {
            name: agent.to_string(),
            provider: Some(model.provider),
            model: Some(model.model),
            effort: model.effort,
            cwd,
            computer: None,
            tools: Some(AGENT_TOOLS.iter().map(|t| t.to_string()).collect()),
        };
        let started = match self
            .caller
            .create_with_task(request, &format!("Read {prompt} and follow it."))
            .await
        {
            Ok(started) => started,
            Err(error) => {
                record(
                    &mut outcome,
                    AgentPhase::Create,
                    false,
                    format!("{agent} was not started: {}", model_error(&error)),
                );
                return outcome;
            }
        };
        record(&mut outcome, AgentPhase::Create, true, String::new());
        self.agents.lock().unwrap().push(agent.to_string());
        self.owned.lock().unwrap().push(started.owned);
        let slot = self.hold(started.answer);
        if let Err(Unanswered(why)) = self.answer(slot).await {
            record(&mut outcome, AgentPhase::Turn, false, why);
            return outcome;
        }
        record(&mut outcome, AgentPhase::Turn, true, String::new());
        let checked = check(result).await;
        finish(&mut outcome, AgentPhase::Validate, &checked);
        if outcome.valid {
            return outcome;
        }
        let back = match &checked {
            Ok(validation) => validation.message(),
            Err(error) => format!(
                "validate {result}: {error}\nWrite your result there as your prompt says, then validate it."
            ),
        };
        outcome.resent = true;
        let slot = match self.caller.ask(agent, &back) {
            Ok(answer) => self.hold(answer),
            Err(error) => {
                record(
                    &mut outcome,
                    AgentPhase::RepairRequest,
                    false,
                    format!("{agent} could not be asked again: {}", model_error(&error)),
                );
                return outcome;
            }
        };
        record(&mut outcome, AgentPhase::RepairRequest, true, String::new());
        if let Err(Unanswered(why)) = self.answer(slot).await {
            record(&mut outcome, AgentPhase::RepairTurn, false, why);
            return outcome;
        }
        record(&mut outcome, AgentPhase::RepairTurn, true, String::new());
        finish(
            &mut outcome,
            AgentPhase::RepairValidate,
            &check(result).await,
        );
        outcome
    }
}

/// Validate a result file off the async workers.
async fn check(result: &str) -> Result<Validation> {
    let path = PathBuf::from(result);
    blocking(move || bruh_review::validate(&path)).await
}

fn record(outcome: &mut AgentResult, phase: AgentPhase, success: bool, message: String) {
    if !message.is_empty() {
        outcome.message = message.clone();
    }
    outcome.attempts.push(AgentAttempt {
        phase,
        success,
        message,
    });
}

fn finish(outcome: &mut AgentResult, phase: AgentPhase, checked: &Result<Validation>) {
    let (valid, message) = match checked {
        Ok(validation) => (
            validation.is_valid(),
            validation.message().trim_end().to_string(),
        ),
        Err(error) => (false, error.to_string()),
    };
    outcome.valid = valid;
    record(outcome, phase, valid, message);
}

impl Drop for Crew {
    fn drop(&mut self) {
        for name in self.agents.get_mut().unwrap().drain(..) {
            let _ = self.caller.delete(&name);
        }
        // Take any ready rejections before dropping their live waiters. A
        // native take does not acknowledge the durable reply for recovery.
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        for answer in self.answers.get_mut().unwrap().iter_mut().flatten() {
            let _ = std::pin::Pin::new(answer).poll(&mut cx);
        }
    }
}

/// The run's checklist in the PR's summary while posting; failures after the
/// first update are logged, not fatal: the review itself goes on.
struct Status<'a> {
    run_dir: PathBuf,
    repo_root: PathBuf,
    labels: BTreeMap<String, String>,
    env: &'a Env,
    log: String,
}

impl Status<'_> {
    fn options(&self, usage: Usage) -> StatusOptions {
        StatusOptions {
            run_dir: self.run_dir.clone(),
            repo: None,
            repo_root: Some(self.repo_root.clone()),
            reviewers: self.labels.clone(),
            github: self.env.github.clone(),
            gitlab: self.env.gitlab.clone(),
            usage: Some(usage),
            hold: self.env.hold,
        }
    }

    async fn update(&mut self, usage: Usage) -> Result<()> {
        let options = self.options(usage);
        bruh_review::status(&options, &mut self.log)
            .await
            .map(|_| ())
    }

    async fn best_effort(&mut self, usage: Usage) {
        if let Err(error) = self.update(usage).await {
            self.log += &format!("summary not updated: {error}\n");
        }
    }

    /// The run failed after it took the summary: `error` status, and the summary says so.
    async fn failed(&mut self, usage: Usage, error: &Error) {
        let options = self.options(usage);
        if let Err(e) = bruh_review::fail(&options, &error.to_string(), &mut self.log).await {
            self.log += &format!("failure not reported on the PR: {e}\n");
        }
    }
}

/// Runs a review as `caller`: see `docs/specs/review.md`. Plans first when given
/// what to plan, and refuses a plan whose digest no longer matches.
pub async fn execute(
    caller: &Caller,
    cwd: &Path,
    input: Input,
    options: ExecuteOptions,
    env: &Env,
) -> Result<Executed> {
    if options.post && !options.verify {
        return Err(Error::from(
            "cannot combine post: true with verify: false; plan with post: true, run execute(..., {verify: false}), runVerifier(...), and then review.post(result)",
        ));
    }
    let since = now();
    let plan = match input {
        Input::Plan(plan) => {
            let plan = *plan;
            blocking(move || plan.check().map(|()| plan)).await?
        }
        Input::Request(mut request) => {
            // A posted run re-checks what is open on the PR.
            request.post |= options.post;
            plan(caller, cwd, request, env).await?
        }
    };
    let default = caller_model(caller)?;
    let run_dir = PathBuf::from(&plan.run_dir);
    let repo_root = repo_root_of(&run_dir)?;
    let crew = Crew::new(caller.clone(), Usage::default(), since);
    let models: Vec<ModelChoice> = plan
        .reviewers
        .iter()
        .map(|r| r.model.clone().unwrap_or_else(|| default.clone()))
        .collect();
    let labels: BTreeMap<String, String> = plan
        .reviewers
        .iter()
        .zip(&models)
        .map(|(r, m)| (r.agent.clone(), m.label()))
        .collect();
    let mut status = options.post.then(|| Status {
        run_dir: run_dir.clone(),
        repo_root: repo_root.clone(),
        labels: labels.clone(),
        env,
        log: String::new(),
    });
    if let Some(status) = &mut status {
        // Fails the review before any model is called when GitHub cannot be reached.
        status.update(crew.usage()).await?;
    }
    let mut running: futures_util::stream::FuturesUnordered<_> = plan
        .reviewers
        .iter()
        .zip(models)
        .map(|(r, model)| {
            crew.run_agent(
                &r.name,
                &r.agent,
                model,
                repo_root.clone(),
                &r.prompt,
                &r.result,
            )
        })
        .collect();
    let mut reviewers = Vec::new();
    while let Some(result) = running.next().await {
        if let Err(error) = bruh_review::save_outcome(&run_dir, &result) {
            if let Some(status) = &mut status {
                status.failed(crew.usage(), &error).await;
            }
            return Err(error);
        }
        reviewers.push(result);
        if let Some(status) = &mut status {
            status.best_effort(crew.usage()).await;
        }
    }
    drop(running);
    let order: Vec<&str> = plan.reviewers.iter().map(|r| r.name.as_str()).collect();
    reviewers.sort_by_key(|r| order.iter().position(|n| *n == r.name));
    if !options.verify {
        return Ok(Executed::Reviewed(Box::new(Reviewed {
            run: plan.run_dir.clone(),
            reviewers,
            verifier: plan.verifier.clone(),
            verifier_agent: plan.verifier_agent.clone(),
            usage: crew.usage(),
            started: since,
        })));
    }
    let verifier = plan.verifier.clone().unwrap_or(default);
    let concluded = conclude(
        &crew,
        vec![run_dir],
        labels,
        verifier,
        &plan.verifier_agent,
        repo_root,
        env,
        status.as_mut(),
    )
    .await;
    let mut decided = match concluded {
        Ok(decided) => decided,
        Err(error) => {
            if let Some(status) = &mut status {
                status.failed(crew.usage(), &error).await;
            }
            return Err(error);
        }
    };
    if let Some(mut status) = status {
        let options = PostOptions {
            report: PathBuf::from(&decided.run).join("report.json"),
            repo_root: Some(status.repo_root.clone()),
            github: env.github.clone(),
            gitlab: env.gitlab.clone(),
            usage: Some(crew.usage()),
            hold: env.hold,
            ..PostOptions::default()
        };
        // A failure is reported on the PR by post itself; a stale head posts nothing.
        match bruh_review::post(&options, &mut status.log).await {
            Ok(posted) => {
                decided.review_url = posted.review_url;
                decided.summary_url = posted.summary_url;
            }
            Err(error) => {
                decided.stale = error.is_stale();
                decided.post_error = Some(error.to_string());
            }
        }
        decided.log = status.log;
    }
    Ok(Executed::Decided(Box::new(decided)))
}

/// Merges, runs the verifier when findings need it, verifies, decides and
/// renders `report.md`.
#[allow(clippy::too_many_arguments)]
async fn conclude(
    crew: &Crew,
    run_dirs: Vec<PathBuf>,
    labels: BTreeMap<String, String>,
    verifier: ModelChoice,
    verifier_agent: &str,
    repo_root: PathBuf,
    env: &Env,
    mut status: Option<&mut Status<'_>>,
) -> Result<Decided> {
    let first = run_dirs[0].clone();
    let tooling = env.tooling.clone();
    let usage = crew.usage();
    let merged =
        blocking(move || bruh_review::merge(&run_dirs, &tooling, &labels, Some(usage))).await?;
    if let Some(status) = status.as_deref_mut() {
        status.best_effort(crew.usage()).await;
    }
    let mut decided_by = None;
    let mut verifier_error = None;
    let report = match &merged.verifier_prompt {
        None => merged.report,
        Some(prompt) => {
            let result = first.join("verification.json").display().to_string();
            let outcome = crew
                .run_agent(
                    "verifier",
                    verifier_agent,
                    verifier.clone(),
                    repo_root,
                    prompt,
                    &result,
                )
                .await;
            bruh_review::save_outcome(&first, &outcome)?;
            if outcome.valid {
                let dir = first.clone();
                let label = verifier.label();
                let usage = crew.usage();
                if let Err(error) =
                    blocking(move || bruh_review::verify(&dir, &label, Some(usage))).await
                {
                    verifier_error = Some(error.to_string());
                }
            } else {
                verifier_error = Some(outcome.failure());
            }
            let dir = first.clone();
            let saved = outcome.clone();
            let error = verifier_error.clone();
            let usage = crew.usage();
            let report = blocking(move || {
                bruh_review::record_verifier_outcome(&dir, &saved, error.as_deref(), Some(usage))
            })
            .await?;
            decided_by = Some(outcome);
            if let Some(status) = status {
                status.best_effort(crew.usage()).await;
            }
            report
        }
    };
    let report_md = bruh_review::render(&report);
    let path = first.join("report.md");
    std::fs::write(&path, &report_md)
        .map_err(|e| Error::from(format!("write {}: {e}", path.display())))?;
    Ok(Decided {
        run: first.display().to_string(),
        verdict: report.verdict.clone(),
        report_md,
        report,
        verifier: decided_by,
        verifier_error,
        review_url: None,
        summary_url: None,
        post_error: None,
        stale: false,
        log: String::new(),
    })
}

/// Merges one or more `execute(…, {verify: false})` results of one target, runs
/// the verifier, decides and renders. The first result's run directory holds
/// the report; the first's verifier model (else the caller's) verifies.
pub async fn run_verifier(caller: &Caller, results: Vec<Reviewed>, env: &Env) -> Result<Decided> {
    let Some(first) = results.first() else {
        return Err(Error::from(
            "nothing to verify: give one or more execute results",
        ));
    };
    let verifier = match &first.verifier {
        Some(model) => model.clone(),
        None => caller_model(caller)?,
    };
    let verifier_agent = first.verifier_agent.clone();
    let run_dirs: Vec<PathBuf> = results.iter().map(|r| PathBuf::from(&r.run)).collect();
    let repo_root = repo_root_of(&run_dirs[0])?;
    let since = results.iter().map(|r| r.started).min().unwrap_or_else(now);
    let mut base = Usage::default();
    let mut labels = BTreeMap::new();
    for result in &results {
        // Serialized execute results retain execution failures even after their agents
        // were deleted, including for results produced before outcome persistence.
        for reviewer in &result.reviewers {
            bruh_review::save_outcome(Path::new(&result.run), reviewer)?;
        }
        base.agents += result.usage.agents;
        base.incomplete |= result.usage.incomplete;
        base.requests += result.usage.requests;
        base.input += result.usage.input;
        base.cached_input += result.usage.cached_input;
        base.cache_write += result.usage.cache_write;
        base.output += result.usage.output;
        for reviewer in &result.reviewers {
            labels.insert(reviewer.agent.clone(), reviewer.model.label());
        }
    }
    let crew = Crew::new(caller.clone(), base, since);
    conclude(
        &crew,
        run_dirs,
        labels,
        verifier,
        &verifier_agent,
        repo_root,
        env,
        None,
    )
    .await
}

/// What [`post`] did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Posted {
    /// The review of new inline findings, when there were any.
    pub review_url: Option<String>,
    /// The PR's summary comment.
    pub summary_url: Option<String>,
    pub log: String,
}

/// Posts the run in `run` to its PR (RFC 0023): the summary, the `bruh/review`
/// status, a review of new inline findings, and fixed threads resolved. Refuses
/// a PR that moved past the reviewed commit ([`Error::is_stale`]). On GitHub a rate-limited
/// status write is only a warning in the log and leaves the commit's earlier status, so go by
/// the run's verdict.
pub async fn post(run: &Path, env: &Env) -> Result<Posted> {
    let options = PostOptions {
        report: run.join("report.json"),
        repo_root: Some(repo_root_of(run)?),
        github: env.github.clone(),
        gitlab: env.gitlab.clone(),
        hold: env.hold,
        ..PostOptions::default()
    };
    let mut log = String::new();
    let posted = bruh_review::post(&options, &mut log).await?;
    Ok(Posted {
        review_url: posted.review_url,
        summary_url: posted.summary_url,
        log,
    })
}
