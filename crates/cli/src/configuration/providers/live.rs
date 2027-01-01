//! The process's provider registry, following the `providers` section.
//!
//! One reconciler per process owns the registry every session, picker and
//! child-agent factory shares (docs/specs/configuration.md). A configuration
//! edit adds, rebuilds or removes instances for later selections; an
//! operation that already holds an instance keeps it.

use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use bruh_config::{Config, ConfigHandle, StoredKeys};
use bruh_core::provider::{Provider, ProviderId, ProviderLogin, Providers};
use tokio::sync::{mpsc, oneshot};

use super::ProviderKinds;
use super::login::{Bindings, ConfiguredLogins};
use crate::configuration::plugins::ProcessPlugins;

/// Told how a pass asked for went.
type Pass = oneshot::Sender<Result<(), String>>;

/// Factories do no network I/O, but a stuck credential file must not hold
/// the reconciler forever. A build past it is abandoned: it may still finish,
/// but only the reconciler publishes, so its result goes nowhere.
const BUILD_DEADLINE: Duration = Duration::from_secs(30);

/// The configuration the active instances were built from: what plugins
/// decode an instance's settings from. Clones share it.
#[derive(Clone, Default)]
pub(crate) struct AppliedConfig(Arc<RwLock<Arc<Config>>>);

impl AppliedConfig {
    pub(crate) fn current(&self) -> Arc<Config> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set(&self, config: Arc<Config>) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = config;
    }
}

impl From<Arc<Config>> for AppliedConfig {
    fn from(config: Arc<Config>) -> Self {
        Self(Arc::new(RwLock::new(config)))
    }
}

/// The live registry, its sign-in bindings and the settings they came from.
#[derive(Clone)]
pub(crate) struct LiveProviders {
    process: Arc<ProcessPlugins>,
    registry: Providers,
    /// Not from configuration (the scripted mock): kept across every rebuild.
    extras: Arc<[Arc<dyn Provider>]>,
    logins: ConfiguredLogins,
    login: Option<Arc<dyn ProviderLogin>>,
    applied: AppliedConfig,
    /// The keys setup stored: read when the process starts, replaced when it
    /// stores one itself. None means the store could not be read, not empty.
    keys: Arc<RwLock<(Option<StoredKeys>, Arc<Config>)>>,
    /// Asks the reconciler for a pass, answered once it is done.
    passes: mpsc::UnboundedSender<Pass>,
    asked: Arc<Mutex<Option<mpsc::UnboundedReceiver<Pass>>>>,
    #[cfg(test)]
    before_publish: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl LiveProviders {
    /// Construct the startup instances. Invalid startup settings still fail.
    pub(crate) fn start(
        process: Arc<ProcessPlugins>,
        config: &Config,
        extras: Vec<Arc<dyn Provider>>,
        keys: Option<StoredKeys>,
    ) -> Result<Self> {
        let kinds = &process.providers;
        let source = Arc::new(config.clone());
        let config =
            &kinds.with_stored_keys(config, keys.as_ref().unwrap_or(&StoredKeys::default()));
        let mut registry = kinds.instances(config)?;
        for extra in &extras {
            registry.register(extra.clone());
        }
        let logins = ConfiguredLogins::default();
        logins.replace(kinds.login_bindings(config, &registry)?);
        let login = kinds.shared_logins(logins.clone());
        let (passes, asked) = mpsc::unbounded_channel();
        Ok(Self {
            registry,
            extras: extras.into(),
            logins,
            login,
            applied: AppliedConfig::from(Arc::new(config.clone())),
            keys: Arc::new(RwLock::new((keys, source))),
            passes,
            asked: Arc::new(Mutex::new(Some(asked))),
            #[cfg(test)]
            before_publish: None,
            process,
        })
    }

    /// The shared registry: every clone follows later reconciliation.
    pub(crate) fn registry(&self) -> Providers {
        self.registry.clone()
    }

    pub(crate) fn login(&self) -> Option<Arc<dyn ProviderLogin>> {
        self.login.clone()
    }

    pub(crate) fn applied(&self) -> AppliedConfig {
        self.applied.clone()
    }

    pub(super) fn kinds(&self) -> &ProviderKinds {
        &self.process.providers
    }

    pub(super) fn no_stored_keys(&self) -> bool {
        let guard = self.keys.read().unwrap_or_else(|e| e.into_inner());
        guard
            .0
            .as_ref()
            .is_some_and(|keys| keys.iter().next().is_none())
    }

    /// Setup checks the address in the file, never another address’s key.
    pub(super) fn keys_for(&self, config: &Config) -> StoredKeys {
        let guard = self.keys.read().unwrap_or_else(|e| e.into_inner());
        let (stored, source) = &*guard;
        let Some(stored) = stored else {
            return StoredKeys::default();
        };
        let mut keys = stored.clone();
        for (id, _) in stored.iter() {
            let Some(server) = self
                .kinds()
                .kind(&id.kind)
                .and_then(|kind| kind.setup().server)
            else {
                continue;
            };
            let address = |config: &Config| {
                self.kinds()
                    .entry(config, id)
                    .ok()
                    .map(|settings| settings[server.setting].clone())
            };
            if address(source) != address(config) {
                keys = keys.with(id, None);
            }
        }
        keys
    }

    /// An address in the file is only half of a move. Keep the active
    /// instance intact until local setup installs the other half. This is
    /// also the publication check, under the same lock as `set_key`.
    pub(super) fn effective(&self, config: &Config) -> (Config, Vec<ProviderId>) {
        let kinds = self.kinds();
        let mut next = kinds.with_stored_keys(config, &self.keys_for(config));
        let active = self.applied.current();
        let guard = self.keys.read().unwrap_or_else(|e| e.into_inner());
        let source = &guard.1;
        let mut waiting = Vec::new();
        for kind in &kinds.providers {
            let setup = kind.setup();
            let (Some(server), Some(_)) = (setup.server, setup.key) else {
                continue;
            };
            for id in super::instance_ids(kind.as_ref(), config) {
                let address = |config: &Config| {
                    kinds
                        .entry(config, &id)
                        .ok()
                        .map(|settings| settings[server.setting].clone())
                };
                let desired = address(config);
                let bound = address(source);
                let applied = address(&active);
                if desired == bound || (bound.is_none() && (applied.is_none() || desired == applied))
                {
                    continue;
                }
                let instances = next.providers.entry(id.kind.clone()).or_default();
                if applied.is_some() {
                    let entry = active
                        .providers
                        .get(&id.kind)
                        .and_then(|entries| entries.get(&id.name));
                    instances.insert(id.name.clone(), entry.cloned().unwrap_or_default());
                } else {
                    // Removed and added back at a different address.
                    instances.remove(&id.name);
                }
                waiting.push(id);
            }
        }
        (next, waiting)
    }

    /// Use `key` for `id` from the next pass on, which this asks for. Called
    /// under the hub's acceptance lock, so that no build with the old key is
    /// published after it.
    pub(super) fn set_key(&self, config: &Arc<Config>, id: &ProviderId, key: Option<&str>) {
        let mut guard = self.keys.write().unwrap_or_else(|e| e.into_inner());
        let (stored, source) = &mut *guard;
        *stored = Some(stored.take().unwrap_or_default().with(id, key));
        // A save for another instance must not approve any pending moves.
        let entry = config
            .providers
            .get(&id.kind)
            .and_then(|entries| entries.get(&id.name));
        Arc::make_mut(source)
            .providers
            .entry(id.kind.clone())
            .or_default()
            .insert(id.name.clone(), entry.cloned().unwrap_or_default());
        let _ = self.passes.send(oneshot::channel().0);
    }

    /// Wait for a pass that began after this call, so that the registry has
    /// what the hub accepted and [`Self::set_key`] set before it. An error is
    /// why the active instances stayed instead.
    pub(crate) async fn settle(&self) -> Result<()> {
        let (done, settled) = oneshot::channel();
        let _ = self.passes.send(done);
        let result = settled.await.context("the host is closing")?;
        result.map_err(anyhow::Error::msg)
    }

    /// Build `next`'s instances and sign-in bindings without publishing
    /// anything. Instances whose settings did not change are kept, not
    /// reconstructed.
    fn build(&self, next: Arc<Config>) -> Result<Staged> {
        let previous = self.applied.current();
        let kinds = &self.process.providers;
        let mut instances = kinds.rebuild(&previous, &next, &self.registry)?;
        instances.extend(self.extras.iter().cloned());
        let staged = Providers::new();
        staged.replace(instances);
        let bindings = kinds.login_bindings(&next, &staged)?;
        Ok(Staged {
            config: next,
            registry: staged,
            bindings,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_publication_probe(mut self, probe: impl Fn() + Send + Sync + 'static) -> Self {
        self.before_publish = Some(Arc::new(probe));
        self
    }

    /// Settings and sign-in bindings precede the registry swap. The caller
    /// drops the old bindings and instances outside the acceptance lock.
    fn publish(&self, staged: Staged) -> impl Send + use<> {
        #[cfg(test)]
        if let Some(probe) = &self.before_publish {
            probe();
        }
        self.applied.set(staged.config);
        let logins = self.logins.replace(staged.bindings);
        let providers = self.registry.replace_from(&staged.registry);
        (logins, providers)
    }

    /// Reconcile the latest provider settings until the hub closes. A failed
    /// build keeps the active instances, is reported once through `notice`,
    /// and is not retried until the section changes again.
    pub(crate) fn follow(
        self,
        config: ConfigHandle<Config>,
        notice: impl Fn(String) + Send + Sync + 'static,
    ) -> Following {
        let asked = self.asked.lock().unwrap().take();
        let task = tokio::spawn(async move {
            let mut asked = asked.expect("one reconciler per process");
            let mut asking = None;
            let mut updates = config.subscribe();
            let mut failed = None;
            let mut waiting = Vec::new();
            loop {
                let section = updates.borrow_and_update().value.clone();
                let (next, pending) = self.effective(&section);
                for id in &pending {
                    if !waiting.contains(id) {
                        notice(format!(
                            "configuration providers: address change for `{id}` waits for local setup to finish; otherwise restart"
                        ));
                    }
                }
                waiting = pending;
                let next = Arc::new(next);
                let applied = self.applied.current();
                if next.providers == applied.providers {
                    failed = None;
                } else if failed.as_ref().map(|(of, _)| of) != Some(&next.providers) {
                    let this = self.clone();
                    let candidate = next.clone();
                    let result = tokio::time::timeout(
                        BUILD_DEADLINE,
                        tokio::task::spawn_blocking(move || this.build(candidate)),
                    )
                    .await
                    .context("building provider instances timed out")
                    .and_then(|joined| joined.context("building provider instances panicked"))
                    .and_then(|built| built);
                    match result {
                        // Published here, never by the blocking build, so an
                        // abandoned build cannot overwrite a later one. A
                        // build the hub has overtaken is not published
                        // either: the next pass reconciles the newer section.
                        Ok(staged) => {
                            let retired = config.with_current(|latest| {
                                let (latest, _) = self.effective(&latest.value);
                                if latest.providers != staged.config.providers {
                                    return Err(staged);
                                }
                                Ok(self.publish(staged))
                            });
                            drop(retired);
                            failed = None;
                        }
                        Err(error) => {
                            let error = format!("{error:#}");
                            notice(format!(
                                "configuration providers: {error}; the active providers are unchanged"
                            ));
                            failed = Some((next.providers.clone(), error));
                        }
                    }
                }
                // A build the hub overtook has its next pass waiting already.
                if !updates.has_changed().unwrap_or(false)
                    && let Some(asking) = asking.take()
                {
                    let failure = failed.as_ref().map(|(_, error)| error.clone());
                    let _ = Pass::send(asking, failure.map_or(Ok(()), Err));
                }
                tokio::select! {
                    changed = updates.changed() => if changed.is_err() {
                        break;
                    },
                    Some(pass) = asked.recv() => asking = Some(pass),
                }
            }
        });
        Following(task)
    }
}

/// One revision's instances, built and not yet visible.
struct Staged {
    config: Arc<Config>,
    registry: Providers,
    bindings: Bindings,
}

/// The reconciler task; dropping it stops following configuration.
pub(crate) struct Following(tokio::task::JoinHandle<()>);

impl Drop for Following {
    fn drop(&mut self) {
        self.0.abort();
    }
}
