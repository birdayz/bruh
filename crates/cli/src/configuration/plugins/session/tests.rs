use super::*;
use crate::configuration::plugins::ProcessPluginHost;
use crate::configuration::providers::ProviderKind;
use async_trait::async_trait;
use bruh_agents::{Agents, Build, Create, Limits, ROOT};
use bruh_core::managed::Managed;
use bruh_core::mock::Mock;
use bruh_core::plugin::PluginTools;
use bruh_core::session::{Meta, SessionRecord, SessionWriter};
use bruh_core::tool::{Async, Tool, ToolCtx, ToolDef, ToolOut, ToolSet};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Deserialize)]
struct Settings {
    label: String,
}

struct Probe(Arc<Mutex<Vec<PluginTools>>>);

impl NativePlugin for Probe {
    fn namespace(&self) -> &str {
        "fixture"
    }

    fn register(&self, host: &mut ProcessPluginHost<'_>) -> Result<()> {
        host.register_provider(
            ProviderKind::new("offline", |_, _: Settings| {
                Ok(Mock::new(serde_json::from_value(json!({
                    "present_as":"offline", "steps": []
                }))?))
            })
            .with_default_instance(),
        )
    }

    fn install(&self, host: &mut PluginHost, context: &SessionPluginContext<'_>) -> Result<()> {
        let first = ProviderId::new("offline", "first");
        let second = ProviderId::new("offline", "second");
        for id in [&first, &second] {
            assert_eq!(context.providers().get(id).unwrap().id(), *id);
        }
        assert!(
            context
                .settings::<Settings>(&ProviderId::default_instance("offline"))
                .is_err()
        );
        assert!(
            context
                .settings::<Settings>(&ProviderId::new("offline", "typo"))
                .is_err()
        );
        let instance_scopes = [
            context.settings::<Settings>(&first)?.label,
            context.settings::<Settings>(&second)?.label,
        ];
        assert_eq!(instance_scopes, ["one", "two"]);
        let value = json!({
            "first": instance_scopes[0],
            "second": instance_scopes[1],
            "direct_provider": context.provider(),
            "root": context.is_root(),
        });
        self.0
            .lock()
            .unwrap()
            .push(host.tools(binding("select_account", value))?);
        Ok(())
    }
}

struct Reads(Value);

#[async_trait]
impl Tool for Reads {
    async fn run(&self, _args: Value, _: &ToolCtx) -> ToolOut {
        ToolOut::ok(self.0.to_string())
    }
}

fn binding(name: &str, value: Value) -> ToolSet {
    ToolSet::one(
        Arc::new(Reads(value)),
        ToolDef {
            name: name.into(),
            description: "Return fixture".into(),
            parameters: json!({"type":"object"}),
            asyncness: Async::Never,
            concurrency: Default::default(),
        },
    )
}

struct RecordingFactory {
    inner: crate::agents::Factory,
    catalogs: Arc<Mutex<BTreeMap<String, Registry>>>,
}

#[async_trait]
impl bruh_agents::Factory for RecordingFactory {
    fn installs_plugin(&self, namespace: &str) -> bool {
        self.inner.installs_plugin(namespace)
    }

    async fn build(&self, build: Build) -> Result<Agent> {
        let name = build.spec.name.clone();
        let tools = build.tools.clone();
        let agent = self.inner.build(build).await?;
        self.catalogs.lock().unwrap().insert(name, tools);
        Ok(agent)
    }

    fn create_journal(&self, _: &Path, _: &Meta) -> Result<Box<dyn SessionWriter>> {
        unreachable!("persistence disabled")
    }

    fn open_journal(&self, _: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        unreachable!("persistence disabled")
    }
}

#[tokio::test]
async fn plugin_uses_exact_accounts_and_fresh_bindings_obey_the_child_allowlist() {
    let mut extensions = Extensions::default();
    let publishers = Arc::new(Mutex::new(Vec::new()));
    extensions
        .register_plugin(Probe(publishers.clone()))
        .unwrap();
    let process = Arc::new(extensions.initialize().unwrap());
    let config = Arc::new(
        serde_json::from_value(json!({
            "providers": { "offline": { "first": {"label":"one"}, "second": {"label":"two"} } }
        }))
        .unwrap(),
    );
    let providers = process.providers.instances(&config).unwrap();
    let session = SessionPlugins::new(process, config, Some("select_account, late"));
    let root = Registry::new();
    let temp = tempfile::tempdir().unwrap();
    let ctx = ToolCtx {
        cwd: temp.path().into(),
    };
    let first = ProviderId::new("offline", "first");
    let second = ProviderId::new("offline", "second");
    let agent = Agent::new(
        providers.get(&first).unwrap().clone(),
        root.clone(),
        ToolCtx {
            cwd: ctx.cwd.clone(),
        },
    );
    let agent = session
        .install(agent, &providers, true, false, None, None)
        .unwrap();
    root.retain(&["select_account".into(), "late".into()]);
    let catalogs = Arc::new(Mutex::new(BTreeMap::new()));
    let factory = Arc::new(RecordingFactory {
        inner: crate::agents::Factory {
            providers,
            session_plugins: session,
            system: String::new(),
            retry: Managed::fixed(Default::default()),
            compactor: Managed::fixed(bruh_core::compaction::build(Default::default())),
            context: None,
            skills: Arc::default(),
            computers: None,
            scratch_home: None,
        },
        catalogs: catalogs.clone(),
    });
    let agents = Agents::new(factory, root.clone(), vec![], Limits::default());
    agents.attach_root(agent.inbox(), None);
    for (name, tools) in [
        ("child", Some(vec!["select_account".into()])),
        ("all", None),
    ] {
        agents
            .create(
                ROOT,
                Create {
                    name: name.into(),
                    provider: Some(second.clone()),
                    model: None,
                    effort: None,
                    cwd: ctx.cwd.clone(),
                    computer: None,
                    tools,
                },
            )
            .await
            .unwrap();
    }
    let child = catalogs.lock().unwrap()["child"].clone();
    let all = catalogs.lock().unwrap()["all"].clone();
    for (tools, id, is_root) in [(&root, first, true), (&child, second, false)] {
        let tool = tools.get("select_account").unwrap();
        assert_eq!(tool.plugin_namespace(), Some("fixture"));
        let ToolOut::Done(out) = tool.run(json!({}), &ctx).await else {
            panic!("expected a direct result")
        };
        let out: Value = serde_json::from_str(&out.text).unwrap();
        assert_eq!(out["first"], "one");
        assert_eq!(out["second"], "two");
        assert_eq!(out["direct_provider"], json!(id));
        assert_eq!(out["root"], is_root);
    }
    let publishers = publishers.lock().unwrap();
    assert_eq!(publishers.len(), 3);
    // Both child catalogs hide a late name outside the process allowlist.
    for publisher in &publishers[1..] {
        publisher.set(binding("unlisted", json!(null))).unwrap();
    }
    assert!(child.get("unlisted").is_none());
    assert!(all.get("unlisted").is_none());
    // A name in the process allowlist is still blocked by the explicit child list.
    for publisher in &publishers[1..] {
        publisher.set(binding("late", json!(null))).unwrap();
    }
    assert!(child.get("late").is_none());
    assert!(all.get("late").is_some());
    assert!(root.get("select_account").is_some());
}
