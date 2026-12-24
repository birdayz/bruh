//! `sessions.switch` for the plain line reader (`--plain`): the saved
//! session opened fresh in this process, and the one it leaves torn down.
//! Interactive terminals switch on their host (RFC 0037), which runs the same
//! switch server-side.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use bruh_core::{provider::Providers, session_store::SessionStore};

use crate::configuration::plugins::session::SessionPlugins;

/// Opens saved sessions for the line reader to switch to.
#[derive(Clone)]
pub(crate) struct Switcher {
    opts: crate::Opts,
    providers: Providers,
    // Late sessions compose clients from the same startup generation.
    provider_config: Arc<bruh_config::Config>,
    session_plugins: SessionPlugins,
    config: bruh_config::ConfigHandle<bruh_config::Config>,
    store: Option<Arc<dyn SessionStore>>,
    vault_hub: Arc<bruh_secrets::VaultHub>,
    vault_settings: Arc<std::sync::Mutex<bruh_config::SecretsSettings>>,
}

/// A saved session, open in this process and ready to run.
pub(crate) struct Switched {
    pub agent: bruh_core::Agent,
    pub agents: Option<bruh_agents::Agents>,
    pub resources: Resources,
}

impl Switcher {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        opts: crate::Opts,
        providers: Providers,
        provider_config: Arc<bruh_config::Config>,
        session_plugins: SessionPlugins,
        config: bruh_config::ConfigHandle<bruh_config::Config>,
        store: Option<Arc<dyn SessionStore>>,
        vault_hub: Arc<bruh_secrets::VaultHub>,
        vault_settings: Arc<std::sync::Mutex<bruh_config::SecretsSettings>>,
    ) -> Self {
        Self {
            opts,
            providers,
            provider_config,
            session_plugins,
            config,
            store,
            vault_hub,
            vault_settings,
        }
    }

    pub(crate) async fn open_saved(self, path: PathBuf) -> Result<Switched> {
        let store = self.store.clone().context("session storage is disabled")?;
        let load_store = store.clone();
        let load_path = path.clone();
        let (writer, loaded, saved_effort, context_measurement_start) =
            tokio::task::spawn_blocking(move || -> Result<_> {
                let (writer, loaded) = load_store.open_and_load(&load_path).map_err(|error| {
                    if error
                        .chain()
                        .any(|cause| cause.is::<bruh_core::session::InUse>())
                    {
                        anyhow::anyhow!("in_use: session is open in another bruh process; use sessions.send instead")
                    } else {
                        error
                    }
                })?;
                let effort = load_store.saved_effort(&load_path)?;
                let start = load_store.context_measurement_start(&load_path)?;
                Ok((writer, loaded, effort, start))
            })
            .await??;
        let cwd = PathBuf::from(&loaded.meta.cwd);
        anyhow::ensure!(
            cwd.is_dir(),
            "invalid_cwd: target session working directory does not exist ({})",
            loaded.meta.cwd
        );
        let provider = self
            .providers
            .get(&loaded.meta.provider)
            .cloned()
            .with_context(|| {
                format!(
                    "provider_unavailable: session needs unavailable provider `{}`",
                    loaded.meta.provider
                )
            })?;
        provider.ready()?;
        let mut opts = self.opts.clone();
        opts.provider = loaded.meta.provider.clone();
        opts.model = None;
        opts.effort = None;
        opts.session = None;
        opts.resume = None;
        opts.prompt = None;
        opts.no_session = false;
        let factory = crate::daemon::CliFactory::for_switches_with_vault_hub(
            provider,
            self.providers.clone(),
            self.provider_config.clone(),
            self.session_plugins.clone(),
            self.config.clone(),
            opts,
            self.vault_hub.clone(),
            self.vault_settings.clone(),
        );
        // The line reader prints what it would otherwise not show.
        let notice: crate::daemon::Notice = Arc::new(|message| eprintln!("{message}"));
        let built = factory.switched_session(cwd, notice.clone()).await?;
        let crate::daemon::TerminalSession {
            session, agents, ..
        } = built;
        let crate::daemon::SessionAgent {
            mut agent,
            mut resources,
        } = session;
        let prepared = (|| -> Result<()> {
            agent.switch_model(loaded.meta.model.clone())?;
            agent.set_effort(saved_effort)?;
            Ok(())
        })();
        if let Err(error) = prepared {
            close_unhosted(&mut agent, agents.as_ref(), resources.take()).await;
            return Err(error);
        }
        let measured_here = loaded
            .records
            .get(context_measurement_start..)
            .is_some_and(|tail| {
                tail.iter()
                    .any(|record| matches!(record, bruh_core::session::SessionRecord::Usage(_)))
            });
        agent = agent.with_session(writer);
        agent.set_session_store(Some(store.clone()));
        // Opening a saved session to continue it in this process makes this
        // process the executor of a turn it was running (RFC 0035).
        match agent.recover(loaded.records) {
            Ok(recovery) => {
                if recovery.resumed() {
                    notice(format!(
                        "continuing the turn that was running when bruh stopped (attempt {} of {})",
                        recovery.attempt,
                        bruh_core::durable::MAX_ATTEMPTS
                    ));
                }
                if let Some(reason) = &recovery.gave_up {
                    notice(format!("a cut-off turn was ended: {reason}"));
                }
            }
            Err(error) => {
                close_unhosted(&mut agent, agents.as_ref(), resources.take()).await;
                return Err(error);
            }
        }
        if !measured_here {
            agent.invalidate_context_measurement();
        }
        if let Some(agents) = &agents {
            agents.attach_root(agent.inbox(), agent.session_path());
            let (_, failed) = agents.restore().await;
            for failure in failed {
                notice(format!("agents: could not restore {failure}"));
            }
        }
        let messaging = match crate::session::Owner::start(agent.inbox(), notice.clone()).await {
            Ok(owner) => owner,
            Err(error) => {
                notice(format!("session messaging unavailable: {error:#}"));
                None
            }
        };
        let mut script_host = bruh_script::HarnessHost::new(
            self.providers.clone(),
            agent.inbox(),
            Some(store.clone()),
        );
        if let Some(owner) = &messaging {
            script_host = script_host.with_messenger(owner.messenger());
        }
        script_host = script_host.with_switcher(local_switcher(
            self.providers.clone(),
            store.clone(),
            agent.tasks().scope().clone(),
            agents.clone(),
        ));
        agent.set_execution_host(Arc::new(script_host));
        Ok(Switched {
            agent,
            agents,
            resources: Resources {
                inner: resources,
                messaging,
            },
        })
    }
}

#[derive(Clone)]
struct LocalSessionSwitcher {
    providers: Providers,
    store: Arc<dyn SessionStore>,
    root_scope: bruh_core::process::Scope,
    agents: Option<bruh_agents::Agents>,
}

pub(crate) fn local_switcher(
    providers: Providers,
    store: Arc<dyn SessionStore>,
    root_scope: bruh_core::process::Scope,
    agents: Option<bruh_agents::Agents>,
) -> Arc<dyn bruh_core::switching::SessionSwitcher> {
    Arc::new(LocalSessionSwitcher {
        providers,
        store,
        root_scope,
        agents,
    })
}

#[async_trait::async_trait]
impl bruh_core::switching::SessionSwitcher for LocalSessionSwitcher {
    async fn preflight(
        &self,
        _source: Option<&std::path::Path>,
        target_path: &std::path::Path,
        target_id: &str,
        _has_handoff: bool,
    ) -> std::result::Result<
        (
            bruh_core::switching::SwitchTarget,
            bruh_core::switching::SwitchStops,
        ),
        String,
    > {
        let store = self.store.clone();
        let path = target_path.to_path_buf();
        let info = tokio::task::spawn_blocking(move || store.metadata(&path))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("missing: {e}"))?;
        let cwd = PathBuf::from(&info.meta.cwd);
        if !cwd.is_dir() {
            return Err(format!(
                "invalid_cwd: target session working directory does not exist ({})",
                info.meta.cwd
            ));
        }
        let provider = self.providers.get(&info.meta.provider).ok_or_else(|| {
            format!(
                "provider_unavailable: session needs unavailable provider `{}`",
                info.meta.provider
            )
        })?;
        provider
            .ready()
            .map_err(|e| format!("provider_unavailable: {e}"))?;
        let processes = self.root_scope.group_count()
            + self.agents.as_ref().map_or(0, |a| a.active_process_count());
        let active_agents = self.agents.as_ref().map_or(0, |a| a.active_count());
        Ok((
            bruh_core::switching::SwitchTarget {
                id: target_id.to_owned(),
                path: target_path.to_path_buf(),
                name: info.name,
                provider: info.meta.provider,
                model: info.meta.model,
                project: info.meta.cwd,
            },
            bruh_core::switching::SwitchStops {
                processes,
                active_agents,
            },
        ))
    }

    fn snapshot(&self) -> Option<Arc<dyn bruh_core::switching::SessionSwitcher>> {
        Some(Arc::new(self.clone()))
    }
}

async fn close_unhosted(
    agent: &mut bruh_core::Agent,
    agents: Option<&bruh_agents::Agents>,
    resources: Option<Box<dyn crate::daemon::Resources>>,
) {
    let grace = bruh_core::process::GRACE;
    if let Some(agents) = agents {
        tokio::join!(agent.tasks().shutdown(grace), agents.shutdown(grace));
    } else {
        agent.tasks().shutdown(grace).await;
    }
    if let Some(resources) = resources {
        resources.close().await;
    }
}

/// A switched-to session's own resources, closed when the line reader
/// leaves it.
pub(crate) struct Resources {
    inner: Option<Box<dyn crate::daemon::Resources>>,
    messaging: Option<crate::session::Owner>,
}

impl Resources {
    pub(crate) async fn shutdown(mut self) {
        drop(self.messaging.take());
        if let Some(inner) = self.inner.take() {
            inner.close().await;
        }
    }
}
