//! The process's provider registry, following the `providers` section.
//!
//! One reconciler per process owns the registry every session, picker and
//! child-agent factory shares (docs/specs/configuration.md). A configuration
//! edit adds, rebuilds or removes instances for later selections; an
//! operation that already holds an instance keeps it.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use bruh_config::{Config, ConfigHandle, StoredKeys};
use bruh_core::provider::{Provider, ProviderLogin, Providers};

use super::login::{Bindings, ConfiguredLogins};
use crate::configuration::plugins::ProcessPlugins;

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
    /// The keys setup stored, as this process read them at its start.
    keys: Arc<StoredKeys>,
    #[cfg(test)]
    before_publish: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl LiveProviders {
    /// Construct the startup instances. Invalid startup settings still fail.
    pub(crate) fn start(
        process: Arc<ProcessPlugins>,
        config: &Config,
        extras: Vec<Arc<dyn Provider>>,
        keys: StoredKeys,
    ) -> Result<Self> {
        let kinds = &process.providers;
        let config = &kinds.with_stored_keys(config, &keys);
        let mut registry = kinds.instances(config)?;
        for extra in &extras {
            registry.register(extra.clone());
        }
        let logins = ConfiguredLogins::default();
        logins.replace(kinds.login_bindings(config, &registry)?);
        let login = kinds.shared_logins(logins.clone());
        Ok(Self {
            registry,
            extras: extras.into(),
            logins,
            login,
            applied: AppliedConfig::from(Arc::new(config.clone())),
            keys: Arc::new(keys),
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
        let task = tokio::spawn(async move {
            let mut updates = config.subscribe();
            let mut failed = None;
            loop {
                let section = updates.borrow_and_update().value.clone();
                let kinds = &self.process.providers;
                let next = Arc::new(kinds.with_stored_keys(&section, &self.keys));
                let applied = self.applied.current();
                if next.providers == applied.providers {
                    failed = None;
                } else if failed.as_ref() != Some(&next.providers) {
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
                                if latest.value.providers != section.providers {
                                    return Err(staged);
                                }
                                Ok(self.publish(staged))
                            });
                            drop(retired);
                            failed = None;
                        }
                        Err(error) => {
                            notice(format!(
                                "configuration providers: {error:#}; the active providers are unchanged"
                            ));
                            failed = Some(next.providers.clone());
                        }
                    }
                }
                if updates.changed().await.is_err() {
                    break;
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
