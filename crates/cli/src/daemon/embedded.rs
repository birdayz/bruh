//! Interactive `bruh` without a daemon (RFC 0037, stage 1): the conversation
//! host `bruh daemon` runs, built in this process with no listener, and the
//! attached terminal on it through an in-memory transport carrying the same
//! HTTP/2 gRPC framing as the daemon's socket.
//!
//! The host belongs to the terminal. How the terminal ended its roots decides
//! how the host closes: quitting stops a running turn (or leaves it to a
//! daemon when the human chose the background), terminal loss and `SIGTERM`
//! suspend it, `SIGINT` stops it, exactly as the in-process terminal does.
//!
//! `BRUH_IN_PROCESS=1` keeps the in-process terminal on core's handles, for
//! comparison while both paths exist; so do the cases the embedded host
//! cannot serve yet ([`hostable_run`], the gap list in RFC 0037).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use bruh_core::session_store::SessionStore;

use super::{CliFactory, Notice, SPEECH};
use crate::configuration::plugins::ProcessPlugins;
use crate::configuration::plugins::session::SessionPlugins;
use crate::{Opts, attach, default_sessions_dir, lifecycle};

/// Set (to anything but `0` or nothing), interactive `bruh` runs the terminal
/// on core's handles in process instead of on an embedded host.
pub(crate) const IN_PROCESS_ENV: &str = "BRUH_IN_PROCESS";

/// Whether this interactive run can use an embedded host; otherwise it keeps
/// the in-process terminal.
pub(crate) fn hostable_run(opts: &Opts) -> bool {
    // Asked not to.
    let opted_out =
        std::env::var_os(IN_PROCESS_ENV).is_some_and(|value| !value.is_empty() && value != "0");
    // `--session`: a path of the human's choosing, where the host names its
    // own journals. A `--resume` journal outside the session directory: the
    // host opens journals of that directory only, by the id their name gives.
    !opted_out
        && opts.session.is_none()
        && opts
            .resume
            .as_ref()
            .is_none_or(|resume| hostable(resume, &default_sessions_dir()))
}

/// Whether the host can open `journal`: a `.jsonl` file directly in the
/// session directory, with a name a conversation id can be.
fn hostable(journal: &Path, sessions: &Path) -> bool {
    let (Ok(journal), Ok(sessions)) = (std::path::absolute(journal), std::path::absolute(sessions))
    else {
        return false;
    };
    let id = journal
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".jsonl"));
    journal.parent() == Some(sessions.as_path())
        && id.is_some_and(|id| bruh_web::valid_id(id).is_ok())
}

/// What the interactive startup has already done that the host reuses.
pub(crate) struct Start {
    /// The configuration, its saved selection already applied to `opts`.
    pub config: bruh_config::Config,
    /// The session catalog, unless `--no-session` left it unopened.
    pub store: Option<Arc<dyn SessionStore>>,
    /// The terminal's diagnostics, before it is up and after.
    pub notice: Notice,
    pub notices: tokio::sync::mpsc::UnboundedReceiver<String>,
    /// Where a daemon that could adopt a suspended turn would answer.
    pub daemon_socket: PathBuf,
}

/// Run the interactive terminal on a conversation this process hosts.
pub(crate) async fn run(opts: Opts, process: &Arc<ProcessPlugins>, start: Start) -> Result<()> {
    let Start {
        config,
        store,
        notice,
        notices,
        daemon_socket,
    } = start;
    // Fail before the terminal starts, as in process.
    let providers = crate::providers(process, &config)?;
    let provider_login = process.providers.interactive_logins(&config, &providers)?;
    let Some(provider) = providers.get(&opts.provider).cloned() else {
        bail!(
            "unknown provider `{}` (have: {})",
            opts.provider,
            providers
                .names()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
    };
    // The picker can recover an expired sign-in; anything else fails now. A
    // resumed journal runs on its own provider unless one was named, as in
    // process, so that is the one that has to be ready.
    let resumed = match (&opts.resume, &store) {
        (Some(path), Some(store)) if !opts.provider_explicit => {
            store.metadata(path).ok().map(|info| info.meta.provider)
        }
        _ => None,
    };
    let (ready_id, ready) =
        match resumed.and_then(|id| providers.get(&id).cloned().map(|p| (id, p))) {
            Some((id, provider)) => (id, provider),
            None => (opts.provider.clone(), provider.clone()),
        };
    if !provider_login
        .as_ref()
        .is_some_and(|login| login.supports(&ready_id))
    {
        ready.ready()?;
    }
    let store = match store {
        Some(store) => store,
        // `--no-session`: the host still needs a catalog to open nothing from.
        None => {
            let root = default_sessions_dir()
                .parent()
                .expect("sessions has a parent")
                .to_path_buf();
            let storage = opts.storage;
            tokio::task::spawn_blocking(move || storage.open(&root)).await??
        }
    };
    let cwd = std::env::current_dir()?;
    let mut options = bruh_web::Options::new(
        // Never bound: the host serves only the in-memory channel below.
        std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        cwd,
        default_sessions_dir(),
        "embedded-terminal".into(),
    )?;
    // The in-process terminal adopts no other journal; neither does this.
    options.adopt = false;
    options.ephemeral = opts.no_session;
    // Its sessions are the terminal's own, named as in process.
    options.terminal_journals = true;
    let loader = bruh_config::FileLoader::yaml(bruh_config::default_path());
    let hub = match bruh_config::ConfigHub::start_validated(loader.clone(), bruh_config::validate)
        .await
    {
        Ok(hub) => hub,
        Err(error) => {
            loader.close().await;
            return Err(error.into());
        }
    };
    let vault_settings = config.secrets.clone();
    let vault_hub = crate::secrets::build_vault_hub(&vault_settings, opts.no_secrets);
    let provider_config = Arc::new(config);
    let session_plugins = SessionPlugins::new(
        process.clone(),
        provider_config.clone(),
        opts.only.as_deref(),
    );
    let vault_settings = Arc::new(std::sync::Mutex::new(vault_settings));
    let (bridge_providers, bridge_config, bridge_plugins, bridge_login) = (
        providers.clone(),
        provider_config.clone(),
        session_plugins.clone(),
        provider_login.clone(),
    );
    let (bridge_vault_hub, bridge_vault_settings) = (vault_hub.clone(), vault_settings.clone());
    let bridge_store = (!opts.no_session).then(|| store.clone());
    let factory = Arc::new(CliFactory {
        provider,
        providers,
        provider_login,
        provider_config,
        session_plugins,
        config: hub.handle(),
        vault_hub,
        vault_settings,
        opts: opts.clone(),
        // Each conversation its own servers, as an in-process terminal has.
        host_mcp: None,
        desktop: Arc::default(),
        embedded: Some(notice.clone()),
    });
    let server = bruh_web::Server::new(factory, store, options);
    let bridge = Bridge {
        server: Arc::downgrade(&server),
        opts: opts.clone(),
        providers: bridge_providers,
        provider_config: bridge_config,
        session_plugins: bridge_plugins,
        config: hub.handle(),
        store: bridge_store,
        provider_login: bridge_login,
        vault_hub: bridge_vault_hub,
        vault_settings: bridge_vault_settings,
    };
    let speech = hub.handle();
    let engine = SPEECH
        .get_or_init(|| {
            Arc::new(bruh_speech::Engine::new(Arc::new(move || {
                crate::configuration::speech(&speech.current().value.speech)
            })))
        })
        .clone();
    server.set_speech(engine.clone());
    server.set_diagnostics(notice);

    // How a signal reaches the terminal: it decides whether running turns
    // are suspended or stopped, as the in-process terminal does.
    let (exit_tx, exit_rx) = bruh_tui::exit_channel();
    let selection_path = bruh_config::default_path();
    let embedded = attach::Embedded {
        exit: exit_rx,
        daemon: Arc::new(move || {
            let socket = daemon_socket.clone();
            Box::pin(async move { attach::daemon_available(&socket).await })
        }),
        save_selection: Arc::new(move |provider, model, effort| {
            bruh_config::save_selection(
                &selection_path,
                bruh_config::Selection {
                    provider: provider.clone(),
                    model: model.to_string(),
                    effort: effort.map(String::from),
                },
            )
        }),
        notices,
        bridge: Box::new(move |context| bridge.bridged(context, engine)),
    };
    let mut signals = lifecycle::Signals::install()?;
    let mut signalled = false;
    let ended = {
        let terminal = attach::run_embedded(&opts, server.embedded(), embedded);
        tokio::pin!(terminal);
        let ended = tokio::select! {
            ended = &mut terminal => ended,
            signal = signals.recv() => {
                lifecycle::record(signal);
                signalled = true;
                // The terminal ends its turns itself, before anything is
                // killed under them: a hangup or `SIGTERM` suspends them,
                // `SIGINT` stops them.
                let _ = exit_tx.send(Some(if lifecycle::suspends(signal) {
                    bruh_tui::ExitRequest::Suspend
                } else {
                    bruh_tui::ExitRequest::Stop
                }));
                tokio::time::timeout(lifecycle::TEARDOWN, &mut terminal)
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("the terminal did not end in time")))
            }
        };
        lifecycle::watchdog(lifecycle::EXIT_LIMIT);
        ended
    };
    drop(exit_tx);
    signals.arm_hard_exit();
    // The host is the terminal's: it closes as the terminal ended its roots.
    // A terminal that failed did not ask for a stop, so its turns are left
    // for whoever continues the journal.
    let suspend = ended.as_ref().map_or(true, |ended| ended.suspend_requested);
    let teardown = async {
        if suspend {
            server.close().await;
        } else {
            server.close_stopping().await;
        }
        bruh_core::process::shutdown(bruh_core::process::GRACE).await;
        hub.close().await;
        loader.close().await;
    };
    if tokio::time::timeout(lifecycle::TEARDOWN, teardown)
        .await
        .is_err()
    {
        bruh_core::process::kill_all();
    }
    let ended = ended?;
    if signalled || lifecycle::hung_up() {
        return Ok(());
    }
    if ended.suspended {
        eprintln!("the running turn was left for the daemon to continue; resume it here with:");
    }
    if let Some(path) = ended.path.as_deref() {
        crate::resume_hint(
            path,
            &ended.provider,
            &ended.model,
            ended.effort.as_deref(),
            ended.steps,
            opts.storage,
        );
    }
    Ok(())
}

/// What the in-process terminal reads from core's handles and the protocol
/// cannot carry yet, taken from the host in this process (stage 1; each is a
/// stage-2 RPC in RFC 0037's gap list).
struct Bridge {
    server: std::sync::Weak<bruh_web::Server>,
    opts: Opts,
    providers: bruh_core::provider::Providers,
    provider_config: Arc<bruh_config::Config>,
    session_plugins: SessionPlugins,
    config: bruh_config::ConfigHandle<bruh_config::Config>,
    store: Option<Arc<dyn SessionStore>>,
    provider_login: Option<Arc<dyn bruh_core::provider::ProviderLogin>>,
    vault_hub: Arc<bruh_secrets::VaultHub>,
    vault_settings: Arc<std::sync::Mutex<bruh_config::SecretsSettings>>,
}

impl Bridge {
    fn bridged(
        self,
        context: attach::BridgeContext,
        speech: Arc<bruh_speech::Engine>,
    ) -> attach::Bridged {
        let browser_profile = self.opts.browser_profile.clone();
        let snapshots: bruh_tui::link::Snapshots = {
            let (server, current) = (self.server.clone(), context.current.clone());
            Arc::new(move || server.upgrade()?.conversation_snapshots(&current()))
        };
        // Live forks are in-process sessions beside the root, built as the
        // in-process terminal builds them.
        let forks = crate::forks::Factory::new(
            self.opts,
            self.providers,
            self.provider_config,
            self.session_plugins,
            self.config,
            self.store,
            crate::forks::Display {
                config_path: bruh_config::default_path(),
                palette: context.palette,
                scrollback: context.scrollback,
                speech,
                provider_login: self.provider_login,
                interactive: true,
            },
            self.vault_hub,
            self.vault_settings,
        );
        attach::Bridged {
            computers: Some(Arc::new(Computers {
                server: self.server,
                current: context.current,
            })),
            forks: Some(Arc::new(forks)),
            snapshots: Some(snapshots),
            browser_profile: Some(Arc::new(crate::BrowserProfiles::new(
                browser_profile.as_deref(),
            ))),
        }
    }
}

/// The computers panel on whichever conversation the terminal shows.
struct Computers {
    server: std::sync::Weak<bruh_web::Server>,
    current: Arc<dyn Fn() -> String + Send + Sync>,
}

impl Computers {
    fn management(&self) -> Option<crate::computers::Management> {
        let computers = self
            .server
            .upgrade()?
            .conversation_computers(&(self.current)())?;
        crate::computers::Execution::management(computers.as_ref())
    }
}

impl bruh_tui::computers::Control for Computers {
    fn entries(&self) -> Vec<bruh_tui::computers::Entry> {
        self.management()
            .map(|management| management.entries())
            .unwrap_or_default()
    }
    fn subscribe(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.management()?.subscribe()
    }
    fn set_local_cwd(&self, cwd: &Path) {
        if let Some(management) = self.management() {
            management.set_local_cwd(cwd);
        }
    }
    fn set_active(
        &self,
        id: String,
        active: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> {
        match self.management() {
            Some(management) => management.set_active(id, active),
            None => Box::pin(async { bail!("this conversation's computers are not available") }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::hostable;
    use std::path::Path;

    #[test]
    fn only_journals_of_the_session_directory_are_hosted() {
        let sessions = Path::new("/home/u/.bruh/sessions");
        assert!(hostable(
            Path::new("/home/u/.bruh/sessions/1-2.jsonl"),
            sessions
        ));
        assert!(hostable(
            Path::new("/home/u/.bruh/sessions/web-abc.jsonl"),
            sessions
        ));
        assert!(!hostable(
            Path::new("/home/u/elsewhere/1-2.jsonl"),
            sessions
        ));
        assert!(!hostable(
            Path::new("/home/u/.bruh/sessions/agents/x/1.jsonl"),
            sessions
        ));
        assert!(!hostable(
            Path::new("/home/u/.bruh/sessions/notes.txt"),
            sessions
        ));
        assert!(!hostable(
            Path::new("/home/u/.bruh/sessions/a b.jsonl"),
            sessions
        ));
    }
}
