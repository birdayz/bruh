use super::*;
use futures_util::stream::{FuturesUnordered, StreamExt};

struct Bulk {
    records: usize,
    bytes: usize,
}
#[async_trait]
impl Tool for Bulk {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        ToolOut::Done(Done {
            records: (0..self.records)
                .map(|_| PluginRecord::new("bulk", 1, json!("x".repeat(self.bytes))))
                .collect(),
            ..Done::ok("bulk receipt")
        })
    }
}
fn bulk_fixture(records: usize, bytes: usize) -> Fixture {
    let mut fixture = fixture(false, None, false, false, false);
    fixture.agent = fixture
        .agent
        .with_plugin("bulk", move |host| {
            host.tool(Arc::new(Bulk { records, bytes }), spec("bulk"))?;
            host.on_record(|| Context {
                reject: false,
                fail_live: false,
            })
        })
        .unwrap();
    fixture
}

#[tokio::test]
async fn pending_native_settlements_are_bounded_by_count_and_bytes() {
    for (calls, payload_bytes, accepted) in [(129, 32, 128), (9, 120 * 1024, 8)] {
        let mut fixture = bulk_fixture(1, payload_bytes);
        let host = Arc::new(host(native_invocation(&fixture)));
        let mut workers: FuturesUnordered<_> = (0..calls)
            .map(|_| {
                let host = host.clone();
                tokio::spawn(async move { host.call("bulk", json!({})).await })
            })
            .collect();
        let first = tokio::time::timeout(Duration::from_secs(3), workers.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(first.unwrap_err().contains("queue is full"));
        fixture.agent.interrupt("drain native effects").unwrap();
        let mut successes = 0;
        while let Some(worker) = tokio::time::timeout(Duration::from_secs(3), workers.next())
            .await
            .unwrap()
        {
            worker.unwrap().unwrap();
            successes += 1;
        }
        assert_eq!(successes, accepted);
        assert_eq!(
            fixture
                .agent
                .records()
                .iter()
                .filter(|r| matches!(r, SessionRecord::Plugin(_)))
                .count(),
            accepted
        );
        assert!(fixture.agent.inbox().is_empty());
        let collected = host.collected.lock().unwrap();
        assert!(collected.trace.len() <= TRACE_CALLS);
        if calls > TRACE_CALLS {
            assert_eq!(collected.omitted.calls, 1);
        }
    }
}

#[tokio::test]
async fn one_settlement_cannot_bypass_fact_count_or_byte_limits() {
    for (records, bytes, expected) in [(129, 1, "128 records"), (9, 120 * 1024, "1048576 bytes")] {
        let fixture = bulk_fixture(records, bytes);
        let host = host(native_invocation(&fixture));
        let error = host.call("bulk", json!({})).await.unwrap_err();
        assert!(error.contains(expected), "{error}");
        assert!(fixture.agent.inbox().is_empty());
        assert!(fixture.agent.records().is_empty());
    }
}

#[tokio::test]
async fn session_replacement_refuses_stale_calls_and_releases_pending_acknowledgements() {
    let mut fixture = fixture(false, None, false, false, false);
    let old = native_invocation(&fixture);
    fixture.agent.resume(Vec::new()).unwrap();
    assert!(
        host(old)
            .call("facts", json!({}))
            .await
            .unwrap_err()
            .contains("session changed")
    );
    let host = Arc::new(host(native_invocation(&fixture)));
    let inbox = fixture.agent.inbox();
    let worker = tokio::spawn(async move { host.call("facts", json!({})).await });
    submitted(&inbox).await;
    inbox.new_session();
    assert!(
        worker
            .await
            .unwrap()
            .unwrap_err()
            .contains("session changed")
    );
    assert!(fixture.agent.records().is_empty());
    assert!(fixture.batches.lock().unwrap().is_empty());
    assert!(inbox.is_empty());
}
