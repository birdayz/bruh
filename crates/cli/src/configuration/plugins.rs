//! Statically linked plugin composition at the CLI boundary.

use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use bruh_core::PluginHost;
use serde::de::DeserializeOwned;

use super::providers::{ProviderKind, ProviderKinds, builtins};

pub(crate) mod session;
use session::SessionPluginContext;

/// A statically linked plugin with optional process and session entry points.
pub trait NativePlugin: Send + Sync {
    /// A stable plugin and journal namespace, unique within this binary.
    fn namespace(&self) -> &str;

    /// Register process-owned capabilities before constructing any sessions.
    fn register(&self, _host: &mut ProcessPluginHost<'_>) -> Result<()> {
        Ok(())
    }

    /// Install fresh session registrations, before replay or execution.
    fn install(&self, _host: &mut PluginHost, _context: &SessionPluginContext<'_>) -> Result<()> {
        Ok(())
    }
}

/// Process registrations for one plugin's startup callback.
pub struct ProcessPluginHost<'a> {
    providers: &'a mut ProviderKinds,
}

impl ProcessPluginHost<'_> {
    /// Register a provider kind. A kind registered by another plugin cannot be replaced.
    pub fn register_provider<S: DeserializeOwned + 'static>(
        &mut self,
        kind: ProviderKind<S>,
    ) -> Result<()> {
        self.providers.register_provider(kind)
    }
}

/// The statically linked plugins available to this binary.
///
/// Start with [`Extensions::default`] (the stock plugins), link additional
/// plugins, then pass the set to [`crate::run`].
pub struct Extensions {
    plugins: Vec<Arc<dyn NativePlugin>>,
}

impl Default for Extensions {
    fn default() -> Self {
        let mut extensions = Self {
            plugins: Vec::new(),
        };
        extensions
            .register_plugin(StockProviders)
            .expect("valid stock plugin namespace");
        session::register_builtins(&mut extensions).expect("valid stock session plugin namespaces");
        extensions
    }
}

impl Extensions {
    /// Link a native plugin. It will register process capabilities on startup,
    /// after startup environment sanitization. Duplicate namespaces fail.
    pub fn register_plugin(&mut self, plugin: impl NativePlugin + 'static) -> Result<()> {
        let name = plugin.namespace();
        bruh_core::plugin::validate_namespace(name)?;
        ensure!(
            !self.plugins.iter().any(|entry| entry.namespace() == name),
            "plugin namespace `{name}` is already registered"
        );
        self.plugins.push(Arc::new(plugin));
        Ok(())
    }

    pub(crate) fn initialize(self) -> Result<ProcessPlugins> {
        let mut providers = ProviderKinds::default();
        for plugin in &self.plugins {
            plugin
                .register(&mut ProcessPluginHost {
                    providers: &mut providers,
                })
                .with_context(|| format!("registering plugin `{}`", plugin.namespace()))?;
        }
        Ok(ProcessPlugins {
            plugins: self.plugins,
            providers,
        })
    }
}

pub(crate) struct ProcessPlugins {
    pub(super) plugins: Vec<Arc<dyn NativePlugin>>,
    pub(crate) providers: ProviderKinds,
}

struct StockProviders;

impl NativePlugin for StockProviders {
    fn namespace(&self) -> &str {
        "bruh-providers"
    }

    fn register(&self, host: &mut ProcessPluginHost<'_>) -> Result<()> {
        builtins::register(host)
    }
}
