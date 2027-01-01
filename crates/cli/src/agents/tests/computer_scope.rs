use super::*;
use bruh_agents::{Agents, Location, ROOT};
use bruh_computers::{Attachment, Catalog, ComputerConfig, Connected, Connector};
use bruh_core::Registry;
use bruh_core::computer::{Computer, ExecOutput, ExecRequest};
use bruh_core::event::Event;
use bruh_core::item::Item;
use bruh_core::tool::{Done, Tool, ToolOut};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Default)]
struct Remote(Mutex<BTreeMap<PathBuf, Vec<u8>>>);

#[async_trait]
impl Computer for Remote {
    async fn read(&self, path: &Path) -> Result<Vec<u8>> {
        self.0
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("remote file not found"))
    }
    async fn write(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        self.0.lock().unwrap().insert(path.into(), bytes.into());
        Ok(())
    }
    async fn create_dir_all(&self, _: &Path) -> Result<()> {
        Ok(())
    }
    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput> {
        Ok(ExecOutput {
            output: format!("{}: {}", request.cwd.display(), request.command).into_bytes(),
            exit_code: 0,
            shell_exited: true,
            truncated: false,
        })
    }
}

struct Connect(Arc<Remote>, PathBuf);
#[async_trait]
impl Connector for Connect {
    async fn connect(&self) -> Result<Connected> {
        Ok(Connected {
            computer: self.0.clone(),
            cwd: self.1.clone(),
        })
    }
}

#[derive(Clone)]
struct Built {
    tools: Registry,
    context: Vec<PathBuf>,
}
struct Recording {
    inner: Factory,
    built: Mutex<BTreeMap<String, Built>>,
}
#[async_trait]
impl bruh_agents::Factory for Recording {
    fn resolve_location(
        &self,
        computer: Option<&str>,
        cwd: Option<&Path>,
        creator: &Location,
    ) -> Result<Location> {
        self.inner.resolve_location(computer, cwd, creator)
    }
    async fn build(&self, build: Build) -> Result<Agent> {
        let name = build.spec.name.clone();
        let tools = build.tools.clone();
        let agent = self.inner.build(build).await?;
        self.built.lock().unwrap().insert(
            name,
            Built {
                tools,
                context: agent.context_files().to_vec(),
            },
        );
        Ok(agent)
    }
    fn providers(&self) -> Option<Providers> {
        Some(self.inner.providers.clone())
    }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        self.inner.create_journal(path, meta)
    }
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        self.inner.open_journal(path)
    }
}

struct Session {
    dir: tempfile::TempDir,
    root: Agent,
    base: Registry,
    factory: Arc<Recording>,
    catalog: Arc<Catalog>,
    remote: Arc<Remote>,
    agents: Agents,
    journal: PathBuf,
    /// Agents keeping `remote` and `other` connected in the session, as
    /// spawning onto a computer requires.
    _holders: Vec<Arc<Attachment>>,
}
impl Session {
    async fn new(steps: Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".bruh")).unwrap();
        std::fs::write(
            home.join(".bruh/AGENTS.md"),
            "controller-global instructions",
        )
        .unwrap();
        let remote = Arc::new(Remote::default());
        let base = Registry::new();
        let catalog =
            Catalog::new(&bruh_core::mock::tools(), &base, dir.path().into(), true).unwrap();
        let mut holders = Vec::new();
        for (name, cwd) in [("remote", "/remote/base"), ("other", "/other/base")] {
            let holder = catalog.agent(&format!("holder-{name}"));
            let config = ComputerConfig {
                endpoint: "fixture".into(),
                working_directory: cwd.into(),
                identity: None,
                connector: Arc::new(Connect(remote.clone(), cwd.into())),
            };
            catalog.attach(&holder, name, config).await.unwrap();
            holders.push(holder);
        }
        let script = Arc::new(bruh_script::TypeScriptTool::default());
        base.register(script.clone(), script.definition()).unwrap();
        let provider = Arc::new(bruh_core::mock::Mock::new(
            serde_json::from_value(json!({"steps":steps})).unwrap(),
        ));
        let mut providers = Providers::new();
        providers.register(provider.clone());
        let factory = Arc::new(Recording {
            inner: Factory {
                providers,
                session_plugins: Default::default(),
                system: "fixture".into(),
                retry: Managed::fixed(RetryPolicy::default()),
                compactor: Managed::fixed(compaction::build(Default::default())),
                context: Some(Some(home)),
                skills: Arc::new(std::sync::OnceLock::new()),
                computers: Some(catalog.clone()),
                scratch: Some(dir.path().join("home/.bruh/scratch")),
            },
            built: Mutex::new(BTreeMap::new()),
        });
        let agents = Agents::new(
            factory.clone(),
            base.clone(),
            EXCLUDE.iter().map(|s| s.to_string()).collect(),
            Default::default(),
        );
        agents.register_tools(&base, ROOT).unwrap();
        let root = Agent::new(
            provider,
            base.clone(),
            ToolCtx {
                cwd: dir.path().into(),
            },
        );
        let journal = dir.path().join("sessions/root.jsonl");
        agents.attach_root(root.inbox(), Some(&journal));
        Self {
            dir,
            root,
            base,
            factory,
            catalog,
            remote,
            agents,
            journal,
            _holders: holders,
        }
    }
    fn tools(&self, name: &str) -> Registry {
        self.factory
            .built
            .lock()
            .unwrap()
            .get(name)
            .unwrap()
            .tools
            .clone()
    }
    fn reopen(&self) -> Agents {
        let agents = Agents::new(
            self.factory.clone(),
            self.base.clone(),
            vec![],
            Default::default(),
        );
        agents.attach_root(self.root.inbox(), Some(&self.journal));
        agents
    }
}

async fn run(tool: Arc<dyn Tool>, args: Value, cwd: &Path) -> Done {
    match tool.run(args, &ToolCtx { cwd: cwd.into() }).await {
        ToolOut::Done(done) => done,
        ToolOut::Deferred(work) => work.await,
    }
}

async fn spawn(tools: &Registry, args: Value, cwd: &Path) {
    let done = run(tools.get("agents.spawn").unwrap(), args, cwd).await;
    assert!(!done.is_error, "{}", done.text);
}

#[tokio::test]
async fn remote_spawn_scope_survives_delegation_filters_and_persistence_without_local_cwd() {
    let s = Session::new(json!([])).await;
    let remote_cwd = s.dir.path().join("no-sshfs/workspace/project");
    assert!(!remote_cwd.exists());
    spawn(
        &s.base,
        json!({
            "name":"worker", "computer":"remote", "cwd":remote_cwd,
            "tools":["script","bash","read","write","edit"]
        }),
        s.dir.path(),
    )
    .await;
    let worker = s.agents.entry("worker").unwrap();
    assert_eq!(worker.computer.as_deref(), Some("remote"));
    assert_eq!(worker.cwd, remote_cwd);
    let tools = s.tools("worker");
    spawn(
        &tools,
        json!({"name":"nested", "cwd":"../library", "tools":["script","read","write"]}),
        &remote_cwd,
    )
    .await;
    let nested = s.agents.entry("nested").unwrap();
    assert_eq!(nested.computer.as_deref(), Some("remote"));
    assert_eq!(nested.cwd, remote_cwd.parent().unwrap().join("library"));
    assert!(s.tools("nested").get("bash").is_none());
    let denied = run(
        s.tools("nested").get("agents.spawn").unwrap(),
        json!({"name":"too-deep","tools":["bash"]}),
        &nested.cwd,
    )
    .await;
    assert!(denied.is_error);
    let shell = run(
        tools.get("bash").unwrap(),
        json!({"command":"cargo build"}),
        s.dir.path(),
    )
    .await;
    assert_eq!(shell.text, format!("{}: cargo build", remote_cwd.display()));
    assert_eq!(shell.metadata.computer.as_deref(), Some("remote"));
    let wrong = run(
        tools.get("write").unwrap(),
        json!({"computer":"local","path":"escaped","content":"wrong"}),
        s.dir.path(),
    )
    .await;
    assert!(
        wrong.is_error && wrong.text.contains("pinned"),
        "{}",
        wrong.text
    );
    assert!(!s.dir.path().join("escaped").exists());
    let manifest = worker
        .journal
        .as_ref()
        .unwrap()
        .parent()
        .unwrap()
        .join("agents.json");
    let specs: Vec<bruh_agents::Spec> =
        serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    assert!(
        specs
            .iter()
            .all(|spec| spec.computer.as_deref() == Some("remote"))
    );
    s.agents.shutdown(Duration::ZERO).await;

    let reopened = s.reopen();
    let (restored, failed) = reopened.restore().await;
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(restored, ["worker", "nested"]);
    let nested = reopened.entry("nested").unwrap();
    assert_eq!(nested.computer.as_deref(), Some("remote"));
    let write = run(
        s.tools("nested").get("write").unwrap(),
        json!({"path":"artifact","content":"remote"}),
        s.dir.path(),
    )
    .await;
    assert!(!write.is_error, "{}", write.text);
    assert_eq!(
        s.remote.read(&nested.cwd.join("artifact")).await.unwrap(),
        b"remote"
    );
    assert!(!remote_cwd.exists());
    assert!(!s.dir.path().join("artifact").exists());
    reopened.shutdown(Duration::ZERO).await;

    s.catalog.revoke("remote");
    let unavailable = s.reopen();
    let (restored, failed) = unavailable.restore().await;
    assert!(restored.is_empty());
    assert_eq!(failed.len(), 2, "{failed:?}");
    unavailable.shutdown(Duration::ZERO).await;
    let specs: Vec<bruh_agents::Spec> =
        serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    assert_eq!(specs.len(), 2);
    assert!(
        specs
            .iter()
            .all(|spec| spec.computer.as_deref() == Some("remote"))
    );
}

#[tokio::test]
async fn explicit_spawn_target_switches_resolve_against_that_targets_directory() {
    let s = Session::new(json!([])).await;
    spawn(
        &s.base,
        json!({"name":"worker", "computer":"remote", "cwd":"repo"}),
        s.dir.path(),
    )
    .await;
    let worker = s.agents.entry("worker").unwrap();
    assert_eq!(worker.cwd, Path::new("/remote/base/repo"));
    let tools = s.tools("worker");
    spawn(&tools, json!({"name":"inherited"}), &worker.cwd).await;
    let inherited = s.agents.entry("inherited").unwrap();
    assert_eq!(inherited.computer.as_deref(), Some("remote"));
    assert_eq!(inherited.cwd, worker.cwd);
    spawn(
        &tools,
        json!({"name":"other", "computer":"other", "cwd":"../build"}),
        &worker.cwd,
    )
    .await;
    assert_eq!(
        s.agents.entry("other").unwrap().cwd,
        Path::new("/other/build")
    );
    spawn(
        &tools,
        json!({"name":"local", "computer":"local"}),
        &worker.cwd,
    )
    .await;
    let local = s.agents.entry("local").unwrap();
    assert_eq!(local.cwd, s.dir.path());
    assert_eq!(local.computer.as_deref(), Some("local"));
    let missing = run(
        s.base.get("agents.spawn").unwrap(),
        json!({"name":"missing","computer":"absent","cwd":"/workspace/project"}),
        s.dir.path(),
    )
    .await;
    assert!(
        missing.is_error && missing.text.contains("no local fallback"),
        "{}",
        missing.text
    );
    assert!(s.agents.entry("missing").is_none());
    s.agents.shutdown(Duration::ZERO).await;
}

#[tokio::test]
async fn remote_context_loads_controller_global_only_not_same_named_local_project() {
    let s = Session::new(json!([])).await;
    std::fs::write(
        s.dir.path().join("AGENTS.md"),
        "must not load a controller project for remote cwd",
    )
    .unwrap();
    spawn(
        &s.base,
        json!({"name":"remote", "computer":"remote", "cwd":s.dir.path()}),
        s.dir.path(),
    )
    .await;
    spawn(
        &s.base,
        json!({"name":"local", "cwd":s.dir.path()}),
        s.dir.path(),
    )
    .await;
    {
        let built = s.factory.built.lock().unwrap();
        let global = s.dir.path().join("home/.bruh/AGENTS.md");
        assert_eq!(
            built["remote"].context.as_slice(),
            std::slice::from_ref(&global)
        );
        assert!(built["local"].context.contains(&global));
        assert!(
            built["local"]
                .context
                .contains(&s.dir.path().join("AGENTS.md"))
        );
    }
    s.agents.shutdown(Duration::ZERO).await;
}

#[cfg(unix)]
#[tokio::test]
async fn local_children_have_distinct_persistent_scratchpads() {
    let source = r#"
        import {self} from 'bruh';
        import {writeFileSync} from 'node:fs';
        const scratch = (await self.inspect({})).scratchpad;
        if (!scratch || process.env.BRUH_SCRATCH !== scratch) throw new Error('scratch mismatch');
        writeFileSync(`${scratch}/note`, 'retained');
        return scratch;
    "#;
    let steps: Vec<_> = ["one", "two"].into_iter().flat_map(|name| [
        json!({"agent":name,"calls":[{"id":"scratch","name":"script","args":json!({"source":source}).to_string()}]}),
        json!({"agent":name,"text":"Done."}),
    ]).collect();
    let s = Session::new(json!(steps)).await;
    let mut paths = Vec::new();
    for name in ["one", "two"] {
        spawn(
            &s.base,
            json!({"name":name,"computer":"local"}),
            s.dir.path(),
        )
        .await;
        let mut events = s.agents.events();
        let answer = s.agents.ask(ROOT, name, "save a note").unwrap();
        let path = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let (agent, event) = events.recv().await.unwrap();
                if agent == name
                    && let Event::Item(Item::ToolResult {
                        id,
                        output,
                        is_error,
                        ..
                    }) = event.as_ref()
                    && id == "scratch"
                {
                    assert!(!is_error, "{output}");
                    break PathBuf::from(output.as_str());
                }
            }
        })
        .await
        .expect("child scratch call did not finish");
        assert_eq!(answer.await.unwrap(), "Done.");
        assert!(
            path.starts_with(s.dir.path().join("home/.bruh/scratch")),
            "{}",
            path.display()
        );
        paths.push(path);
    }
    assert_ne!(paths[0], paths[1]);
    s.agents.delete(Some(ROOT), "one").unwrap();
    s.agents.shutdown(Duration::ZERO).await;
    for path in paths {
        assert_eq!(
            std::fs::read_to_string(path.join("note")).unwrap(),
            "retained"
        );
    }
}

#[tokio::test]
async fn scoped_node_operations_fail_explicitly_instead_of_using_a_controller_or_sshfs_path() {
    let source = r#"
        import {readFileSync, writeFileSync} from 'node:fs';
        import {execFileSync, spawn} from 'node:child_process';
        import {self} from 'bruh';
        const denied = (run) => { try { run(); return 'UNSAFE local fallback'; } catch (error) { return String(error); } };
        let streaming;
        try {
            streaming = await new Promise((resolve) => {
                const child = spawn('/bin/sh', ['-c', 'touch async-escaped']);
                child.once('error', (error) => resolve(String(error)));
                child.once('exit', () => resolve('UNSAFE local fallback'));
            });
        } catch (error) { streaming = String(error); }
        return JSON.stringify({
            streaming,
            scratchpad: (await self.inspect({})).scratchpad,
            scratchEnv: process.env.BRUH_SCRATCH ?? null,
            read: denied(() => readFileSync('local-only', 'utf8')),
            write: denied(() => writeFileSync('escaped', 'wrong target')),
            process: denied(() => execFileSync('/bin/sh', ['-c', 'touch process-escaped']))
        });
    "#;
    let s = Session::new(json!([
        {"agent":"worker","calls":[{"id":"node_scope","name":"script","args":json!({"source":source}).to_string()}]},
        {"agent":"worker","text":"Done."}
    ])).await;
    // Deliberately use a controller-existing path, as an SSHFS workaround would:
    // a fallback could succeed and leak this file or create local processes.
    std::fs::write(s.dir.path().join("local-only"), "controller secret").unwrap();
    spawn(
        &s.base,
        json!({"name":"worker","computer":"remote","cwd":s.dir.path()}),
        s.dir.path(),
    )
    .await;
    let mut events = s.agents.events();
    let answer = s.agents.ask(ROOT, "worker", "run node operations").unwrap();
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let (agent, event) = events.recv().await.unwrap();
            if agent == "worker"
                && let Event::Item(Item::ToolResult {
                    id,
                    output,
                    is_error,
                    ..
                }) = event.as_ref()
                && id == "node_scope"
            {
                assert!(!is_error, "{output}");
                break serde_json::from_str::<Value>(output).unwrap();
            }
        }
    })
    .await
    .expect("remote scoped script did not finish");
    assert_eq!(answer.await.unwrap(), "Done.");
    assert!(result["scratchpad"].is_null(), "{result}");
    assert!(result["scratchEnv"].is_null(), "{result}");
    assert!(!s.dir.path().join("home/.bruh/scratch").exists());
    for field in ["read", "write", "process", "streaming"] {
        let error = result[field].as_str().unwrap();
        assert!(error.contains("remote computer remote"), "{field}: {error}");
        assert!(!error.contains("UNSAFE"), "{field}: {error}");
    }
    assert!(!s.dir.path().join("escaped").exists());
    assert!(!s.dir.path().join("process-escaped").exists());
    assert!(!s.dir.path().join("async-escaped").exists());
    assert_eq!(
        std::fs::read_to_string(s.dir.path().join("local-only")).unwrap(),
        "controller secret"
    );
    assert!(s.remote.0.lock().unwrap().is_empty());
    s.agents.shutdown(Duration::ZERO).await;
}
