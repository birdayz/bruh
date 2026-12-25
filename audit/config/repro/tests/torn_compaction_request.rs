//! Reproduction (finding 3): the compaction request is built from two catalog
//! snapshots (crates/core/src/agent.rs:1528 and 1530), the model step from one
//! (agent.rs:1827, 1837-1839). A configuration reload that lands between the
//! two gives a request whose system prompt was chosen for one tool mode and
//! whose tool list is the other's.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Result;
use async_trait::async_trait;
use bruh_core::interceptor::InterceptorCx;
use bruh_core::managed::{self, Publisher};
use bruh_core::mock::{Mock, Script};
use bruh_core::tool::{Async, Concurrency, ExposurePolicy, ToolPolicy};
use bruh_core::{Agent, Compactor, Item, Registry, Tool, ToolCtx, ToolDef, ToolOut};

struct Stub;

#[async_trait]
impl Tool for Stub {
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        ToolOut::ok("ok")
    }
}

/// The managed `tools` value. The registry calls `apply` on the value it takes
/// up inside every `snapshot()` (tool.rs:2491-2495). While `armed`, that call
/// stands in for the configuration runtime's section task publishing the other
/// mode right after this snapshot was taken, i.e. between two consecutive
/// snapshots, which is where another thread can run.
struct Flipping {
    exposure: ExposurePolicy,
    other: ExposurePolicy,
    publisher: Arc<OnceLock<Publisher<Flipping>>>,
    armed: Arc<AtomicBool>,
}

impl ToolPolicy for Flipping {
    fn exposure(&self) -> &ExposurePolicy {
        &self.exposure
    }
    fn apply(&self) {
        if self.armed.load(Ordering::SeqCst)
            && let Some(publisher) = self.publisher.get()
        {
            publisher.replace(Flipping {
                exposure: self.other.clone(),
                other: self.exposure.clone(),
                publisher: self.publisher.clone(),
                armed: self.armed.clone(),
            });
        }
    }
}

/// Records the request prefix the compaction was handed.
struct Capture(Arc<Mutex<Vec<(String, Vec<String>)>>>);

#[async_trait]
impl Compactor for Capture {
    async fn compact(
        &mut self,
        _history: &[Item],
        cx: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        let prefix = cx.conversation().expect("the compaction request prefix");
        let mut tools: Vec<String> = prefix.tools.iter().map(|tool| tool.name.clone()).collect();
        tools.sort();
        self.0.lock().unwrap().push((prefix.system.clone(), tools));
        Ok(None)
    }
}

#[tokio::test]
async fn a_reload_between_the_two_snapshots_tears_the_compaction_request() {
    let registry = Registry::new();
    let script_tool = Arc::new(bruh_script::TypeScriptTool::default());
    registry
        .register(script_tool.clone(), script_tool.definition())
        .unwrap();
    registry
        .register(
            Arc::new(Stub),
            ToolDef {
                name: "bash".into(),
                description: "shell".into(),
                parameters: serde_json::json!({"type": "object"}),
                asyncness: Async::Never,
                concurrency: Concurrency::Exclusive,
            },
        )
        .unwrap();

    // `tools.mode: standard` and `tools.mode: script`.
    let standard = ExposurePolicy::Source;
    let script_mode = ExposurePolicy::DirectOnly(["script".to_string()].into());
    let cell = Arc::new(OnceLock::new());
    let armed = Arc::new(AtomicBool::new(false));
    let (policy, publisher) = managed::channel(Flipping {
        exposure: standard.clone(),
        other: script_mode.clone(),
        publisher: cell.clone(),
        armed: armed.clone(),
    });
    cell.set(publisher).ok().unwrap();
    registry.set_exposure_policy(policy);

    let script: Script = serde_json::from_value(serde_json::json!({ "steps": [] })).unwrap();
    let provider: Arc<dyn bruh_core::Provider> = Arc::new(Mock::new(script));
    let captured = Arc::new(Mutex::new(Vec::new()));
    let seen = captured.clone();
    let mut agent = Agent::new(provider, registry.clone(), ToolCtx { cwd: ".".into() })
        .with_system("BASE")
        .with_tool_guidance()
        .with_plugin("compaction", move |host| host.compactor(Capture(seen)))
        .unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    // The two consistent requests, with no reload in flight.
    agent.compact(&tx).await.unwrap();
    cell.get().unwrap().replace(Flipping {
        exposure: script_mode.clone(),
        other: standard.clone(),
        publisher: cell.clone(),
        armed: armed.clone(),
    });
    agent.compact(&tx).await.unwrap();
    let (standard_request, script_request) = {
        let seen = captured.lock().unwrap();
        (seen[0].clone(), seen[1].clone())
    };
    eprintln!("standard mode offers {:?}; script mode offers {:?}", standard_request.1, script_request.1);
    assert!(standard_request.1.contains(&"bash".to_string()));
    assert_eq!(script_request.1, ["script"]);
    assert_ne!(standard_request.0, script_request.0, "each mode has its own system prompt");

    // A reload lands between the two snapshots of one compaction request.
    armed.store(true, Ordering::SeqCst);
    agent.compact(&tx).await.unwrap();
    armed.store(false, Ordering::SeqCst);
    let torn = captured.lock().unwrap()[2].clone();
    let system_of = if torn.0 == standard_request.0 {
        "standard"
    } else if torn.0 == script_request.0 {
        "script"
    } else {
        "neither"
    };
    let tools_of = if torn.1 == standard_request.1 {
        "standard"
    } else if torn.1 == script_request.1 {
        "script"
    } else {
        "neither"
    };
    eprintln!("torn request: system prompt of `{system_of}` mode, tools of `{tools_of}` mode: {:?}", torn.1);
    assert_ne!(system_of, "neither");
    assert_ne!(tools_of, "neither");
    assert_ne!(
        system_of, tools_of,
        "expected the tear this reproduction demonstrates; if this fails the request uses one snapshot"
    );
}
