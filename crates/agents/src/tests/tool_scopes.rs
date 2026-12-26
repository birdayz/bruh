use super::*;
use bruh_core::tool::{Async, Concurrency, Exposure, Tool, ToolDef, ToolOut};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counter {
    /// The agents it was forked for, in order.
    forks: Arc<Mutex<Vec<String>>>,
    calls: AtomicUsize,
}

#[async_trait]
impl Tool for Counter {
    fn fork_for_agent(&self, agent: &str) -> Option<Arc<dyn Tool>> {
        self.forks.lock().unwrap().push(agent.to_string());
        Some(Arc::new(Self {
            forks: self.forks.clone(),
            calls: AtomicUsize::new(0),
        }))
    }
    async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
        ToolOut::ok(self.calls.fetch_add(1, Ordering::SeqCst).to_string())
    }
}

struct RecordingFactory {
    inner: Fixture,
    tools: Mutex<Vec<(String, Registry)>>,
}

#[async_trait]
impl Factory for RecordingFactory {
    async fn build(&self, build: Build) -> Result<Agent> {
        self.tools
            .lock()
            .unwrap()
            .push((build.spec.name.clone(), build.tools.clone()));
        self.inner.build(build).await
    }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        self.inner.create_journal(path, meta)
    }
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        self.inner.open_journal(path)
    }
}

async fn count(tool: Arc<dyn Tool>) -> String {
    let ToolOut::Done(done) = tool
        .run(serde_json::json!({}), &ToolCtx { cwd: ".".into() })
        .await
    else {
        panic!("counter is immediate");
    };
    done.text
}

#[tokio::test]
async fn stateful_tools_fork_only_for_selected_children_and_keep_catalog_policy() {
    let base = Registry::new();
    let forks = Arc::new(Mutex::new(Vec::<String>::new()));
    let counter = Arc::new(Counter {
        forks: forks.clone(),
        calls: AtomicUsize::new(0),
    });
    let definition = ToolDef {
        name: "browser".into(),
        description: "fixture".into(),
        parameters: serde_json::json!({"type":"object", "properties":{"sudo":{"type":"boolean"}}}),
        asyncness: Async::Never,
        concurrency: Concurrency::Parallel,
    };
    base.register(counter.clone(), definition.clone())
        .unwrap()
        .set_exposure(Exposure::Nested)
        .unwrap();
    let shared: Arc<dyn Tool> = Arc::new(bruh_core::tools::Read::default());
    base.register(shared.clone(), bruh_core::tools::Read::default().definition())
        .unwrap();
    let factory = Arc::new(RecordingFactory {
        inner: Fixture {
            provider: script(serde_json::json!([])),
        },
        tools: Mutex::new(Vec::new()),
    });
    let agents = Agents::new(factory.clone(), base, vec![], Limits::default());
    let root = Agent::new(
        factory.inner.provider.clone(),
        Registry::new(),
        ToolCtx { cwd: ".".into() },
    );
    agents.attach_root(root.inbox(), None);
    assert!(forks.lock().unwrap().is_empty());
    let mut excluded = create_request("excluded");
    excluded.tools = Some(vec!["read".into()]);
    agents.create(ROOT, excluded).await.unwrap();
    assert!(forks.lock().unwrap().is_empty());
    agents.create(ROOT, create_request("one")).await.unwrap();
    agents.create(ROOT, create_request("two")).await.unwrap();
    agents
        .create("one", create_request("nested"))
        .await
        .unwrap();
    agents.delete(Some(ROOT), "two").unwrap();
    agents.create(ROOT, create_request("two")).await.unwrap();
    // Each fork is for the child that will own it, by name.
    assert_eq!(*forks.lock().unwrap(), ["one", "two", "nested", "two"]);

    let built = factory.tools.lock().unwrap().clone();
    assert!(built[0].1.get("browser").is_none());
    for (_, tools) in &built {
        assert!(Arc::ptr_eq(&tools.get("read").unwrap(), &shared));
    }
    assert_eq!(count(counter.clone()).await, "0");
    for (_, tools) in &built[1..] {
        let snapshot = tools.snapshot();
        assert_eq!(snapshot.exposure("browser"), Some(Exposure::Nested));
        assert_eq!(snapshot.asyncness("browser"), Some(Async::Never));
        assert_eq!(snapshot.concurrency("browser"), Concurrency::Parallel);
        let spec = snapshot
            .all_specs()
            .into_iter()
            .find(|spec| spec.name == "browser")
            .unwrap();
        assert_eq!(spec.description, definition.description);
        assert!(spec.parameters["properties"].get("sudo").is_none());
        let tool = tools.get("browser").unwrap();
        let ToolOut::Done(denied) = tool
            .run(
                serde_json::json!({"sudo":true}),
                &ToolCtx { cwd: ".".into() },
            )
            .await
        else {
            panic!("sudo refusal is immediate");
        };
        assert!(denied.is_error);
        assert_eq!(count(tool.clone()).await, "0");
        assert_eq!(count(tool).await, "1");
    }
    assert_eq!(count(counter).await, "1");
    agents.shutdown(Duration::ZERO).await;
}
