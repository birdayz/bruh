//! The same plugin installation path for every freshly composed agent.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use bruh_core::plugin::MachineToolRouter;
use bruh_core::provider::{ProviderId, Providers};
use bruh_core::{Agent, PluginHost, Registry};
use serde::de::DeserializeOwned;

use super::{Extensions, NativePlugin, ProcessPlugins};
use crate::configuration::providers::decode_settings;

#[cfg(test)]
mod tests;

/// Trusted, construction-time inputs for a native plugin. Provider settings
/// are from the same restart-only configuration as the provider instances.
pub struct SessionPluginContext<'a> {
    startup: &'a SessionPlugins,
    providers: &'a Providers,
    provider: &'a ProviderId,
    cwd: &'a Path,
    is_root: bool,
    goal: bool,
    skills: Option<&'a bruh_skills::Catalog>,
}

impl SessionPluginContext<'_> {
    /// All active startup instances, indexed by exact identity, not just the
    /// agent's current selection.
    pub fn providers(&self) -> &Providers {
        self.providers
    }

    /// The provider selected at construction. Later selection changes do not
    /// rebuild the plugin or alter any explicitly bound accounts.
    pub fn provider(&self) -> &ProviderId {
        self.provider
    }

    /// The agent's starting working directory, not a live view of its context.
    pub fn cwd(&self) -> &Path {
        self.cwd
    }

    /// Whether this is the root agent rather than a delegated child.
    pub fn is_root(&self) -> bool {
        self.is_root
    }

    /// Decode configuration for the exact provider identity. An instance that
    /// is absent (even an omitted default) is never substituted. The caller
    /// must keep any credentials out of definitions, journals and tool output.
    pub fn settings<S: DeserializeOwned>(&self, id: &ProviderId) -> Result<S> {
        anyhow::ensure!(
            self.providers.get(id).is_some(),
            "provider `{id}` is not configured"
        );
        let settings = self
            .startup
            .process
            .providers
            .settings(&self.startup.config, id)?;
        decode_settings(settings)
            .with_context(|| format!("invalid providers.{}.{} settings", id.kind, id.name))
    }
}

/// Startup plugin code and the generation of provider settings it must use.
/// Clones retain factories, not installations or session state.
#[derive(Clone)]
pub(crate) struct SessionPlugins {
    process: Arc<ProcessPlugins>,
    config: Arc<bruh_config::Config>,
    only: Option<Arc<[String]>>,
}

#[cfg(test)]
impl Default for SessionPlugins {
    fn default() -> Self {
        Self::new(
            Arc::new(
                Extensions::default()
                    .initialize()
                    .expect("stock plugins initialize"),
            ),
            Arc::default(),
            None,
        )
    }
}

impl SessionPlugins {
    pub(crate) fn new(
        process: Arc<ProcessPlugins>,
        config: Arc<bruh_config::Config>,
        only: Option<&str>,
    ) -> Self {
        Self {
            process,
            config,
            only: only.map(|list| {
                list.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect::<Vec<_>>()
                    .into()
            }),
        }
    }

    pub(crate) fn installs(&self, namespace: &str) -> bool {
        self.process
            .plugins
            .iter()
            .any(|plugin| plugin.namespace() == namespace)
    }

    pub(crate) fn install(
        &self,
        mut agent: Agent,
        providers: &Providers,
        is_root: bool,
        goal: bool,
        skills: Option<&bruh_skills::Catalog>,
        router: Option<MachineToolRouter>,
    ) -> Result<Agent> {
        let cwd = agent.cwd().to_path_buf();
        let provider = agent.provider_id();
        let context = SessionPluginContext {
            startup: self,
            providers,
            provider: &provider,
            cwd: &cwd,
            is_root,
            goal,
            skills,
        };
        for plugin in &self.process.plugins {
            agent = install_plugin(agent, &context, plugin.as_ref(), router.clone())?;
        }
        Ok(agent)
    }

    /// Child selection already narrowed the copied tools. Keep their scoped
    /// registrations (including core-owned operations), but don't let a newly
    /// installed plugin publish names outside either explicit selection.
    pub(crate) fn restrict_child_tools(&self, tools: &Registry, selected: Option<&[String]>) {
        let Some(allowed) = selected.or(self.only.as_deref()) else {
            return;
        };
        let mut keep = tools.names();
        keep.extend(
            allowed
                .iter()
                .filter(|name| self.allows_tool(name))
                .cloned(),
        );
        tools.retain(&keep);
    }

    pub(crate) fn allows_tool(&self, name: &str) -> bool {
        self.only
            .as_ref()
            .is_none_or(|only| only.iter().any(|entry| entry == name))
    }
}

fn install_plugin(
    agent: Agent,
    context: &SessionPluginContext<'_>,
    plugin: &dyn NativePlugin,
    router: Option<MachineToolRouter>,
) -> Result<Agent> {
    let namespace = plugin.namespace();
    agent
        .with_plugin_tool_routing(namespace, router, |host| plugin.install(host, context))
        .with_context(|| format!("install plugin `{namespace}`"))
}

pub(super) fn register_builtins(extensions: &mut Extensions) -> Result<()> {
    extensions.register_plugin(StockGoal)?;
    extensions.register_plugin(StockSkills)?;
    Ok(())
}

struct StockGoal;

impl NativePlugin for StockGoal {
    fn namespace(&self) -> &str {
        "goal"
    }

    fn install(&self, host: &mut PluginHost, context: &SessionPluginContext<'_>) -> Result<()> {
        if context.goal {
            bruh_goal::install(host)?;
        }
        Ok(())
    }
}

struct StockSkills;

impl NativePlugin for StockSkills {
    fn namespace(&self) -> &str {
        "skills"
    }

    fn install(&self, host: &mut PluginHost, context: &SessionPluginContext<'_>) -> Result<()> {
        if let Some(skills) = context.skills {
            bruh_skills::install(host, skills.clone())?;
        }
        Ok(())
    }
}
