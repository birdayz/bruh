//! Building agents the way `main` builds the root.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use bruh_agents::{Build, Location};
use bruh_core::Agent;
use bruh_core::managed::Managed;
use bruh_core::provider::Providers;
use bruh_core::retry::RetryPolicy;
use bruh_core::session::{Meta, SessionRecord, SessionWriter};
use bruh_core::tool::ToolCtx;

use bruh_core::compaction;

use crate::configuration::plugins::session::SessionPlugins;

pub struct Factory {
    pub providers: Providers,
    pub(crate) session_plugins: SessionPlugins,
    /// The root's system prompt before its working directory and context files,
    /// which each agent discovers from its own directory.
    pub system: String,
    pub retry: Managed<RetryPolicy>,
    pub compactor: Managed<compaction::Instance>,
    /// `None` when context files are disabled; otherwise the home whose
    /// global file every agent also loads.
    pub context: Option<Option<PathBuf>>,
    /// Set once the root's skills are discovered; empty when skills are off.
    pub skills: Arc<std::sync::OnceLock<bruh_skills::Catalog>>,
    /// Shared inventory/activation authority; pins never create connections.
    pub computers: Option<Arc<bruh_computers::Catalog>>,
    /// Application data directory for persisted child-session scratchpads.
    pub scratch_home: Option<PathBuf>,
}

/// Tools every agent gets from its own plugins rather than from the root.
pub const EXCLUDE: &[&str] = &["tasks", "skills"];

#[async_trait]
impl bruh_agents::Factory for Factory {
    fn installs_plugin(&self, namespace: &str) -> bool {
        self.session_plugins.installs(namespace)
    }

    fn resolve_location(
        &self,
        computer: Option<&str>,
        cwd: Option<&Path>,
        creator: &Location,
    ) -> Result<Location> {
        let selected = computer.or(creator.computer.as_deref());
        let (Some(catalog), Some(selected)) = (&self.computers, selected) else {
            return Location::resolve_local(computer, cwd, creator);
        };
        let same_target = creator.computer.as_deref().unwrap_or("local") == selected;
        let cwd =
            catalog.resolve_cwd(selected, cwd, same_target.then_some(creator.cwd.as_path()))?;
        Ok(Location {
            computer: Some(selected.to_owned()),
            cwd,
        })
    }

    async fn build(&self, build: Build) -> Result<Agent> {
        let spec = &build.spec;
        if let Some(computer) = spec.computer.as_deref() {
            let creator = Location {
                computer: None,
                cwd: spec.cwd.clone(),
            };
            // Reauthorize persisted/native specs against current activation.
            // Absolute cwd stays on its selected target, never the controller.
            self.resolve_location(Some(computer), Some(&spec.cwd), &creator)?;
        }
        let Some(provider) = self.providers.get(&spec.provider).cloned() else {
            bail!(
                "unknown provider `{}` (have: {})",
                spec.provider,
                self.providers
                    .names()
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        };
        provider.ready()?;
        let models = provider.models().await;
        let model = if spec.model.is_empty() {
            provider.default_model().to_string()
        } else if models.iter().any(|m| m == &spec.model) {
            spec.model.clone()
        } else if let Some(error) = provider.catalog_error() {
            // The list is empty or a fallback, not the catalog's word.
            bail!(
                "cannot check model `{}`: {}",
                spec.model,
                bruh_core::provider::catalog_unavailable(&spec.provider, &error)
            );
        } else if models.is_empty() {
            spec.model.clone()
        } else {
            bail!(
                "{} has no model `{}` (have: {}); `agents models` lists every provider's",
                spec.provider,
                spec.model,
                models.join(", ")
            );
        };
        if let Some(effort) = &spec.effort {
            let options = provider.effort_options(&model).await;
            if !options.levels.contains(effort) {
                use bruh_core::provider::EffortRefusal;
                // A model that offers no effort at all accepts one, as before,
                // unless that is only because the catalog could not be loaded.
                let refusal = if options.levels.is_empty() {
                    provider
                        .catalog_error()
                        .map(EffortRefusal::CatalogUnavailable)
                } else {
                    Some(EffortRefusal::NotOffered {
                        have: options.levels,
                    })
                };
                if let Some(refusal) = refusal {
                    bail!(
                        "{}",
                        refusal.message(&format!("effort `{effort}`"), &spec.provider, &model)
                    );
                }
            }
        }
        let compactor = self.compactor.clone();
        let scope = match spec.computer.as_deref() {
            Some(computer) => format!(
                "\n\nExecution is pinned to computer `{computer}` at `{}`. Shell/file calls without a computer use this target; explicitly naming another target is refused. Node filesystem/child-process operations may be unsupported remotely and must never fall back to the controller. Startup instructions and skills are controller-side; read remote project instructions explicitly.",
                spec.cwd.display()
            ),
            None => String::new(),
        };
        let mut publication_scope = spec.plugin_tools.clone().unwrap_or_default();
        publication_scope.retain(|name, _| self.session_plugins.allows_tool(name));
        let mut agent = Agent::new(
            provider,
            build.tools,
            ToolCtx {
                cwd: spec.cwd.clone(),
            },
        )
        .with_plugin_tool_projection(Arc::new(move |owner, tool, def| {
            (publication_scope.get(&def.name).map(String::as_str) == Some(owner))
                .then(|| bruh_agents::without_sudo(tool, def))
        }))
        .with_managed_retry(self.retry.clone())?
        .with_system(format!("{}\n\n{}{scope}", self.system, build.preamble))
        .with_plugin("compaction", |host| host.managed_compactor(compactor))?;
        agent.set_local_scratchpad_enabled(
            spec.computer
                .as_deref()
                .is_none_or(|computer| computer == "local"),
        );
        if let Some(home) = &self.context {
            if spec
                .computer
                .as_deref()
                .is_some_and(|computer| computer != "local")
            {
                let context = bruh_core::context::ContextFiles::load_global(home.as_deref())?;
                agent = agent.with_context_files(&context);
            } else {
                agent = agent.with_context_discovery(home.clone())?;
            }
        }
        // A deliberate tool list without `skills` removes the capability.
        // When directly exposed, its large catalog is sent with every request;
        // minimal exposure keeps it callable without advertising the catalog.
        let wants_skills = self.session_plugins.allows_tool("skills")
            && spec
                .tools
                .as_ref()
                .is_none_or(|tools| tools.iter().any(|t| t == "skills"));
        agent = self.session_plugins.install(
            agent,
            &self.providers,
            false,
            false,
            self.skills.get().filter(|_| wants_skills),
            self.computers.as_ref().map(|catalog| {
                catalog.local_tool_router(
                    &spec.name,
                    spec.computer.as_deref().map(|id| (id, spec.cwd.as_path())),
                )
            }),
        )?;
        agent.switch_model(model)?;
        if spec.effort.is_some() {
            agent.set_effort(spec.effort.clone())?;
        }
        agent.set_providers(self.providers.clone());
        let script_host =
            bruh_script::HarnessHost::new(self.providers.clone(), agent.inbox(), None);
        Ok(agent.with_execution_host(Arc::new(script_host)))
    }

    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        let writer = bruh_session_store::create_unlisted(path, meta)?;
        match &self.scratch_home {
            Some(home) => bruh_session_store::with_scratchpad(writer, home),
            None => Ok(writer),
        }
    }

    fn providers(&self) -> Option<Providers> {
        Some(self.providers.clone())
    }

    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        let (writer, loaded) = bruh_session_store::open_unlisted(path)?;
        let writer = match &self.scratch_home {
            Some(home) => bruh_session_store::with_scratchpad(writer, home)?,
            None => writer,
        };
        Ok((writer, loaded.records))
    }
}

pub fn agents(
    factory: Factory,
    root_tools: &bruh_core::Registry,
    limits: Managed<bruh_agents::Limits>,
) -> bruh_agents::Agents {
    let agents = bruh_agents::Agents::with_managed_limits(
        Arc::new(factory),
        root_tools.clone(),
        EXCLUDE.iter().map(|s| s.to_string()).collect(),
        limits,
    );
    // The `review` namespace, acting as whichever agent's script calls it.
    match review_env() {
        Ok(env) => agents.add_agent_tools(Arc::new(bruh_review_harness::ReviewTools::new(env))),
        Err(error) => eprintln!("review is unavailable: {error:#}"),
    }
    agents
}

/// Review's files under `~/.bruh/review/` (written when a review is first
/// planned), and this binary as the command reviewers validate results with.
pub fn review_env() -> Result<bruh_review_harness::Env> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("no home directory"))?;
    let bruh = std::env::current_exe()?;
    Ok(bruh_review_harness::Env::local(&home.join(".bruh"), &bruh))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_agents::{Factory as _, Spec};

    mod computer_scope;

    fn build(tools: Option<&[&str]>) -> Build {
        Build {
            spec: Spec {
                name: "child".into(),
                parent: bruh_agents::ROOT.into(),
                provider: bruh_core::provider::ProviderId::default_instance("mock"),
                model: String::new(),
                effort: None,
                cwd: std::env::temp_dir(),
                computer: None,
                tools: tools.map(|t| t.iter().map(|s| s.to_string()).collect()),
                plugin_tools: None,
                journal: None,
                deleted: false,
                created: 0,
            },
            preamble: String::new(),
            tools: bruh_core::Registry::new(),
        }
    }

    #[tokio::test]
    async fn a_tool_list_without_skills_gets_no_skill_catalog() {
        let mut providers = Providers::new();
        let script = serde_json::from_value(serde_json::json!({"steps": []})).unwrap();
        providers.register(Arc::new(bruh_core::mock::Mock::new(script)));
        let skills = Arc::new(std::sync::OnceLock::new());
        assert!(skills.set(bruh_skills::Catalog::default()).is_ok());
        let factory = Factory {
            providers,
            session_plugins: Default::default(),
            system: "fixture".into(),
            retry: Managed::fixed(RetryPolicy::default()),
            compactor: Managed::fixed(compaction::build(Default::default())),
            context: None,
            skills,
            computers: None,
            scratch_home: None,
        };
        let has_skills = async |tools| {
            let agent = factory.build(build(tools)).await.unwrap();
            agent.commands().contains("skills")
        };
        assert!(has_skills(None).await, "everything its creator had");
        assert!(has_skills(Some(&["bash", "skills"])).await, "named");
        assert!(!has_skills(Some(&["bash", "read"])).await, "left out");
    }
}
