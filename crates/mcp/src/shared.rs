//! One reconciler's sources, mounted into any number of registries.
//!
//! The reconciler publishes each configured server's catalog once, here. Every
//! mounted registry gets its own source for that server, wrapped for the
//! mount's secrets and capped like any MCP tool, and follows the server's
//! publications, exposure and revocation. See `docs/specs/mcp.md`.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use bruh_core::tool::Rejected;
use bruh_core::{CatalogRefresher, Definitions, Exposure, Registry, ToolSet};
use bruh_secrets::SecretBroker;

/// Where a reconciler publishes. Cheap to clone.
#[derive(Clone)]
pub(crate) struct Hub {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    /// `mcp.max_output_bytes`, live, shared by every capped tool.
    limit: Arc<AtomicUsize>,
    /// The reconciler's turn-start refresher; every mount forwards to it.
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
    sources: BTreeMap<u64, Definitions>,
}

impl Mounted {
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
    pub(crate) fn mount(&self, registry: &Registry, secrets: Option<Arc<SecretBroker>>) -> Mount {
        let mut inner = self.inner.lock().unwrap();
        let mut mounted = Mounted {
            registry: registry.clone(),
            secrets,
            sources: BTreeMap::new(),
        };
        let limit = Arc::clone(&inner.limit);
        for (id, published) in &inner.sources {
            // A name another source of this registry already owns keeps the
            // server out of this registry only; the next publication retries.
            let _ = mounted.publish(*id, published, &limit);
        }
        let refresher = Arc::new(MountRefresher(inner.refresher.clone()));
        let weak: Weak<dyn CatalogRefresher> = Arc::downgrade(&refresher) as _;
        registry.add_refresher("mcp", weak);
        let id = inner.next_mount;
        inner.next_mount += 1;
        inner.mounts.insert(id, mounted);
        Mount {
            hub: self.clone(),
            id,
            _refresher: refresher,
        }
    }
}

/// The reconciler's handle to one generation's source in every mount.
pub(crate) struct Source {
    hub: Hub,
    id: u64,
}

impl Source {
    /// Replace the catalog in every mount. The first rejection is returned;
    /// a mount whose registry is gone is dropped silently.
    pub(crate) fn set(&self, tools: ToolSet) -> Result<(), Rejected> {
        let mut inner = self.hub.inner.lock().unwrap();
        let Inner {
            limit,
            sources,
            mounts,
            ..
        } = &mut *inner;
        let published = sources.get_mut(&self.id).ok_or(Rejected::SourceClosed)?;
        published.tools = tools;
        publish_all(self.id, published, limit, mounts)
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
        publish_all(self.id, published, limit, mounts)
    }

    /// Revoke this source in every mount. Later calls are rejected.
    pub(crate) fn close(&self) {
        let mut inner = self.hub.inner.lock().unwrap();
        inner.sources.remove(&self.id);
        for mounted in inner.mounts.values_mut() {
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
) -> Result<(), Rejected> {
    let mut first = Ok(());
    let mut dropped = Vec::new();
    for (mount, mounted) in mounts.iter_mut() {
        match mounted.publish(id, published, limit) {
            Ok(()) => {}
            Err(Rejected::RegistryDropped) => dropped.push(*mount),
            Err(Rejected::SourceClosed) => {
                mounted.sources.remove(&id);
            }
            Err(error) => {
                if first.is_ok() {
                    first = Err(error);
                }
            }
        }
    }
    for mount in dropped {
        if let Some(mounted) = mounts.remove(&mount) {
            mounted.close();
        }
    }
    first
}

/// One registry's view of a reconciler's servers. Dropping it removes them
/// from that registry; the connections are untouched.
pub struct Mount {
    hub: Hub,
    id: u64,
    /// Registered weakly on the registry: dropping the mount unregisters it.
    _refresher: Arc<MountRefresher>,
}

impl Drop for Mount {
    fn drop(&mut self) {
        let mounted = self.hub.inner.lock().unwrap().mounts.remove(&self.id);
        if let Some(mounted) = mounted {
            mounted.close();
        }
    }
}

/// Forwards a mounted registry's turn start to the reconciler, while both live.
struct MountRefresher(Option<Weak<dyn CatalogRefresher>>);

#[async_trait]
impl CatalogRefresher for MountRefresher {
    async fn refresh(&self) -> Vec<String> {
        match self.0.as_ref().and_then(Weak::upgrade) {
            Some(refresher) => refresher.refresh().await,
            None => Vec::new(),
        }
    }
}
