//! The process's provider registry, following the `providers` section.
//!
//! One reconciler per process owns the registry every session, picker and
//! child-agent factory shares (docs/specs/configuration.md). A configuration
//! edit adds, rebuilds or removes instances for later selections; an
//! operation that already holds an instance keeps it.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use bruh_config::{Config, ConfigHandle};
use bruh_core::provider::{Provider, ProviderLogin, Providers};

use super::login::ConfiguredLogins;
use crate::configuration::plugins::ProcessPlugins;

/// Factories do no network I/O, but a stuck credential file must not hold
/// the reconciler forever; the active registry stays until a build finishes.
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
}

impl LiveProviders {
    /// Construct the startup instances. Invalid startup settings still fail.
    pub(crate) fn start(
        process: Arc<ProcessPlugins>,
        config: &Config,
        extras: Vec<Arc<dyn Provider>>,
    ) -> Result<Self> {
        let kinds = &process.providers;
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

    /// Build `next`'s instances and publish them, or change nothing. Instances
    /// whose settings did not change are kept, not reconstructed.
    pub(crate) fn apply(&self, next: Arc<Config>) -> Result<()> {
        let previous = self.applied.current();
        if previous.providers == next.providers {
            return Ok(());
        }
        let kinds = &self.process.providers;
        let mut built = kinds.rebuild(&previous, &next, &self.registry)?;
        built.extend(self.extras.iter().cloned());
        let staged = Providers::new();
        staged.replace(built.iter().cloned());
        let bindings = kinds.login_bindings(&next, &staged)?;
        self.registry.replace(built);
        self.logins.replace(bindings);
        self.applied.set(next);
        Ok(())
    }

    /// Apply every accepted configuration revision until the hub closes. A
    /// failed build keeps the active instances, is reported once through
    /// `notice`, and is not retried until the section changes again.
    pub(crate) fn follow(
        self,
        config: ConfigHandle<Config>,
        notice: impl Fn(String) + Send + Sync + 'static,
    ) -> Following {
        let task = tokio::spawn(async move {
            let mut updates = config.subscribe();
            let mut failed = None;
            loop {
                let next = updates.borrow_and_update().value.clone();
                let applied = self.applied.current();
                if next.providers == applied.providers {
                    failed = None;
                } else if failed.as_ref() != Some(&next.providers) {
                    let this = self.clone();
                    let candidate = next.clone();
                    let result = tokio::time::timeout(
                        BUILD_DEADLINE,
                        tokio::task::spawn_blocking(move || this.apply(candidate)),
                    )
                    .await
                    .context("building provider instances timed out")
                    .and_then(|joined| joined.context("building provider instances panicked"))
                    .and_then(|built| built);
                    match result {
                        Ok(()) => failed = None,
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

/// The reconciler task; dropping it stops following configuration.
pub(crate) struct Following(tokio::task::JoinHandle<()>);

impl Drop for Following {
    fn drop(&mut self) {
        self.0.abort();
    }
}
