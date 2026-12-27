//! One reconciler's sources, mounted into any number of registries.
//!
//! The reconciler publishes each configured server's catalog once, here. Every
//! mounted registry gets its own source for that server, wrapped for the
//! mount's secrets and capped like any MCP tool, and follows the server's
//! publications, exposure and revocation. See `docs/specs/mcp.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use bruh_core::tool::Rejected;
use bruh_core::{CatalogRefresher, Definitions, Exposure, Inherited, Registry, Tool, ToolSet};
use bruh_secrets::SecretBroker;

/// Where a reconciler publishes. Cheap to clone.
#[derive(Clone)]
pub(crate) struct Hub {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    /// `mcp.max_output_bytes`, live, shared by every capped tool.
    limit: Arc<AtomicUsize>,
    /// The reconciler's step refresher; every mount forwards to it.
    refresher: Option<Weak<dyn CatalogRefresher>>,
    next_source: u64,
    next_mount: u64,
    sources: BTreeMap<u64, Published>,
    mounts: BTreeMap<u64, Mounted>,
}

/// One server generation's current catalog, before any mount wraps it.
struct Published {
    server: String,
    tools: ToolSet,
    exposure: Option<Exposure>,
}

struct Mounted {
    registry: Registry,
    secrets: Option<Arc<SecretBroker>>,
    /// The child agent this mount serves, whose executors are forked for it;
    /// `None` for a conversation's own registry.
    agent: Option<String>,
    /// The child's tool selection, when it has one.
    keep: Option<BTreeSet<String>>,
    sources: BTreeMap<u64, Definitions>,
    /// Sources this registry currently refuses, by name collision. Local to
    /// this mount: the server and every other mount are unaffected.
    rejections: BTreeMap<u64, Rejection>,
}

/// Why a mount can no longer follow a source. A name collision is not here:
/// it stays the mount's own diagnostic.
enum Gone {
    /// The mount's registry was dropped.
    Registry,
    /// This registry closed the mount's source.
    Source,
}

/// Why one mount keeps a source out of its registry.
struct Rejection {
    message: String,
    /// Whether the mount's conversation has been told.
    reported: bool,
}

impl Mounted {
    /// Follow `published` in this mount. A name collision with another
    /// source of this registry withdraws the server here and is recorded as
    /// this mount's diagnostic; it is never returned, so it cannot fail the
    /// generation for every other mount.
    fn follow(
        &mut self,
        id: u64,
        published: &Published,
        limit: &Arc<AtomicUsize>,
    ) -> Result<(), Gone> {
        match self.publish(id, published, limit) {
            Ok(()) => {
                self.rejections.remove(&id);
                Ok(())
            }
            Err(Rejected::DuplicateName(name)) => {
                // An empty set cannot collide: the registry keeps no stale
                // catalog of this server while it refuses the current one.
                if let Some(source) = self.sources.get(&id) {
                    let _ = source.set(ToolSet::new());
                }
                let message = format!(
                    "MCP server `{}` is unavailable in this conversation: another tool is already called `{name}`",
                    published.server
                );
                match self.rejections.get_mut(&id) {
                    Some(rejection) if rejection.message == message => {}
                    _ => {
                        self.rejections.insert(
                            id,
                            Rejection {
                                message,
                                reported: false,
                            },
                        );
                    }
                }
                Ok(())
            }
            Err(Rejected::RegistryDropped) => Err(Gone::Registry),
            Err(Rejected::SourceClosed) => Err(Gone::Source),
        }
    }

    /// Diagnostics this mount's conversation has not seen yet.
    fn unreported(&mut self) -> Vec<String> {
        self.rejections
            .values_mut()
            .filter(|rejection| !rejection.reported)
            .map(|rejection| {
                rejection.reported = true;
                rejection.message.clone()
            })
            .collect()
    }

    /// Publish `published` into this mount's registry, registering its source
    /// on first use.
    fn publish(
        &mut self,
        id: u64,
        published: &Published,
        limit: &Arc<AtomicUsize>,
    ) -> Result<(), Rejected> {
        let tools = crate::capped(
            &published.server,
            published.tools.clone(),
            limit,
            self.secrets.as_ref(),
        );
        let tools = match &self.keep {
            Some(keep) => tools.filter(|def| keep.contains(&def.name)),
            None => tools,
        };
        let tools = match &self.agent {
            Some(agent) => tools.map_tools(|_, tool| tool.fork_for_agent(agent).unwrap_or(tool)),
            None => tools,
        };
        match self.sources.get(&id) {
            Some(source) => source.set(tools)?,
            None => {
                let source = self.registry.register_set(tools)?;
                self.sources.insert(id, source);
            }
        }
        if let Some(exposure) = published.exposure {
            self.sources[&id].set_exposure(exposure)?;
        }
        Ok(())
    }

    fn close(self) {
        for source in self.sources.into_values() {
            source.close();
        }
    }
}

impl Hub {
    pub(crate) fn new(limit: Arc<AtomicUsize>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                limit,
                refresher: None,
                next_source: 0,
                next_mount: 0,
                sources: BTreeMap::new(),
                mounts: BTreeMap::new(),
            })),
        }
    }

    pub(crate) fn limit(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.inner.lock().unwrap().limit)
    }

    pub(crate) fn set_refresher(&self, refresher: Weak<dyn CatalogRefresher>) {
        self.inner.lock().unwrap().refresher = Some(refresher);
    }

    /// A new, empty source for one generation of `server`.
    pub(crate) fn register(&self, server: &str) -> Source {
        let mut inner = self.inner.lock().unwrap();
        let id = inner.next_source;
        inner.next_source += 1;
        inner.sources.insert(
            id,
            Published {
                server: server.to_owned(),
                tools: ToolSet::new(),
                exposure: None,
            },
        );
        Source {
            hub: self.clone(),
            id,
        }
    }

    /// Publish every current source into `registry`, and every later change.
    /// The mount registers itself on `registry` as inherited, so a child
    /// agent derived from this conversation gets a mount of its own rather
    /// than a copy of these executors.
    pub(crate) fn mount(&self, registry: &Registry, secrets: Option<Arc<SecretBroker>>) -> Mount {
        let inheritance = Arc::new(Inheritance {
            hub: self.clone(),
            secrets: secrets.clone(),
        });
        let weak: Weak<dyn Inherited> = Arc::downgrade(&inheritance) as _;
        registry.add_inherited(weak);
        let mut mount = self.mount_with(registry, secrets, None, None);
        mount._inheritance = Some(inheritance);
        mount
    }

    /// [`Self::mount`] without registering for inheritance, for the child
    /// agent `agent` when given and narrowed to `keep`. Children, at any
    /// depth, mount from the conversation's own registry's producers.
    fn mount_with(
        &self,
        registry: &Registry,
        secrets: Option<Arc<SecretBroker>>,
        agent: Option<String>,
        keep: Option<BTreeSet<String>>,
    ) -> Mount {
        let mut inner = self.inner.lock().unwrap();
        let mut mounted = Mounted {
            registry: registry.clone(),
            secrets,
            agent,
            keep,
            sources: BTreeMap::new(),
            rejections: BTreeMap::new(),
        };
        let limit = Arc::clone(&inner.limit);
        for (id, published) in &inner.sources {
            // A name another source of this registry already owns keeps the
            // server out of this registry only; the next publication retries.
            let _ = mounted.follow(*id, published, &limit);
        }
        let id = inner.next_mount;
        inner.next_mount += 1;
        let refresher = Arc::new(MountRefresher {
            reconciler: inner.refresher.clone(),
            hub: Arc::downgrade(&self.inner),
            mount: id,
        });
        let weak: Weak<dyn CatalogRefresher> = Arc::downgrade(&refresher) as _;
        registry.add_refresher("mcp", weak);
        inner.mounts.insert(id, mounted);
        Mount {
            hub: self.clone(),
            id,
            _refresher: refresher,
            _inheritance: None,
        }
    }
}

/// The reconciler's handle to one generation's source in every mount.
pub(crate) struct Source {
    hub: Hub,
    id: u64,
}

impl Source {
    /// Replace the catalog in every mount. Only a catalog that is invalid on
    /// its own (a duplicate name within it) or a closed source is rejected; a
    /// collision in one mount stays that mount's diagnostic, and a mount whose
    /// registry is gone is dropped silently.
    pub(crate) fn set(&self, tools: ToolSet) -> Result<(), Rejected> {
        let mut names = BTreeSet::new();
        for tool in tools.described() {
            if !names.insert(tool.name.clone()) {
                return Err(Rejected::DuplicateName(tool.name));
            }
        }
        let mut inner = self.hub.inner.lock().unwrap();
        let Inner {
            limit,
            sources,
            mounts,
            ..
        } = &mut *inner;
        let published = sources.get_mut(&self.id).ok_or(Rejected::SourceClosed)?;
        published.tools = tools;
        publish_all(self.id, published, limit, mounts, false);
        Ok(())
    }

    /// An unchanged catalog can become available where a conflicting tool
    /// has gone away. Leave successful mounts and their executors alone.
    pub(crate) fn retry_rejected(&self) -> Result<(), Rejected> {
        let mut inner = self.hub.inner.lock().unwrap();
        let Inner {
            limit,
            sources,
            mounts,
            ..
        } = &mut *inner;
        let published = sources.get(&self.id).ok_or(Rejected::SourceClosed)?;
        publish_all(self.id, published, limit, mounts, true);
        Ok(())
    }

    pub(crate) fn set_exposure(&self, exposure: Exposure) -> Result<(), Rejected> {
        let mut inner = self.hub.inner.lock().unwrap();
        let Inner {
            limit,
            sources,
            mounts,
            ..
        } = &mut *inner;
        let published = sources.get_mut(&self.id).ok_or(Rejected::SourceClosed)?;
        if published.exposure == Some(exposure) {
            return Ok(());
        }
        published.exposure = Some(exposure);
        publish_all(self.id, published, limit, mounts, false);
        Ok(())
    }

    /// Revoke this source in every mount. Later calls are rejected.
    pub(crate) fn close(&self) {
        let mut inner = self.hub.inner.lock().unwrap();
        inner.sources.remove(&self.id);
        for mounted in inner.mounts.values_mut() {
            mounted.rejections.remove(&self.id);
            if let Some(source) = mounted.sources.remove(&self.id) {
                source.close();
            }
        }
    }
}

fn publish_all(
    id: u64,
    published: &Published,
    limit: &Arc<AtomicUsize>,
    mounts: &mut BTreeMap<u64, Mounted>,
    rejected_only: bool,
) {
    let mut dropped = Vec::new();
    for (mount, mounted) in mounts.iter_mut() {
        if rejected_only && !mounted.rejections.contains_key(&id) {
            continue;
        }
        match mounted.follow(id, published, limit) {
            Ok(()) => {}
            Err(Gone::Registry) => dropped.push(*mount),
            Err(Gone::Source) => {
                mounted.sources.remove(&id);
            }
        }
    }
    for mount in dropped {
        if let Some(mounted) = mounts.remove(&mount) {
            mounted.close();
        }
    }
}

/// One registry's view of a reconciler's servers. Dropping it removes them
/// from that registry; the connections are untouched.
pub struct Mount {
    hub: Hub,
    id: u64,
    /// Registered weakly on the registry: dropping the mount unregisters it.
    _refresher: Arc<MountRefresher>,
    /// Likewise, for a conversation's own mount: how a child agent's registry
    /// gets a mount of its own.
    _inheritance: Option<Arc<Inheritance>>,
}

/// A mount's offer to child agents derived from its registry: a mount of
/// their own with the same secrets (`docs/specs/mcp.md`), never a copy of
/// executors that the next reconnect leaves bound to a closed connection.
struct Inheritance {
    hub: Hub,
    secrets: Option<Arc<SecretBroker>>,
}

impl Inherited for Inheritance {
    /// Every MCP tool, whether or not its server still publishes it: a
    /// binding of a generation revoked since the creator's snapshot must not
    /// be copied either, or the next generation's names would collide with it
    /// in the child.
    fn publishes(&self, tool: &dyn Tool) -> bool {
        tool.mcp_origin().is_some()
    }

    fn mount_for_agent(
        &self,
        child: &Registry,
        agent: &str,
        keep: Option<&BTreeSet<String>>,
    ) -> Box<dyn std::any::Any + Send + Sync> {
        Box::new(self.hub.mount_with(
            child,
            self.secrets.clone(),
            Some(agent.to_owned()),
            keep.cloned(),
        ))
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        let mounted = self.hub.inner.lock().unwrap().mounts.remove(&self.id);
        if let Some(mounted) = mounted {
            mounted.close();
        }
    }
}

/// Forwards a mounted registry's model step to the reconciler, while both
/// live, then adds this mount's own diagnostics.
struct MountRefresher {
    reconciler: Option<Weak<dyn CatalogRefresher>>,
    hub: Weak<Mutex<Inner>>,
    mount: u64,
}

#[async_trait]
impl CatalogRefresher for MountRefresher {
    async fn refresh(&self) -> Vec<String> {
        let mut diagnostics = match self.reconciler.as_ref().and_then(Weak::upgrade) {
            Some(refresher) => refresher.refresh().await,
            None => Vec::new(),
        };
        if let Some(hub) = self.hub.upgrade()
            && let Some(mounted) = hub.lock().unwrap().mounts.get_mut(&self.mount)
        {
            diagnostics.extend(mounted.unreported());
        }
        diagnostics
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use async_trait::async_trait;
    use bruh_core::tool::{Async, Concurrency};
    use bruh_core::{Exposure, Registry, Tool, ToolCtx, ToolDef, ToolOut, ToolSet};
    use bruh_secrets::{
        ApprovalDecision, ListFilter, MemoryVault, SecretBroker, SecretRequestKind, VaultHub,
    };

    use super::Hub;

    /// Answers with the agent it was forked for.
    struct Owned(Option<String>);

    #[async_trait]
    impl Tool for Owned {
        fn fork_for_agent(&self, agent: &str) -> Option<Arc<dyn Tool>> {
            Some(Arc::new(Owned(Some(agent.to_owned()))))
        }
        async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
            ToolOut::ok(format!("agent={}", self.0.as_deref().unwrap_or("none")))
        }
    }

    /// A child's mount wraps for the conversation's secret broker under the
    /// child's name and forks each executor for the child (issue #104).
    #[tokio::test]
    async fn a_child_mount_forks_for_the_child_and_keeps_the_secret_broker() {
        let vault = Arc::new(MemoryVault::new("bw"));
        vault.insert_login(
            "gh",
            "GitHub",
            ["https://github.com"],
            "alice@example.com",
            "child_mount_secret_31337",
            None,
        );
        let vaults = Arc::new(VaultHub::new());
        vaults.register(vault);
        let broker = Arc::new(SecretBroker::new(vaults));
        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        let handle = listed.items[0].fields["password"].clone();

        let hub = Hub::new(Arc::new(AtomicUsize::new(1 << 20)));
        let source = hub.register("srv");
        let def = |name: &str| ToolDef {
            name: name.into(),
            description: "owned".into(),
            parameters: serde_json::json!({"type": "object"}),
            asyncness: Async::Never,
            concurrency: Concurrency::Exclusive,
        };
        let mut tools = ToolSet::new();
        tools.push(Arc::new(Owned(None)), def("srv.owned"));
        tools.push(Arc::new(Owned(None)), def("srv.other"));
        source.set(tools).unwrap();
        source.set_exposure(Exposure::Nested).unwrap();

        let root = Registry::new();
        let _root_mount = hub.mount(&root, Some(broker.clone()));
        let producers = root.inherited();
        assert_eq!(producers.len(), 1);
        let child = Registry::new();
        let keep = std::collections::BTreeSet::from(["srv.owned".to_string()]);
        let child_mount = producers[0].mount_for_agent(&child, "worker", Some(&keep));
        // The selection narrows the child; the child's own mount offers no
        // inheritance of its own.
        assert_eq!(child.names(), vec!["srv.owned"]);
        assert!(child.inherited().is_empty());
        // The server's exposure reaches the child, and so does a change.
        assert_eq!(
            child.snapshot().source_exposure("srv.owned"),
            Some(Exposure::Nested)
        );
        source.set_exposure(Exposure::Direct).unwrap();
        assert_eq!(
            child.snapshot().source_exposure("srv.owned"),
            Some(Exposure::Direct)
        );

        let ctx = ToolCtx { cwd: "/tmp".into() };
        let tool = child.get("srv.owned").unwrap();
        let mut changes = broker.subscribe();
        let run = tool.run(serde_json::json!({ "token": handle }), &ctx);
        let approve = async {
            loop {
                if let Some(request) = broker.pending_requests().first() {
                    let SecretRequestKind::Approval(info) = &request.request else {
                        panic!("expected an approval request");
                    };
                    assert_eq!(info.agent, "worker");
                    broker
                        .resolve_request(&request.id, ApprovalDecision::ApproveOnce)
                        .unwrap();
                    break;
                }
                changes.changed().await.unwrap();
            }
        };
        let (out, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(run, approve)
        })
        .await
        .expect("no approval request: the child mount lost the secret broker");
        let ToolOut::Done(done) = out else {
            panic!("expected an immediate result")
        };
        assert_eq!(done.text, "agent=worker", "{}", done.text);

        drop(child_mount);
        assert!(child.names().is_empty());

        // A binding from a creator's snapshot whose generation has since been
        // revoked is still never copied: the next generation would collide
        // with it in the child.
        let stale = root.get("srv.owned").unwrap();
        source.close();
        assert!(root.names().is_empty());
        assert!(producers[0].publishes(stale.as_ref()));
    }
}
