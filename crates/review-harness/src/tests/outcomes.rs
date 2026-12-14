//! Execution failures stay data after agent teardown, merging, rendering and repair.

use super::*;
use bruh_core::provider::Providers;
use bruh_review::{AgentPhase, AgentResult, load_outcome};

const PRIVATE: &str = "PRIVATE_CREDENTIAL_AND_RESPONSE_SENTINEL";
const SAFE: &str = "provider response unavailable (request req-42)";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Failure {
    None,
    Create,
    Provider,
    AfterWrite,
    RepairTurn,
    Missing,
}

struct OutcomeProvider {
    inner: Arc<Scripted>,
    failure: Arc<Mutex<Failure>>,
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl bruh_core::Provider for OutcomeProvider {
    fn name(&self) -> &str {
        "scripted"
    }
    fn default_model(&self) -> &str {
        "scripted-1"
    }
    async fn models(&self) -> Vec<String> {
        vec!["scripted-1".into()]
    }
    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        let agent = agent_of(req.system).expect("only child agents take turns");
        self.calls.lock().unwrap().push(agent);
        let failure = *self.failure.lock().unwrap();
        match failure {
            Failure::Provider => {
                return Err(anyhow::anyhow!("underlying connection reset")
                    .context("provider request req-42"));
            }
            Failure::AfterWrite if matches!(req.items.last(), Some(Item::ToolResult { .. })) => {
                // The file exists and validates, but the turn actually failed. The
                // normal safe error seam must hide diagnostic reports and causes.
                return Err(bruh_core::diagnostics::attach(
                    anyhow::anyhow!("raw response: {PRIVATE}"), SAFE, PRIVATE,
                ).context(format!("private outer context: {PRIVATE}")));
            }
            Failure::RepairTurn if req.items.iter().any(|item| matches!(item,
                Item::Message { role: Role::User, text, .. } if text.contains("fix them and run validate again")
            )) => anyhow::bail!("repair provider error: request req-99"),
            Failure::Missing => return Ok(Response {
                items: vec![Item::assistant("Finished without writing a file.")],
                usage: USAGE,
                ttft: None,
            }),
            _ => {}
        }
        self.inner.stream(req, tx).await
    }
}

struct OutcomeFactory {
    provider: Arc<OutcomeProvider>,
    failure: Arc<Mutex<Failure>>,
}

#[async_trait]
impl Factory for OutcomeFactory {
    async fn build(&self, build: Build) -> Result<Agent> {
        if *self.failure.lock().unwrap() == Failure::Create {
            return Err(bruh_core::diagnostics::attach(
                anyhow::anyhow!("create credential: {PRIVATE}"),
                "create backend unavailable (request create-17)",
                PRIVATE,
            )
            .context(format!("private create context: {PRIVATE}")));
        }
        Ok(Agent::new(
            self.provider.clone(),
            build.tools,
            ToolCtx {
                cwd: build.spec.cwd,
            },
        )
        .with_system(format!("base prompt\n\n{}", build.preamble)))
    }
    fn providers(&self) -> Option<Providers> {
        let mut providers = Providers::new();
        providers.register(self.provider.clone());
        Some(providers)
    }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        bruh_session_store::create_unlisted(path, meta)
    }
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        let (writer, loaded) = bruh_session_store::open_unlisted(path)?;
        Ok((writer, loaded.records))
    }
}

struct Rig {
    agents: Agents,
    _root: Agent,
    provider: Arc<OutcomeProvider>,
    env: Env,
    repo: tempfile::TempDir,
    _home: tempfile::TempDir,
}

fn rig(failure: Failure, behaviour: Behaviour) -> Rig {
    let failure = Arc::new(Mutex::new(failure));
    let provider = Arc::new(OutcomeProvider {
        inner: Scripted::new(behaviour),
        failure: failure.clone(),
        calls: Mutex::default(),
    });
    let home = tempfile::tempdir().unwrap();
    let base = bruh_core::tools::builtin();
    let agents = Agents::new(
        Arc::new(OutcomeFactory {
            provider: provider.clone(),
            failure,
        }),
        base.clone(),
        vec!["tasks".into()],
        bruh_agents::Limits::default(),
    );
    let repo = repository();
    let root = Agent::new(
        provider.clone(),
        base,
        ToolCtx {
            cwd: repo.path().into(),
        },
    );
    agents.attach_root(root.inbox(), Some(&home.path().join("sessions/root.jsonl")));
    let env = Env::local(home.path(), Path::new("/usr/local/bin/bruh"));
    Rig {
        agents,
        _root: root,
        provider,
        env,
        repo,
        _home: home,
    }
}

impl Rig {
    async fn execute(&self, verify: bool) -> Executed {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            crate::execute(
                &self.agents.caller(ROOT),
                self.repo.path(),
                Input::Request(PlanRequest {
                    target: Some("HEAD".into()),
                    ..Default::default()
                }),
                ExecuteOptions {
                    verify,
                    post: false,
                },
                &self.env,
            ),
        )
        .await
        .expect("review did not finish")
        .unwrap()
    }

    async fn interrupt(&self, verify: bool) -> Executed {
        let review = self.execute(verify);
        tokio::pin!(review);
        tokio::select! {
            _ = &mut review => panic!("expected a pending model call"),
            _ = self.provider.inner.hung.notified() => {}
        }
        // Unlike cancelling the script, session shutdown removes the agents table
        // while the harness can still receive and persist the rejected answers.
        self.agents
            .shutdown(std::time::Duration::from_secs(1))
            .await;
        review.await
    }

    fn saved(&self, run: &str) -> AgentResult {
        assert!(self.agents.entries().is_empty(), "agents were not deleted");
        load_outcome(Path::new(run), "core")
            .unwrap()
            .expect("durable outcome")
    }
}

fn phases(outcome: &AgentResult) -> Vec<(AgentPhase, bool)> {
    outcome
        .attempts
        .iter()
        .map(|a| (a.phase, a.success))
        .collect()
}

fn assert_failed_report(review: &Decided, outcome: &AgentResult, text: &str) {
    assert_eq!(review.verdict, "NAK", "{}", review.report_md);
    let lens = &review.report.lenses[0];
    assert!(!lens.complete && !lens.missing.is_empty());
    assert_eq!(lens.outcome.as_ref(), Some(outcome));
    assert!(lens.error.contains(text), "{}", lens.error);
    assert!(review.report.reasons.iter().any(|r| r.contains(text)));
    assert!(review.report_md.contains(text));
    assert!(
        !review
            .report_md
            .contains("no result file: the reviewer did not finish")
    );
    assert!(!serde_json::to_string(review).unwrap().contains(PRIVATE));
    let disk = read_json(&Path::new(&review.run).join("report.json"));
    assert_eq!(
        disk["lenses"][0]["outcome"],
        serde_json::to_value(outcome).unwrap()
    );
}

#[tokio::test]
async fn session_end_during_review_reports_incomplete_not_zero_calls_or_a_clean_review() {
    let r = rig(
        Failure::None,
        Behaviour {
            hanging: vec!["-core"],
            ..Default::default()
        },
    );
    let review = decided(r.interrupt(true).await);
    let outcome = r.saved(&review.run);
    assert_failed_report(&review, &outcome, "ended with its session before answering");
    assert!(!outcome.valid && !outcome.resent);
    assert_eq!(r.provider.calls.lock().unwrap().len(), 1);
    let spend = review.report.spend.unwrap();
    assert_eq!(spend.agents, 1);
    assert!(!spend.measured, "{spend:?}");
    assert!(review.report_md.contains("Review incomplete"));
    assert!(review.report_md.contains("fresh review"));
    assert!(review.report_md.contains("totals unavailable"));
    assert!(!review.report_md.contains("0 model calls"));
    assert!(!review.report_md.contains("No findings."));
    assert!(review.report_md.trim_end().ends_with(&format!(
        "bruh-code-review: NAK {}",
        review.report.target.head
    )));
}

#[tokio::test]
async fn session_end_during_verification_keeps_findings_and_marks_usage_unknown() {
    let r = rig(
        Failure::None,
        Behaviour {
            finding: Some("high"),
            hanging: vec!["-verifier"],
            ..Default::default()
        },
    );
    let review = decided(r.interrupt(true).await);
    assert_eq!(r.provider.calls.lock().unwrap().len(), 3);
    assert_eq!(review.verdict, "NAK");
    assert!(!review.report.verified);
    assert!(review.report.lenses[0].complete);
    assert_eq!(review.report.findings[0].status, "unverified");
    assert!(review.report_md.contains(&review.report.findings[0].title));
    assert!(review.report_md.contains("Review incomplete"));
    assert!(!review.report.spend.unwrap().measured);
}

#[tokio::test]
async fn interrupted_usage_survives_serialization_and_run_verifier() {
    let r = rig(
        Failure::Missing,
        Behaviour {
            hanging: vec!["-core"],
            ..Default::default()
        },
    );
    // A reviewer that answered both requests without writing a file still has
    // measured usage. Merging it cannot recover the interrupted run's usage.
    let measured = reviewed(r.execute(false).await);
    assert_eq!(measured.usage.requests, 2);
    *r.provider.failure.lock().unwrap() = Failure::None;
    let failed = reviewed(r.interrupt(false).await);
    let failed: Reviewed = serde_json::from_value(serde_json::to_value(failed).unwrap()).unwrap();
    let review = crate::run_verifier(&r.agents.caller(ROOT), vec![failed, measured], &r.env)
        .await
        .unwrap();
    assert_eq!(review.verdict, "NAK");
    let spend = review.report.spend.unwrap();
    assert_eq!(spend.agents, 2);
    assert_eq!(spend.requests, 2, "preserve the known subtotal");
    assert!(!spend.measured, "a subtotal is not a total");
    assert!(review.report_md.contains("totals unavailable"));
}

#[tokio::test]
async fn creation_failure_is_persisted_with_its_safe_original_error() {
    let r = rig(Failure::Create, Behaviour::default());
    let review = decided(r.execute(true).await);
    let outcome = r.saved(&review.run);
    assert!(!outcome.valid && !outcome.resent);
    assert_eq!(phases(&outcome), [(AgentPhase::Create, false)]);
    assert_eq!(
        outcome.message,
        format!(
            "{} was not started: create backend unavailable (request create-17)",
            outcome.agent
        )
    );
    assert!(r.provider.calls.lock().unwrap().is_empty());
    assert_failed_report(
        &review,
        &outcome,
        "create backend unavailable (request create-17)",
    );
}

#[tokio::test]
async fn actual_provider_failure_is_not_retried_and_survives_execute_merge() {
    let r = rig(Failure::Provider, Behaviour::default());
    let review = decided(r.execute(true).await);
    let outcome = r.saved(&review.run);
    assert!(!outcome.valid && !outcome.resent);
    assert_eq!(
        phases(&outcome),
        [(AgentPhase::Create, true), (AgentPhase::Turn, false)]
    );
    assert_eq!(
        outcome.message,
        format!(
            "{} failed: provider request req-42: underlying connection reset",
            outcome.agent
        )
    );
    assert_eq!(
        r.provider.calls.lock().unwrap().len(),
        1,
        "failed turn retried"
    );
    assert_failed_report(
        &review,
        &outcome,
        "provider request req-42: underlying connection reset",
    );
}

#[tokio::test]
async fn a_valid_leftover_file_does_not_mask_a_failed_turn_or_leak_private_diagnostics() {
    let r = rig(Failure::AfterWrite, Behaviour::default());
    let review = decided(r.execute(true).await);
    let outcome = r.saved(&review.run);
    assert!(
        bruh_review::validate(Path::new(&outcome.result))
            .unwrap()
            .is_valid()
    );
    assert!(!outcome.valid && !outcome.resent);
    assert_eq!(outcome.message, format!("{} failed: {SAFE}", outcome.agent));
    assert_eq!(
        r.provider.calls.lock().unwrap().len(),
        2,
        "failed turn retried"
    );
    assert_failed_report(&review, &outcome, SAFE);
    let durable =
        std::fs::read_to_string(Path::new(&review.run).join("outcomes/core.json")).unwrap();
    assert!(!durable.contains(PRIVATE));
}

#[tokio::test]
async fn absent_output_after_one_repair_keeps_both_validation_failures() {
    let r = rig(Failure::Missing, Behaviour::default());
    let review = decided(r.execute(true).await);
    let outcome = r.saved(&review.run);
    assert!(!outcome.valid && outcome.resent);
    assert_eq!(
        phases(&outcome),
        [
            (AgentPhase::Create, true),
            (AgentPhase::Turn, true),
            (AgentPhase::Validate, false),
            (AgentPhase::RepairRequest, true),
            (AgentPhase::RepairTurn, true),
            (AgentPhase::RepairValidate, false),
        ]
    );
    assert_eq!(
        r.provider.calls.lock().unwrap().len(),
        2,
        "repair was repeated"
    );
    assert_eq!(outcome.attempts[2].message, outcome.attempts[5].message);
    assert!(outcome.message.contains("no such file or directory"));
    assert_failed_report(&review, &outcome, "validation after repair:");
}

#[tokio::test]
async fn invalid_output_after_repair_keeps_exact_messages_and_never_gets_another_turn() {
    let r = rig(
        Failure::None,
        Behaviour {
            invalid: 99,
            ..Default::default()
        },
    );
    let review = decided(r.execute(true).await);
    let outcome = r.saved(&review.run);
    assert!(!outcome.valid && outcome.resent);
    assert_eq!(
        r.provider.calls.lock().unwrap().len(),
        4,
        "write/final twice only"
    );
    assert_eq!(outcome.attempts[2].message, outcome.attempts[5].message);
    assert!(outcome.message.starts_with("invalid: 1 problems"));
    assert_failed_report(&review, &outcome, "this file belongs to");
}

#[tokio::test]
async fn failed_repair_turn_preserves_initial_validation_and_provider_error() {
    let r = rig(
        Failure::RepairTurn,
        Behaviour {
            invalid: 1,
            ..Default::default()
        },
    );
    let review = decided(r.execute(true).await);
    let outcome = r.saved(&review.run);
    assert!(!outcome.valid && outcome.resent);
    assert_eq!(
        phases(&outcome).last(),
        Some(&(AgentPhase::RepairTurn, false))
    );
    assert_eq!(
        r.provider.calls.lock().unwrap().len(),
        3,
        "failed repair turn retried"
    );
    assert_failed_report(&review, &outcome, "repair provider error: request req-99");
    assert!(review.report_md.contains("this file belongs to"));
}

#[tokio::test]
async fn valid_complete_and_repaired_results_keep_their_outcomes_without_blocking() {
    for invalid in [0, 1] {
        let r = rig(
            Failure::None,
            Behaviour {
                invalid,
                ..Default::default()
            },
        );
        let review = decided(r.execute(true).await);
        let outcome = r.saved(&review.run);
        assert!(outcome.valid);
        assert_eq!(outcome.resent, invalid != 0);
        assert_eq!(review.verdict, "ACK", "{}", review.report_md);
        assert!(review.report.lenses[0].complete);
        assert_eq!(review.report.lenses[0].outcome.as_ref(), Some(&outcome));
        assert!(review.report.reasons.is_empty());
        assert!(!review.report_md.contains("Review incomplete"));
        assert!(review.report_md.contains("No findings."));
        assert_eq!(
            outcome.attempts.iter().filter(|a| !a.success).count(),
            invalid
        );
        if invalid != 0 {
            assert!(review.report_md.contains("Result repaired after"));
        }
    }
}

#[tokio::test]
async fn run_verifier_preserves_failed_and_valid_reviewers_after_agent_deletion() {
    let r = rig(Failure::Provider, Behaviour::default());
    let failed = reviewed(r.execute(false).await);
    let first = r.saved(&failed.run);
    assert_eq!(failed.reviewers.as_slice(), std::slice::from_ref(&first));
    // Rehydrate from the serialized execute result even if a legacy run has no
    // sidecar. The second run is the same pinned target, with a successful agent.
    std::fs::remove_file(Path::new(&failed.run).join("outcomes/core.json")).unwrap();
    *r.provider.failure.lock().unwrap() = Failure::None;
    let good = reviewed(r.execute(false).await);
    assert!(r.saved(&good.run).valid);
    let failed: Reviewed = serde_json::from_value(serde_json::to_value(failed).unwrap()).unwrap();
    let review = crate::run_verifier(&r.agents.caller(ROOT), vec![failed, good], &r.env)
        .await
        .unwrap();
    assert_eq!(review.verdict, "NAK", "{}", review.report_md);
    assert_eq!(review.report.lenses.len(), 2);
    assert_eq!(review.report.lenses[0].outcome.as_ref(), Some(&first));
    assert!(
        review.report.lenses[0]
            .error
            .contains("underlying connection reset")
    );
    assert!(review.report.lenses[1].complete && review.report.lenses[1].error.is_empty());
    assert!(review.report_md.contains("underlying connection reset"));
    assert!(r.agents.entries().is_empty());
}

#[tokio::test]
async fn verifier_failure_is_durable_and_is_visible_in_the_cli_report() {
    let r = rig(
        Failure::None,
        Behaviour {
            finding: Some("low"),
            failing: vec!["-verifier"],
            ..Default::default()
        },
    );
    // The run normally verifies only blocking severities. Ask to verify low too,
    // proving a verifier failure cannot accidentally ACK nonblocking findings.
    std::fs::write(
        r.repo.path().join(".bruh/review/config.yaml"),
        "combine_core_below_lines: 1000\nverify_from: low\n",
    )
    .unwrap();
    git(r.repo.path(), &["add", "."]);
    git(r.repo.path(), &["commit", "-qm", "verify low findings"]);
    let review = decided(r.execute(true).await);
    let verifier = review.verifier.as_ref().expect("verifier was needed");
    assert!(!verifier.valid && !verifier.resent);
    assert!(
        review
            .verifier_error
            .as_ref()
            .unwrap()
            .contains("deliberate failure")
    );
    assert_eq!(review.report.verifier_outcome.as_ref(), Some(verifier));
    assert!(review.report.verifier_error.contains("deliberate failure"));
    assert!(review.report_md.contains("verifier: turn:"));
    assert_eq!(review.verdict, "NAK");
    assert!(!review.report.verified);
    assert_eq!(
        load_outcome(Path::new(&review.run), "verifier")
            .unwrap()
            .as_ref(),
        Some(verifier)
    );
    assert!(r.agents.entries().is_empty());
}
