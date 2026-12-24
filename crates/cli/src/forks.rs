//! Fresh application wiring for independently owned terminal session forks.
//! No source registry, task authority, inbox, or mutable resource is reused.
use std::{
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

use anyhow::{Context, Result};
use bruh_core::{
    provider::Providers, session::Meta, session_store::SessionStore, snapshot::SessionSnapshot,
};
use bruh_tui::{ForkFactory, HostedSession, SessionResources};

use crate::configuration::plugins::session::SessionPlugins;

#[cfg(test)]
mod tests;

/// Fork-local defaults outrank the global picker selection, but explicit CLI
/// selection still wins. A different provider/model also selects its own defaults.
pub(crate) fn restore_startup(opts: &mut crate::Opts, metadata: &bruh_session_store::ForkMetadata) {
    if !opts.provider_explicit {
        opts.provider = metadata.meta.provider.clone();
        if !opts.model_explicit {
            opts.model = Some(metadata.meta.model.clone());
            if !opts.effort_explicit {
                opts.effort = metadata.provenance.effort.clone();
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct Display {
    pub config_path: PathBuf,
    pub palette: tokio::sync::watch::Receiver<bruh_tui::Palette>,
    pub scrollback: tokio::sync::watch::Receiver<bruh_tui::Scrollback>,
    /// The process's one dictation engine, shared with every fork.
    pub speech: Arc<dyn bruh_speech::Dictate>,
    pub provider_login: Option<Arc<dyn bruh_tui::ProviderLogin>>,
    /// The terminal UI runs, so a session's browser is watchable (Ctrl-N);
    /// a plain or prompt run has nobody to show it to.
    pub interactive: bool,
}

#[derive(Clone)]
pub(crate) struct Factory {
    opts: crate::Opts,
    providers: Providers,
    // Late forks must compose clients from the same startup generation.
    provider_config: Arc<bruh_config::Config>,
    session_plugins: SessionPlugins,
    config: bruh_config::ConfigHandle<bruh_config::Config>,
    store: Option<Arc<dyn SessionStore>>,
    display: Display,
    vault_hub: Arc<bruh_secrets::VaultHub>,
    vault_settings: Arc<std::sync::Mutex<bruh_config::SecretsSettings>>,
}

impl Factory {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        opts: crate::Opts,
        providers: Providers,
        provider_config: Arc<bruh_config::Config>,
        session_plugins: SessionPlugins,
        config: bruh_config::ConfigHandle<bruh_config::Config>,
        store: Option<Arc<dyn SessionStore>>,
        display: Display,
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
            display,
            vault_hub,
            vault_settings,
        }
    }

    /// The catalog a new session's browser goes in: frames only, as the
    /// startup session's, and only when the terminal UI can show it.
    fn browsers(&self) -> Option<bruh_browser::BrowserCatalog> {
        self.display
            .interactive
            .then(bruh_browser::BrowserCatalog::frames_only)
    }

    async fn construct(self, snapshot: SessionSnapshot) -> Result<HostedSession> {
        // An explicit fork keeps a new journal even when the source was started
        // with --no-session. Do not create a source journal as a side effect.
        let store = match &self.store {
            Some(store) => store.clone(),
            None => {
                let root = crate::default_sessions_dir()
                    .parent()
                    .context("session directory has no parent")?
                    .to_path_buf();
                let storage = self.opts.storage;
                tokio::task::spawn_blocking(move || storage.open(&root)).await??
            }
        };
        let provider = self
            .providers
            .get(&snapshot.settings.provider)
            .cloned()
            .with_context(|| {
                format!(
                    "fork needs unavailable provider `{}`",
                    snapshot.settings.provider
                )
            })?;
        if !self
            .display
            .provider_login
            .as_ref()
            .is_some_and(|login| login.supports(&provider.id()))
        {
            provider.ready()?;
        }
        let mut opts = self.opts.clone();
        opts.provider = snapshot.settings.provider.clone();
        // The captured effective settings are applied after fresh construction;
        // stale startup flags must neither override them nor cause catalog IO.
        opts.model = None;
        opts.effort = None;
        opts.session = None;
        opts.resume = None;
        opts.prompt = None;
        opts.no_session = false;
        let factory = crate::daemon::CliFactory::for_forks_with_vault_hub(
            provider,
            self.providers.clone(),
            self.provider_config.clone(),
            self.session_plugins.clone(),
            self.config.clone(),
            opts,
            self.vault_hub.clone(),
            self.vault_settings.clone(),
        )
        .with_provider_login(self.display.provider_login.clone());
        let (notice_tx, notices) = tokio::sync::mpsc::unbounded_channel();
        let notice: crate::daemon::Notice = Arc::new(move |message| {
            let _ = notice_tx.send(message);
        });
        let built = factory
            .terminal_fork(snapshot.cwd.clone(), notice.clone(), self.browsers())
            .await?;
        let crate::daemon::TerminalSession {
            session,
            agents,
            browsers,
            secrets,
            mcp,
            computers,
            ..
        } = built;
        let crate::daemon::SessionAgent {
            mut agent,
            mut resources,
        } = session;
        let destination =
            crate::default_sessions_dir().join(format!("fork-{}.jsonl", uuid::Uuid::new_v4()));
        let meta = Meta {
            provider: snapshot.settings.provider.clone(),
            model: snapshot.settings.model.clone(),
            cwd: snapshot.cwd.display().to_string(),
        };
        let provenance = bruh_session_store::ForkProvenance {
            source_id: snapshot.session_path.as_ref().map_or_else(
                || format!("memory:{}", snapshot.incarnation),
                |path| path.display().to_string(),
            ),
            source_agent: None,
            source_incarnation: snapshot.incarnation.clone(),
            source_generation: snapshot.generation,
            source_publication: snapshot.publication,
            record_count: snapshot.records.len(),
            request_id: None,
            effort: snapshot.settings.effort.clone(),
        };
        let fork_store = store.clone();
        // Aborting this future cannot stop blocking filesystem IO. Instead it
        // wins or loses one explicit point-of-no-return before publication.
        let publication = PublicationGate::default();
        let gate = publication.0.clone();
        let source = snapshot.session_path.clone();
        let copy_notice = notice.clone();
        let forked = tokio::task::spawn_blocking(move || {
            let forked = bruh_session_store::fork_with_prepublication(
                &*fork_store,
                &destination,
                &meta,
                &snapshot.records,
                &provenance,
                || begin_publication(&gate),
            )?;
            // The calls of the copied executions come along. The fork is
            // published either way: without them it only cannot page those.
            if let Some(source) = source
                && let Err(error) =
                    bruh_session_store::copy_calls(&source, forked.writer.path(), &snapshot.records)
            {
                copy_notice(format!(
                    "fork {}: {error:#}",
                    forked.writer.path().display()
                ));
            }
            anyhow::Ok(forked)
        })
        .await;
        let forked = match forked {
            Ok(Ok(forked)) => forked,
            result => {
                close_unhosted(&mut agent, agents.as_ref(), resources.take()).await;
                return match result {
                    Ok(Err(error)) => Err(error),
                    Err(error) => Err(error.into()),
                    Ok(Ok(_)) => unreachable!(),
                };
            }
        };
        let settings = forked.metadata.provenance.effort.clone();
        let prepared = (|| -> Result<()> {
            agent.switch_model(forked.loaded.meta.model.clone())?;
            agent.set_effort(settings)?;
            Ok(())
        })();
        if let Err(error) = prepared {
            close_unhosted(&mut agent, agents.as_ref(), resources.take()).await;
            return Err(error.context(format!(
                "fork was saved at {}; destination setup failed",
                forked.writer.path().display()
            )));
        }
        // No work is launched by replay. Its unanswered-call/goal repairs go
        // exclusively to this new writer, never the source's journal.
        agent = agent.with_session(forked.writer);
        agent.set_session_store(Some(store.clone()));
        if let Err(error) = agent.resume(forked.loaded.records) {
            let path = agent.session_path().map(PathBuf::from).unwrap_or_default();
            close_unhosted(&mut agent, agents.as_ref(), resources.take()).await;
            return Err(error.context(format!(
                "fork was saved at {}; replay failed",
                path.display()
            )));
        }
        agent.invalidate_context_measurement();
        if let Some(agents) = &agents {
            // A new agents directory has no source manifest to restore.
            agents.attach_root(agent.inbox(), agent.session_path());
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
        let (mcp_runtime, projection) = project_mcp(
            mcp.clone(),
            self.config.clone(),
            self.display.config_path.clone(),
        );
        let secret_control = match secrets {
            Some(broker) => Some(
                crate::secrets::LocalSecretControl::new(broker).await
                    as Arc<dyn bruh_tui::SecretControl>,
            ),
            None => None,
        };
        let config_path = self.display.config_path.clone();
        let selection_path = config_path.clone();
        let options = bruh_tui::Options {
            providers: self.providers.clone(),
            sessions: Some(store),
            provider_login: self.display.provider_login.clone(),
            save_selection: Some(Arc::new(move |provider, model, effort| {
                bruh_config::save_selection(
                    &selection_path,
                    bruh_config::Selection {
                        provider: provider.clone(),
                        model: model.into(),
                        effort: effort.map(String::from),
                    },
                )
            })),
            show_reasoning: self.opts.think,
            scrollback: self.display.scrollback.clone(),
            palette: self.display.palette.clone(),
            notices: Some(notices),
            mcp_runtime: Some(mcp_runtime),
            mcp_control: Some(Arc::new(crate::McpManagement {
                runtime: mcp,
                path: config_path.clone(),
            })),
            computers: computers.map(|catalog| {
                Arc::new(crate::computers::Management { catalog })
                    as Arc<dyn bruh_tui::computers::Control>
            }),
            browser_profile: Some(Arc::new(crate::BrowserProfiles::new(
                self.opts.browser_profile.as_deref(),
            ))),
            // Its own browser, frames only, as the session it came from.
            browser: browsers.map(|catalog| Arc::new(catalog) as Arc<dyn bruh_tui::BrowserView>),
            agents: agents.map(|agents| Arc::new(agents) as bruh_tui::link::Agents),
            secrets: secret_control,
            speech: Some(self.display.speech.clone()),
            // Only the primary terminal's own loop is asked to quit or exit.
            daemon: None,
            exit: None,
            execution_calls: None,
            forks: Some(Arc::new(self)),
        };
        Ok(HostedSession {
            agent,
            options,
            resources: Box::new(Resources {
                inner: resources,
                projection: Some(projection),
                messaging,
            }),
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

impl Factory {
    pub(crate) async fn open_saved(self, path: PathBuf) -> Result<HostedSession> {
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
        if !self
            .display
            .provider_login
            .as_ref()
            .is_some_and(|login| login.supports(&provider.id()))
        {
            provider.ready()?;
        }
        let mut opts = self.opts.clone();
        opts.provider = loaded.meta.provider.clone();
        opts.model = None;
        opts.effort = None;
        opts.session = None;
        opts.resume = None;
        opts.prompt = None;
        opts.no_session = false;
        let factory = crate::daemon::CliFactory::for_forks_with_vault_hub(
            provider,
            self.providers.clone(),
            self.provider_config.clone(),
            self.session_plugins.clone(),
            self.config.clone(),
            opts,
            self.vault_hub.clone(),
            self.vault_settings.clone(),
        )
        .with_provider_login(self.display.provider_login.clone());
        let (notice_tx, notices) = tokio::sync::mpsc::unbounded_channel();
        let notice: crate::daemon::Notice = Arc::new(move |message| {
            let _ = notice_tx.send(message);
        });
        let built = factory
            .terminal_fork(cwd, notice.clone(), self.browsers())
            .await?;
        let crate::daemon::TerminalSession {
            session,
            agents,
            browsers,
            secrets,
            mcp,
            computers,
            ..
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
        let (mcp_runtime, projection) = project_mcp(
            mcp.clone(),
            self.config.clone(),
            self.display.config_path.clone(),
        );
        let secret_control = match secrets {
            Some(broker) => Some(
                crate::secrets::LocalSecretControl::new(broker).await
                    as Arc<dyn bruh_tui::SecretControl>,
            ),
            None => None,
        };
        let config_path = self.display.config_path.clone();
        let selection_path = config_path.clone();
        let options = bruh_tui::Options {
            providers: self.providers.clone(),
            sessions: Some(store),
            provider_login: self.display.provider_login.clone(),
            save_selection: Some(Arc::new(move |provider, model, effort| {
                bruh_config::save_selection(
                    &selection_path,
                    bruh_config::Selection {
                        provider: provider.clone(),
                        model: model.into(),
                        effort: effort.map(String::from),
                    },
                )
            })),
            show_reasoning: self.opts.think,
            scrollback: self.display.scrollback.clone(),
            palette: self.display.palette.clone(),
            notices: Some(notices),
            mcp_runtime: Some(mcp_runtime),
            mcp_control: Some(Arc::new(crate::McpManagement {
                runtime: mcp,
                path: config_path.clone(),
            })),
            computers: computers.map(|catalog| {
                Arc::new(crate::computers::Management { catalog })
                    as Arc<dyn bruh_tui::computers::Control>
            }),
            browser_profile: Some(Arc::new(crate::BrowserProfiles::new(
                self.opts.browser_profile.as_deref(),
            ))),
            // Its own browser, frames only, as the session it came from.
            browser: browsers.map(|catalog| Arc::new(catalog) as Arc<dyn bruh_tui::BrowserView>),
            agents: agents.map(|agents| Arc::new(agents) as bruh_tui::link::Agents),
            secrets: secret_control,
            speech: Some(self.display.speech.clone()),
            // Only the primary terminal's own loop is asked to quit or exit.
            daemon: None,
            exit: None,
            execution_calls: None,
            forks: Some(Arc::new(self)),
        };
        Ok(HostedSession {
            agent,
            options,
            resources: Box::new(Resources {
                inner: resources,
                projection: Some(projection),
                messaging,
            }),
        })
    }
}

impl ForkFactory for Factory {
    fn create(
        &self,
        snapshot: SessionSnapshot,
    ) -> Pin<Box<dyn Future<Output = Result<HostedSession>> + Send>> {
        Box::pin(self.clone().construct(snapshot))
    }

    fn open_saved(
        &self,
        path: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<HostedSession>> + Send>> {
        Box::pin(self.clone().open_saved(path))
    }
}

const PENDING: u8 = 0;
const PUBLISHING: u8 = 1;
const CANCELLED: u8 = 2;

#[derive(Default)]
struct PublicationGate(Arc<AtomicU8>);

impl Drop for PublicationGate {
    fn drop(&mut self) {
        let _ = self
            .0
            .compare_exchange(PENDING, CANCELLED, Ordering::SeqCst, Ordering::SeqCst);
    }
}

fn begin_publication(gate: &AtomicU8) -> Result<()> {
    gate.compare_exchange(PENDING, PUBLISHING, Ordering::SeqCst, Ordering::SeqCst)
        .map(|_| ())
        .map_err(|_| anyhow::anyhow!("fork setup cancelled before publication"))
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

struct Resources {
    inner: Option<Box<dyn crate::daemon::Resources>>,
    projection: Option<tokio::task::JoinHandle<()>>,
    messaging: Option<crate::session::Owner>,
}
impl Drop for Resources {
    fn drop(&mut self) {
        if let Some(projection) = self.projection.take() {
            projection.abort();
        }
        // The inner runtime owners revoke their sources on emergency Drop.
    }
}
impl SessionResources for Resources {
    fn shutdown(mut self: Box<Self>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            drop(self.messaging.take());
            if let Some(inner) = self.inner.take() {
                inner.close().await;
            }
            if let Some(projection) = self.projection.take() {
                let _ = projection.await;
            }
        })
    }
}

fn project_mcp(
    runtime: bruh_mcp::RuntimeHandle,
    config: bruh_config::ConfigHandle<bruh_config::Config>,
    path: PathBuf,
) -> (Arc<bruh_tui::McpRuntime>, tokio::task::JoinHandle<()>) {
    let mut updates = runtime.subscribe();
    let initial = crate::mcp_runtime_view(&updates.borrow(), &config.current().value, &path);
    let (tx, rx) = tokio::sync::watch::channel(initial);
    let projection = tokio::spawn(async move {
        let mut opened = std::collections::BTreeMap::new();
        while updates.changed().await.is_ok() {
            let snapshot = updates.borrow_and_update().clone();
            opened.retain(|id, _| snapshot.servers.iter().any(|server| &server.id == id));
            for server in &snapshot.servers {
                if let bruh_mcp::ApplyState::Authorizing { url: Some(url) } = &server.state
                    && opened.get(&server.id) != Some(&server.generation)
                {
                    opened.insert(server.id.clone(), server.generation);
                    let url = url.clone();
                    tokio::task::spawn_blocking(move || {
                        let _ = crate::open_browser(&url);
                    });
                }
            }
            let config = config.current();
            let path = path.clone();
            let Ok(view) = tokio::task::spawn_blocking(move || {
                crate::mcp_runtime_view(&snapshot, &config.value, &path)
            })
            .await
            else {
                return;
            };
            tx.send_replace(view);
        }
    });
    (Arc::new(move || rx.borrow().clone()), projection)
}
