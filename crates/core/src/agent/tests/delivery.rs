use super::*;
use crate::delivery::{State as DeliveryState, WaitKind};
use crate::session::SessionWriter;
use tokio::sync::{Notify, Semaphore};

struct InspectCommit {
    inbox: Inbox,
    fail: bool,
}
impl SessionWriter for InspectCommit {
    fn path(&self) -> &Path {
        Path::new("in-memory")
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        if records.iter().any(|r| {
            matches!(
                r,
                SessionRecord::Item(Item::Message {
                    role: Role::User,
                    ..
                })
            )
        }) {
            let snapshot = self.inbox.delivery();
            assert_eq!(snapshot.inputs[0].state, DeliveryState::Queued);
            assert_eq!(snapshot.inputs[0].record, None);
            assert!(self.inbox.pending().iter().any(|input| matches!(input, crate::inbox::PendingInput::Message(text) if text == "durable first")));
            if self.fail {
                anyhow::bail!("reject input commit");
            }
        }
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn delivery_acceptance_follows_commit_and_failed_commit_discards() {
    for fail in [false, true] {
        let p = Script::new(vec![vec![Item::assistant("done")]]);
        let mut a = agent(p.clone());
        let inbox = a.inbox();
        a = a.with_session(Box::new(InspectCommit {
            inbox: inbox.clone(),
            fail,
        }));
        let (tx, mut rx) = crate::event::channel();
        let result = a.run("durable first", &tx).await;
        assert_eq!(result.is_err(), fail);
        let snapshot = inbox.delivery();
        let input = &snapshot.inputs[0];
        assert!(snapshot.waits.is_empty());
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        if fail {
            assert_eq!(input.state, DeliveryState::Discarded);
            assert_eq!(input.record, None);
            assert_eq!(p.requests(), 0);
            assert!(!events.iter().any(|event| matches!(event, Event::Delivery(s) if s.inputs.iter().any(|i| matches!(i.state, DeliveryState::Accepted | DeliveryState::Submitted)))));
        } else {
            assert_eq!(input.state, DeliveryState::Submitted);
            assert!(input.record.is_some());
            assert_eq!(input.request, Some(1));
            let item = events
                .iter()
                .position(|event| {
                    matches!(
                        event,
                        Event::Item(Item::Message {
                            role: Role::User,
                            ..
                        })
                    )
                })
                .unwrap();
            let accepted = events.iter().position(|event| matches!(event, Event::Delivery(s) if s.inputs[0].state == DeliveryState::Accepted)).unwrap();
            let submitted = events.iter().position(|event| matches!(event, Event::Delivery(s) if s.inputs[0].state == DeliveryState::Submitted)).unwrap();
            assert!(item < accepted && accepted < submitted);
        }
        drop(tx);
        assert!(
            rx.recv().await.is_none(),
            "delivery reporter retained a per-turn sender"
        );
    }
}

#[tokio::test]
async fn delivery_rejected_and_stale_plugin_input_get_dispositions_not_requests() {
    let p = Script::new(vec![]);
    let mut a = agent(p.clone());
    let inbox = a.inbox();
    let old = inbox.generation();
    inbox.new_session();
    inbox.push_plugin_for(
        old,
        crate::plugin::PluginInput::runtime("stale feedback", vec![]),
    );
    inbox.push_plugin(crate::plugin::PluginInput::new(
        "rejected feedback",
        vec![crate::plugin::PluginRecord::new(
            "invalid name",
            0,
            serde_json::json!({}),
        )],
    ));
    let (tx, mut rx) = crate::event::channel();
    assert!(!a.run_pending(&tx).await.unwrap());
    let snapshot = inbox.delivery();
    assert_eq!(snapshot.inputs.len(), 2);
    assert!(
        snapshot
            .inputs
            .iter()
            .all(|input| input.state == DeliveryState::Discarded
                && input.record.is_none()
                && input.request.is_none())
    );
    assert!(
        snapshot.inputs[0]
            .reason
            .as_ref()
            .unwrap()
            .contains("conversation replaced")
    );
    assert!(
        snapshot.inputs[1]
            .reason
            .as_ref()
            .unwrap()
            .contains("plugin input rejected")
    );
    assert_eq!(p.requests(), 0);
    assert!(
        !std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(
            event,
            Event::Item(Item::Message {
                role: Role::User,
                ..
            })
        ))
    );
}

struct HoldPreparation(Arc<Notify>);
#[async_trait]
impl ModelInterceptor for HoldPreparation {
    async fn intercept(
        &mut self,
        _: ModelCall,
        _: &mut dyn ModelNext,
        _: &mut dyn InterceptorCx,
    ) -> Result<Response> {
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn delivery_cancelled_preparation_is_accepted_but_never_submitted() {
    let p = Script::new(vec![]);
    let entered = Arc::new(Notify::new());
    let mut a = agent(p.clone())
        .with_plugin("hold", |host| {
            host.model_interceptor(HoldPreparation(entered.clone()));
            Ok(())
        })
        .unwrap();
    let inbox = a.inbox();
    let (tx, mut rx) = crate::event::channel();
    let run = tokio::spawn(async move { a.run("before leaf", &tx).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    let snapshot = inbox.delivery();
    assert_eq!(snapshot.inputs[0].state, DeliveryState::Accepted);
    assert_eq!(snapshot.waits[0].kind, WaitKind::Preparing);
    run.abort();
    assert!(run.await.unwrap_err().is_cancelled());
    assert_eq!(p.requests(), 0);
    assert_eq!(inbox.delivery().inputs[0].request, None);
    assert!(inbox.delivery().waits.is_empty());
    while rx.recv().await.is_some() {}
}

struct ShortCircuit;
#[async_trait]
impl ModelInterceptor for ShortCircuit {
    async fn intercept(
        &mut self,
        _: ModelCall,
        _: &mut dyn ModelNext,
        _: &mut dyn InterceptorCx,
    ) -> Result<Response> {
        Ok(Response {
            items: vec![Item::assistant("local answer")],
            usage: Usage::default(),
            ttft: None,
        })
    }
}

#[tokio::test]
async fn delivery_short_circuit_does_not_claim_provider_submission() {
    let p = Script::new(vec![]);
    let mut a = agent(p.clone())
        .with_plugin("local", |host| {
            host.model_interceptor(ShortCircuit);
            Ok(())
        })
        .unwrap();
    let (tx, _rx) = crate::event::channel();
    a.run("local input", &tx).await.unwrap();
    assert_eq!(
        a.inbox().delivery().inputs[0].state,
        DeliveryState::Accepted
    );
    assert!(a.inbox().delivery().waits.is_empty());
    assert_eq!(p.requests(), 0);
}

struct RejectDispatch;
#[async_trait]
impl Provider for RejectDispatch {
    fn name(&self) -> &str {
        "reject"
    }
    fn default_model(&self) -> &str {
        "reject-model"
    }
    fn validate_output(&self, _: &crate::provider::OutputOptions) -> Result<()> {
        anyhow::bail!("local request validation failed")
    }
    async fn stream(&self, _: Request<'_>, _: &EventTx) -> Result<Response> {
        panic!("invalid request was dispatched")
    }
}

#[tokio::test]
async fn delivery_local_validation_failure_never_claims_submission() {
    let mut a = Agent::new(
        Arc::new(RejectDispatch),
        Registry::new(),
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    let (tx, _rx) = crate::event::channel();
    let error = a
        .run("valid input, invalid request", &tx)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("local request validation failed")
    );
    let snapshot = a.inbox().delivery();
    assert_eq!(snapshot.inputs[0].state, DeliveryState::Accepted);
    assert_eq!(snapshot.inputs[0].request, None);
    assert!(snapshot.waits.is_empty());
}

struct HeldProvider {
    entered: Notify,
    release: Semaphore,
}
#[async_trait]
impl Provider for HeldProvider {
    fn name(&self) -> &str {
        "held"
    }
    fn default_model(&self) -> &str {
        "held-model"
    }
    async fn stream(&self, req: Request<'_>, _: &EventTx) -> Result<Response> {
        assert!(
            req.items
                .iter()
                .any(|item| matches!(item, Item::Message { text, .. } if text == "first"))
        );
        self.entered.notify_one();
        let _permit = self.release.acquire().await.unwrap();
        Ok(Response {
            items: vec![Item::assistant("done")],
            usage: Usage::default(),
            ttft: None,
        })
    }
}

#[tokio::test]
async fn delivery_during_provider_is_queued_with_a_non_yieldable_blocker() {
    let provider = Arc::new(HeldProvider {
        entered: Notify::new(),
        release: Semaphore::new(0),
    });
    let mut a = Agent::new(
        provider.clone(),
        Registry::new(),
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    let inbox = a.inbox();
    let (tx, _rx) = crate::event::channel();
    let run = tokio::spawn(async move { a.run("first", &tx).await });
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        provider.entered.notified(),
    )
    .await
    .unwrap();
    inbox.push_user("second");
    let snapshot = inbox.delivery();
    assert_eq!(snapshot.inputs[0].state, DeliveryState::Submitted);
    assert_eq!(snapshot.inputs[1].state, DeliveryState::Queued);
    assert_eq!(snapshot.waits[0].kind, WaitKind::Provider);
    assert_eq!(snapshot.waits[0].request, snapshot.inputs[0].request);
    assert!(
        snapshot
            .status(&snapshot.inputs[1])
            .contains("non-yieldable")
    );
    run.abort();
    assert!(run.await.unwrap_err().is_cancelled());
    assert!(inbox.delivery().waits.is_empty());
    assert_eq!(inbox.delivery().inputs[1].state, DeliveryState::Queued);
}

#[tokio::test]
async fn delivery_late_collected_completion_is_discarded_without_a_provider_request() {
    let p = Script::new(vec![vec![Item::assistant("done")]]);
    let mut a = agent(p.clone());
    let (tx, _rx) = crate::event::channel();
    a.run("first", &tx).await.unwrap();
    let id = a
        .tasks()
        .spawn("finished", "{}", async { Done::ok("result") });
    assert_eq!(a.tasks().wait_result(id).await.text, "result");
    // Force the publication-after-collection interleaving without a sleep or
    // a probabilistic scheduler race. The original worker's marker is inert too.
    a.inbox().push_task_finished(id);
    assert!(!a.run_pending(&tx).await.unwrap());
    assert_eq!(p.requests(), 1);
    let snapshot = a.inbox().delivery();
    assert!(
        snapshot
            .inputs
            .iter()
            .any(|input| input.operation_id == Some(id)
                && input.state == DeliveryState::Discarded
                && input.record.is_none())
    );
}

#[tokio::test]
async fn delivery_coalesced_tasks_keep_distinct_ids_and_one_journal_record() {
    let mut a = agent(Script::new(vec![]));
    let mut changes = a.tasks().subscribe_changes();
    let one = a.tasks().spawn("one", "{}", async { Done::ok("one") });
    let two = a.tasks().spawn("two", "{}", async { Done::ok("two") });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while a.tasks().running() != 0 {
            changes.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let (tx, _rx) = crate::event::channel();
    assert_eq!(a.accept_inbox(&tx).unwrap(), 1);
    let snapshot = a.inbox().delivery();
    assert_eq!(snapshot.inputs.len(), 2);
    assert_ne!(snapshot.inputs[0].id, snapshot.inputs[1].id);
    assert_eq!(snapshot.inputs[0].record, snapshot.inputs[1].record);
    for input in &snapshot.inputs {
        assert_eq!(input.state, DeliveryState::Accepted);
        assert!([Some(one), Some(two)].contains(&input.operation_id));
    }
}
