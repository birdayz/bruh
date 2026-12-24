//! The daemon (`bruh web`, `bruh daemon`) and the conversation factory it
//! shares with live terminal forks; no process-wide chdir.
use std::{path::PathBuf, sync::Arc};

use anyhow::{Result, bail};
use async_trait::async_trait;
use bruh_core::{Agent, SYSTEM_PROMPT, provider::Provider, tool::ToolCtx, tools};

use crate::configuration::plugins::session::SessionPlugins;
use crate::{Opts, classifier, configured_mcp_name, default_sessions_dir};

/// Owned outside-core resources (e.g. MCP subprocesses), closed after a session.
#[async_trait]
pub(crate) trait Resources: Send + Sync {
    async fn close(self: Box<Self>);
}

pub(crate) struct SessionAgent {
    pub agent: Agent,
    pub resources: Option<Box<dyn Resources>>,
}

pub async fn run(
    mut opts: Opts,
    process: &Arc<crate::configuration::plugins::ProcessPlugins>,
) -> Result<()> {
    let daemon = matches!(opts.command, Some(crate::Command::Daemon));
    let listen = opts
        .listen
        .unwrap_or_else(|| "127.0.0.1:7777".parse().unwrap());
    let cwd = opts.server_cwd.clone().unwrap_or(std::env::current_dir()?);
    let cwd = cwd.canonicalize()?;
    let token = match crate::secrets::web_token() {
        Ok(token) => token,
        Err(std::env::VarError::NotPresent) => {
            let path = default_sessions_dir()
                .parent()
                .expect("session directory parent")
                .join("web-token");
            let token = bruh_web::token_from_file(&path)?;
            eprintln!("Web UI access key: {} (keep private)", path.display());
            token
        }
        Err(error) => return Err(error.into()),
    };
    let mut options = bruh_web::Options::new(listen, cwd, default_sessions_dir(), token)?;
    options.allowed_hosts.extend(opts.allow_hosts.clone());
    options.adopt = !opts.no_resume;
    let config = bruh_config::load(&bruh_config::default_path())?;
    if let Some(selection) = &config.selection
        && !opts.provider_explicit
    {
        opts.provider = selection.provider.clone();
        if !opts.model_explicit {
            opts.model = Some(selection.model.clone());
            if !opts.effort_explicit {
                opts.effort = selection.effort.clone();
            }
        }
    }
    let providers = crate::providers(process, &config)?;
    let provider_login = process.providers.interactive_logins(&config, &providers)?;
    let provider = providers
        .get(&opts.provider)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("unknown provider `{}`", opts.provider))?;
    let root = default_sessions_dir()
        .parent()
        .expect("sessions has a parent")
        .to_path_buf();
    let storage = opts.storage;
    let store = tokio::task::spawn_blocking(move || storage.open(&root)).await??;
    // SIGTERM, a closed terminal (SIGHUP), Ctrl-C and SIGQUIT end the server
    // the same way: every session closes, its work gets its grace. A second
    // signal while that runs kills what is left and exits at once.
    let mut signals = crate::lifecycle::Signals::install()?;
    let shutdown = async move {
        signals.recv().await;
        signals.arm_hard_exit();
        crate::lifecycle::watchdog(crate::lifecycle::EXIT_LIMIT);
        // The next daemon continues the turns this one suspends, and reattaches
        // to the supervised commands they started: leave those running
        // (RFC 0035). A crash still kills them through the reaper.
        bruh_core::process::suspend_detached();
    };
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
    let opts_http = opts.http || opts.listen.is_some();
    let socket_path = opts
        .socket
        .clone()
        .unwrap_or_else(bruh_web::socket::default_socket_path);
    let vault_settings = config.secrets.clone();
    let vault_hub = crate::secrets::build_vault_hub(&vault_settings, opts.no_secrets);
    // One set of MCP servers for every conversation, started now and never
    // waited for (docs/specs/mcp.md).
    let log: Notice = Arc::new(|message| {
        eprintln!("{}", crate::render::diagnostic_text(&message));
    });
    let host_mcp = match host_mcp::HostMcp::start(&hub.handle(), options.cwd.clone(), log).await {
        Ok(host) => Arc::new(host),
        Err(error) => {
            hub.close().await;
            loader.close().await;
            return Err(error);
        }
    };
    let provider_config = Arc::new(config);
    let session_plugins = SessionPlugins::new(
        process.clone(),
        provider_config.clone(),
        opts.only.as_deref(),
    );
    let factory = Arc::new(CliFactory {
        provider,
        providers,
        provider_login,
        provider_config,
        session_plugins,
        config: hub.handle(),
        vault_hub,
        vault_settings: Arc::new(std::sync::Mutex::new(vault_settings)),
        opts,
        host_mcp: Some(host_mcp.clone()),
        desktop: Arc::default(),
        embedded: None,
    });
    let result = async {
        // `bruh daemon` serves browsers when asked (`--web`, `--http` or `--listen`).
        let listener = if !daemon || opts_http {
            let listener = tokio::net::TcpListener::bind(options.listen).await?;
            eprintln!(
                "bruh web: http://{} — workspace {}",
                listener.local_addr()?,
                options.cwd.display()
            );
            Some(listener)
        } else {
            None
        };
        // Attached terminals (RFC 0028). The browser server goes on
        // without them when another daemon already owns the socket.
        let socket = match bruh_web::socket::bind(&socket_path) {
            Ok(socket) => {
                eprintln!("bruh daemon: {}", socket_path.display());
                Some(socket)
            }
            Err(error) if !daemon => {
                eprintln!("bruh web: no terminal socket: {error:#}");
                None
            }
            Err(error) => return Err(error),
        };
        let socket_owner = socket.as_ref().and_then(|_| socket_identity(&socket_path));
        let server = bruh_web::Server::new(factory, store, options);
        // Browsers and attached terminals dictate through this one engine;
        // each dictation reads the current `speech` section as it starts.
        let speech = hub.handle();
        let engine = SPEECH
            .get_or_init(|| {
                Arc::new(bruh_speech::Engine::new(Arc::new(move || {
                    crate::configuration::speech(&speech.current().value.speech)
                })))
            })
            .clone();
        server.set_speech(engine);
        let served = server.serve_all(listener, socket, shutdown).await;
        remove_owned_socket(&socket_path, socket_owner);
        served
    }
    .await;
    // Sessions have closed their own; nothing the server started outlives it.
    host_mcp.close().await;
    bruh_core::process::shutdown(bruh_core::process::GRACE).await;
    hub.close().await;
    loader.close().await;
    result
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct SocketOwner(std::fs::File);

#[cfg(target_os = "linux")]
impl SocketOwner {
    fn id(&self) -> Option<(u64, u64)> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = self.0.metadata().ok()?;
        Some((meta.dev(), meta.ino()))
    }
}

#[cfg(target_os = "linux")]
fn socket_identity(path: &std::path::Path) -> Option<SocketOwner> {
    use std::ffi::CString;
    use std::os::fd::{FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::FileTypeExt as _;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // Pin the socket inode with O_PATH while draining so the kernel cannot
    // free and recycle its inode number to a replacement daemon (e.g. on ext4).
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    let pinned = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let meta = pinned.metadata().ok()?;
    if !meta.file_type().is_socket() {
        return None;
    }
    Some(SocketOwner(pinned))
}

#[cfg(target_os = "linux")]
fn remove_owned_socket(path: &std::path::Path, owner: Option<SocketOwner>) {
    use std::os::unix::fs::MetadataExt as _;
    if let Some(owner) = owner
        && let Some(owner_id) = owner.id()
        && let Ok(meta) = std::fs::symlink_metadata(path)
        && (meta.dev(), meta.ino()) == owner_id
    {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SocketOwner {
    dev: u64,
    ino: u64,
    ctime: i64,
    ctime_nsec: i64,
}

#[cfg(all(unix, not(target_os = "linux")))]
impl SocketOwner {
    fn id(&self) -> (u64, u64, i64, i64) {
        (self.dev, self.ino, self.ctime, self.ctime_nsec)
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn socket_identity(path: &std::path::Path) -> Option<SocketOwner> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_socket() {
        return None;
    }
    Some(SocketOwner {
        dev: meta.dev(),
        ino: meta.ino(),
        ctime: meta.ctime(),
        ctime_nsec: meta.ctime_nsec(),
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn remove_owned_socket(path: &std::path::Path, owner: Option<SocketOwner>) {
    if let Some(owner) = owner
        && socket_identity(path) == Some(owner)
    {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(not(unix))]
struct SocketOwner;

#[cfg(not(unix))]
fn socket_identity(_path: &std::path::Path) -> Option<SocketOwner> {
    Some(SocketOwner)
}

#[cfg(not(unix))]
fn remove_owned_socket(path: &std::path::Path, owner: Option<SocketOwner>) {
    if owner.is_some() {
        let _ = std::fs::remove_file(path);
    }
}

/// The web frontend's browser, in a catalog its live pane can find it and
/// every agent's fork of it through (RFC 0026).
#[cfg(test)]
fn register_web_browser(
    opts: &Opts,
    toolbox: &bruh_core::Registry,
) -> Result<Option<bruh_browser::BrowserCatalog>> {
    register_web_browser_with_secrets(opts, toolbox, None, bruh_browser::BrowserCatalog::new())
}

/// The browser, registered in `catalog`: the web's, which may stream, or a
/// terminal's frames-only one.
fn register_web_browser_with_secrets(
    opts: &Opts,
    toolbox: &bruh_core::Registry,
    secrets: Option<&Arc<bruh_secrets::SecretBroker>>,
    catalog: bruh_browser::BrowserCatalog,
) -> Result<Option<bruh_browser::BrowserCatalog>> {
    if let Some(mut browser) = crate::browser(opts)? {
        browser = browser.with_catalog(catalog.clone());
        if let Some(broker) = secrets {
            browser = browser.with_secrets(broker.clone());
        }
        let browser = Arc::new(browser);
        catalog.register(bruh_agents::ROOT, &browser);
        toolbox.register(browser.clone(), browser.definition())?;
        return Ok(Some(catalog));
    }
    Ok(None)
}

/// The daemon's dictation engine: one per process, shared by the web
/// server and every conversation's `speech` tool.
static SPEECH: std::sync::OnceLock<Arc<bruh_speech::Engine>> = std::sync::OnceLock::new();

#[derive(Clone)]
pub(crate) struct CliFactory {
    provider: Arc<dyn Provider>,
    providers: bruh_core::provider::Providers,
    provider_login: Option<Arc<dyn bruh_core::provider::ProviderLogin>>,
    // Provider clients are restart-only, even for sessions created after reload.
    provider_config: Arc<bruh_config::Config>,
    session_plugins: SessionPlugins,
    config: bruh_config::ConfigHandle<bruh_config::Config>,
    vault_hub: Arc<bruh_secrets::VaultHub>,
    vault_settings: Arc<std::sync::Mutex<bruh_config::SecretsSettings>>,
    opts: Opts,
    /// The daemon's MCP servers, mounted by every conversation it builds.
    /// `None` builds each session its own, as an in-process terminal does.
    host_mcp: Option<Arc<host_mcp::HostMcp>>,
    /// The desktop once found: finding it asks the compositor for its whole
    /// tree and runs `grim`, which every new terminal conversation waited on.
    /// Each conversation forks its own look at the same screen. Not finding
    /// one is not remembered, so a desktop that appears later is found.
    desktop: Arc<tokio::sync::Mutex<Option<bruh_desktop::Desktop>>>,
    /// Set for an embedded host (RFC 0037): where its terminal shows a
    /// conversation's construction and runtime diagnostics, as the
    /// in-process terminal shows its own. A daemon logs them to standard
    /// error.
    embedded: Option<Notice>,
}

pub(crate) type Notice = Arc<dyn Fn(String) + Send + Sync>;

pub(crate) struct TerminalSession {
    pub session: SessionAgent,
    pub agents: Option<bruh_agents::Agents>,
    /// The browsers a conversation's viewers can watch: a daemon
    /// conversation's, or an interactive in-process terminal's (frames only);
    /// `None` when nobody can show them.
    pub browsers: Option<bruh_browser::BrowserCatalog>,
    pub secrets: Option<Arc<bruh_secrets::SecretBroker>>,
    pub mcp: bruh_mcp::RuntimeHandle,
    pub computers: Option<Arc<bruh_computers::Catalog>>,
    #[cfg(test)]
    pub tools: bruh_core::Registry,
}

impl CliFactory {
    async fn desktop(&self) -> Option<bruh_desktop::Desktop> {
        let mut found = self.desktop.lock().await;
        if found.is_none() {
            *found = bruh_desktop::Desktop::detect().await;
        }
        found.as_ref().map(bruh_desktop::Desktop::fork)
    }

    fn resume_selection(&self, meta: &bruh_core::session::Meta) -> Result<Self> {
        let mut factory = self.clone();
        factory.provider = self.providers.get(&meta.provider).cloned().ok_or_else(|| {
            anyhow::anyhow!("session needs unavailable provider `{}`", meta.provider)
        })?;
        factory.opts.provider = meta.provider.clone();
        factory.opts.provider_explicit = false;
        factory.opts.model = Some(meta.model.clone());
        factory.opts.model_explicit = false;
        factory.opts.effort = None;
        factory.opts.effort_explicit = false;
        Ok(factory)
    }

    #[cfg(test)]
    pub(crate) fn for_forks(
        provider: Arc<dyn Provider>,
        providers: bruh_core::provider::Providers,
        provider_config: Arc<bruh_config::Config>,
        config: bruh_config::ConfigHandle<bruh_config::Config>,
        opts: Opts,
    ) -> Self {
        let vault_settings = config.current().value.secrets.clone();
        let vault_hub = crate::secrets::build_vault_hub(&vault_settings, opts.no_secrets);
        Self::for_forks_with_vault_hub(
            provider,
            providers,
            provider_config,
            SessionPlugins::default(),
            config,
            opts,
            vault_hub,
            Arc::new(std::sync::Mutex::new(vault_settings)),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_forks_with_vault_hub(
        provider: Arc<dyn Provider>,
        providers: bruh_core::provider::Providers,
        provider_config: Arc<bruh_config::Config>,
        session_plugins: SessionPlugins,
        config: bruh_config::ConfigHandle<bruh_config::Config>,
        opts: Opts,
        vault_hub: Arc<bruh_secrets::VaultHub>,
        vault_settings: Arc<std::sync::Mutex<bruh_config::SecretsSettings>>,
    ) -> Self {
        Self {
            provider,
            providers,
            provider_login: None,
            provider_config,
            session_plugins,
            config,
            vault_hub,
            vault_settings,
            opts,
            host_mcp: None,
            desktop: Arc::default(),
            embedded: None,
        }
    }

    pub(crate) fn with_provider_login(
        mut self,
        login: Option<Arc<dyn bruh_core::provider::ProviderLogin>>,
    ) -> Self {
        self.provider_login = login;
        self
    }

    /// An in-process terminal's fork or switched session. `browsers`: the
    /// frames-only catalog its browser view (Ctrl-N) reads, when it has one.
    pub(crate) async fn terminal_fork(
        &self,
        cwd: PathBuf,
        notice: Notice,
        browsers: Option<bruh_browser::BrowserCatalog>,
    ) -> Result<TerminalSession> {
        self.build_session(cwd, Some(notice), true, browsers).await
    }

    /// A web conversation: its root, the agents it can create, and the
    /// catalog of their browsers. A fork skips optional readiness waits.
    async fn web_session(&self, cwd: PathBuf, fork: bool) -> Result<bruh_web::SessionAgent> {
        let built = self.build_scoped(cwd, None, fork).await?;
        let mcp = self.mcp_servers(built.mcp.clone());
        Ok(bruh_web::SessionAgent {
            mcp: Some(mcp),
            agent: built.session.agent,
            resources: built
                .session
                .resources
                .map(|r| Box::new(WebResources(r)) as Box<dyn bruh_web::Resources>),
            agents: built.agents,
            browsers: built.browsers,
            secrets: built.secrets,
            computers: crate::computers::Execution::of(built.computers),
        })
    }

    /// The factory an attached terminal's options describe (RFC 0028): the
    /// command line's selection and construction flags, over the daemon's.
    fn for_native(
        &self,
        options: &bruh_web::proto::bruh::web::v1::ConversationOptions,
    ) -> Result<Self> {
        let mut factory = self.clone();
        let opts = &mut factory.opts;
        if let Some(provider) = options.provider.as_option()
            && !provider.r#type.is_empty()
            && !provider.name.is_empty()
        {
            let id = bruh_core::provider::ProviderId::new(
                provider.r#type.clone(),
                provider.name.clone(),
            );
            factory.provider = self
                .providers
                .get(&id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("unknown provider `{id}`"))?;
            opts.provider = id;
            opts.provider_explicit = true;
            // A named provider starts from its own defaults.
            opts.model = None;
            opts.model_explicit = false;
            opts.effort = None;
            opts.effort_explicit = false;
        }
        if !options.model.is_empty() {
            opts.model = Some(options.model.clone());
            opts.model_explicit = true;
        }
        if !options.effort.is_empty() {
            opts.effort = Some(options.effort.clone());
            opts.effort_explicit = true;
        }
        opts.no_context_files = options.no_context_files;
        opts.no_skills = options.no_skills;
        opts.project_skills = options.project_skills;
        opts.no_browser = options.no_browser;
        opts.no_desktop = options.no_desktop;
        if !options.browser_profile.is_empty() {
            opts.browser_profile = Some(PathBuf::from(&options.browser_profile));
        }
        Ok(factory)
    }

    /// A conversation for an attached terminal: built as a terminal session
    /// is, or as the browser's when its profile says so.
    async fn native_session(
        &self,
        cwd: PathBuf,
        profile: Option<bruh_web::proto::bruh::web::v1::ConversationProfile>,
    ) -> Result<bruh_web::SessionAgent> {
        if profile == Some(bruh_web::proto::bruh::web::v1::ConversationProfile::Browser) {
            return self.web_session(cwd, false).await;
        }
        // No terminal is attached while it is built; its diagnostics go to
        // the daemon's log, or to the terminal an embedded host belongs to.
        let notice: Notice = self.embedded.clone().unwrap_or_else(|| {
            Arc::new(|message| {
                eprintln!("{}", crate::render::diagnostic_text(&message));
            })
        });
        // The daemon hosts it, so the web UI can watch it like any other of
        // its conversations: its browser goes in the live pane's catalog. An
        // embedded host's terminal is its only viewer, and it only takes
        // frames, as the in-process terminal's does.
        let catalog = if self.embedded.is_some() {
            bruh_browser::BrowserCatalog::frames_only()
        } else {
            bruh_browser::BrowserCatalog::new()
        };
        let built = self
            .build_session(cwd, Some(notice), false, Some(catalog))
            .await?;
        let mcp = self.mcp_servers(built.mcp.clone());
        Ok(bruh_web::SessionAgent {
            mcp: Some(mcp),
            agent: built.session.agent,
            resources: built
                .session
                .resources
                .map(|r| Box::new(WebResources(r)) as Box<dyn bruh_web::Resources>),
            agents: built.agents,
            browsers: built.browsers,
            secrets: built.secrets,
            computers: crate::computers::Execution::of(built.computers),
        })
    }

    /// A conversation's MCP servers as attached terminals see them: the
    /// in-process Ctrl-M projection, kept current, and its actions.
    fn mcp_servers(&self, runtime: bruh_mcp::RuntimeHandle) -> Arc<dyn bruh_web::McpServers> {
        let path = bruh_config::default_path();
        let config = self.config.clone();
        let project = {
            let path = path.clone();
            let config = config.clone();
            move |snapshot: &bruh_mcp::RuntimeSnapshot| -> Arc<[pb::McpServer]> {
                let current = config.current();
                crate::mcp_runtime_view(snapshot, &current.value, &path)
                    .iter()
                    .map(|entry| {
                        let mut server = mcp_server_to_proto(entry);
                        server.config = current
                            .value
                            .mcp
                            .servers
                            .get(&entry.id)
                            .map(mcp_config_to_proto)
                            .into();
                        server
                    })
                    .collect::<Vec<_>>()
                    .into()
            }
        };
        // Options that reconnect nothing change the configuration but not
        // the runtime, so both wake the projection.
        let mut changes = runtime.subscribe();
        let mut edits = config.subscribe();
        let initial = project(&changes.borrow_and_update());
        let initial_settings = mcp_settings_to_proto(&edits.borrow_and_update().value);
        let (tx, servers) = tokio::sync::watch::channel(initial);
        let (settings_tx, settings) = tokio::sync::watch::channel(initial_settings);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = changes.changed() => if changed.is_err() { return },
                    changed = edits.changed() => {
                        if changed.is_err() { return }
                        let next = mcp_settings_to_proto(&edits.borrow_and_update().value);
                        settings_tx.send_if_modified(|shown| {
                            let modified = *shown != next;
                            *shown = next;
                            modified
                        });
                    }
                    () = tx.closed() => return,
                }
                let snapshot = changes.borrow_and_update().clone();
                let next = project(&snapshot);
                tx.send_if_modified(|shown| {
                    let modified = **shown != *next;
                    *shown = next;
                    modified
                });
            }
        });
        Arc::new(DaemonMcp {
            servers,
            settings,
            control: crate::McpManagement { runtime, path },
        })
    }

    /// A terminal's session when `terminal_notice` is given, else a browser
    /// conversation's. Only the browser's is watchable.
    async fn build_scoped(
        &self,
        cwd: PathBuf,
        terminal_notice: Option<Notice>,
        fork: bool,
    ) -> Result<TerminalSession> {
        // An embedded host's only viewer is its terminal, which takes frames.
        let browsers = terminal_notice.is_none().then(|| {
            if self.embedded.is_some() {
                bruh_browser::BrowserCatalog::frames_only()
            } else {
                bruh_browser::BrowserCatalog::new()
            }
        });
        self.build_session(cwd, terminal_notice, fork, browsers)
            .await
    }

    /// `browsers`: the catalog a viewer finds the browser in (RFC 0026). A
    /// streaming one for every conversation the daemon hosts, whichever
    /// profile built it, since the web UI may watch it; a frames-only one for
    /// an interactive in-process terminal's, whose own view only takes
    /// frames; none for a browser nobody can show.
    async fn build_session(
        &self,
        cwd: PathBuf,
        terminal_notice: Option<Notice>,
        fork: bool,
        browsers: Option<bruh_browser::BrowserCatalog>,
    ) -> Result<TerminalSession> {
        // A frontend can open an unauthenticated account solely to sign in.
        // Other unready providers still fail before constructing resources.
        if !self
            .provider_login
            .as_ref()
            .is_some_and(|login| login.supports(&self.provider.id()))
        {
            self.provider.ready()?;
        }
        let terminal = terminal_notice.is_some();
        // An embedded host shares its terminal's screen: every conversation
        // it builds reports there, a browser-made journal's too.
        let notice: Notice = terminal_notice
            .or_else(|| self.embedded.clone())
            .unwrap_or_else(|| {
                Arc::new(|message| {
                    eprintln!("{}", crate::render::diagnostic_text(&message));
                })
            });
        let opts = &self.opts;
        let initial = self.config.current();
        {
            let mut guard = self.vault_settings.lock().unwrap();
            if *guard != initial.value.secrets {
                crate::secrets::reconcile_vault_hub(
                    &self.vault_hub,
                    &guard,
                    &initial.value.secrets,
                    opts.no_secrets,
                );
                *guard = initial.value.secrets.clone();
            }
        }
        let secrets = (!opts.no_secrets
            && initial.value.secrets.enabled
            && !self.vault_hub.is_empty())
        .then(|| {
            Arc::new(bruh_secrets::SecretBroker::with_default_ttl(
                self.vault_hub.clone(),
                std::time::Duration::from_secs(initial.value.secrets.default_ttl_secs),
            ))
        });

        let mut config = (*initial.value).clone();
        config.mcp = session_mcp(&config, &cwd)?;
        let context = if opts.no_context_files || terminal {
            bruh_core::context::ContextFiles::default()
        } else {
            let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
            bruh_core::context::ContextFiles::load(&cwd, home.as_deref().map(std::path::Path::new))?
        };
        // Every construction owns a fresh catalog and session-bound executors.
        // A Registry clone from the source would also share its task controls.
        let bash = if terminal {
            crate::elevation().map_or_else(tools::Bash::default, tools::Bash::with_elevation)
        } else {
            tools::Bash::default()
        };
        let toolbox =
            crate::secrets::builtin_registry(bash.with_lazy_user_path(), secrets.as_ref());
        if bruh_core::mock::active() {
            bruh_core::mock::register_tools(&toolbox)?;
        }
        let browsers = match browsers {
            Some(catalog) => {
                register_web_browser_with_secrets(opts, &toolbox, secrets.as_ref(), catalog)?
            }
            None => {
                if let Some(mut browser) = crate::browser(opts)? {
                    if let Some(broker) = &secrets {
                        browser = browser.with_secrets(broker.clone());
                    }
                    let browser = Arc::new(browser);
                    toolbox.register(browser.clone(), browser.definition())?;
                }
                None
            }
        };
        if !opts.no_phone {
            crate::secrets::register_phone(&toolbox, secrets.as_ref())?;
        }
        if terminal
            && !opts.no_desktop
            && let Some(desktop) = self.desktop().await
        {
            let desktop = Arc::new(desktop);
            toolbox.register(desktop.clone(), desktop.definition())?;
        }
        // Every daemon conversation, terminal or web, manages computers.
        let routed = bruh_core::Registry::new();
        let catalog = bruh_computers::Catalog::new(&toolbox, &routed, cwd.clone(), true)?;
        let compute = Arc::new(crate::computers::ComputeTool {
            catalog: catalog.clone(),
            path: bruh_config::default_path(),
            mounts: Default::default(),
            ports: Default::default(),
        });
        compute.register(&routed)?;
        let toolbox = routed;
        if !terminal {
            // Registered after the catalog: the web UI's widgets live on the
            // controller, never on an attached computer.
            let widgets = Arc::new(
                bruh_web::Widgets::new(
                    default_sessions_dir()
                        .parent()
                        .expect("session directory parent")
                        .join("web-widgets"),
                )
                .with_preview_origin(format!(
                    "http://{}",
                    opts.listen
                        .unwrap_or_else(|| "127.0.0.1:7777".parse().expect("default web address"))
                )),
            );
            toolbox.register(widgets.clone(), widgets.definition())?;
        }
        let mut component_config = (*initial.value).clone();
        component_config.providers = self.provider_config.providers.clone();
        let mut components = crate::configuration::Components::new(component_config).await?;
        toolbox.set_exposure_policy(components.tool_exposure.clone());
        let mut script =
            bruh_script::TypeScriptTool::with_managed_limits(components.script_limits.clone());
        if let Some(broker) = &secrets {
            let b = broker.clone();
            script =
                script.with_secret_guard(Arc::new(move |s: &str| b.contains_active_handle_str(s)));
        }
        let script = Arc::new(script);
        toolbox.register(script.clone(), script.definition())?;
        if let Some(engine) = SPEECH.get() {
            let speech = Arc::new(crate::speech_tool::SpeechTool::new(engine.clone()));
            // Reached from script (`speech.status()`), not a provider tool.
            toolbox
                .register(speech.clone(), speech.definition())?
                .set_exposure(bruh_core::tool::Exposure::Nested)?;
        }
        let runtime_tools = toolbox.clone();
        // Built before the root, whose own `agents` tool they provide. The
        // skills catalog is handed over once discovered below.
        let skills_catalog = Arc::new(std::sync::OnceLock::new());
        let machines = "Machine tools run on this agent's attached computer: local until you call await compute.attach({computer}) inside script, then everything runs there, never locally, until compute.detach({}). compute.list({}) shows computers, capabilities and working directories. Local startup instructions and skills describe the controller, not necessarily the selected remote project. Read remote project instructions explicitly. Never reinterpret a path from one computer as a path on another.";
        let system = if terminal {
            format!("{SYSTEM_PROMPT}\n\n{machines}")
        } else {
            format!(
                "{SYSTEM_PROMPT}\n\n{machines}\n\n{}\n\n{}\n\n{}",
                bruh_web::CHART_INSTRUCTIONS,
                bruh_web::WIDGET_INSTRUCTIONS,
                bruh_web::PANEL_INSTRUCTIONS
            )
        };
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        let session_agents = crate::agents::agents(
            crate::agents::Factory {
                providers: self.providers.clone(),
                session_plugins: self.session_plugins.clone(),
                system: system.clone(),
                retry: components.retry.clone(),
                compactor: components.compactor.clone(),
                context: (!opts.no_context_files).then_some(home),
                skills: skills_catalog.clone(),
                computers: Some(catalog.clone()),
                scratch_home: default_sessions_dir()
                    .parent()
                    .map(std::path::Path::to_path_buf),
            },
            &toolbox,
            components.agent_limits.clone(),
        );
        let elicitation_router = match &self.host_mcp {
            Some(host) => host.elicitation(),
            None => Arc::new(bruh_mcp::ElicitationRouter::new(secrets.clone())),
        };
        if let Some(broker) = &secrets {
            session_agents
                .add_agent_tools(Arc::new(bruh_secrets::SecretTools::new(broker.clone())));
            let elicitation = match &self.host_mcp {
                Some(_) => bruh_mcp::ElicitationTools::for_conversation(
                    elicitation_router.clone(),
                    Some(broker.clone()),
                ),
                None => bruh_mcp::ElicitationTools::new(elicitation_router.clone()),
            };
            session_agents.add_agent_tools(Arc::new(elicitation));
        }
        session_agents.register_tools(&toolbox, bruh_agents::ROOT)?;
        let mut agent = Agent::new(self.provider.clone(), toolbox, ToolCtx { cwd: cwd.clone() })
            .with_automatic_names(crate::automatic_names::enabled())
            .with_managed_retry(components.retry.clone())?
            .with_system(system)
            .with_tool_guidance()
            .with_context_files(&context)
            .with_plugin("compaction", |host| {
                host.managed_compactor(components.compactor.clone())
            })?;
        if terminal && !opts.no_context_files {
            let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
            agent = agent.with_context_discovery(home.map(PathBuf::from))?;
        }
        if let Some(url) = &opts.classifier_model_url {
            agent = agent.with_plugin("classifier", |host| {
                host.tool_gate(classifier::ChatClassifier::new(
                    url,
                    opts.classifier_model.clone(),
                )?);
                Ok(())
            })?;
        }
        if !opts.no_skills {
            let mut skills = bruh_skills::Config::new(cwd.clone());
            skills.project = opts.project_skills;
            skills.extra_roots = opts.skills_dirs.clone();
            let catalog = bruh_skills::Catalog::discover(&skills);
            for diagnostic in &catalog.diagnostics {
                notice(format!("skills: {diagnostic}"));
            }
            let _ = skills_catalog.set(catalog);
        }
        agent = self.session_plugins.install(
            agent,
            &self.providers,
            true,
            true,
            skills_catalog.get(),
            Some(catalog.local_tool_router(bruh_agents::ROOT, None)),
        )?;
        if let Some(only) = &opts.only {
            let keep: Vec<String> = only
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            if keep.is_empty() {
                bail!("--only needs at least one tool name");
            }
            let unknown: Vec<_> = runtime_tools
                .retain(&keep)
                .into_iter()
                .filter(|name| !configured_mcp_name(&config, name))
                .collect();
            if !unknown.is_empty() {
                bail!("--only names no such tool: {}", unknown.join(", "));
            }
        }
        if !fork && let Some(model) = &opts.model {
            agent.switch_model(model)?;
        }
        if !fork && let Some(effort) = &opts.effort {
            agent.set_startup_effort(effort.clone(), opts.effort_explicit)?;
        }
        let mcp_source = match &self.host_mcp {
            Some(host) => {
                // The daemon reconciles `mcp` once for every conversation.
                components.runtime.project("mcp", |_| (), |()| ())?;
                McpSource::Host(host.clone())
            }
            None => {
                let mcp_notice = notice.clone();
                let connector =
                    Arc::new(
                        bruh_mcp::HttpConnector::new(
                            bruh_mcp::HttpConnector::default_auth_directory(),
                        )?
                        .with_diagnostics(move |message| mcp_notice(message))
                        .with_elicitation(elicitation_router.clone()),
                    );
                let session_cwd = cwd.clone();
                let section = components.runtime.try_reconciled(
                    "mcp",
                    move |config| session_mcp(config, &session_cwd),
                    bruh_config::runtime::Retirement::Revoke,
                )?;
                McpSource::Own(connector, section)
            }
        };
        let computer_section = components.computer_providers.clone();
        let config_notice = notice.clone();
        let diagnostics = crate::configuration::diagnostics(&components.runtime, move |message| {
            config_notice(message);
        });
        components.runtime.attach(self.config.clone())?;
        components.runtime.settle(&self.config).await?;
        let secrets_reconciler = crate::secrets::spawn_config_reconciler(
            self.vault_hub.clone(),
            self.vault_settings.clone(),
            secrets.clone(),
            components.secrets,
            opts.no_secrets,
        );
        #[cfg(test)]
        let test_tools = runtime_tools.clone();
        let (mcp, mcp_runtime) = match mcp_source {
            // Never waits: tools arrive as the daemon's servers come up.
            McpSource::Host(host) => (
                SessionMcp::Mounted(host.mount(&runtime_tools, secrets.clone())),
                host.runtime(),
            ),
            McpSource::Own(connector, section) => {
                let mcp = bruh_mcp::Reconciler::start_section_with_elicitation(
                    section,
                    runtime_tools,
                    connector,
                    components.mcp_exposure.clone(),
                    secrets.clone(),
                    elicitation_router,
                )
                .await;
                // An attached terminal is interactive: like the in-process one it
                // starts at once and its MCP tools arrive as their servers come up.
                if !fork && !terminal {
                    mcp.settle().await;
                }
                let mcp_runtime = mcp.runtime();
                for server in mcp_runtime.current().servers.iter() {
                    if !matches!(
                        server.state,
                        bruh_mcp::ApplyState::Ready { .. } | bruh_mcp::ApplyState::Disabled
                    ) {
                        notice(format!("MCP {}: {:?}", server.id, server.state));
                    }
                }
                (SessionMcp::Own(mcp), mcp_runtime)
            }
        };
        // A browser's model picker queues a selection the agent applies itself.
        agent.set_providers(self.providers.clone());
        let script_host =
            bruh_script::HarnessHost::new(self.providers.clone(), agent.inbox(), None);
        agent = agent.with_execution_host(Arc::new(script_host));
        let computer_runtime =
            crate::computers::Runtime::start_section(catalog.clone(), computer_section);
        Ok(TerminalSession {
            session: SessionAgent {
                agent,
                resources: Some(Box::new(SessionResources {
                    mcp,
                    components: components.runtime,
                    diagnostics: Diagnostics(diagnostics),
                    secrets_reconciler: Diagnostics(secrets_reconciler),
                    computer_runtime: Some(computer_runtime),
                    compute: Some(compute),
                    notice,
                })),
            },
            agents: Some(session_agents),
            browsers,
            secrets,
            mcp: mcp_runtime,
            computers: Some(catalog),
            #[cfg(test)]
            tools: test_tools,
        })
    }
}

use bruh_web::proto::bruh::web::v1 as pb;

struct DaemonMcp {
    servers: tokio::sync::watch::Receiver<Arc<[pb::McpServer]>>,
    settings: tokio::sync::watch::Receiver<pb::McpSettings>,
    control: crate::McpManagement,
}

impl bruh_web::McpServers for DaemonMcp {
    fn subscribe(&self) -> tokio::sync::watch::Receiver<Arc<[pb::McpServer]>> {
        self.servers.clone()
    }

    fn action(
        &self,
        id: String,
        generation: u64,
        action: pb::McpAction,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> {
        use bruh_tui::McpControl;
        let action = match action {
            pb::McpAction::MCP_ACTION_AUTHENTICATE => bruh_tui::McpAction::Authenticate,
            pb::McpAction::MCP_ACTION_RECONNECT => bruh_tui::McpAction::Reconnect,
            pb::McpAction::MCP_ACTION_CANCEL_AUTHORIZATION => {
                bruh_tui::McpAction::CancelAuthorization
            }
            pb::McpAction::MCP_ACTION_ENABLE => bruh_tui::McpAction::Enable,
            pb::McpAction::MCP_ACTION_DISABLE => bruh_tui::McpAction::Disable,
            pb::McpAction::MCP_ACTION_UNSPECIFIED => {
                return Box::pin(async { bail!("unknown MCP action") });
            }
        };
        self.control.action(id, generation, action)
    }

    fn settings(&self) -> Option<tokio::sync::watch::Receiver<pb::McpSettings>> {
        Some(self.settings.clone())
    }

    fn save(
        &self,
        id: String,
        generation: Option<u64>,
        config: Option<pb::McpServerConfig>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> {
        let runtime = self.control.runtime.clone();
        let path = self.control.path.clone();
        Box::pin(async move {
            if let Some(generation) = generation {
                let snapshot = runtime.current();
                if !snapshot
                    .servers
                    .iter()
                    .any(|s| s.id == id && s.generation == generation)
                {
                    bail!("MCP server `{id}` changed since it was shown; look again");
                }
            }
            tokio::task::spawn_blocking(move || {
                let base = path.parent().map(std::path::Path::to_path_buf);
                bruh_config::update_mcp_server(&path, &id, |current| {
                    match (generation, current) {
                        (None, Some(_)) => bail!("an MCP server named `{id}` already exists"),
                        (Some(_), None) => bail!("MCP server `{id}` is no longer configured"),
                        _ => {}
                    }
                    config
                        .map(|config| mcp_config_from_proto(config, current, base.as_deref()))
                        .transpose()
                })
            })
            .await?
        })
    }

    fn save_settings(
        &self,
        settings: pb::McpSettings,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> {
        let path = self.control.path.clone();
        Box::pin(async move {
            let max_output_bytes = usize::try_from(settings.max_output_bytes)?;
            let ttl = catalog_ttl_from_proto(settings.catalog_ttl.as_option())
                .unwrap_or(bruh_config::DEFAULT_MCP_CATALOG_TTL);
            tokio::task::spawn_blocking(move || {
                bruh_config::save_mcp_settings(
                    &path,
                    max_output_bytes,
                    ttl,
                    settings.tools_mcp_only,
                )
            })
            .await?
        })
    }
}

fn catalog_ttl_to_proto(ttl: bruh_config::CatalogTtl) -> pb::McpCatalogTtl {
    match ttl {
        bruh_config::CatalogTtl::Seconds(seconds) => pb::McpCatalogTtl {
            seconds,
            ..Default::default()
        },
        bruh_config::CatalogTtl::Never => pb::McpCatalogTtl {
            never: true,
            ..Default::default()
        },
    }
}

fn catalog_ttl_from_proto(ttl: Option<&pb::McpCatalogTtl>) -> Option<bruh_config::CatalogTtl> {
    ttl.map(|ttl| {
        if ttl.never {
            bruh_config::CatalogTtl::Never
        } else {
            bruh_config::CatalogTtl::Seconds(ttl.seconds)
        }
    })
}

fn mcp_settings_to_proto(config: &bruh_config::Config) -> pb::McpSettings {
    pb::McpSettings {
        max_output_bytes: config.mcp.max_output_bytes as u64,
        catalog_ttl: Some(catalog_ttl_to_proto(config.mcp.catalog_ttl_seconds)).into(),
        tools_mcp_only: config.featureflags.tools_mcp_only,
        ..Default::default()
    }
}

/// Names only: header and environment values often hold credentials.
fn names(values: &std::collections::BTreeMap<String, String>) -> Vec<pb::McpVariable> {
    values
        .keys()
        .map(|name| pb::McpVariable {
            name: name.clone(),
            ..Default::default()
        })
        .collect()
}

fn mcp_config_to_proto(server: &bruh_config::McpServer) -> pb::McpServerConfig {
    use bruh_web::proto::bruh::web::v1::__buffa::oneof::mcp_server_config::Transport;
    let transport = match (&server.stdio, &server.http) {
        (Some(stdio), _) => Some(Transport::from(pb::McpStdioConfig {
            command: stdio.command.clone(),
            args: stdio.args.clone(),
            cwd: stdio.cwd.as_ref().map(|cwd| cwd.display().to_string()),
            env: names(&stdio.env),
            ..Default::default()
        })),
        (None, Some(http)) => Some(Transport::from(pb::McpHttpConfig {
            url: http.url.clone(),
            headers: names(&http.headers),
            transport: match http.transport {
                bruh_config::HttpMcpTransport::Auto => {
                    pb::McpHttpTransport::MCP_HTTP_TRANSPORT_UNSPECIFIED
                }
                bruh_config::HttpMcpTransport::StreamableHttp => {
                    pb::McpHttpTransport::MCP_HTTP_TRANSPORT_STREAMABLE_HTTP
                }
                bruh_config::HttpMcpTransport::Sse => pb::McpHttpTransport::MCP_HTTP_TRANSPORT_SSE,
            }
            .into(),
            allow_insecure_http: http.allow_insecure_http,
            ..Default::default()
        })),
        (None, None) => None,
    };
    pb::McpServerConfig {
        enabled: server.enabled,
        catalog_ttl: server.catalog_ttl_seconds.map(catalog_ttl_to_proto).into(),
        transport,
        ..Default::default()
    }
}

/// Values a client sent, with any it left out taken from `current` by name.
fn merge_values(
    sent: Vec<pb::McpVariable>,
    current: Option<&std::collections::BTreeMap<String, String>>,
    what: &str,
) -> Result<std::collections::BTreeMap<String, String>> {
    let mut values = std::collections::BTreeMap::new();
    for variable in sent {
        let value = match variable.value {
            Some(value) => value,
            None => current
                .and_then(|current| current.get(&variable.name))
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("set a value for {what} `{}`", variable.name))?,
        };
        if values.insert(variable.name.clone(), value).is_some() {
            bail!("{what} `{}` is given twice", variable.name);
        }
    }
    Ok(values)
}

/// The configuration a client sent, as the file should hold it. A relative
/// `cwd` sent back as the host resolved it stays relative.
fn mcp_config_from_proto(
    config: pb::McpServerConfig,
    current: Option<&bruh_config::McpServer>,
    base: Option<&std::path::Path>,
) -> Result<bruh_config::McpServer> {
    use bruh_web::proto::bruh::web::v1::__buffa::oneof::mcp_server_config::Transport;
    let catalog_ttl_seconds = catalog_ttl_from_proto(config.catalog_ttl.as_option());
    let (stdio, http) = match config.transport {
        Some(Transport::Stdio(stdio)) => {
            let old = current.and_then(|c| c.stdio.as_ref());
            let cwd = stdio.cwd.filter(|cwd| !cwd.is_empty()).map(|sent| {
                let sent = std::path::PathBuf::from(sent);
                match (old.and_then(|o| o.cwd.as_ref()), base) {
                    (Some(raw), Some(base)) if raw.is_relative() && base.join(raw) == sent => {
                        raw.clone()
                    }
                    _ => sent,
                }
            });
            let stdio = bruh_config::StdioMcpServer {
                command: stdio.command,
                args: stdio.args,
                cwd,
                env: merge_values(stdio.env, old.map(|o| &o.env), "environment variable")?,
            };
            (Some(stdio), None)
        }
        Some(Transport::Http(http)) => {
            let old = current.and_then(|c| c.http.as_ref());
            let http = bruh_config::HttpMcpServer {
                url: http.url,
                headers: merge_values(http.headers, old.map(|o| &o.headers), "header")?,
                transport: match http.transport.as_known() {
                    Some(pb::McpHttpTransport::MCP_HTTP_TRANSPORT_STREAMABLE_HTTP) => {
                        bruh_config::HttpMcpTransport::StreamableHttp
                    }
                    Some(pb::McpHttpTransport::MCP_HTTP_TRANSPORT_SSE) => {
                        bruh_config::HttpMcpTransport::Sse
                    }
                    _ => bruh_config::HttpMcpTransport::Auto,
                },
                allow_insecure_http: http.allow_insecure_http,
            };
            (None, Some(http))
        }
        None => bail!("an MCP server needs stdio or http"),
    };
    Ok(bruh_config::McpServer {
        enabled: config.enabled,
        catalog_ttl_seconds,
        stdio,
        http,
    })
}

fn mcp_server_to_proto(entry: &bruh_tui::McpRuntimeEntry) -> pb::McpServer {
    use bruh_tui::McpRuntimeState as S;
    let (state, detail) = match &entry.state {
        S::Applying => (pb::McpServerState::MCP_SERVER_STATE_APPLYING, String::new()),
        S::Ready => (pb::McpServerState::MCP_SERVER_STATE_READY, String::new()),
        S::Degraded(why) => (pb::McpServerState::MCP_SERVER_STATE_DEGRADED, why.clone()),
        S::AuthorizationRequired(why) => (
            pb::McpServerState::MCP_SERVER_STATE_AUTHORIZATION_REQUIRED,
            why.clone(),
        ),
        S::Authorizing(url) => (
            pb::McpServerState::MCP_SERVER_STATE_AUTHORIZING,
            url.clone().unwrap_or_default(),
        ),
        S::Disabled => (pb::McpServerState::MCP_SERVER_STATE_DISABLED, String::new()),
    };
    pb::McpServer {
        id: entry.id.clone(),
        generation: entry.generation,
        tools: u32::try_from(entry.tools).unwrap_or(u32::MAX),
        catalog: entry
            .catalog
            .iter()
            .map(|tool| pb::McpTool {
                name: tool.name.clone(),
                description: tool.description.clone(),
                input_schema: tool.input_schema.clone(),
                output_schema: tool.output_schema.clone(),
                ..Default::default()
            })
            .collect(),
        authenticated: entry.authenticated,
        state: state.into(),
        detail,
        transport: entry.transport.clone(),
        endpoint: entry.endpoint.clone(),
        config_location: entry.config_location.clone(),
        ..Default::default()
    }
}

fn session_mcp(config: &bruh_config::Config, cwd: &std::path::Path) -> Result<bruh_config::Mcp> {
    let mut config = config.clone();
    // Unspecified MCP cwd follows this session, not the daemon's cwd.
    for server in config.mcp.servers.values_mut() {
        if let Some(stdio) = &mut server.stdio {
            stdio.cwd.get_or_insert_with(|| cwd.to_path_buf());
        }
    }
    Ok(bruh_config::validate(config, &bruh_config::ConfigOrigin::rooted(cwd))?.mcp)
}

enum McpSource {
    Host(Arc<host_mcp::HostMcp>),
    Own(
        Arc<bruh_mcp::HttpConnector>,
        bruh_config::runtime::Section<bruh_config::Mcp>,
    ),
}

/// A session's MCP servers: its own, or the daemon's mounted into its registry.
enum SessionMcp {
    Own(bruh_mcp::Reconciler),
    /// `None` when the daemon's servers had already closed.
    Mounted(Option<bruh_mcp::Mount>),
}

impl SessionMcp {
    async fn close(self) {
        match self {
            SessionMcp::Own(reconciler) => reconciler.close().await,
            SessionMcp::Mounted(mount) => drop(mount),
        }
    }
}

struct SessionResources {
    mcp: SessionMcp,
    components: bruh_config::runtime::Runtime<bruh_config::Config>,
    diagnostics: Diagnostics,
    secrets_reconciler: Diagnostics,
    computer_runtime: Option<crate::computers::Runtime>,
    compute: Option<Arc<crate::computers::ComputeTool>>,
    notice: Notice,
}

/// Runtime diagnostics carry no work authority, but must not detach when a
/// partially constructed or forcibly closed session drops its resources.
struct Diagnostics(tokio::task::JoinHandle<()>);
impl Drop for Diagnostics {
    fn drop(&mut self) {
        self.0.abort();
    }
}
impl Diagnostics {
    async fn join(mut self) {
        let _ = (&mut self.0).await;
    }
}

#[async_trait]
impl Resources for SessionResources {
    async fn close(self: Box<Self>) {
        if let Some(compute) = self.compute {
            compute.ports.close().await;
            for error in compute.mounts.close().await {
                (self.notice)(format!("compute mount cleanup: {error}"));
            }
        }
        if let Some(runtime) = self.computer_runtime {
            runtime.close().await;
        }
        self.mcp.close().await;
        self.components.close().await;
        self.secrets_reconciler.join().await;
        self.diagnostics.join().await;
    }
}

#[async_trait]
impl bruh_web::Factory for CliFactory {
    async fn create(&self, cwd: PathBuf) -> Result<bruh_web::SessionAgent> {
        self.web_session(cwd, false).await
    }
    async fn create_for_fork(&self, cwd: PathBuf) -> Result<bruh_web::SessionAgent> {
        self.web_session(cwd, true).await
    }
    async fn create_for_resume(
        &self,
        cwd: PathBuf,
        meta: &bruh_core::session::Meta,
        fork: bool,
    ) -> Result<bruh_web::SessionAgent> {
        let factory = self.resume_selection(meta)?;
        let mut built = factory.build_scoped(cwd, None, fork).await?;
        if fork {
            // Fork construction skips startup selection and catalog waits. This
            // saved model transition is local and the fresh agent is still idle.
            built.session.agent.switch_model(meta.model.clone())?;
        }
        let mcp = self.mcp_servers(built.mcp.clone());
        Ok(bruh_web::SessionAgent {
            mcp: Some(mcp),
            agent: built.session.agent,
            resources: built
                .session
                .resources
                .map(|resources| Box::new(WebResources(resources)) as Box<dyn bruh_web::Resources>),
            agents: built.agents,
            browsers: built.browsers,
            secrets: built.secrets,
            computers: crate::computers::Execution::of(built.computers),
        })
    }
    async fn create_native(
        &self,
        cwd: PathBuf,
        options: &bruh_web::proto::bruh::web::v1::ConversationOptions,
    ) -> Result<bruh_web::SessionAgent> {
        self.for_native(options)?
            .native_session(cwd, options.profile.as_known())
            .await
    }
    async fn create_native_for_resume(
        &self,
        cwd: PathBuf,
        meta: &bruh_core::session::Meta,
        options: &bruh_web::proto::bruh::web::v1::ConversationOptions,
    ) -> Result<bruh_web::SessionAgent> {
        self.for_native(options)?
            .resume_selection(meta)?
            .native_session(cwd, options.profile.as_known())
            .await
    }
    fn mcp(&self) -> Option<Arc<dyn bruh_web::McpServers>> {
        let host = self.host_mcp.as_ref()?;
        Some(self.mcp_servers(host.runtime()))
    }
    fn execution_host(
        &self,
        inbox: bruh_core::inbox::Inbox,
        store: Arc<dyn bruh_core::session_store::SessionStore>,
        messenger: Option<Arc<dyn bruh_core::messaging::SessionMessenger>>,
        switcher: Option<Arc<dyn bruh_core::switching::SessionSwitcher>>,
    ) -> Option<Arc<dyn bruh_core::execution::Host>> {
        let mut host = bruh_script::HarnessHost::new(self.providers.clone(), inbox, Some(store));
        if let Some(messenger) = messenger {
            host = host.with_messenger(messenger);
        }
        if let Some(switcher) = switcher {
            host = host.with_switcher(switcher);
        }
        Some(Arc::new(host))
    }
    fn provider(&self, id: Option<&bruh_core::provider::ProviderId>) -> Result<Arc<dyn Provider>> {
        let default = self.provider.id();
        let id = id.unwrap_or(&default);
        self.providers
            .get(id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Unknown provider `{id}`"))
    }
    fn provider_login(&self) -> Option<Arc<dyn bruh_core::provider::ProviderLogin>> {
        self.provider_login.clone()
    }

    fn providers(&self) -> Vec<bruh_web::ProviderChoice> {
        self.providers
            .names()
            .into_iter()
            .map(|id| bruh_web::ProviderChoice {
                id: id.clone(),
                available: self.providers.get(id).unwrap().ready().is_ok(),
            })
            .collect()
    }
}
struct WebResources(Box<dyn Resources>);
#[async_trait]
impl bruh_web::Resources for WebResources {
    async fn close(self: Box<Self>) {
        self.0.close().await;
    }
}

pub(crate) mod embedded;
mod host_mcp;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod mcp_config_tests {
    use super::*;
    use bruh_web::proto::bruh::web::v1::__buffa::oneof::mcp_server_config::Transport;

    fn configured() -> bruh_config::McpServer {
        bruh_config::McpServer {
            enabled: true,
            catalog_ttl_seconds: Some(bruh_config::CatalogTtl::Seconds(60)),
            stdio: Some(bruh_config::StdioMcpServer {
                command: "files-mcp".into(),
                args: vec!["--root".into()],
                cwd: Some("srv".into()),
                env: [("TOKEN".to_string(), "secret".to_string())].into(),
            }),
            http: None,
        }
    }

    #[test]
    fn values_never_leave_and_come_back_unchanged() {
        let server = configured();
        let shown = mcp_config_to_proto(&server);
        let Some(Transport::Stdio(stdio)) = &shown.transport else {
            panic!("stdio")
        };
        assert_eq!(stdio.env[0].name, "TOKEN");
        assert_eq!(stdio.env[0].value, None, "the value is not shown");
        assert_eq!(shown.catalog_ttl.as_option().unwrap().seconds, 60);

        // The host shows the cwd it resolved; sent back unchanged, the
        // file keeps the relative one, and the token keeps its value.
        let base = std::path::Path::new("/home/me/.bruh");
        let mut sent = shown.clone();
        if let Some(Transport::Stdio(stdio)) = &mut sent.transport {
            stdio.cwd = Some("/home/me/.bruh/srv".into());
        }
        let saved = mcp_config_from_proto(sent, Some(&server), Some(base)).unwrap();
        assert_eq!(saved, server);

        // A new name needs its value; a replaced value is taken.
        let mut sent = shown.clone();
        if let Some(Transport::Stdio(stdio)) = &mut sent.transport {
            stdio.env.push(pb::McpVariable {
                name: "NEW".into(),
                ..Default::default()
            });
        }
        let refused = mcp_config_from_proto(sent, Some(&server), Some(base)).unwrap_err();
        assert!(refused.to_string().contains("`NEW`"), "{refused}");
        let mut sent = shown;
        if let Some(Transport::Stdio(stdio)) = &mut sent.transport {
            stdio.env[0].value = Some("rotated".into());
        }
        let saved = mcp_config_from_proto(sent, Some(&server), Some(base)).unwrap();
        assert_eq!(saved.stdio.unwrap().env["TOKEN"], "rotated");
    }

    #[test]
    fn an_http_server_round_trips() {
        let server = bruh_config::McpServer {
            enabled: false,
            catalog_ttl_seconds: None,
            stdio: None,
            http: Some(bruh_config::HttpMcpServer {
                url: "http://box:3080/sse".into(),
                headers: [("Authorization".to_string(), "Bearer x".to_string())].into(),
                transport: bruh_config::HttpMcpTransport::Sse,
                allow_insecure_http: true,
            }),
        };
        let shown = mcp_config_to_proto(&server);
        assert!(!shown.catalog_ttl.is_set());
        assert_eq!(
            mcp_config_from_proto(shown, Some(&server), None).unwrap(),
            server
        );
    }
}
