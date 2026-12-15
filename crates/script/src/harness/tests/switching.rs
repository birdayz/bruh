use super::*;
use bruh_core::{
    Agent, Registry, ToolCtx,
    session::SessionRecord,
    switching::{SessionSwitcher, SwitchStops, SwitchTarget},
};
use std::path::PathBuf;

struct StubWriter(PathBuf);
impl SessionWriter for StubWriter {
    fn path(&self) -> &Path {
        &self.0
    }
    fn append(&mut self, _: &bruh_core::Item) -> anyhow::Result<()> {
        Ok(())
    }
    fn append_records(&mut self, _: &[SessionRecord]) -> anyhow::Result<()> {
        Ok(())
    }
    fn sync(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

struct Store(Vec<SessionInfo>);
impl SessionStore for Store {
    fn create(&self, _: &Path, _: &Meta) -> anyhow::Result<Box<dyn SessionWriter>> {
        unimplemented!()
    }
    fn open(&self, _: &Path) -> anyhow::Result<Box<dyn SessionWriter>> {
        unimplemented!()
    }
    fn load(&self, _: &Path) -> anyhow::Result<Loaded> {
        unimplemented!()
    }
    fn list(&self, _: &SessionQuery) -> anyhow::Result<SessionPage> {
        Ok(SessionPage {
            sessions: self.0.clone(),
            next: None,
        })
    }
    fn metadata(&self, path: &Path) -> anyhow::Result<SessionInfo> {
        self.0
            .iter()
            .find(|i| i.path == path)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("missing"))
    }
    fn rename(&self, _: &Path, _: u64, _: Option<&str>) -> anyhow::Result<SessionInfo> {
        unimplemented!()
    }
    fn reconcile(&self) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }
}

#[derive(Clone)]
struct FakeSwitcher {
    stops: SwitchStops,
}
#[async_trait]
impl SessionSwitcher for FakeSwitcher {
    async fn preflight(
        &self,
        _source: Option<&Path>,
        target_path: &Path,
        target_id: &str,
        _has_handoff: bool,
    ) -> Result<(SwitchTarget, SwitchStops), String> {
        Ok((
            SwitchTarget {
                id: target_id.to_owned(),
                path: target_path.to_path_buf(),
                name: Some("Auth refactor".into()),
                provider: ProviderId::default_instance("fake"),
                model: "one".into(),
                project: "/project".into(),
            },
            self.stops,
        ))
    }
    fn snapshot(&self) -> Option<Arc<dyn SessionSwitcher>> {
        Some(Arc::new(self.clone()))
    }
}

fn sample_store(current: PathBuf, target: PathBuf) -> Arc<dyn SessionStore> {
    let meta = Meta {
        provider: ProviderId::default_instance("fake"),
        model: "one".into(),
        cwd: "/project".into(),
    };
    Arc::new(Store(vec![
        SessionInfo {
            path: current,
            name: Some("Current".into()),
            meta: meta.clone(),
            activity: 20,
            revision: 1,
        },
        SessionInfo {
            path: target,
            name: Some("Auth refactor".into()),
            meta,
            activity: 10,
            revision: 2,
        },
    ]))
}

fn inbox_at(path: PathBuf) -> (Agent, Inbox) {
    let agent = Agent::new(
        Arc::new(Fake),
        Registry::new(),
        ToolCtx {
            cwd: PathBuf::from("/project"),
        },
    )
    .with_session(Box::new(StubWriter(path)));
    let inbox = agent.inbox();
    (agent, inbox)
}

#[tokio::test]
async fn switch_grant_is_opt_in_and_preserved_in_snapshot() {
    let store = sample_store(
        PathBuf::from("/sessions/a.jsonl"),
        PathBuf::from("/sessions/b.jsonl"),
    );
    let without = host(Some(store.clone()));
    assert!(
        !without
            .operations()
            .iter()
            .any(|op| op.name == "sessions.switch")
    );
    assert!(
        !without
            .operations()
            .iter()
            .any(|op| op.name == "sessions.cancelSwitch")
    );

    let with = host(Some(store)).with_switcher(Arc::new(FakeSwitcher {
        stops: SwitchStops {
            processes: 2,
            active_agents: 1,
        },
    }));
    assert!(
        with.operations()
            .iter()
            .any(|op| op.name == "sessions.switch")
    );
    assert!(
        with.operations()
            .iter()
            .any(|op| op.name == "sessions.cancelSwitch")
    );
    let snap = with.snapshot().unwrap();
    assert!(
        snap.operations()
            .iter()
            .any(|op| op.name == "sessions.switch")
    );
}

#[tokio::test]
async fn search_marks_current_inspect_exposes_session_id_and_switch_queues_and_cancels() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.jsonl");
    let b = dir.path().join("b.jsonl");
    std::fs::write(&a, "").unwrap();
    std::fs::write(&b, "").unwrap();
    let mut providers = Providers::new();
    providers.register(Arc::new(Fake));
    let (_agent, inbox) = inbox_at(a.clone());
    let h = Arc::new(
        HarnessHost::new(
            providers,
            inbox.clone(),
            Some(sample_store(a.clone(), b.clone())),
        )
        .with_switcher(Arc::new(FakeSwitcher {
            stops: SwitchStops {
                processes: 1,
                active_agents: 0,
            },
        })),
    );
    let execution = crate::execute(
        r#"
            import { self } from "bruh";
            const before = await self.inspect({});
            const page = await sessions.search({});
            const current = page.sessions.find(s => s.current);
            const target = page.sessions.find(s => !s.current);
            let selfErr = null;
            try { await sessions.switch(current.id); } catch (e) { selfErr = e.message; }
            const receipt = await sessions.switch(target.id, "Check token refresh.");
            const during = await self.inspect({});
            let dupErr = null;
            try { await sessions.switch({ id: target.id }); } catch (e) { dupErr = e.message; }
            const cancelled = await sessions.cancelSwitch();
            const after = await self.inspect({});
            return { before, currentId: current.id, selfErr, receipt, during, dupErr, cancelled, after };
        "#,
        h,
        crate::Limits::default(),
    )
    .await
    .unwrap();
    let out = execution.value;
    assert_eq!(out["before"]["session_id"], out["currentId"]);
    assert!(out["before"]["pending_switch"].is_null());
    assert!(out["selfErr"].as_str().unwrap().contains("self:"));
    assert_eq!(out["receipt"]["status"], "queued");
    assert_eq!(out["receipt"]["applies"], "turn_end");
    assert_eq!(out["receipt"]["stops"]["processes"], 1);
    assert_eq!(out["receipt"]["target"]["name"], "Auth refactor");
    assert_eq!(
        out["during"]["pending_switch"]["switch_id"],
        out["receipt"]["switch_id"]
    );
    assert!(out["dupErr"].as_str().unwrap().contains("pending:"));
    assert_eq!(out["cancelled"]["cancelled"], true);
    assert!(out["after"]["pending_switch"].is_null());
}

#[tokio::test]
async fn whitespace_handoff_is_rejected_and_valid_handoff_queues() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.jsonl");
    let b = dir.path().join("b.jsonl");
    std::fs::write(&a, "").unwrap();
    std::fs::write(&b, "").unwrap();
    let mut providers = Providers::new();
    providers.register(Arc::new(Fake));
    let (_agent, inbox) = inbox_at(a.clone());
    let h = HarnessHost::new(providers, inbox, Some(sample_store(a.clone(), b.clone())))
        .with_switcher(Arc::new(FakeSwitcher {
            stops: SwitchStops::default(),
        }));
    let page = h.call("sessions.search", json!({})).await.unwrap();
    let target_id = page["sessions"][1]["id"].as_str().unwrap().to_owned();

    let err = h
        .call(
            "sessions.switch",
            json!({"id": target_id, "handoff": "   \n\t "}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("invalid_handoff:"), "{err}");

    let receipt = h
        .call(
            "sessions.switch",
            json!({"id": target_id, "handoff": "first hop"}),
        )
        .await
        .unwrap();
    assert_eq!(receipt["status"], "queued");
}
