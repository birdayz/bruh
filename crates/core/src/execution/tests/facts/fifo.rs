use super::*;
use crate::action::Action;
use crate::delivery::State as DeliveryState;
use tokio::sync::Notify;

struct GatedProgram {
    started: Arc<Notify>,
    submit: Arc<Notify>,
    advanced: Arc<Notify>,
    finish: Arc<Notify>,
    batches: Batches,
}
#[async_trait]
impl Coordinator for GatedProgram {
    async fn execute(&self, _: Value, host: Arc<dyn Host>) -> Result<Value, String> {
        self.started.notify_one();
        self.submit.notified().await;
        assert_eq!(
            host.call("facts", json!({})).await?,
            json!("native receipt")
        );
        assert_atomic_fact(&self.batches);
        // Keep the outer call open after guest progress, so the test can inspect
        // both queues without racing the next safe conversation boundary.
        self.advanced.notify_one();
        self.finish.notified().await;
        Ok(json!("guest progressed before queued conversation"))
    }
}
#[async_trait]
impl Tool for GatedProgram {
    fn coordinator(&self) -> Option<&dyn Coordinator> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        unreachable!()
    }
}

#[tokio::test]
async fn native_fact_acknowledgement_bypasses_queued_human_and_action_fifo() {
    let mut fixture = fixture(false, None, false, false, false);
    let started = Arc::new(Notify::new());
    let submit = Arc::new(Notify::new());
    let advanced = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    fixture
        .registry
        .register(
            Arc::new(GatedProgram {
                started: started.clone(),
                submit: submit.clone(),
                advanced: advanced.clone(),
                finish: finish.clone(),
                batches: fixture.batches.clone(),
            }),
            spec("gated_program"),
        )
        .unwrap();
    fixture
        .model
        .steps
        .lock()
        .unwrap()
        .push_back(vec![Item::ToolCall {
            id: "gated".into(),
            name: "gated_program".into(),
            args: "{}".into(),
            opaque: None,
        }]);
    let inbox = fixture.agent.inbox();
    let snapshots = fixture.agent.snapshots();
    let (tx, _) = event::channel();
    let mut run = Box::pin(fixture.agent.run("start foreground coordinator", &tx));
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::select! {
            _ = started.notified() => {},
            result = &mut run => panic!("coordinator did not wait for submission: {result:?}"),
        }
    })
    .await
    .expect("foreground coordinator started");

    const QUEUED: &str = "human input behind the active coordinator";
    inbox.push_user(QUEUED);
    let action = inbox.push_action(Action::Effort(None));
    assert_eq!(inbox.pending_users(), [QUEUED]);
    assert!(
        inbox
            .snapshot()
            .actions
            .iter()
            .any(|pending| pending.id == action && !pending.running)
    );
    submit.notify_one();
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::select! {
            _ = advanced.notified() => {},
            result = &mut run => panic!("coordinator ended before acknowledged guest progress: {result:?}"),
        }
    }).await.expect("native settlement was acknowledged despite queued conversation input");

    // The guest has resumed from its acknowledged native call, and the fact
    // plus successful execution trace are already durable. Neither the human
    // message nor the following conversation action has crossed its FIFO barrier.
    assert_atomic_fact(&fixture.batches);
    let capture = snapshots.capture().unwrap();
    assert!(
        capture
            .records
            .iter()
            .any(|record| matches!(record, SessionRecord::Plugin(_)))
    );
    assert!(!capture.records.iter().any(
        |record| matches!(record, SessionRecord::Item(Item::Message { text, .. }) if text == QUEUED)
    ));
    let delivery = inbox.delivery();
    let human = delivery
        .inputs
        .iter()
        .find(|input| input.preview == QUEUED)
        .unwrap();
    assert_eq!(human.state, DeliveryState::Queued);
    assert_eq!(human.record, None);
    assert_eq!(human.request, None);
    assert_eq!(inbox.pending_users(), [QUEUED]);
    assert!(
        inbox
            .snapshot()
            .actions
            .iter()
            .any(|pending| pending.id == action && !pending.running)
    );
    assert_eq!(
        fixture.model.requests.lock().unwrap().len(),
        1,
        "queued input released the foreground coordinator"
    );

    finish.notify_one();
    tokio::time::timeout(Duration::from_secs(3), &mut run)
        .await
        .expect("finished coordinator did not release the conversation FIFO")
        .unwrap();
    drop(run);
    assert!(
        fixture
            .agent
            .items()
            .iter()
            .any(|item| matches!(item, Item::Message { text, .. } if text == QUEUED))
    );
    assert!(inbox.pending_users().is_empty());
    assert!(inbox.snapshot().actions.is_empty());
}
