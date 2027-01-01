//! Interactive `bruh` without a daemon (RFC 0037): the conversation host
//! `bruh daemon` runs, built in this process with no listener, and the
//! attached terminal on it through an in-memory transport carrying the same
//! HTTP/2 gRPC framing as the daemon's socket. Nothing in the terminal reads
//! the host any other way.
//!
//! The host belongs to the terminal. How the terminal ended its roots decides
//! how the host closes: quitting stops a running turn (or leaves it to a
//! daemon when the human chose the background), terminal loss and `SIGTERM`
//! suspend it, `SIGINT` stops it.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, bail};
use bruh_core::session_store::SessionStore;

use super::{CliFactory, Notice, SPEECH, Setup};
use crate::configuration::plugins::ProcessPlugins;
use crate::configuration::plugins::session::SessionPlugins;
use crate::{Opts, attach, default_sessions_dir, lifecycle};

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
    let live_providers = crate::live_providers(process, &config, &*notice)?;
    let providers = live_providers.registry();
    let provider_login = live_providers.login();
    let Some(provider) = providers.get(&opts.provider) else {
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
    // The picker can recover an expired sign-in; anything else fails now. A
    // resumed journal runs on its own provider unless one was named, as in
    // process, so that is the one that has to be ready.
    let resumed = match &opts.resume {
        Some(path) if !opts.provider_explicit => {
            store.metadata(path).ok().map(|info| info.meta.provider)
        }
        _ => None,
    };
    let (ready_id, ready) = match resumed.and_then(|id| providers.get(&id).map(|p| (id, p))) {
        Some((id, provider)) => (id, provider),
        None => (opts.provider.clone(), provider.clone()),
    };
    if !provider_login
        .as_ref()
        .is_some_and(|login| login.supports(&ready_id))
    {
        crate::ensure_ready(process, &config, &*ready)?;
    }
    let cwd = std::env::current_dir()?;
    let mut options = bruh_web::Options::new(
        // Never bound: the host serves only the in-memory channel below.
        std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        cwd,
        default_sessions_dir(),
        "embedded-terminal".into(),
    )?;
    // A terminal's host adopts no other journal.
    options.adopt = false;
    options.ephemeral = opts.no_session;
    // Its sessions are the terminal's own, named as a terminal names them.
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
    // Every conversation, picker and child agent of this host shares this
    // registry; the task follows `providers` until the terminal ends.
    let provider_notice = notice.clone();
    let _following_providers = live_providers
        .clone()
        .follow(hub.handle(), move |message| provider_notice(message));
    let session_plugins = SessionPlugins::new(
        process.clone(),
        live_providers.applied(),
        opts.only.as_deref(),
    );
    let vault_settings = Arc::new(std::sync::Mutex::new(vault_settings));
    let setup = Arc::new(Setup::new(
        live_providers.clone(),
        hub.handle(),
        Default::default(),
    ));
    let factory = Arc::new(CliFactory {
        resumed: false,
        setup: Some(setup.clone()),
        provider,
        providers,
        provider_login,
        session_plugins,
        config: hub.handle(),
        vault_hub,
        vault_settings,
        // Only the factory counts an adopted startup selection as chosen.
        // The attaching terminal still distinguishes an explicit CLI override.
        opts: Opts {
            provider_explicit: opts.provider_explicit
                || config
                    .selection
                    .as_ref()
                    .is_some_and(|saved| saved.provider == opts.provider),
            ..opts.clone()
        },
        // Each conversation its own servers.
        host_mcp: None,
        desktop: Arc::default(),
        embedded: Some(notice.clone()),
    });
    let server = bruh_web::Server::new(factory, store, options);
    let speech = hub.handle();
    let engine = SPEECH
        .get_or_init(|| {
            Arc::new(bruh_speech::Engine::new(Arc::new(move || {
                crate::configuration::speech(&speech.current().value.speech)
            })))
        })
        .clone();
    server.set_speech(engine);
    server.set_diagnostics(notice);

    // How a signal reaches the terminal: it decides whether running turns
    // are suspended or stopped.
    let (exit_tx, exit_rx) = bruh_tui::exit_channel();
    let embedded = attach::Embedded {
        exit: exit_rx,
        daemon: Arc::new(move || {
            let socket = daemon_socket.clone();
            Box::pin(async move { attach::daemon_available(&socket).await })
        }),
        save_selection: Arc::new(move |provider, model, effort| {
            setup.save_selection(bruh_config::Selection {
                provider: provider.clone(),
                model: model.to_string(),
                effort: effort.map(String::from),
            })
        }),
        notices,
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
    signals.arm_terminal_hard_exit();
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
