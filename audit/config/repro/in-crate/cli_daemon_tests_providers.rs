// Append to crates/cli/src/daemon/tests/providers.rs (the type is pub(crate)).
/// Audit reproduction (finding 8): `LiveProviders::follow`
/// (crates/cli/src/configuration/providers/live.rs:123-168) publishes what it
/// built without asking whether the hub has accepted a newer configuration
/// meanwhile. An instance that the latest accepted configuration no longer has
/// becomes available to new conversations until the next build completes.
#[tokio::test(flavor = "multi_thread")]
async fn audit_a_superseded_provider_build_is_published() {
    use crate::configuration::providers::LiveProviders;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    static ENTERED: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];
    static RELEASE: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];

    struct Reply;

    #[async_trait]
    impl Provider for Reply {
        fn name(&self) -> &str {
            "slow-fixture"
        }
        fn default_model(&self) -> &str {
            "test-model"
        }
        async fn stream(&self, _: Request<'_>, _: &bruh_core::event::EventTx) -> Result<Response> {
            Ok(Response {
                items: vec![bruh_core::Item::assistant("ok")],
                usage: Default::default(),
                ttft: None,
            })
        }
    }

    struct Fixture;

    impl crate::NativePlugin for Fixture {
        fn namespace(&self) -> &str {
            "slow-fixture"
        }
        fn register(&self, host: &mut crate::ProcessPluginHost<'_>) -> Result<()> {
            host.register_provider(crate::ProviderKind::new(
                "slow-fixture",
                |_, settings: serde_json::Value| {
                    // A factory that takes a while: a credential file on a slow
                    // mount, say. It runs on the blocking pool (live.rs:141).
                    if let Some(gate) = settings["gate"].as_u64() {
                        let gate = gate as usize;
                        ENTERED[gate].store(true, Ordering::SeqCst);
                        while !RELEASE[gate].load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    Ok(Reply)
                },
            ))
        }
    }

    let config = |instances: serde_json::Value| Config {
        providers: serde_json::from_value(serde_json::json!({ "slow-fixture": instances }))
            .unwrap(),
        ..Default::default()
    };
    async fn until(what: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !what() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("did not happen");
    }

    let mut extensions = crate::Extensions::default();
    extensions.register_plugin(Fixture).unwrap();
    let process = Arc::new(extensions.initialize().unwrap());
    let startup = config(serde_json::json!({"work": {}}));
    let live = LiveProviders::start(process, &startup, Vec::new()).unwrap();
    let loader = MemoryLoader::new(startup);
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let _following = live.clone().follow(hub.handle(), |_| {});
    let registry = live.registry();
    let temp = ProviderId::new("slow-fixture", "temp");
    let other = ProviderId::new("slow-fixture", "other");

    // Revision 2 adds `temp`; its construction is slow.
    loader.publish(config(serde_json::json!({"work": {}, "temp": {"gate": 0}})));
    until(|| ENTERED[0].load(Ordering::SeqCst)).await;

    // While it builds, revision 3 is accepted: `temp` is gone again, `other`
    // is new (and slow too, so the window stays open for this test).
    loader.publish(config(serde_json::json!({"work": {}, "other": {"gate": 1}})));
    hub.handle().settle().await.unwrap();
    let accepted = hub.handle().current();
    assert_eq!(accepted.revision, 3);
    assert!(!accepted.value.providers["slow-fixture"].contains_key("temp"));
    assert!(registry.get(&temp).is_none(), "nothing published yet");

    // The first build finishes: superseded, yet published.
    RELEASE[0].store(true, Ordering::SeqCst);
    until(|| ENTERED[1].load(Ordering::SeqCst)).await;
    let visible = registry.get(&temp).is_some();
    eprintln!(
        "hub revision {} has no `temp`; registry offers `temp`: {visible}",
        hub.handle().current().revision
    );
    assert!(
        visible,
        "expected the superseded instance to be published; if this fails follow() re-checks the hub"
    );
    assert!(live.login().is_none() || registry.get(&other).is_none());

    // It converges once the second build completes.
    RELEASE[1].store(true, Ordering::SeqCst);
    until(|| registry.get(&other).is_some()).await;
    assert!(registry.get(&temp).is_none());
    hub.close().await;
}
