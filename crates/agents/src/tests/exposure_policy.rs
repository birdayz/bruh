use super::*;
use bruh_core::tool::{Exposure, ExposurePolicy, Tool, ToolDef, ToolOut};

struct Leaf;

#[async_trait]
impl Tool for Leaf {
    async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
        ToolOut::ok("ok")
    }
}

fn definition(name: &str) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: format!("{name} tool"),
        parameters: serde_json::json!({"type": "object"}),
        asyncness: Default::default(),
        concurrency: Default::default(),
        doc: None,
    }
}

fn minimal() -> ExposurePolicy {
    ExposurePolicy::DirectOnly(
        ["bash", "write", "read", "edit", "tasks", "script"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
    )
}

fn base_registry() -> Registry {
    let base = Registry::new();
    let coordinator = Arc::new(bruh_script::TypeScriptTool::default());
    base.register(coordinator.clone(), coordinator.definition())
        .unwrap();
    for name in ["bash", "write", "read", "edit", "browser"] {
        base.register(Arc::new(Leaf), definition(name)).unwrap();
    }
    base.register(Arc::new(Leaf), definition("docs.search"))
        .unwrap()
        .set_exposure(Exposure::Nested)
        .unwrap();
    base
}

fn child_spec(s: &Session, name: &str, tools: Option<Vec<String>>) -> Spec {
    Spec {
        name: name.into(),
        parent: ROOT.into(),
        provider: ProviderId::default_instance("mock"),
        model: "mock".into(),
        effort: None,
        cwd: s._dir.path().to_path_buf(),
        computer: None,
        tools,
        plugin_tools: None,
        journal: None,
        deleted: false,
        created: 0,
    }
}

fn child(s: &Session, name: &str) -> (Registry, Agent) {
    let tools = s
        .agents
        .tools_for(
            &child_spec(s, name, None),
            s.agents.new_life(),
            &s.agents.shared.base.snapshot(),
        )
        .unwrap();
    // As in a frontend's factory: agent-local tasks and skills arrive after the
    // inherited tools and the child's own agents tool.
    let agent = Agent::new(
        script(serde_json::json!([])),
        tools.clone(),
        ToolCtx {
            cwd: s._dir.path().to_path_buf(),
        },
    );
    tools
        .register(Arc::new(Leaf), definition("skills"))
        .unwrap();
    (tools, agent)
}

fn advertised_names(registry: &Registry) -> Vec<String> {
    registry.specs().into_iter().map(|spec| spec.name).collect()
}

fn assert_minimal(registry: &Registry) {
    assert_eq!(
        advertised_names(registry),
        ["bash", "edit", "read", "script", "tasks", "write"]
    );
    let snapshot = registry.snapshot();
    for name in ["browser", "skills"] {
        assert_eq!(snapshot.source_exposure(name), Some(Exposure::Direct));
        assert_eq!(snapshot.exposure(name), Some(Exposure::Nested));
        assert!(snapshot.get(name).is_some());
    }
    for name in ["agents.spawn", "agents.ask", "agents.send", "docs.search"] {
        assert_eq!(snapshot.source_exposure(name), Some(Exposure::Nested));
        assert_eq!(snapshot.exposure(name), Some(Exposure::Nested));
    }
}

#[tokio::test]
async fn existing_and_new_children_share_live_policy_without_baking_effective_exposure() {
    let base = base_registry();
    let (policy, publisher) = bruh_core::managed::channel(ExposurePolicy::Source);
    base.set_exposure_policy(policy);
    let s = session_with_registry(script(serde_json::json!([])), base.clone());
    let (before, _before_agent) = child(&s, "before");
    assert!(
        advertised_names(&before)
            .iter()
            .any(|name| name == "browser")
    );

    publisher.replace(minimal());
    let (during, _during_agent) = child(&s, "during");
    // A frontend can register session-bound tools after policy is active.
    base.register(Arc::new(Leaf), definition("skills")).unwrap();
    for registry in [&base, &before, &during] {
        assert_minimal(registry);
    }
    assert!(!Arc::ptr_eq(
        &base.get("agents.spawn").unwrap(),
        &during.get("agents.spawn").unwrap()
    ));
    let pinned = during.snapshot();

    publisher.replace(ExposurePolicy::Source);
    for registry in [&base, &before, &during] {
        let snapshot = registry.snapshot();
        for name in ["browser", "skills"] {
            assert_eq!(snapshot.exposure(name), Some(Exposure::Direct));
            assert!(advertised_names(registry).iter().any(|shown| shown == name));
        }
        for name in ["agents.spawn", "agents.ask", "agents.send", "docs.search"] {
            assert_eq!(snapshot.exposure(name), Some(Exposure::Nested));
            assert!(!advertised_names(registry).iter().any(|shown| shown == name));
        }
    }
    assert_eq!(pinned.exposure("browser"), Some(Exposure::Nested));
    assert_eq!(pinned.specs().len(), 6);

    publisher.replace(minimal());
    for registry in [&base, &before, &during] {
        assert_minimal(registry);
    }
}

#[tokio::test]
async fn a_child_created_after_policy_closes_inherits_the_last_accepted_value() {
    let base = base_registry();
    let (policy, publisher) = bruh_core::managed::channel(minimal());
    base.set_exposure_policy(policy);
    let s = session_with_registry(script(serde_json::json!([])), base.clone());
    publisher.close();

    let (child, _agent) = child(&s, "closed");
    assert_minimal(&child);
    assert_eq!(
        base.snapshot().exposure("agents.spawn"),
        Some(Exposure::Nested)
    );
    assert_eq!(base.snapshot().exposure("browser"), Some(Exposure::Nested));
}

#[tokio::test]
async fn a_child_selection_without_a_coordinator_keeps_the_direct_fallback() {
    let base = base_registry();
    base.set_exposure_policy(Managed::fixed(minimal()));
    let s = session_with_registry(script(serde_json::json!([])), base);
    let child = s
        .agents
        .tools_for(
            &child_spec(&s, "narrow", Some(vec!["read".into(), "browser".into()])),
            s.agents.new_life(),
            &s.agents.shared.base.snapshot(),
        )
        .unwrap();

    assert_eq!(child.snapshot().exposure("browser"), Some(Exposure::Nested));
    assert_eq!(
        child.snapshot().source_exposure("browser"),
        Some(Exposure::Direct)
    );
    assert_eq!(advertised_names(&child), ["browser", "read"]);
    assert!(child.get("script").is_none());
    assert!(child.get("agents.ask").is_none());
}
