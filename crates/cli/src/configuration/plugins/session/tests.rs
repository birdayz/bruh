use super::*;
use crate::configuration::plugins::ProcessPluginHost;
use crate::configuration::providers::ProviderKind;
use async_trait::async_trait;
use bruh_agents::{Agents, Build, Create, Limits, ROOT};
use bruh_core::Registry;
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

struct StaticProbe;

impl NativePlugin for StaticProbe {
    fn namespace(&self) -> &str {
        "static_fixture"
    }

    fn install(&self, host: &mut PluginHost, context: &SessionPluginContext<'_>) -> Result<()> {
        host.tool(Arc::new(Reads(json!("static"))), definition("static_sudo"))?;
        if !context.is_root() {
            for name in ["child_only", "select_account"] {
                // The creator lacks child_only and has select_account only
                // under another plugin owner, not this one.
                host.tool(Arc::new(Reads(json!(null))), definition(name))?;
            }
        }
        Ok(())
    }
}

struct Reads(Value);

#[async_trait]
impl Tool for Reads {
    async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
        if args["sudo"] == true {
            return ToolOut::ok("elevation reached the fixture executor");
        }
        ToolOut::ok(self.0.to_string())
    }
}

fn definition(name: &str) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: "Return fixture".into(),
        parameters: json!({"type":"object", "properties":{"sudo":{"type":"boolean"}}}),
        asyncness: Async::Never,
        concurrency: Default::default(),
        doc: None,
    }
}

fn binding(name: &str, value: Value) -> ToolSet {
    ToolSet::one(Arc::new(Reads(value)), definition(name))
}

async fn assert_no_sudo(tools: &Registry, name: &str, ctx: &ToolCtx) {
    let schema = tools
        .all_specs()
        .into_iter()
        .find(|spec| spec.name == name)
        .unwrap();
    assert!(schema.parameters["properties"].get("sudo").is_none());
    let tool = tools.get(name).unwrap();
    let ToolOut::Done(out) = tool.run(json!({"sudo":true}), ctx).await else {
        panic!("expected a refusal")
    };
    assert!(
        out.is_error
            && out
                .text
                .contains("sudo is only available to the root agent")
    );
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

    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        let mut writer = self.inner.create_journal(path, meta)?;
        writer.append(&bruh_core::Item::user("Replay this fixture"))?;
        Ok(writer)
    }

    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        self.inner.open_journal(path)
    }
}

#[tokio::test]
async fn plugin_uses_exact_accounts_and_fresh_bindings_obey_the_child_allowlist() {
    assert_child_scope(None).await;
    assert_child_scope(Some("select_account, late, static_sudo")).await;
}

async fn assert_child_scope(only: Option<&str>) {
    let mut extensions = Extensions::default();
    let publishers = Arc::new(Mutex::new(Vec::new()));
    extensions
        .register_plugin(Probe(publishers.clone()))
        .unwrap();
    extensions.register_plugin(StaticProbe).unwrap();
    let process = Arc::new(extensions.initialize().unwrap());
    let config = Arc::new(
        serde_json::from_value(json!({
            "providers": { "offline": { "first": {"label":"one"}, "second": {"label":"two"} } }
        }))
        .unwrap(),
    );
    let providers = process.providers.instances(&config).unwrap();
    let session = SessionPlugins::new(process, config, only);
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
    if only.is_some() {
        root.retain(&["select_account".into(), "late".into(), "static_sudo".into()]);
    }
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
    let root_journal = temp.path().join("root.jsonl");
    let agents = Agents::new(factory.clone(), root.clone(), vec![], Limits::default());
    agents.attach_root(agent.inbox(), Some(&root_journal));
    let create = |name: &str, tools| Create {
        name: name.into(),
        provider: Some(second.clone()),
        model: None,
        effort: None,
        cwd: ctx.cwd.clone(),
        computer: None,
        tools,
    };
    for (name, tools) in [
        ("child", Some(vec!["select_account".into()])),
        ("all", None),
        ("empty", Some(vec![])),
    ] {
        agents.create(ROOT, create(name, tools)).await.unwrap();
    }
    let child = catalogs.lock().unwrap()["child"].clone();
    let all = catalogs.lock().unwrap()["all"].clone();
    let empty = catalogs.lock().unwrap()["empty"].clone();
    assert_eq!(empty.names(), ["tasks"]);
    assert!(all.get("child_only").is_none());
    assert!(child.get("static_sudo").is_none());
    assert_no_sudo(&all, "static_sudo", &ctx).await;
    assert_no_sudo(&child, "select_account", &ctx).await;
    for (tools, id, is_root) in [(&root, &first, true), (&child, &second, false)] {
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
    let initial = publishers.lock().unwrap().clone();
    assert_eq!(initial.len(), 4);
    for publisher in &initial[1..] {
        publisher.set(binding("unlisted", json!(null))).unwrap();
        publisher.set(binding("late", json!(null))).unwrap();
    }
    assert!(child.get("late").is_none());
    assert!(all.get("late").is_none(), "never present at delegation");
    // A descendant cannot recover a tool their actual creator no longer has,
    // even though the root has it and the creator's requested list was omitted.
    agents
        .create("all", create("grandchild", None))
        .await
        .unwrap();
    let grandchild = catalogs.lock().unwrap()["grandchild"].clone();
    assert!(grandchild.get("select_account").is_none());
    assert_no_sudo(&grandchild, "static_sudo", &ctx).await;
    // The creator did have select_account at delegation and can publish a fresh
    // implementation, which must continue to strip and reject sudo.
    initial[2]
        .set(binding("select_account", json!(null)))
        .unwrap();
    assert_no_sudo(&all, "select_account", &ctx).await;
    let mut later = binding("late", json!(null));
    later.push(Arc::new(Reads(json!(null))), definition("select_account"));
    initial[0].set(later).unwrap();
    assert!(root.get("late").is_some());
    agents.shutdown(std::time::Duration::from_secs(1)).await;

    let agents = Agents::new(factory, root, vec![], Limits::default());
    agents.attach_root(agent.inbox(), Some(&root_journal));
    let (restored, failed) = agents.restore().await;
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(restored.len(), 4);
    let all = catalogs.lock().unwrap()["all"].clone();
    let grandchild = catalogs.lock().unwrap()["grandchild"].clone();
    assert_no_sudo(&all, "select_account", &ctx).await;
    assert!(
        grandchild.get("select_account").is_none(),
        "saved delegation was narrower"
    );
    let reopened = publishers.lock().unwrap().clone();
    assert_eq!(reopened.len(), 9);
    for publisher in &reopened[5..] {
        publisher.set(binding("late", json!(null))).unwrap();
    }
    assert!(
        all.get("late").is_none(),
        "not in original delegation even after replay"
    );
    assert!(grandchild.get("late").is_none());
}
