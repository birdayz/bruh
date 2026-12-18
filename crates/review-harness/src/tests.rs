//! Reviews run end to end on scripted providers: reviewer agents write their
//! result files with tool calls, the verifier writes `verification.json`.

mod instances;
mod outcomes;
mod post;
mod script;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use bruh_agents::{Agents, Build, Factory, ROOT};
use bruh_core::Agent;
use bruh_core::event::EventTx;
use bruh_core::item::{Item, Role, Usage};
use bruh_core::provider::{Instance, ProviderId, Providers, Request, Response};
use bruh_core::session::{Meta, SessionRecord, SessionWriter};
use bruh_core::tool::ToolCtx;
use serde_json::{Value, json};

use crate::{Decided, Env, ExecuteOptions, Executed, Input, PlanRequest, Reviewed};

/// How the scripted reviewers and verifier behave.
#[derive(Clone, Default)]
pub(crate) struct Behaviour {
    /// Severity of the one finding each reviewer reports on its first scope file;
    /// none reports nothing.
    finding: Option<&'static str>,
    /// Write an invalid result first; how many times (more than once tests that
    /// a result is sent back only once).
    invalid: usize,
    /// The verifier's verdict on every finding.
    verdict: &'static str,
    /// Reviewers whose model calls fail.
    failing: Vec<&'static str>,
    /// Reviewers whose model calls never return.
    hanging: Vec<&'static str>,
}

#[derive(Debug, PartialEq, Eq)]
struct ModelRequest {
    agent: String,
    model: String,
    effort: Option<String>,
}

/// Every agent's model: reviewers, the verifier, and (for scripts) the root.
pub(crate) struct Scripted {
    behaviour: Behaviour,
    /// Requests each agent has received, by agent name.
    pub(crate) requests: Mutex<BTreeMap<String, Vec<String>>>,
    /// Every stream request received by this exact leaf, including tool followups.
    model_requests: Mutex<Vec<ModelRequest>>,
    /// Invalid results written so far, by agent.
    invalid: Mutex<BTreeMap<String, usize>>,
    /// The root's turns, for script tests: each returns these items.
    root: Mutex<Vec<Vec<Item>>>,
    /// Woken when a hanging reviewer's call arrives.
    pub(crate) hung: tokio::sync::Notify,
}

impl Scripted {
    pub(crate) fn new(behaviour: Behaviour) -> Arc<Self> {
        Arc::new(Scripted {
            behaviour,
            requests: Mutex::default(),
            model_requests: Mutex::default(),
            invalid: Mutex::default(),
            root: Mutex::default(),
            hung: tokio::sync::Notify::new(),
        })
    }

    pub(crate) fn root_steps(&self, steps: Vec<Vec<Item>>) {
        *self.root.lock().unwrap() = steps;
    }
}

const USAGE: Usage = Usage {
    input: 1000,
    cached_input: 400,
    cache_write: 0,
    output: 50,
    reasoning: 0,
};

fn agent_of(system: &str) -> Option<String> {
    let rest = system.split("You are the agent `").nth(1)?;
    Some(rest.split('`').next()?.to_string())
}

fn write_call(id: &str, path: &Path, content: &Value) -> Item {
    Item::ToolCall {
        id: id.into(),
        name: "write".into(),
        args: json!({ "path": path, "content": content.to_string() }).to_string(),
        opaque: None,
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// The run directory and reviewer name of `Read <dir>/prompts/<name>.md and follow it.`
fn task(text: &str) -> Option<(PathBuf, String)> {
    let path = text
        .split("Read ")
        .nth(1)?
        .split(" and follow it.")
        .next()?;
    let path = Path::new(path);
    let name = path.file_stem()?.to_str()?.to_string();
    Some((path.parent()?.parent()?.to_path_buf(), name))
}

impl Scripted {
    fn reviewer_result(&self, agent: &str, run_dir: &Path, name: &str, valid: bool) -> Value {
        let run = read_json(&run_dir.join("run.json"));
        let target = &run["target"];
        let reviewed = if target["kind"] == "worktree" {
            format!("worktree:{}", target["tree"].as_str().unwrap())
        } else {
            target["head"].as_str().unwrap().to_string()
        };
        let assignment = run["lenses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == name)
            .unwrap_or_else(|| panic!("{agent}: no reviewer {name} in run.json"));
        let scope: Vec<String> = assignment["scope"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap().to_string())
            .collect();
        let mut findings = Vec::new();
        if let Some(severity) = self.behaviour.finding {
            let rule = assignment["rules"][0].as_str().unwrap();
            findings.push(json!({
                "rule": rule,
                "severity": severity,
                "path": scope[0],
                "start_line": null,
                "line": 1,
                "title": format!("{name} found a problem"),
                "body": "It is wrong.",
                "evidence": "Line 1 shows it.",
                "fix": "Change line 1.",
            }));
        }
        json!({
            "lens": if valid { name } else { "not-this-lens" },
            "reviewed": reviewed,
            "scope": { "reviewed": scope, "not_reviewed": [] },
            "summary": format!("{name} reviewed the change."),
            "findings": findings,
        })
    }

    fn verification(&self, run_dir: &Path) -> Value {
        let report = read_json(&run_dir.join("report.json"));
        let target = &report["target"];
        let verdicts: Vec<Value> = report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                json!({
                    "id": f["id"],
                    "status": self.behaviour.verdict,
                    "duplicate_of": null,
                    "evidence": "Checked line 1.",
                })
            })
            .collect();
        json!({ "reviewed": target["head"], "verdicts": verdicts })
    }

    fn agent_turn(&self, agent: &str, items: &[Item]) -> Result<Vec<Item>> {
        if self.behaviour.failing.iter().any(|f| agent.ends_with(f)) {
            anyhow::bail!("deliberate failure");
        }
        if let Some(Item::ToolResult { .. }) = items.last() {
            return Ok(vec![Item::assistant("Done; the result is written.")]);
        }
        let request = items
            .iter()
            .rev()
            .find_map(|item| match item {
                Item::Message {
                    role: Role::User,
                    text,
                    ..
                } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default();
        self.requests
            .lock()
            .unwrap()
            .entry(agent.to_string())
            .or_default()
            .push(request.clone());
        let first = items
            .iter()
            .find_map(|item| match item {
                Item::Message {
                    role: Role::User,
                    text,
                    ..
                } => task(text),
                _ => None,
            })
            .expect("the first request is the task");
        let (run_dir, name) = first;
        if name == "verifier" {
            let path = run_dir.join("verification.json");
            return Ok(vec![write_call("v", &path, &self.verification(&run_dir))]);
        }
        let path = run_dir.join("results").join(format!("{name}.json"));
        let invalid = {
            let mut written = self.invalid.lock().unwrap();
            let count = written.entry(agent.to_string()).or_default();
            let invalid = *count < self.behaviour.invalid;
            if invalid {
                *count += 1;
            }
            invalid
        };
        let result = self.reviewer_result(agent, &run_dir, &name, !invalid);
        Ok(vec![write_call("w", &path, &result)])
    }
}

#[async_trait]
impl bruh_core::Provider for Scripted {
    fn name(&self) -> &str {
        "scripted"
    }
    fn default_model(&self) -> &str {
        "scripted-1"
    }
    async fn models(&self) -> Vec<String> {
        vec!["scripted-1".into(), "scripted-2".into()]
    }
    async fn effort_options(&self, _: &str) -> bruh_core::provider::EffortOptions {
        bruh_core::provider::EffortOptions {
            levels: vec!["low".into(), "high".into()],
            default: Some("low".into()),
        }
    }
    async fn stream(&self, req: Request<'_>, _: &EventTx) -> Result<Response> {
        let agent = agent_of(req.system);
        self.model_requests.lock().unwrap().push(ModelRequest {
            agent: agent.clone().unwrap_or_else(|| ROOT.into()),
            model: req.model.into(),
            effort: req.effort.map(str::to_owned),
        });
        let items = match agent {
            Some(agent) if self.behaviour.hanging.iter().any(|h| agent.ends_with(h)) => {
                self.hung.notify_one();
                std::future::pending().await
            }
            Some(agent) => self.agent_turn(&agent, req.items)?,
            None => {
                let mut root = self.root.lock().unwrap();
                anyhow::ensure!(!root.is_empty(), "the root has no more steps");
                root.remove(0)
            }
        };
        Ok(Response {
            items,
            usage: USAGE,
            ttft: None,
        })
    }
}

struct Fixture {
    providers: Providers,
}

#[async_trait]
impl Factory for Fixture {
    async fn build(&self, build: Build) -> Result<Agent> {
        let provider = self
            .providers
            .get(&build.spec.provider)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown provider instance {}", build.spec.provider))?;
        let mut agent = Agent::new(
            provider,
            build.tools,
            ToolCtx {
                cwd: build.spec.cwd,
            },
        )
        .with_system(format!("base prompt\n\n{}", build.preamble));
        if !build.spec.model.is_empty() {
            agent = agent.with_model(build.spec.model);
        }
        agent.set_effort(build.spec.effort)?;
        Ok(agent)
    }
    fn providers(&self) -> Option<Providers> {
        Some(self.providers.clone())
    }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        bruh_session_store::create_unlisted(path, meta)
    }
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        let (writer, loaded) = bruh_session_store::open_unlisted(path)?;
        Ok((writer, loaded.records))
    }
}

pub(crate) struct Session {
    pub(crate) agents: Agents,
    pub(crate) root: Agent,
    pub(crate) provider: Arc<Scripted>,
    alternate_provider: Arc<Scripted>,
    pub(crate) env: Env,
    pub(crate) repo: tempfile::TempDir,
    _home: tempfile::TempDir,
}

fn git(dir: &Path, args: &[&str]) {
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
}

/// A repository whose last commit changes `src/lib.rs`; the core lenses are one
/// reviewer for a change this small.
pub(crate) fn repository() -> tempfile::TempDir {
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

pub(crate) fn session(behaviour: Behaviour, script: bool) -> Session {
    let provider = Scripted::new(behaviour.clone());
    let alternate_provider = Scripted::new(behaviour);
    let mut providers = Providers::new();
    providers.register(provider.clone());
    providers.register(Arc::new(Instance::new(
        "review-account".into(),
        alternate_provider.clone(),
    )));
    let home = tempfile::tempdir().unwrap();
    let base = bruh_core::tools::builtin();
    if script {
        let tool = Arc::new(bruh_script::TypeScriptTool::default());
        base.register(tool.clone(), tool.definition()).unwrap();
    }
    let agents = Agents::new(
        Arc::new(Fixture { providers }),
        base.clone(),
        vec!["tasks".into()],
        bruh_agents::Limits::default(),
    );
    let env = Env::local(home.path(), Path::new("/usr/local/bin/bruh"));
    agents.add_agent_tools(Arc::new(crate::ReviewTools::new(env.clone())));
    agents.register_tools(&base, ROOT).unwrap();
    let repo = repository();
    let root = Agent::new(
        provider.clone(),
        base,
        ToolCtx {
            cwd: repo.path().into(),
        },
    )
    .with_system("base prompt");
    agents.attach_root(root.inbox(), Some(&home.path().join("sessions/root.jsonl")));
    Session {
        agents,
        root,
        provider,
        alternate_provider,
        env,
        repo,
        _home: home,
    }
}

impl Session {
    async fn execute(
        &self,
        input: Input,
        options: ExecuteOptions,
    ) -> bruh_review::Result<Executed> {
        let caller = self.agents.caller(ROOT);
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            crate::execute(&caller, self.repo.path(), input, options, &self.env),
        )
        .await
        .expect("the review never finished")
    }

    fn head(&self) -> PlanRequest {
        PlanRequest {
            target: Some("HEAD".into()),
            ..PlanRequest::default()
        }
    }

    fn requests(&self, suffix: &str) -> Vec<String> {
        self.provider
            .requests
            .lock()
            .unwrap()
            .iter()
            .find(|(agent, _)| agent.ends_with(suffix))
            .map(|(_, requests)| requests.clone())
            .unwrap_or_default()
    }

    fn inbox_replies(&self) -> Vec<String> {
        self.root.inbox().pending_users()
    }

    fn assert_alternate_review_requests_and_persistence(&self, children: usize) {
        let expected = ProviderId::new("scripted", "review-account");
        assert_eq!(
            self.root.provider_id(),
            ProviderId::default_instance("scripted")
        );
        assert!(
            self.provider.requests.lock().unwrap().is_empty(),
            "review work reached the caller's account"
        );
        assert!(
            self.provider
                .model_requests
                .lock()
                .unwrap()
                .iter()
                .all(|req| req.agent == ROOT),
            "a delegated model request reached the caller's account"
        );
        let specs = self.agents.deleted();
        assert_eq!(specs.len(), children);
        assert!(
            self.agents.entries().is_empty(),
            "review agents were not deleted"
        );
        let received = self.alternate_provider.model_requests.lock().unwrap();
        assert_eq!(received.len(), children * 2, "{received:?}");
        for spec in &specs {
            assert_eq!(spec.provider, expected);
            assert_eq!(spec.model, "scripted-2");
            assert_eq!(spec.effort.as_deref(), Some("high"));
            let requests: Vec<_> = received
                .iter()
                .filter(|req| req.agent == spec.name)
                .collect();
            assert_eq!(requests.len(), 2, "write and final answer: {received:?}");
            for request in requests {
                assert_eq!(request.model, "scripted-2");
                assert_eq!(request.effort.as_deref(), Some("high"));
            }
            let journal = spec.journal.as_ref().expect("the child has a journal");
            let loaded = bruh_session_store::load(journal).unwrap();
            assert_eq!(loaded.meta.provider, expected);
            assert_eq!(loaded.meta.model, "scripted-2");
            let manifest: Vec<bruh_agents::Spec> =
                serde_json::from_value(read_json(&journal.parent().unwrap().join("agents.json")))
                    .unwrap();
            let saved = manifest
                .iter()
                .find(|saved| saved.name == spec.name)
                .unwrap();
            assert_eq!(saved, spec);
            assert!(saved.deleted);
            assert_eq!(
                serde_json::to_value(saved).unwrap()["provider"],
                json!({
                    "type": "scripted", "name": "review-account",
                })
            );
        }
    }
}

fn decided(executed: Executed) -> Decided {
    match executed {
        Executed::Decided(decided) => *decided,
        Executed::Reviewed(_) => panic!("expected a decided review"),
    }
}

fn reviewed(executed: Executed) -> Reviewed {
    match executed {
        Executed::Reviewed(reviewed) => *reviewed,
        Executed::Decided(_) => panic!("expected reviewer results"),
    }
}

#[tokio::test]
async fn a_clean_change_is_acked_and_its_agents_are_deleted() {
    let s = session(Behaviour::default(), false);
    let review = decided(
        s.execute(Input::Request(s.head()), ExecuteOptions::default())
            .await
            .unwrap(),
    );
    assert_eq!(review.verdict, "ACK", "{}", review.report_md);
    assert!(review.verifier.is_none(), "nothing to verify");
    assert!(review.report_md.trim_end().ends_with(&format!(
        "bruh-code-review: ACK {}",
        review.report.target.head
    )));
    let run = PathBuf::from(&review.run);
    assert!(run.starts_with(&s.env.runs));
    assert_eq!(
        std::fs::read_to_string(run.join("report.md")).unwrap(),
        review.report_md
    );
    // One reviewer, on the caller's model, and nothing left of it.
    assert_eq!(review.report.lenses.len(), 1);
    assert_eq!(
        review.report.lenses[0].reviewer,
        "scripted/default/scripted-1"
    );
    assert!(s.agents.entries().is_empty(), "agents deleted");
    assert_eq!(s.requests("-core").len(), 1, "the task only");
    assert!(s.inbox_replies().is_empty(), "{:?}", s.inbox_replies());
    // Two model calls (write, then answer), counted by the harness.
    let spend = review.report.spend.unwrap();
    assert!(spend.measured);
    assert_eq!(spend.agents, 1);
    assert_eq!(spend.requests, 2);
    assert_eq!(spend.input, 2000);
    assert_eq!(spend.cached_input, 800);
    assert_eq!(spend.output, 100);
}

#[tokio::test]
async fn a_confirmed_blocking_finding_is_a_nak_after_the_verifier() {
    let s = session(
        Behaviour {
            finding: Some("high"),
            verdict: "confirmed",
            ..Behaviour::default()
        },
        false,
    );
    let review = decided(
        s.execute(Input::Request(s.head()), ExecuteOptions::default())
            .await
            .unwrap(),
    );
    assert_eq!(review.verdict, "NAK", "{}", review.report_md);
    assert!(review.report.verified);
    assert_eq!(review.report.verifier, "scripted/default/scripted-1");
    assert_eq!(review.report.findings[0].status, "confirmed");
    let verifier = review.verifier.unwrap();
    assert!(verifier.valid && !verifier.resent, "{verifier:?}");
    // Reviewer and verifier: two agents, two calls each.
    let spend = review.report.spend.unwrap();
    assert_eq!((spend.agents, spend.requests), (2, 4));
    assert_eq!(spend.input, 4000);
    assert!(s.agents.entries().is_empty());
    assert!(s.inbox_replies().is_empty(), "{:?}", s.inbox_replies());
}

#[tokio::test]
async fn a_refuted_finding_does_not_block() {
    let s = session(
        Behaviour {
            finding: Some("blocker"),
            verdict: "refuted",
            ..Behaviour::default()
        },
        false,
    );
    let review = decided(
        s.execute(Input::Request(s.head()), ExecuteOptions::default())
            .await
            .unwrap(),
    );
    assert_eq!(review.verdict, "ACK", "{}", review.report_md);
    assert_eq!(review.report.findings[0].status, "refuted");
}

#[tokio::test]
async fn a_finding_already_on_the_base_does_not_block() {
    let s = session(
        Behaviour {
            finding: Some("blocker"),
            verdict: "preexisting",
            ..Behaviour::default()
        },
        false,
    );
    let review = decided(
        s.execute(Input::Request(s.head()), ExecuteOptions::default())
            .await
            .unwrap(),
    );
    assert_eq!(review.verdict, "ACK", "{}", review.report_md);
    assert_eq!(review.report.findings[0].status, "preexisting");
    assert!(
        review.report_md.contains("## Already on the base"),
        "{}",
        review.report_md
    );
}

#[tokio::test]
async fn an_invalid_result_is_sent_back_once() {
    // Invalid once: fixed after the send-back.
    let s = session(
        Behaviour {
            invalid: 1,
            ..Behaviour::default()
        },
        false,
    );
    let review = decided(
        s.execute(Input::Request(s.head()), ExecuteOptions::default())
            .await
            .unwrap(),
    );
    assert_eq!(review.verdict, "ACK", "{}", review.report_md);
    let requests = s.requests("-core");
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(
        requests[1].contains("invalid: 1 problems"),
        "{}",
        requests[1]
    );
    assert!(
        requests[1].contains("this file belongs to"),
        "{}",
        requests[1]
    );
    // Invalid twice: still one send-back, and the lens is not reviewed.
    let s = session(
        Behaviour {
            invalid: 2,
            ..Behaviour::default()
        },
        false,
    );
    let review = decided(
        s.execute(Input::Request(s.head()), ExecuteOptions::default())
            .await
            .unwrap(),
    );
    assert_eq!(s.requests("-core").len(), 2, "sent back exactly once");
    assert_eq!(review.verdict, "NAK");
    assert!(review.report.lenses[0].error.starts_with("invalid result"));
    assert!(s.agents.entries().is_empty());
}

#[tokio::test]
async fn a_failed_reviewer_is_not_asked_again_and_its_lens_is_not_reviewed() {
    let s = session(
        Behaviour {
            failing: vec!["-core"],
            ..Behaviour::default()
        },
        false,
    );
    let review = reviewed(
        s.execute(
            Input::Request(s.head()),
            ExecuteOptions {
                verify: false,
                post: false,
            },
        )
        .await
        .unwrap(),
    );
    let core = &review.reviewers[0];
    assert!(!core.valid && !core.resent, "{core:?}");
    assert!(core.message.contains("failed"), "{}", core.message);
    assert!(s.inbox_replies().is_empty(), "{:?}", s.inbox_replies());
}

#[tokio::test]
async fn a_plan_whose_digest_no_longer_matches_is_refused() {
    let s = session(Behaviour::default(), false);
    let caller = s.agents.caller(ROOT);
    let plan = crate::plan(&caller, s.repo.path(), s.head(), &s.env)
        .await
        .unwrap();
    assert_eq!(plan.reviewers.len(), 1);
    assert_eq!(
        plan.reviewers[0].model.as_ref().unwrap().label(),
        "scripted/default/scripted-1",
        "the caller's model by default"
    );
    // A changed model is fine; a changed scope is not.
    let mut edited = plan.clone();
    edited.reviewers[0].model = Some(bruh_review::ModelChoice {
        provider: ProviderId::default_instance("scripted"),
        model: "scripted-2".into(),
        effort: Some("high".into()),
    });
    let mut tampered = edited.clone();
    tampered.reviewers[0].scope.push("src/other.rs".into());
    let error = s
        .execute(Input::Plan(Box::new(tampered)), ExecuteOptions::default())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("does not match its digest"),
        "{error}"
    );
    assert!(
        s.agents.entries().is_empty(),
        "refused before any agent started"
    );
    assert!(s.provider.requests.lock().unwrap().is_empty());
    let review = decided(
        s.execute(Input::Plan(Box::new(edited)), ExecuteOptions::default())
            .await
            .unwrap(),
    );
    assert_eq!(
        review.report.lenses[0].reviewer,
        "scripted/default/scripted-2 high"
    );
}

#[tokio::test]
async fn run_verifier_merges_reviews_run_without_verifying() {
    let s = session(
        Behaviour {
            finding: Some("medium"),
            verdict: "confirmed",
            ..Behaviour::default()
        },
        false,
    );
    let unverified = ExecuteOptions {
        verify: false,
        post: false,
    };
    let first = reviewed(
        s.execute(Input::Request(s.head()), unverified)
            .await
            .unwrap(),
    );
    let second = reviewed(
        s.execute(Input::Request(s.head()), unverified)
            .await
            .unwrap(),
    );
    assert!(first.reviewers[0].valid && second.reviewers[0].valid);
    assert_eq!(first.usage.agents, 1);
    assert!(
        s.agents.entries().is_empty(),
        "reviewers deleted after each execute"
    );
    let caller = s.agents.caller(ROOT);
    let review = crate::run_verifier(&caller, vec![first.clone(), second], &s.env)
        .await
        .unwrap();
    assert_eq!(review.run, first.run);
    assert_eq!(review.verdict, "NAK", "{}", review.report_md);
    // Two reviewers' findings at one place, word for word: one finding, both lenses.
    assert_eq!(review.report.lenses.len(), 2);
    assert!(review.report.verified);
    let spend = review.report.spend.unwrap();
    assert_eq!(spend.agents, 3, "two reviewers and the verifier");
    assert!(s.agents.entries().is_empty());
}

#[tokio::test]
async fn a_cancelled_review_deletes_its_agents_and_leaves_the_inbox_alone() {
    let s = session(
        Behaviour {
            hanging: vec!["-core"],
            ..Behaviour::default()
        },
        false,
    );
    let caller = s.agents.caller(ROOT);
    let review = crate::execute(
        &caller,
        s.repo.path(),
        Input::Request(s.head()),
        ExecuteOptions::default(),
        &s.env,
    );
    tokio::select! {
        _ = review => panic!("the reviewer never answers"),
        _ = s.provider.hung.notified() => {}
    }
    // Dropped mid-review: the review was cancelled.
    assert!(s.agents.entries().is_empty(), "its agents are deleted");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(s.inbox_replies().is_empty(), "{:?}", s.inbox_replies());
}
