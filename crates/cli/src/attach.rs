//! `bruh --attach`: the terminal as a Connect/gRPC client of `bruh.web.v1.BruhService`
//! (RFC 0028).
//!
//! Nothing runs here but the terminal. It speaks the same `BruhService`
//! protocol as the browser over the daemon's Unix socket (`Watch`, `Send`,
//! `Stop`, `Compact`, `RunAction`, `DeleteAgent`, `ListProviders`,
//! `GetModelInfo`, `GetProviderQuota`, `ListConversations`,
//! `CreateConversation`, `RenameConversation`, `GetTranscript`, and the
//! live browser's `OpenBrowser`, `ControlBrowser`, `BrowserInput` and
//! `GetBrowserFrame`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use bruh_core::action::{Action, Settings, Snapshot};
use bruh_core::delivery;
use bruh_core::driver::{Elsewhere, Ended, News, Root};
use bruh_core::event::{Event, EventTx};
use bruh_core::inbox::PendingInput;
use bruh_core::item::Usage;
use bruh_core::plugin::{CommandOutput, PluginControl, PluginInput, PluginStatus};
use bruh_core::provider::{EffortOptions, Provider, ProviderId, ProviderLogin, Providers};
use bruh_core::session::{Loaded, Meta, SessionWriter};
use bruh_core::session_store::{
    SessionCursor, SessionInfo, SessionPage, SessionQuery, SessionStore,
};
use bruh_core::state::Phase;
use bruh_proto::client::{Channel, ConnectError, ErrorCode, Transport, WatchStream};
use bruh_proto::pb;
use bruh_proto::service::BruhServiceClient;
use bruh_tui::link::{ConnectionState, Reconnected};
use bruh_web::proto_conv;
use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
#[cfg(test)]
use pb::__buffa::oneof::entry::Kind as EntryKind;
use pb::__buffa::oneof::{agent_update::Change, watch_response::Update};
use tokio::sync::{mpsc, oneshot, watch};

use crate::Opts;

#[cfg(test)]
#[path = "attach_proxy_tests.rs"]
mod proxy_tests;
#[cfg(test)]
#[path = "attach_reconnect_tests.rs"]
mod reconnect_tests;
#[cfg(test)]
#[path = "attach_stream_tests.rs"]
mod stream_tests;
#[cfg(test)]
#[path = "attach_tests.rs"]
mod tests;

/// The longest a request waits to see its own updates arrive on Watch. They
/// were published before it returned; this only bounds a stalled stream.
const CATCH_UP: Duration = Duration::from_secs(2);

/// The longest later updates wait for the terminal to draw a request's own.
const HOLD: Duration = Duration::from_millis(250);

/// What a request made while the connection is down is refused with. Nothing
/// is kept to be sent later: by then it may no longer be what anyone wants.
const OFFLINE: &str = "not connected to the daemon";

/// How long the attached terminal waits for the daemon, and how it tries
/// again when it has lost it. Tests shorten these.
#[derive(Debug, Clone, Copy)]
struct Timing {
    /// Nothing at all on Watch for this long, heartbeats included (the daemon
    /// sends one every 20 seconds): the daemon is gone even if the socket and
    /// its HTTP/2 keepalive say otherwise.
    stall: Duration,
    /// The longest a call the terminal blocks on waits for an answer.
    call: Duration,
    /// The longest one attempt to reconnect, or to open a selected session,
    /// may take: opening a journal, its first snapshot and its history.
    attempt: Duration,
    /// The pause before the second attempt; doubled for each after it.
    backoff: Duration,
    /// The longest pause between attempts.
    max_backoff: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            stall: Duration::from_secs(50),
            call: Duration::from_secs(15),
            attempt: Duration::from_secs(30),
            backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(10),
        }
    }
}

impl Timing {
    /// The pause before attempt `attempts + 1`. The first is immediate: a
    /// stream that broke while the daemon lives is back at once, and a
    /// restarting daemon is back within the first few.
    fn backoff(&self, attempts: u32) -> Duration {
        match attempts {
            0 => Duration::ZERO,
            n => self
                .backoff
                .saturating_mul(1 << (n - 1).min(16))
                .min(self.max_backoff),
        }
    }
}

/// What opening the conversation again needs beyond its id and journal,
/// which the watched state holds.
#[derive(Debug, Clone, Default)]
struct Reopen {
    /// How the session was built when this terminal opened it, for a daemon
    /// that has to build it again. `None` for a session selected later,
    /// which was opened as recorded.
    options: Option<pb::ConversationOptions>,
}

/// Whether a daemon answers at `socket`.
///
/// No daemon is found at once: the path is missing or the connect is
/// refused, which the kernel answers without the daemon's help. A socket
/// that accepted the connection has a daemon behind it, so its answer gets
/// time: a busy or loaded daemon is slow, not absent, and taking it for
/// absent stops a turn the human would have left to it (and skips attaching
/// at startup). A single 500 ms budget for both did that on loaded CI runners.
pub(crate) async fn daemon_available(socket: &Path) -> bool {
    const CONNECT: Duration = Duration::from_millis(500);
    const ANSWER: Duration = Duration::from_secs(5);
    if !matches!(
        tokio::time::timeout(CONNECT, bruh_proto::client::connect(socket)).await,
        Ok(Ok(_))
    ) {
        return false;
    }
    let channel = Channel::unix(socket);
    tokio::time::timeout(
        ANSWER,
        channel
            .client()
            .get_account(pb::GetAccountRequest::default()),
    )
    .await
    .is_ok_and(|result| result.is_ok())
}

/// Attach the terminal to a conversation of the daemon at `socket`: the one
/// `opts.resume` names, or a new one in this directory.
pub(crate) async fn run(opts: &Opts, socket: &Path) -> Result<()> {
    if opts.no_session {
        bail!("a daemon conversation is always saved; omit --no-session");
    }
    run_on(opts, Channel::unix(socket), Host::Daemon(socket))
        .await
        .map(|_| ())
}

/// What an embedded host's owner hands the terminal that a daemon's
/// attached terminal does without (RFC 0037): the terminal owns the
/// conversation, so it is told about signals, may offer to leave a turn to a
/// running daemon, saves the human's selection and shows the host's
/// diagnostics.
pub(crate) struct Embedded {
    pub exit: watch::Receiver<Option<bruh_tui::ExitRequest>>,
    pub daemon: Arc<bruh_tui::DaemonProbe>,
    pub save_selection: Arc<bruh_tui::SaveSelection>,
    pub notices: mpsc::UnboundedReceiver<String>,
}

/// Who hosts the conversation the terminal talks to.
enum Host<'a> {
    /// A daemon at this socket: quitting only detaches.
    Daemon(&'a Path),
    /// This process (RFC 0037): the terminal owns it.
    Embedded(Embedded),
}

/// The terminal on this process's embedded host (RFC 0037), over `channel`:
/// the same adapter and the same calls as on a daemon, owned by the
/// terminal. Returns how the terminal ended, for the host's owner to close
/// the host the same way.
pub(crate) async fn run_embedded(
    opts: &Opts,
    channel: Channel,
    embedded: Embedded,
) -> Result<bruh_tui::FinalSession> {
    run_on(opts, channel, Host::Embedded(embedded))
        .await
        .map(|ended| ended.expect("an embedded terminal reports how it ended"))
}

/// How the command line asks for its conversation: `--resume` opens a
/// journal and continues it; `--session` writes a new one where it says,
/// starting as a copy of the `--resume`d one when that is another; neither
/// starts a new conversation here.
fn create_request(opts: &Opts) -> Result<pb::CreateConversationRequest> {
    let mut create = pb::CreateConversationRequest {
        options: conversation_options(opts).into(),
        ..Default::default()
    };
    let resume = opts
        .resume
        .as_deref()
        .map(std::path::absolute)
        .transpose()?;
    let session = opts
        .session
        .as_deref()
        .filter(|_| !opts.no_session)
        .map(std::path::absolute)
        .transpose()?;
    let continued = match (&session, &resume) {
        (Some(session), Some(resume)) => {
            session == resume
                || session
                    .canonicalize()
                    .is_ok_and(|session| resume.canonicalize().is_ok_and(|r| r == session))
        }
        _ => false,
    };
    match (session, resume) {
        (Some(session), resume) if !continued => {
            create.journal = Some(session.display().to_string());
            create.path = resume.map(|resume| resume.display().to_string());
            create.cwd = std::env::current_dir()?.display().to_string();
        }
        (_, Some(resume)) => create.path = Some(resume.display().to_string()),
        (_, None) => create.cwd = std::env::current_dir()?.display().to_string(),
    }
    Ok(create)
}

async fn run_on(
    opts: &Opts,
    channel: Channel,
    host: Host<'_>,
) -> Result<Option<bruh_tui::FinalSession>> {
    bruh_tui::prewarm_highlighting();
    let client = channel.client();
    let account = client
        .get_account(pb::GetAccountRequest::default())
        .await
        .map_err(|error| match &host {
            Host::Daemon(socket) => anyhow::anyhow!(
                "cannot attach to the bruh daemon at {}: {error}\n\
                 start one with `bruh daemon` (or `bruh web`), or run without --attach",
                socket.display()
            ),
            Host::Embedded(_) => anyhow::anyhow!("the embedded host did not answer: {error}"),
        })?
        .into_owned();

    let create = create_request(opts)?;
    let config = bruh_config::load(&bruh_config::default_path())?;
    let scrollback_policy = crate::configuration::scrollback(&config.tui);
    let whole = scrollback_policy.items == 0;
    // The provider list does not depend on the conversation: fetch it while
    // the daemon builds and opens that.
    let open = async {
        let id = client
            .create_conversation(create)
            .await
            .map_err(|error| match &host {
                Host::Daemon(_) => {
                    anyhow::anyhow!("the daemon could not open the conversation: {error}")
                }
                // The host is this process: its own words, unprefixed.
                Host::Embedded(_) => anyhow::anyhow!(
                    "{}",
                    error
                        .message
                        .as_deref()
                        .unwrap_or("could not open the conversation")
                ),
            })?
            .into_owned()
            .id;
        // The newest window only: earlier history is paged in after the
        // first frame (see `Link::backfill`). Unless every entry is to be
        // written: then it all is, before the first frame, rather than
        // written again once it arrives.
        let (stream, snapshot) = watch_snapshot(&client, &id).await?;
        let (stream, snapshot) = if whole {
            hydrate_or_refresh(&client, &id, stream, snapshot).await?
        } else {
            (stream, snapshot)
        };
        anyhow::Ok((id, stream, snapshot))
    };
    let ((id, stream, snapshot), provider_list) = tokio::try_join!(open, list_providers(&client))?;

    let (_palette_tx, palette) = watch::channel(crate::palette(&config.palette));
    let (_scrollback_tx, scrollback) = watch::channel(scrollback_policy);
    let owned = matches!(host, Host::Embedded(_));
    let views = Arc::new(Views {
        client: client.clone(),
        cwd: PathBuf::from(&account.cwd),
        home: account
            .home
            .as_deref()
            .filter(|h| !h.is_empty())
            .map(PathBuf::from),
        providers: provider_list,
        timing: match &host {
            Host::Daemon(_) => Timing::default(),
            // The host is this process: a quiet stream is an idle one, not a
            // lost one, and it sends no heartbeats.
            Host::Embedded(_) => Timing {
                stall: Duration::from_secs(365 * 24 * 60 * 60),
                ..Timing::default()
            },
        },
        whole,
        think: opts.think,
        palette,
        scrollback,
        // The microphone is this terminal's; recognition is the host's.
        speech_source: config.speech.source.clone(),
        owned,
        // An unsaved embedded conversation has no catalog, as in process.
        catalog: !(owned && opts.no_session),
        save_selection: match &host {
            Host::Daemon(_) => None,
            Host::Embedded(embedded) => Some(embedded.save_selection.clone()),
        },
        provider: opts.provider.clone(),
        // The banner's `host` row: a daemon's socket, or the embedded host.
        daemon: match &host {
            Host::Daemon(socket) => Some(std::path::absolute(socket)?),
            Host::Embedded(_) => None,
        },
    });
    let view = views.open(
        id,
        stream,
        snapshot,
        Reopen {
            options: Some(conversation_options(opts)),
        },
    )?;
    let mut options = views.options(&view);
    let View {
        start,
        root,
        link,
        pump,
        ..
    } = view;
    if let Host::Embedded(embedded) = host {
        options.notices = Some(embedded.notices);
        // An embedded conversation is this terminal's: quitting mid-turn
        // offers the background only to a daemon that is there to adopt the
        // turn. A daemon's conversation is the daemon's; quitting only
        // detaches.
        options.daemon = Some(embedded.daemon);
        options.exit = Some(embedded.exit);
        let ended = bruh_tui::run_embedded(start, root, options).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), pump).await;
        // Freeing a long conversation's cache is not worth waiting for on exit.
        let state = std::mem::take(&mut *link.state.lock().unwrap());
        std::thread::spawn(move || drop(state));
        return ended.map(Some);
    }
    let result = bruh_tui::run_attached(start, root, options).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), pump).await;
    let me = std::env::args().next().unwrap_or_else(|| "bruh".into());
    let socket = opts
        .socket
        .as_deref()
        .map(std::path::absolute)
        .transpose()?;
    let journal = link.session_path().filter(|path| path.is_file());
    let offline = match bruh_tui::link::Connection::state(&*link) {
        ConnectionState::Connected => None,
        ConnectionState::Reconnecting { error, .. } | ConnectionState::Lost { error, .. } => {
            Some(error)
        }
    };
    eprintln!(
        "{}",
        detach_hint(
            &me,
            &link.id(),
            journal.as_deref(),
            socket.as_deref(),
            offline.as_deref()
        )
    );
    // Freeing a long conversation's cache is not worth waiting for on exit.
    let state = std::mem::take(&mut *link.state.lock().unwrap());
    std::thread::spawn(move || drop(state));
    result.map(|()| None)
}

/// What every view of one terminal shares: the connection, and what does not
/// depend on the conversation a view shows. A live fork (Ctrl-F) is another
/// conversation of the same host, opened as the first was.
struct Views {
    client: BruhServiceClient<Transport>,
    /// The host's directory, for a status that names none.
    cwd: PathBuf,
    home: Option<PathBuf>,
    providers: pb::ListProvidersResponse,
    timing: Timing,
    /// Every entry is written before the first frame (`scrollback-items: 0`).
    whole: bool,
    think: bool,
    palette: watch::Receiver<bruh_tui::Palette>,
    scrollback: watch::Receiver<bruh_tui::Scrollback>,
    speech_source: String,
    /// The terminal owns the host (RFC 0037): a session it picks is switched
    /// to by the host, which tears the one it leaves down.
    owned: bool,
    /// The session catalog is offered.
    catalog: bool,
    save_selection: Option<Arc<bruh_tui::SaveSelection>>,
    /// The provider a status that names none falls back to.
    provider: ProviderId,
    /// The daemon's socket for the banner's `host` row; `None` embedded.
    daemon: Option<PathBuf>,
}

/// One conversation, opened for a view.
struct View {
    start: bruh_tui::link::Start,
    root: Root,
    link: Arc<Link>,
    pump: tokio::task::JoinHandle<()>,
    /// The host reports MCP servers for it.
    mcp: bool,
    /// It has a password manager.
    secrets: bool,
}

impl Views {
    async fn watch(&self, id: &str) -> Result<(WatchStream, pb::Snapshot)> {
        let (stream, snapshot) = watch_snapshot(&self.client, id).await?;
        if self.whole {
            hydrate_or_refresh(&self.client, id, stream, snapshot).await
        } else {
            Ok((stream, snapshot))
        }
    }

    /// Follow conversation `id` from its first snapshot on `stream`.
    fn open(
        &self,
        id: String,
        stream: WatchStream,
        snapshot: pb::Snapshot,
        reopen: Reopen,
    ) -> Result<View> {
        let root_agent = snapshot
            .agents
            .first()
            .context("snapshot contains no root agent")?;
        let items = transcript_items(root_agent);
        let root_status = root_agent.status.as_option().cloned().unwrap_or_default();
        let provider = root_status.provider.as_option().map_or_else(
            || self.provider.clone(),
            bruh_web::provider_identity::from_proto,
        );
        let model = root_status.model.clone();
        let effort = (!root_status.effort.is_empty()).then(|| root_status.effort.clone());
        let cwd = if root_status.cwd.is_empty() {
            self.cwd.clone()
        } else {
            PathBuf::from(&root_status.cwd)
        };
        let session_path = snapshot
            .session_path
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let context_files: Vec<PathBuf> =
            snapshot.context_files.iter().map(PathBuf::from).collect();
        let cost = proto_conv::cost_from_proto(root_status.cost.as_option());
        let context_measured = root_status.context_tokens.is_some();

        let mut initial_state =
            State::from_snapshot(&snapshot).context("snapshot contains no root status")?;
        // Older hosts may omit workspace/selection details. These startup
        // fallbacks come from the account response and CLI, not a second
        // snapshot projection.
        initial_state.cwd = cwd.clone();
        initial_state.settings = Settings {
            provider: provider.clone(),
            model: model.clone(),
            effort: effort.clone(),
        };

        let (root, elsewhere) = Root::elsewhere();
        let (task_tx, task_news) = bruh_core::event::channel();
        let (recoveries, recovery_rx) = mpsc::unbounded_channel();
        let link = Arc::new(
            Link::new(
                self.client.clone(),
                id,
                initial_state,
                elsewhere.news.clone(),
                recoveries,
            )
            .reopening(reopen)
            .timed(self.timing)
            .owning(self.owned),
        );
        let (earlier, backfill) = backfill(&snapshot);
        // A running snapshot needs the same replacement path as lag recovery:
        // unanswered calls are still live, not interrupted replay history.
        let (earlier, initial_recovery) = if snapshot.running_turn.is_some() {
            (
                None,
                link.replace_snapshot_for(snapshot.clone(), Replace::Resync, earlier),
            )
        } else {
            (earlier, None)
        };
        if let Some(backfill) = backfill {
            link.backfill(backfill);
        }
        let pump_link = link.clone();
        let pump = tokio::spawn(async move {
            let mut elsewhere = elsewhere;
            let mut switches = pump_link
                .switch_rx
                .lock()
                .unwrap()
                .take()
                .expect("one attached pump");
            if let Some(applied) = initial_recovery
                && !pump_link
                    .recovered(applied, &mut elsewhere.dropped, &mut switches)
                    .await
            {
                return;
            }
            pump_with(pump_link, stream, elsewhere, task_tx, switches).await;
        });
        let start = bruh_tui::link::Start {
            items,
            human_turns: snapshot.human_turns.unwrap_or(0) as usize,
            provider,
            model,
            effort,
            cwd,
            home: self.home.clone(),
            session_path,
            context_files,
            cost,
            context_measured,
            inbox: link.clone(),
            commands: link.clone(),
            tasks: link.clone(),
            task_news,
            recoveries: Some(recovery_rx),
            connection: Some(link.clone()),
            daemon: self.daemon.clone(),
            earlier,
        };
        Ok(View {
            start,
            root,
            link,
            pump,
            mcp: snapshot.mcp.is_set(),
            secrets: snapshot.secrets_enabled.unwrap_or(true),
        })
    }

    /// What the terminal is given to show `view`: everything over its
    /// connection. The owner's own parts (notices, exit, the daemon probe)
    /// are the caller's to add.
    fn options(self: &Arc<Self>, view: &View) -> bruh_tui::Options {
        let link = &view.link;
        let (providers, provider_login) = providers(link, self.providers.clone());
        bruh_tui::Options {
            providers,
            sessions: self
                .catalog
                .then(|| Arc::new(RemoteStore(link.clone())) as Arc<dyn SessionStore>),
            provider_login,
            save_selection: self.save_selection.clone(),
            show_reasoning: self.think,
            scrollback: self.scrollback.clone(),
            palette: self.palette.clone(),
            notices: None,
            // A host without MCP state cannot show it, as before.
            mcp_runtime: view.mcp.then(|| {
                let link = link.clone();
                Arc::new(move || link.mcp()) as Arc<bruh_tui::McpRuntime>
            }),
            mcp_control: Some(link.clone()),
            browser_profile: Some(Arc::new(BrowserProfiles(link.clone()))),
            browser: Some(link.clone()),
            agents: Some(link.clone()),
            // Without a password manager there is no control.
            secrets: view
                .secrets
                .then(|| link.clone() as Arc<dyn bruh_tui::SecretControl>),
            forks: Some(Arc::new(Forks {
                views: self.clone(),
                link: link.clone(),
            })),
            speech: Some(Arc::new(DaemonDictation {
                link: link.clone(),
                source: self.speech_source.clone(),
            })),
            daemon: None,
            exit: None,
            execution_calls: Some(link.clone()),
        }
    }
}

/// Live forks of one view's conversation (Ctrl-F): `ForkConversation`, the
/// browser's fork, then the fork opened for a view of its own.
struct Forks {
    views: Arc<Views>,
    link: Arc<Link>,
}

impl bruh_tui::ForkFactory for Forks {
    fn fork(&self) -> BoxFuture<'static, Result<bruh_tui::Opened>> {
        let (views, link) = (self.views.clone(), self.link.clone());
        Box::pin(async move {
            link.online()?;
            let source = link.id();
            let opening = async {
                let id = views
                    .client
                    .fork_conversation(pb::ForkConversationRequest {
                        source_conversation_id: source,
                        idempotency_key: uuid::Uuid::new_v4().to_string(),
                        ..Default::default()
                    })
                    .await
                    .map_err(rpc_err)?
                    .into_owned()
                    .id;
                let (stream, snapshot) = views.watch(&id).await?;
                anyhow::Ok((id, stream, snapshot))
            };
            let (id, stream, snapshot) = tokio::time::timeout(views.timing.attempt, opening)
                .await
                .map_err(|_| {
                    anyhow::anyhow!(
                        "the host did not open the fork within {}",
                        bruh_core::fmt::duration(views.timing.attempt)
                    )
                })??;
            let view = views.open(id, stream, snapshot, Reopen::default())?;
            let options = views.options(&view);
            // The pump follows the fork until its view lets go of the root.
            Ok(bruh_tui::Opened {
                start: view.start,
                root: view.root,
                options,
            })
        })
    }
}

/// `:browser-profile` on the host's Firefox profiles, for the browser of
/// the conversation shown.
struct BrowserProfiles(Arc<Link>);

impl bruh_tui::BrowserProfile for BrowserProfiles {
    fn list(&self) -> Result<Vec<bruh_tui::BrowserProfileEntry>> {
        let link = &self.0;
        let list = link.call(link.client.list_browser_profiles(
            pb::ListBrowserProfilesRequest {
                conversation_id: link.id(),
                ..Default::default()
            },
        ))?;
        Ok(list
            .into_owned()
            .profiles
            .into_iter()
            .map(|profile| bruh_tui::BrowserProfileEntry {
                name: profile.name,
                path: profile.path,
                in_use: profile.in_use,
            })
            .collect())
    }

    fn select(&self, name_or_path: &str) -> Result<String> {
        self.set(
            pb::__buffa::oneof::set_browser_profile_request::Change::Source(
                name_or_path.to_string(),
            ),
        )
    }

    fn unlink(&self) -> Result<String> {
        self.set(pb::__buffa::oneof::set_browser_profile_request::Change::Unlink(true))
    }
}

impl BrowserProfiles {
    fn set(
        &self,
        change: pb::__buffa::oneof::set_browser_profile_request::Change,
    ) -> Result<String> {
        let link = &self.0;
        // A profile import can take longer than a quick call.
        link.online()?;
        let request = link
            .client
            .set_browser_profile(pb::SetBrowserProfileRequest {
                conversation_id: link.id(),
                change: Some(change),
                ..Default::default()
            });
        let answer = link.block_on(async {
            tokio::time::timeout(link.timing.attempt, request)
                .await
                .map_err(|_| anyhow::anyhow!("the host did not answer in time"))?
                .map_err(rpc_err)
        })?;
        Ok(answer.into_owned().message)
    }
}

/// What the terminal prints on the way out: when the selected session's
/// journal exists on disk, the whole command that attaches to the same
/// conversation again, on a line of its own so it can be pasted; before any
/// turn has written one, only `detached from conversation <id>`.
///
/// The executable as invoked, so a development build not on `PATH` comes back
/// to itself. `--socket` only when one was given, made absolute: the default
/// socket is found again from anywhere. The journal is the session selected at
/// exit, which a switch may have changed since attach.
///
/// Leaving while the daemon was unreachable says so first: nothing it was
/// running was stopped, and it may still be running there.
fn detach_hint(
    me: &str,
    id: &str,
    journal: Option<&Path>,
    socket: Option<&Path>,
    offline: Option<&str>,
) -> String {
    use bruh_core::process_run::quote;
    let offline = offline.map_or_else(String::new, |error| {
        format!("{OFFLINE}: {error}; anything it was running was not stopped\n")
    });
    let Some(journal) = journal else {
        return format!("{offline}detached from conversation {id}");
    };
    let socket = socket.map_or_else(String::new, |socket| {
        format!(" --socket {}", quote(&socket.display().to_string()))
    });
    format!(
        "{offline}detached from conversation {id}; reattach with:\n{} --attach{socket} --resume {}",
        quote(me),
        quote(&journal.display().to_string())
    )
}

fn conversation_options(opts: &Opts) -> pb::ConversationOptions {
    pb::ConversationOptions {
        profile: pb::ConversationProfile::Terminal.into(),
        provider: opts
            .provider_explicit
            .then(|| bruh_web::provider_identity::to_proto(&opts.provider))
            .into(),
        model: opts
            .model_explicit
            .then(|| opts.model.clone())
            .flatten()
            .unwrap_or_default(),
        effort: opts
            .effort_explicit
            .then(|| opts.effort.clone())
            .flatten()
            .unwrap_or_default(),
        no_context_files: opts.no_context_files,
        no_skills: opts.no_skills,
        project_skills: opts.project_skills,
        no_browser: opts.no_browser,
        browser_profile: opts
            .browser_profile
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        no_desktop: opts.no_desktop,
        ..Default::default()
    }
}

/// A fresh subscription is also the resynchronization boundary when a paged
/// transcript is invalidated by another watcher's deletion or an epoch change.
async fn watch_snapshot(
    client: &BruhServiceClient<Transport>,
    id: &str,
) -> Result<(WatchStream, pb::Snapshot)> {
    let mut stream = client
        .watch(pb::WatchRequest {
            conversation_id: id.to_string(),
            ..Default::default()
        })
        .await
        .map_err(rpc_err)?;
    loop {
        let message = stream
            .message()
            .await
            .map_err(rpc_err)?
            .context("the daemon ended the watch stream before sending a snapshot")?;
        let message: pb::WatchResponse = message.to_owned_message();
        if let Some(Update::Snapshot(snapshot)) = message.update {
            return Ok((stream, *snapshot));
        }
    }
}

async fn hydrate_or_refresh(
    client: &BruhServiceClient<Transport>,
    id: &str,
    mut stream: WatchStream,
    mut snapshot: pb::Snapshot,
) -> Result<(WatchStream, pb::Snapshot)> {
    loop {
        match hydrate_snapshot(client, id, &mut snapshot).await {
            Ok(()) => return Ok((stream, snapshot)),
            Err(error)
                if error
                    .downcast_ref::<bruh_proto::client::ConnectError>()
                    .is_some_and(|error| {
                        error.code == bruh_proto::client::ErrorCode::FailedPrecondition
                    }) =>
            {
                // The root is healthy; this snapshot no longer names a stable
                // history. Drop its watch before opening another bounded slot.
                drop(stream);
                (stream, snapshot) = watch_snapshot(client, id).await?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Complete the same bounded transcript windows that the browser pages on
/// demand. Keep the Watch stream open while paging: it owns every change after
/// this snapshot, and those changes must not overtake its history.
async fn hydrate_snapshot(
    client: &BruhServiceClient<Transport>,
    id: &str,
    snapshot: &mut pb::Snapshot,
) -> Result<()> {
    for agent in &mut snapshot.agents {
        let name = agent
            .status
            .as_option()
            .map(|s| s.name.clone())
            .unwrap_or_default();
        if agent.transcript_start == 0 {
            continue;
        }
        let mut earlier = entries_before(
            client,
            id,
            &name,
            agent.transcript_epoch,
            agent.transcript_start,
        )
        .await?;
        earlier.append(&mut agent.transcript);
        agent.transcript = earlier;
        agent.transcript_start = 0;
    }
    Ok(())
}

/// Every entry of `agent`'s transcript before index `before`, oldest first,
/// as pages of the transcript named `epoch`.
async fn entries_before(
    client: &BruhServiceClient<Transport>,
    id: &str,
    agent: &str,
    epoch: u64,
    mut before: u64,
) -> Result<Vec<pb::Entry>> {
    // Newest page first; joined once at the end rather than prepending each
    // page to everything gathered so far.
    let mut pages = Vec::new();
    while before > 0 {
        let page = client
            .get_transcript(pb::GetTranscriptRequest {
                conversation_id: id.to_string(),
                agent: agent.to_string(),
                before,
                epoch,
                ..Default::default()
            })
            .await
            .map_err(anyhow::Error::new)?
            .into_owned();
        anyhow::ensure!(
            page.start < before && page.entries.len() as u64 == before - page.start,
            "invalid transcript page for {agent}"
        );
        before = page.start;
        pages.push(page.entries);
    }
    let mut entries = Vec::with_capacity(pages.iter().map(Vec::len).sum());
    for page in pages.into_iter().rev() {
        entries.extend(page);
    }
    Ok(entries)
}

/// Earlier history of a snapshot's windowed transcripts, to page in once the
/// newest entries are shown.
struct Backfill {
    /// Agent, transcript epoch and the index its window starts at.
    windows: Vec<(String, u64, u64)>,
    /// The terminal waiting for the root's.
    root: Option<tokio::sync::oneshot::Sender<Vec<bruh_core::Item>>>,
}

/// What `snapshot` leaves out, and the terminal's side of waiting for the
/// root's part of it; `None` when every transcript is whole.
fn backfill(snapshot: &pb::Snapshot) -> (Option<bruh_tui::link::Earlier>, Option<Backfill>) {
    let windows: Vec<_> = snapshot
        .agents
        .iter()
        .filter(|agent| agent.transcript_start > 0)
        .map(|agent| {
            let name = agent
                .status
                .as_option()
                .map(|s| s.name.clone())
                .unwrap_or_default();
            (name, agent.transcript_epoch, agent.transcript_start)
        })
        .collect();
    if windows.is_empty() {
        return (None, None);
    }
    let (root, earlier) = match snapshot.agents.first() {
        Some(root) if root.transcript_start > 0 => {
            let (tx, items) = tokio::sync::oneshot::channel();
            (
                Some(tx),
                Some(bruh_tui::link::Earlier {
                    count: root.transcript_start as usize,
                    items,
                }),
            )
        }
        _ => (None, None),
    };
    (earlier, Some(Backfill { windows, root }))
}

fn transcript_items(agent: &pb::Agent) -> Vec<bruh_core::Item> {
    agent
        .transcript
        .iter()
        .filter_map(proto_conv::entry_to_item)
        .collect()
}

fn transcripts(snapshot: &pb::Snapshot) -> HashMap<String, bruh_tui::link::AgentTranscript> {
    snapshot
        .agents
        .iter()
        .map(|agent| {
            let name = agent
                .status
                .as_option()
                .map(|s| s.name.clone())
                .unwrap_or_default();
            (
                name,
                bruh_tui::link::AgentTranscript {
                    revision: 1,
                    items: transcript_items(agent),
                },
            )
        })
        .collect()
}

#[cfg(test)]
async fn pump(link: Arc<Link>, stream: WatchStream, elsewhere: Elsewhere, tasks: EventTx) {
    let switches = link
        .switch_rx
        .lock()
        .unwrap()
        .take()
        .expect("one attached pump");
    pump_with(link, stream, elsewhere, tasks, switches).await;
}

async fn pump_with(
    link: Arc<Link>,
    mut stream: WatchStream,
    mut elsewhere: Elsewhere,
    tasks: EventTx,
    mut switches: mpsc::UnboundedReceiver<SwitchRequest>,
) {
    loop {
        let error = match link
            .follow(stream, &mut elsewhere, &tasks, &mut switches)
            .await
        {
            Follow::Dropped => return,
            Follow::Lost(error) => error,
        };
        // The daemon still owns whatever it was running. Until the stream is
        // back the terminal shows what it last saw, marked as not current.
        let Some((fresh, applied)) = link.reconnect(error, &mut elsewhere, &mut switches).await
        else {
            return;
        };
        stream = fresh;
        if !link
            .recovered(applied, &mut elsewhere.dropped, &mut switches)
            .await
        {
            return;
        }
    }
}

/// Why following one Watch stream stopped.
enum Follow {
    /// The terminal let go of its root: nothing more to do.
    Dropped,
    /// The stream was lost, for this reason as the human will read it.
    Lost(String),
}

/// A conversation opened again on a new Watch.
struct Found {
    id: String,
    stream: WatchStream,
    snapshot: pb::Snapshot,
    /// A new conversation, because the daemon had lost one never saved.
    replaced: bool,
}

struct State {
    // Routing and projection change under the same lock. Generations and turn
    // IDs on the shared wire are only unique within a conversation.
    id: String,
    generation_base: u64,
    turn_base: u64,
    turn_highwater: u64,
    snapshot: Snapshot,
    pending: Vec<PendingInput>,
    empty: bool,
    delivery: Option<delivery::Snapshot>,
    command_names: Vec<String>,
    plugin_statuses: Vec<PluginStatus>,
    agents: Vec<bruh_agents::Entry>,
    deleted_agents: Vec<bruh_agents::Spec>,
    agent_deliveries: HashMap<String, delivery::Snapshot>,
    tally: bruh_core::task::Tally,
    elapsed: HashMap<u64, Duration>,
    /// The root's background tasks as last sent, and when: an open task's
    /// time is as of then.
    task_list: (Vec<bruh_core::task::Listing>, usize, Instant),
    settings: Settings,
    cwd: PathBuf,
    phase: Phase,
    cost: bruh_core::item::Cost,
    running_turn: Option<u64>,
    active_call_id: Option<String>,
    session_path: Option<PathBuf>,
    title: Option<String>,
    title_revision: u64,
    transcripts: HashMap<String, bruh_tui::link::AgentTranscript>,
    secrets: bruh_secrets::SecretState,
    /// The conversation's MCP servers, as Ctrl-M shows them.
    mcp: Arc<[bruh_tui::McpRuntimeEntry]>,
    /// The remote computer each agent, the root included, is attached to.
    computers: HashMap<String, bruh_tui::computers::Attached>,
    /// The conversation's browsers as `Watch` last listed them, the root's
    /// first: what Ctrl-N shows.
    browsers: Vec<bruh_browser::live::Status>,
    /// Servers this terminal asked to authenticate: their authorization page
    /// opens here, where the human is, once the daemon has its URL.
    mcp_logins: std::collections::HashSet<String>,
    /// The last update sequence of this conversation applied here.
    applied_seq: u64,
    /// Names the root's transcript as the daemon hosts it now. Another after
    /// a reconnect means the daemon opened the conversation again.
    root_epoch: u64,
    /// Transcripts that start partway, by the epoch their window belongs to,
    /// until their earlier entries are paged in.
    windows: HashMap<String, u64>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            id: String::new(),
            generation_base: 0,
            turn_base: 0,
            turn_highwater: 0,
            snapshot: Snapshot::default(),
            pending: Vec::new(),
            empty: true,
            delivery: None,
            command_names: Vec::new(),
            plugin_statuses: Vec::new(),
            agents: Vec::new(),
            deleted_agents: Vec::new(),
            agent_deliveries: HashMap::new(),
            tally: bruh_core::task::Tally::default(),
            elapsed: HashMap::new(),
            task_list: (Vec::new(), 0, Instant::now()),
            settings: Settings {
                provider: ProviderId::default_instance("anthropic"),
                model: String::new(),
                effort: None,
            },
            cwd: PathBuf::new(),
            phase: Phase::Idle,
            cost: bruh_core::item::Cost::default(),
            running_turn: None,
            active_call_id: None,
            session_path: None,
            title: None,
            title_revision: 0,
            transcripts: HashMap::new(),
            secrets: bruh_secrets::SecretState::default(),
            mcp: Arc::new([]),
            computers: HashMap::new(),
            browsers: Vec::new(),
            mcp_logins: std::collections::HashSet::new(),
            applied_seq: 0,
            root_epoch: 0,
            windows: HashMap::new(),
        }
    }
}

impl State {
    /// The one projection for startup and replacement snapshots. Transcript
    /// revision continuity and the UI recovery barrier belong to the caller.
    fn from_snapshot(snapshot: &pb::Snapshot) -> Option<Self> {
        let root = snapshot.agents.first()?;
        let status = root.status.as_option()?;
        let mut state = Self {
            settings: Settings {
                provider: status
                    .provider
                    .as_option()
                    .map(bruh_web::provider_identity::from_proto)
                    .unwrap_or_else(|| Self::default().settings.provider),
                model: status.model.clone(),
                effort: (!status.effort.is_empty()).then(|| status.effort.clone()),
            },
            phase: status
                .phase
                .as_known()
                .map_or(Phase::Idle, proto_conv::phase_from_proto),
            cost: proto_conv::cost_from_proto(status.cost.as_option()),
            cwd: PathBuf::from(&status.cwd),
            running_turn: snapshot.running_turn,
            turn_highwater: snapshot.running_turn.unwrap_or(0),
            active_call_id: status.activity.as_option().and_then(|a| a.id.clone()),
            session_path: snapshot
                .session_path
                .as_deref()
                .filter(|p| !p.is_empty())
                .map(PathBuf::from),
            title: (!snapshot.title.is_empty()).then(|| snapshot.title.clone()),
            title_revision: snapshot.title_revision,
            transcripts: transcripts(snapshot),
            delivery: root
                .delivery
                .as_option()
                .map(proto_conv::delivery_from_proto),
            tally: proto_conv::tally_from_proto(snapshot.tasks.as_option()),
            task_list: {
                let (tasks, omitted) = snapshot
                    .task_list
                    .as_option()
                    .map(proto_conv::task_list_from_proto)
                    .unwrap_or_default();
                (tasks, omitted, Instant::now())
            },
            agents: snapshot
                .agents
                .iter()
                .skip(1)
                .filter_map(|a| a.status.as_option().map(proto_conv::agent_entry_from_proto))
                .collect(),
            agent_deliveries: snapshot
                .agents
                .iter()
                .skip(1)
                .filter_map(|a| {
                    Some((
                        a.status.as_option()?.name.clone(),
                        proto_conv::delivery_from_proto(a.delivery.as_option()?),
                    ))
                })
                .collect(),
            deleted_agents: snapshot
                .deleted_agents
                .iter()
                .map(proto_conv::deleted_agent_from_proto)
                .collect(),
            secrets: snapshot
                .secrets
                .as_option()
                .map(proto_conv::secret_state_from_proto)
                .unwrap_or_default(),
            mcp: snapshot
                .mcp
                .as_option()
                .map(|list| mcp_from_proto(&list.servers))
                .unwrap_or_else(|| Arc::new([])),
            computers: snapshot
                .agents
                .iter()
                .filter_map(|agent| {
                    let status = agent.status.as_option()?;
                    Some((status.name.clone(), attached_from_proto(status)?))
                })
                .collect(),
            browsers: snapshot
                .browsers
                .as_option()
                .map(browsers_from_proto)
                .unwrap_or_default(),
            applied_seq: snapshot.seq.unwrap_or(0),
            root_epoch: root.transcript_epoch,
            windows: snapshot
                .agents
                .iter()
                .filter(|agent| agent.transcript_start > 0)
                .filter_map(|agent| {
                    Some((
                        agent.status.as_option()?.name.clone(),
                        agent.transcript_epoch,
                    ))
                })
                .collect(),
            ..Self::default()
        };
        if let Some(inbox) = snapshot.inbox.as_option() {
            state.set_inbox(inbox);
        }
        if let Some(commands) = snapshot.commands.as_option() {
            (state.command_names, state.plugin_statuses) =
                proto_conv::commands_from_proto(commands);
        }
        Some(state)
    }

    fn frontend_turn(&self) -> Option<u64> {
        self.running_turn.map(|turn| self.turn_base + turn)
    }

    /// Whether `name`'s computer changed.
    fn set_computer(&mut self, name: &str, status: &pb::AgentStatus) -> bool {
        let next = attached_from_proto(status);
        if self.computers.get(name) == next.as_ref() {
            return false;
        }
        match next {
            Some(computer) => self.computers.insert(name.to_owned(), computer),
            None => self.computers.remove(name),
        };
        true
    }

    fn translate_delivery(&self, mut delivery: delivery::Snapshot) -> delivery::Snapshot {
        delivery.generation += self.generation_base;
        for input in &mut delivery.inputs {
            input.generation += self.generation_base;
        }
        delivery
    }

    fn set_inbox(&mut self, proto: &pb::InboxSnapshot) {
        let (mut snapshot, mut pending, empty) = proto_conv::inbox_from_proto(proto);
        snapshot.generation += self.generation_base;
        for action in &mut snapshot.actions {
            action.generation += self.generation_base;
        }
        for input in &mut pending {
            if let PendingInput::Action(action) = input {
                action.generation += self.generation_base;
            }
        }
        if snapshot.session_path.is_some() {
            self.session_path = snapshot.session_path.clone();
        }
        self.snapshot = snapshot;
        self.pending = pending;
        self.empty = empty;
    }
}

/// What updates wait for, so the terminal shows its own request as it would
/// in process: see `Link::held`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    Free,
    /// A request is in flight; its updates are not yet known.
    Request,
    /// Updates after this sequence wait for the terminal's next frame.
    Through(u64),
}

/// A fully prepared second subscription. The UI waits only for acceptance,
/// never for Recovery.applied (which that same UI must acknowledge).
struct SwitchRequest {
    id: String,
    generation: u64,
    /// The conversation already shown, opened again: its fresh snapshot
    /// replaces the display, as re-selecting a session reloads it.
    reload: bool,
    stream: WatchStream,
    snapshot: pb::Snapshot,
    accepted: tokio::sync::oneshot::Sender<bool>,
}

/// An attached terminal's dictation (docs/specs/speech.md): this terminal
/// records, the daemon recognises over the `Dictate` RPC, with its one engine
/// and its own `speech` settings.
struct DaemonDictation {
    link: Arc<Link>,
    source: String,
}

impl bruh_speech::Dictate for DaemonDictation {
    fn dictate(&self) -> bruh_speech::Dictation {
        use bruh_proto::pb::__buffa::oneof::{
            dictate_request::Input as Up, dictate_response::Event as Down,
        };
        let (dictation, mut far) = bruh_speech::Dictation::channel();
        let client = self.link.client.clone();
        tokio::spawn(async move {
            let failed = |events: &mpsc::UnboundedSender<bruh_speech::Event>, error: String| {
                let _ = events.send(bruh_speech::Event::Failed(error));
            };
            let stream = match client.dictate().await {
                Ok(stream) => stream,
                Err(error) => {
                    return failed(
                        &far.events,
                        format!("the daemon: {}", error.message.unwrap_or_default()),
                    );
                }
            };
            let (mut send, mut recv) = stream.into_split();
            // Audio up, until the terminal finishes or drops the dictation.
            let up = tokio::spawn(async move {
                while let Some(input) = far.input.recv().await {
                    let message = match input {
                        bruh_speech::Input::Audio(audio) => {
                            let mut bytes = Vec::with_capacity(audio.len() * 2);
                            for sample in audio {
                                bytes.extend_from_slice(
                                    &((sample.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes(),
                                );
                            }
                            Up::Audio(bytes)
                        }
                        bruh_speech::Input::Finish => Up::Finish(true),
                    };
                    let finish = matches!(message, Up::Finish(_));
                    if send
                        .send(pb::DictateRequest {
                            input: Some(message),
                            ..Default::default()
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                    if finish {
                        send.close_send();
                        return;
                    }
                }
                // Dropped without finishing: ending the request stream cancels.
            });
            loop {
                let message = tokio::select! {
                    message = recv.message::<pb::DictateResponse>() => message,
                    _ = far.events.closed() => break,
                };
                let event = match message {
                    Ok(Some(message)) => match message.to_owned_message().event {
                        Some(Down::Text(text)) => bruh_speech::Event::Text(bruh_speech::Text {
                            committed: text.committed,
                            tentative: text.tentative,
                        }),
                        Some(Down::Done(text)) => bruh_speech::Event::Done(text),
                        Some(Down::Error(error)) => bruh_speech::Event::Failed(error),
                        None => continue,
                    },
                    Ok(None) => bruh_speech::Event::Failed("the daemon ended the dictation".into()),
                    Err(error) => bruh_speech::Event::Failed(format!(
                        "the daemon: {}",
                        error.message.unwrap_or_default()
                    )),
                };
                let last = !matches!(event, bruh_speech::Event::Text(_));
                if far.events.send(event).is_err() || last {
                    break;
                }
            }
            up.abort();
        });
        dictation
    }

    fn source(&self) -> String {
        self.source.clone()
    }
}

struct Link {
    client: BruhServiceClient<Transport>,
    switches: mpsc::UnboundedSender<SwitchRequest>,
    switch_rx: Mutex<Option<mpsc::UnboundedReceiver<SwitchRequest>>>,
    handle: tokio::runtime::Handle,
    state: Mutex<State>,
    commands: watch::Sender<u64>,
    agents: watch::Sender<u64>,
    secrets: watch::Sender<u64>,
    /// Bumped when the cached browser list changes.
    browsers: watch::Sender<u64>,
    /// Bumped when the cached task tally changes.
    tasks: watch::Sender<()>,
    /// Bumped after each Watch update is applied.
    applied: watch::Sender<()>,
    /// Updates waiting on this terminal's own request: see `held`.
    hold: Mutex<Hold>,
    /// The pump is waiting for the terminal to take a replacement snapshot,
    /// so nothing more is applied until the terminal next looks.
    recovering: std::sync::atomic::AtomicBool,
    released: tokio::sync::Notify,
    news: mpsc::UnboundedSender<News>,
    recoveries: mpsc::UnboundedSender<bruh_tui::link::Recovery>,
    /// Whether Watch is up, as the terminal shows it.
    connection: watch::Sender<ConnectionState>,
    /// The human asked to try again now.
    retry: tokio::sync::Notify,
    /// How the conversation is opened again after a restart.
    reopen: Mutex<Reopen>,
    timing: Timing,
    /// Counts replaced projections, so earlier history paged in for one is
    /// never added to another.
    replaced: std::sync::atomic::AtomicU64,
    /// The terminal owns the host (RFC 0037): a session it picks is the
    /// host's to switch to.
    owned: bool,
}

/// How a snapshot replaces what the terminal shows.
enum Replace {
    /// The same conversation on the same stream, as after falling behind.
    Resync,
    /// The same conversation on a new stream, because the human picked it
    /// again.
    Reload,
    /// The session this terminal selected instead, or (`switched_to`, the
    /// target's label) one its host switched to.
    Switch {
        id: String,
        stopped: u64,
        switched_to: Option<String>,
    },
    /// The same conversation, on a new stream after the old one was lost;
    /// possibly hosted anew, numbering its turns and generations afresh.
    Reconnect {
        id: String,
        stopped: u64,
        reconnected: Reconnected,
    },
}

impl Link {
    fn new(
        client: BruhServiceClient<Transport>,
        id: String,
        mut state: State,
        news: mpsc::UnboundedSender<News>,
        recoveries: mpsc::UnboundedSender<bruh_tui::link::Recovery>,
    ) -> Self {
        state.id = id;
        let (switches, switch_rx) = mpsc::unbounded_channel();
        Self {
            client,
            switches,
            switch_rx: Mutex::new(Some(switch_rx)),
            handle: tokio::runtime::Handle::current(),
            state: Mutex::new(state),
            commands: watch::channel(0).0,
            agents: watch::channel(0).0,
            secrets: watch::channel(0).0,
            browsers: watch::channel(0).0,
            tasks: watch::channel(()).0,
            applied: watch::channel(()).0,
            hold: Mutex::new(Hold::Free),
            recovering: std::sync::atomic::AtomicBool::new(false),
            released: tokio::sync::Notify::new(),
            news,
            recoveries,
            connection: watch::channel(ConnectionState::Connected).0,
            retry: tokio::sync::Notify::new(),
            reopen: Mutex::new(Reopen::default()),
            timing: Timing::default(),
            replaced: std::sync::atomic::AtomicU64::new(0),
            owned: false,
        }
    }

    /// Page in what the shown snapshot's windows leave out, oldest entries
    /// last to arrive but first in place: the root's for the terminal's
    /// ledger, others for their agents' views. Abandoned when the projection
    /// is replaced first; a failed page leaves that transcript as it was.
    fn backfill(self: &Arc<Self>, backfill: Backfill) {
        let link = self.clone();
        let (id, replaced) = {
            let state = self.state.lock().unwrap();
            (
                state.id.clone(),
                self.replaced.load(std::sync::atomic::Ordering::SeqCst),
            )
        };
        tokio::spawn(async move {
            let Backfill { windows, mut root } = backfill;
            for (name, epoch, start) in windows {
                let is_root = name == bruh_agents::ROOT;
                let Ok(entries) = entries_before(&link.client, &id, &name, epoch, start).await
                else {
                    if is_root {
                        root.take();
                    }
                    continue;
                };
                let items: Vec<bruh_core::Item> = entries
                    .iter()
                    .filter_map(proto_conv::entry_to_item)
                    .collect();
                {
                    let mut state = link.state.lock().unwrap();
                    if link.replaced.load(std::sync::atomic::Ordering::SeqCst) != replaced {
                        return;
                    }
                    if state.windows.get(&name) != Some(&epoch) {
                        continue;
                    }
                    state.windows.remove(&name);
                    // The root's earlier history is the terminal's ledger's
                    // alone: the cache serves views of other agents, and
                    // settled entries are never enriched that late.
                    if !is_root {
                        if let Some(transcript) = state.transcripts.get_mut(&name) {
                            transcript.items.splice(0..0, items);
                            transcript.revision += 1;
                        }
                        drop(state);
                        link.agents.send_modify(|v| *v += 1);
                        continue;
                    }
                }
                if let Some(root) = root.take() {
                    let _ = root.send(items);
                }
            }
        });
    }

    fn reopening(self, reopen: Reopen) -> Self {
        *self.reopen.lock().unwrap() = reopen;
        self
    }

    fn timed(mut self, timing: Timing) -> Self {
        self.timing = timing;
        self
    }

    fn owning(mut self, owned: bool) -> Self {
        self.owned = owned;
        self
    }

    fn id(&self) -> String {
        self.state.lock().unwrap().id.clone()
    }

    fn session_path(&self) -> Option<PathBuf> {
        self.state.lock().unwrap().session_path.clone()
    }

    fn route_for(&self, generation: u64) -> Option<(String, u64)> {
        let state = self.state.lock().unwrap();
        (generation == state.snapshot.generation)
            .then(|| (state.id.clone(), generation - state.generation_base))
    }

    fn switch(&self, generation: u64, path: PathBuf) -> bool {
        let opening = async {
            self.online()?;
            if self.recovering.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(false);
            }
            let Some((id, _)) = self.route_for(generation) else {
                return Ok(false);
            };
            let path = std::path::absolute(path)?;
            let shown = self.state.lock().unwrap().session_path.as_deref() == Some(path.as_path());
            let target = if shown {
                id.clone()
            } else {
                self.client
                    .create_conversation(pb::CreateConversationRequest {
                        path: Some(path.display().to_string()),
                        ..Default::default()
                    })
                    .await
                    .map_err(rpc_err)?
                    .into_owned()
                    .id
            };
            let reload = target == id;
            let (stream, snapshot) = watch_snapshot(&self.client, &target).await?;
            let (stream, snapshot) =
                hydrate_or_refresh(&self.client, &target, stream, snapshot).await?;
            anyhow::ensure!(
                State::from_snapshot(&snapshot).is_some(),
                "snapshot contains no root status"
            );
            let (accepted, ready) = tokio::sync::oneshot::channel();
            self.switches
                .send(SwitchRequest {
                    id: target,
                    generation,
                    reload,
                    stream,
                    snapshot,
                    accepted,
                })
                .map_err(|_| anyhow::anyhow!("the attached watch is no longer running"))?;
            ready
                .await
                .context("the attached watch ended before accepting the session")
        };
        // Bounded as reconnecting is: the terminal waits for this.
        let result = self.block_on(async {
            tokio::time::timeout(self.timing.attempt, opening)
                .await
                .unwrap_or_else(|_| {
                    bail!(
                        "the daemon did not open it within {}",
                        bruh_core::fmt::duration(self.timing.attempt)
                    )
                })
        });
        match result {
            Ok(accepted) => accepted,
            Err(error) => {
                let _ = self.news.send(News::Event(Event::Notice {
                    source: "session".into(),
                    message: format!("could not open the session: {error}"),
                }));
                false
            }
        }
    }

    fn apply(
        &self,
        message: pb::WatchResponse,
        tasks: &EventTx,
    ) -> Option<tokio::sync::oneshot::Receiver<()>> {
        let seq = message.seq;
        let applied = self.apply_update(message, tasks);
        if seq > 0 {
            let mut state = self.state.lock().unwrap();
            state.applied_seq = state.applied_seq.max(seq);
        }
        self.applied.send_replace(());
        applied
    }

    /// Wait for the terminal to take a replacement snapshot; false when it is
    /// gone. Meanwhile a request does not wait to see its own updates applied,
    /// and any session switch that races with the unapplied snapshot is
    /// rejected instead of deadlocking the pump and UI threads.
    async fn recovered(
        &self,
        mut applied: tokio::sync::oneshot::Receiver<()>,
        dropped: &mut watch::Receiver<()>,
        switches: &mut mpsc::UnboundedReceiver<SwitchRequest>,
    ) -> bool {
        use std::sync::atomic::Ordering;
        self.recovering.store(true, Ordering::SeqCst);
        self.applied.send_replace(());
        let taken = loop {
            tokio::select! {
                _ = &mut applied => break true,
                _ = dropped.changed() => break false,
                Some(request) = switches.recv() => {
                    let _ = request.accepted.send(false);
                }
            }
        };
        self.recovering.store(false, Ordering::SeqCst);
        taken
    }

    /// Before a request that changes the conversation: until its response
    /// says which updates are its own, apply none, so the agent's reaction
    /// cannot overtake them. Every `requesting` is followed by `caught_up`
    /// or `release`.
    fn requesting(&self) {
        *self.hold.lock().unwrap() = Hold::Request;
    }

    /// Wait until this terminal has applied every update a request to
    /// conversation `id` published, as `seq` from its response says. In
    /// process, what the terminal queues is in the queue it draws at once;
    /// attached, it is once the daemon's update about it has been applied.
    ///
    /// `queued` says the request queued something the terminal will draw;
    /// later updates then also wait for its next frame boundary: see `held`.
    fn caught_up(&self, id: &str, seq: Option<u64>, queued: bool) {
        let Some(seq) = seq else {
            self.release();
            return;
        };
        *self.hold.lock().unwrap() = Hold::Through(seq);
        self.released.notify_waiters();
        // Subscribed before checking, so no update between them is missed.
        let mut applied = self.applied.subscribe();
        let reached = || {
            let state = self.state.lock().unwrap();
            !self.connection.borrow().is_connected()
                || state.id != id
                || state.applied_seq >= seq
                || self.recovering.load(std::sync::atomic::Ordering::SeqCst)
        };
        if !reached() {
            self.block_on(async {
                let _ = tokio::time::timeout(CATCH_UP, async {
                    while applied.changed().await.is_ok() {
                        if reached() {
                            return;
                        }
                    }
                })
                .await;
            });
        }
        if !queued {
            self.release();
        }
    }

    fn release(&self) {
        let held = std::mem::replace(&mut *self.hold.lock().unwrap(), Hold::Free);
        if held != Hold::Free {
            self.released.notify_waiters();
        }
    }

    /// Wait to apply update `seq` while it is past this terminal's own last
    /// request and the terminal has reached no frame boundary since: see
    /// `Queue::frame_boundary`. Bounded, for a terminal that is not drawing.
    async fn held(&self, seq: u64) {
        let deadline = tokio::time::Instant::now() + HOLD;
        loop {
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            let waits = match *self.hold.lock().unwrap() {
                Hold::Free => false,
                // A heartbeat or replacement snapshot carries no sequence.
                Hold::Request => seq > 0,
                Hold::Through(held) => seq > held,
            };
            if !waits {
                return;
            }
            if tokio::time::timeout_at(deadline, released).await.is_err() {
                self.release();
                return;
            }
        }
    }

    fn apply_update(
        &self,
        message: pb::WatchResponse,
        tasks: &EventTx,
    ) -> Option<tokio::sync::oneshot::Receiver<()>> {
        let update = message.update?;
        match update {
            Update::Agent(agent_update) => {
                if agent_update.agent.is_empty() || agent_update.agent == bruh_agents::ROOT {
                    self.apply_root(*agent_update);
                } else {
                    self.apply_child(*agent_update);
                }
            }
            Update::DeletedAgents(deleted) => {
                self.state.lock().unwrap().deleted_agents = deleted
                    .agents
                    .iter()
                    .map(proto_conv::deleted_agent_from_proto)
                    .collect();
                self.agents.send_modify(|v| *v += 1);
            }
            Update::Removed(removed) => {
                let mut state = self.state.lock().unwrap();
                state
                    .agents
                    .retain(|entry| !removed.names.contains(&entry.name));
                state
                    .transcripts
                    .retain(|name, _| !removed.names.contains(name));
                state
                    .agent_deliveries
                    .retain(|name, _| !removed.names.contains(name));
                state
                    .windows
                    .retain(|name, _| !removed.names.contains(name));
                state
                    .computers
                    .retain(|name, _| !removed.names.contains(name));
                drop(state);
                self.agents.send_modify(|v| *v += 1);
            }
            Update::Title(title) => {
                let (path, generation) = {
                    let mut state = self.state.lock().unwrap();
                    state.title = (!title.title.is_empty()).then(|| title.title.clone());
                    state.title_revision = title.revision;
                    (
                        state.session_path.clone().unwrap_or_default(),
                        state.snapshot.generation,
                    )
                };
                let _ = self.news.send(News::Event(Event::SessionNameChanged {
                    path,
                    generation,
                    revision: title.revision,
                    name: (!title.title.is_empty()).then_some(title.title),
                }));
            }
            Update::Inbox(inbox) => {
                self.state.lock().unwrap().set_inbox(&inbox);
            }
            Update::Commands(commands) => {
                let (names, statuses) = proto_conv::commands_from_proto(&commands);
                let mut state = self.state.lock().unwrap();
                state.command_names = names;
                state.plugin_statuses = statuses;
                drop(state);
                self.commands.send_modify(|v| *v += 1);
            }
            Update::SessionSwitch(sw) => {
                self.apply_session_switch(&sw);
            }
            Update::Task(task) => {
                let (event, tally, elapsed) = proto_conv::task_update_from_proto(&task);
                {
                    let mut state = self.state.lock().unwrap();
                    state.tally = tally;
                    if let Some((id, d)) = elapsed {
                        state.elapsed.insert(id, d);
                    }
                }
                self.tasks.send_replace(());
                let _ = tasks.send(event);
            }
            Update::TaskTally(tally) => {
                self.state.lock().unwrap().tally = proto_conv::tally_from_proto(Some(&tally));
                self.tasks.send_replace(());
            }
            Update::TaskList(list) => {
                let (tasks, omitted) = proto_conv::task_list_from_proto(&list);
                self.state.lock().unwrap().task_list = (tasks, omitted, Instant::now());
                self.tasks.send_replace(());
            }
            Update::Secrets(secrets) => {
                self.state.lock().unwrap().secrets = proto_conv::secret_state_from_proto(&secrets);
                self.secrets.send_modify(|v| *v += 1);
            }
            Update::Mcp(list) => {
                let servers = mcp_from_proto(&list.servers);
                let mut state = self.state.lock().unwrap();
                for server in servers.iter() {
                    if let bruh_tui::McpRuntimeState::Authorizing(Some(url)) = &server.state
                        && state.mcp_logins.remove(&server.id)
                    {
                        let url = url.clone();
                        tokio::task::spawn_blocking(move || {
                            let _ = crate::open_browser(&url);
                        });
                    }
                }
                state.mcp = servers;
            }
            Update::Snapshot(snapshot) => return self.replace_snapshot(*snapshot),
            Update::Browsers(list) => {
                self.state.lock().unwrap().browsers = browsers_from_proto(&list);
                self.browsers.send_modify(|v| *v += 1);
            }
            // The terminal does not show the session panel yet (docs/specs/panel.md).
            Update::Heartbeat(_) | Update::Panel(_) => {}
        }
        None
    }

    fn replace_snapshot(
        &self,
        snapshot: pb::Snapshot,
    ) -> Option<tokio::sync::oneshot::Receiver<()>> {
        self.replace_snapshot_for(snapshot, Replace::Resync, None)
    }

    /// `earlier` is the terminal's side of history this snapshot's window
    /// leaves out, when it is being paged in.
    fn replace_snapshot_for(
        &self,
        snapshot: pb::Snapshot,
        replace: Replace,
        earlier: Option<bruh_tui::link::Earlier>,
    ) -> Option<tokio::sync::oneshot::Receiver<()>> {
        let root = snapshot.agents.first()?;
        let status = root.status.as_option()?;
        let (applied, ready) = tokio::sync::oneshot::channel();
        // A new route numbers turns and generations from where this terminal
        // has been, so nothing aimed at the old one can reach it.
        let reloaded = matches!(replace, Replace::Reload);
        let (id, rebase, switched, reconnected, switched_to) = match replace {
            Replace::Resync | Replace::Reload => (None, None, false, None, None),
            Replace::Switch {
                id,
                stopped,
                switched_to,
            } => (Some(id), Some(stopped), true, None, switched_to),
            Replace::Reconnect {
                id,
                stopped,
                reconnected,
            } => (Some(id), Some(stopped), false, Some(reconnected), None),
        };
        let rebased = rebase.is_some();
        let recovery = {
            let mut state = self.state.lock().unwrap();
            let mut next = State::from_snapshot(&snapshot)?;
            let switch_from = switched.then(|| state.session_path.clone().unwrap_or_default());
            next.id = id.unwrap_or_else(|| state.id.clone());
            next.generation_base = if rebased {
                state.snapshot.generation + 1
            } else {
                state.generation_base
            };
            next.turn_base = rebase.map_or(state.turn_base, |stopped| {
                state.turn_highwater.max(stopped) + 1
            });
            next.turn_highwater = state.turn_highwater.max(next.frontend_turn().unwrap_or(0));
            next.snapshot.generation += next.generation_base;
            for action in &mut next.snapshot.actions {
                action.generation += next.generation_base;
            }
            for input in &mut next.pending {
                if let PendingInput::Action(action) = input {
                    action.generation += next.generation_base;
                }
            }
            next.delivery = next
                .delivery
                .take()
                .map(|delivery| next.translate_delivery(delivery));
            next.agent_deliveries = std::mem::take(&mut next.agent_deliveries)
                .into_iter()
                .map(|(name, delivery)| (name, next.translate_delivery(delivery)))
                .collect();
            for (name, transcript) in &mut next.transcripts {
                transcript.revision = state.transcripts.get(name).map_or(1, |t| t.revision + 1);
            }
            *state = next;
            self.replaced
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            bruh_tui::link::Recovery {
                switch_from,
                switched_to,
                reloaded,
                items: transcript_items(root),
                human_turns: snapshot.human_turns.unwrap_or(0) as usize,
                settings: state.settings.clone(),
                cwd: PathBuf::from(&status.cwd),
                context_files: snapshot.context_files.iter().map(PathBuf::from).collect(),
                cost: state.cost,
                context_measured: status.context_tokens.is_some(),
                running_turn: state.frontend_turn(),
                phase: state.phase,
                streaming_text: root.streaming_text.clone(),
                streaming_reasoning: root.streaming_reasoning.clone(),
                title: (!snapshot.title.is_empty()).then_some(snapshot.title),
                title_revision: snapshot.title_revision,
                applied: Some(applied),
                reconnected,
                earlier,
            }
        };
        // A held sequence numbers the conversation or stream this replaced.
        if rebased {
            self.release();
        }
        self.agents.send_modify(|v| *v += 1);
        self.commands.send_modify(|v| *v += 1);
        self.secrets.send_modify(|v| *v += 1);
        self.browsers.send_modify(|v| *v += 1);
        self.recoveries.send(recovery).ok()?;
        Some(ready)
    }

    /// Enrich a settled exchange in the cache without emitting a second live
    /// completion (an Item after ToolEnd may add images or presentation).
    fn record_item(&self, name: &str, item: &bruh_core::Item) -> bool {
        let mut state = self.state.lock().unwrap();
        let transcript = state
            .transcripts
            .entry(name.to_string())
            .or_insert_with(|| bruh_tui::link::AgentTranscript {
                revision: 0,
                items: Vec::new(),
            });
        let existing = match item {
            bruh_core::Item::ToolCall { id, .. } => transcript
                .items
                .iter_mut()
                .find(|i| matches!(i, bruh_core::Item::ToolCall { id: old, .. } if old == id)),
            bruh_core::Item::ToolResult { id, .. } => transcript
                .items
                .iter_mut()
                .find(|i| matches!(i, bruh_core::Item::ToolResult { id: old, .. } if old == id)),
            _ => None,
        };
        if let Some(existing) = existing {
            if existing != item {
                *existing = item.clone();
                transcript.revision += 1;
            }
            false
        } else {
            transcript.items.push(item.clone());
            transcript.revision += 1;
            true
        }
    }

    fn apply_root(&self, update: pb::AgentUpdate) {
        let Some(change) = update.change else {
            return;
        };
        match change {
            Change::Delta(delta) => {
                let ev = match delta.kind.as_known() {
                    Some(pb::delta::Kind::KIND_REASONING) => Event::ReasoningDelta(delta.text),
                    _ => Event::TextDelta(delta.text),
                };
                let _ = self.news.send(News::Event(ev));
            }
            Change::Entry(entry) => {
                let Some(item) = proto_conv::entry_to_item(&entry) else {
                    return;
                };
                if !self.record_item(bruh_agents::ROOT, &item)
                    || entry.failed_attempt.unwrap_or(false)
                {
                    return;
                }
                let event = match item {
                    bruh_core::Item::ToolResult {
                        synthetic: Some(_), ..
                    } => return,
                    bruh_core::Item::ToolResult {
                        id,
                        output,
                        output_kind,
                        metadata,
                        elapsed,
                        is_error,
                        presentation,
                        ..
                    } => Event::ToolEnd {
                        id,
                        output,
                        output_kind,
                        metadata: Box::new(metadata),
                        elapsed,
                        is_error,
                        presentation,
                    },
                    item => Event::Item(item),
                };
                let _ = self.news.send(News::Event(event));
            }
            Change::Status(status) => {
                let mut events = Vec::new();
                let mut started_turn = None;
                {
                    let mut state = self.state.lock().unwrap();
                    if state.set_computer(bruh_agents::ROOT, &status) {
                        // Its indicator is read with the table's.
                        self.agents.send_modify(|v| *v += 1);
                    }
                    if let Some(inbox) = status.inbox.as_option() {
                        state.set_inbox(inbox);
                    }
                    state.cost = proto_conv::cost_from_proto(status.cost.as_option());
                    state.cwd = PathBuf::from(&status.cwd);
                    if let Some(turn) = status.running_turn
                        && state.running_turn != Some(turn)
                    {
                        state.running_turn = Some(turn);
                        let turn = state.frontend_turn().unwrap();
                        state.turn_highwater = state.turn_highwater.max(turn);
                        started_turn = Some(turn);
                    }
                    if let Some(usage) = status.last_step_usage.as_option() {
                        let u = Usage {
                            input: usage.input,
                            cached_input: usage.cached_input,
                            cache_write: usage.cache_write,
                            output: usage.output,
                            reasoning: usage.reasoning,
                        };
                        // Exact where the daemon sends it: the step's rate
                        // is derived from these, as in process.
                        let elapsed = usage.elapsed_ns.map_or_else(
                            || Duration::from_millis(usage.elapsed_ms),
                            Duration::from_nanos,
                        );
                        let ttft = match (usage.ttft_ns, usage.ttft_ms) {
                            (Some(ns), _) => Some(Duration::from_nanos(ns)),
                            (None, ms) => ms.map(Duration::from_millis),
                        };
                        events.push(if usage.auxiliary {
                            Event::AuxiliaryUsage {
                                usage: u,
                                elapsed,
                                ttft,
                            }
                        } else {
                            Event::Usage {
                                usage: u,
                                elapsed,
                                ttft,
                                // The web protocol puts it on the reasoning entry.
                                thinking: Vec::new(),
                            }
                        });
                    }
                    if let Some(provider) = status
                        .provider
                        .as_option()
                        .map(bruh_web::provider_identity::from_proto)
                    {
                        let next_settings = Settings {
                            provider,
                            model: status.model.clone(),
                            effort: (!status.effort.is_empty()).then(|| status.effort.clone()),
                        };
                        if next_settings != state.settings {
                            state.settings = next_settings.clone();
                            events.push(Event::SettingsChanged(next_settings));
                        }
                    }
                    if let Some(mut finished) = status
                        .action_finished
                        .as_option()
                        .and_then(proto_conv::action_finished_from_proto)
                    {
                        if let Event::ActionFinished { action, .. } = &mut finished {
                            action.generation += state.generation_base;
                        }
                        events.push(finished);
                    }
                    let next_phase = status
                        .phase
                        .as_known()
                        .map_or(Phase::Idle, proto_conv::phase_from_proto);
                    if next_phase != state.phase {
                        state.phase = next_phase;
                        events.push(Event::Phase(next_phase));
                    }
                    match status
                        .activity
                        .as_option()
                        .and_then(|c| Some((c.id.as_deref().filter(|id| !id.is_empty())?, c)))
                    {
                        Some((id, call)) if state.active_call_id.as_deref() != Some(id) => {
                            state.active_call_id = Some(id.to_string());
                            events.push(Event::ToolStart {
                                id: id.to_string(),
                                name: call.tool.clone(),
                                args: call.args.clone(),
                                of: call.of.unwrap_or(1).max(1) as usize,
                            });
                        }
                        None => state.active_call_id = None,
                        _ => {}
                    }
                }
                if let Some(turn) = started_turn {
                    let _ = self.news.send(News::Started(turn));
                }
                for ev in events {
                    let _ = self.news.send(News::Event(ev));
                }
            }
            Change::Notice(notice) => {
                if let Some(retry) = notice.retry.as_option() {
                    let _ = self.news.send(News::Event(Event::Retry {
                        attempt: retry.attempt,
                        max_retries: retry.max_retries,
                        delay: Duration::from_millis(retry.delay_ms),
                        error: retry.error.clone(),
                        reset_output: retry.reset_output,
                    }));
                } else if let Some(stop) = notice.stop_evaluated.as_option() {
                    let outcome = stop.outcome.as_known().map_or(
                        bruh_core::stop::StopOutcome::Failed,
                        proto_conv::stop_outcome_from_proto,
                    );
                    let _ = self.news.send(News::Event(Event::StopEvaluated {
                        source: stop.source.clone(),
                        outcome,
                        message: stop.message.clone(),
                    }));
                } else if notice.repaired.unwrap_or(false) {
                    let _ = self.news.send(News::Event(Event::Repaired(notice.text)));
                } else if notice.core_error {
                    let _ = self.news.send(News::Event(Event::Error(notice.text)));
                } else if let Some(source) = notice.source.filter(|s| !s.is_empty()) {
                    let prefix = format!("{source}: ");
                    let message = notice
                        .text
                        .strip_prefix(&prefix)
                        .unwrap_or(&notice.text)
                        .to_string();
                    let _ = self
                        .news
                        .send(News::Event(Event::Notice { source, message }));
                } else {
                    let _ = self.news.send(News::Event(Event::Notice {
                        source: "daemon".into(),
                        message: notice.text,
                    }));
                }
            }
            Change::Progress(p) => {
                let _ = self.news.send(News::Event(Event::Progress {
                    purpose: p.purpose,
                    completed: p.completed as usize,
                    total: p.total as usize,
                }));
            }
            Change::NestedCall(call) => {
                let _ = self.news.send(News::Event(Event::NestedCall {
                    id: call.id,
                    index: call.index as usize,
                    name: call.name,
                    args: call.args,
                    state: if call.finished {
                        bruh_core::event::NestedState::Finished {
                            is_error: call.is_error,
                            elapsed: call.elapsed_ns.map(Duration::from_nanos),
                        }
                    } else {
                        bruh_core::event::NestedState::Started
                    },
                }));
            }
            Change::TurnEnded(ended) => {
                let phase = ended
                    .phase
                    .and_then(|p| p.as_known())
                    .map_or(Phase::Idle, proto_conv::phase_from_proto);
                {
                    let mut state = self.state.lock().unwrap();
                    state.running_turn = None;
                    state.phase = phase;
                }
                let stopped =
                    ended.reason.as_known() == Some(pb::turn_ended::Reason::REASON_STOPPED);
                let interrupted = stopped.then(|| {
                    ended
                        .interrupted
                        .iter()
                        .filter_map(proto_conv::entry_to_item)
                        .collect()
                });
                let error = (!ended.error.is_empty()).then_some(ended.error);
                let cost = proto_conv::cost_from_proto(ended.cost.as_option());
                let _ = self.news.send(News::Ended(Ended {
                    error,
                    interrupted,
                    phase,
                    cost,
                }));
            }
            Change::Delivery(del) => {
                let mut state = self.state.lock().unwrap();
                let snapshot = state.translate_delivery(proto_conv::delivery_from_proto(&del));
                state.delivery = Some(snapshot.clone());
                drop(state);
                let _ = self.news.send(News::Event(Event::Delivery(snapshot)));
            }
        }
    }

    fn apply_child(&self, update: pb::AgentUpdate) {
        let name = update.agent;
        let Some(change) = update.change else {
            return;
        };
        match change {
            Change::Entry(entry) => {
                if let Some(item) = proto_conv::entry_to_item(&entry) {
                    self.record_item(&name, &item);
                    self.agents.send_modify(|v| *v += 1);
                }
            }
            Change::Status(status) => {
                let entry = proto_conv::agent_entry_from_proto(&status);
                let mut state = self.state.lock().unwrap();
                state.set_computer(&name, &status);
                state.transcripts.entry(name.clone()).or_insert_with(|| {
                    bruh_tui::link::AgentTranscript {
                        revision: 0,
                        items: Vec::new(),
                    }
                });
                if let Some(existing) = state.agents.iter_mut().find(|a| a.name == name) {
                    *existing = entry;
                } else {
                    state.agents.push(entry);
                }
                drop(state);
                self.agents.send_modify(|v| *v += 1);
            }
            Change::Delivery(del) => {
                let mut state = self.state.lock().unwrap();
                let snapshot = state.translate_delivery(proto_conv::delivery_from_proto(&del));
                state.agent_deliveries.insert(name, snapshot);
                self.agents.send_modify(|v| *v += 1);
            }
            _ => {}
        }
    }

    fn apply_session_switch(&self, sw: &pb::SessionSwitch) {
        use bruh_core::switching::{SwitchPhase, SwitchProgress};
        let Some(state) = sw.state.as_known() else {
            return;
        };
        let phase = match state {
            pb::SessionSwitchState::SESSION_SWITCH_STATE_PREPARING => SwitchPhase::Preparing,
            pb::SessionSwitchState::SESSION_SWITCH_STATE_CLOSING => SwitchPhase::Closing,
            pb::SessionSwitchState::SESSION_SWITCH_STATE_SWITCHED => {
                let _ = self.news.send(News::Event(Event::SessionSwitch(None)));
                return;
            }
            pb::SessionSwitchState::SESSION_SWITCH_STATE_FAILED => {
                let _ = self.news.send(News::Event(Event::SessionSwitch(None)));
                return;
            }
            pb::SessionSwitchState::SESSION_SWITCH_STATE_UNSPECIFIED => return,
        };
        let _ = self
            .news
            .send(News::Event(Event::SessionSwitch(Some(SwitchProgress {
                phase,
                target_id: sw.target_conversation_id.clone(),
                target_label: sw.target_label.clone(),
                remaining_ms: sw.remaining_ms,
                total_ms: sw.total_ms,
                processes: sw.processes as usize,
                active_agents: sw.active_agents as usize,
                error: (!sw.error.is_empty()).then(|| sw.error.clone()),
            }))));
    }

    fn notice(&self, message: String) {
        let _ = self.news.send(News::Event(Event::Notice {
            source: "daemon".into(),
            message,
        }));
    }

    fn block_on<F: std::future::Future>(&self, fut: F) -> F::Output {
        tokio::task::block_in_place(|| self.handle.block_on(fut))
    }
}

impl Link {
    /// Apply one Watch stream until it is lost or the terminal goes. Session
    /// switches replace the stream; lag resynchronizes it.
    async fn follow(
        &self,
        mut stream: WatchStream,
        elsewhere: &mut Elsewhere,
        tasks: &EventTx,
        switches: &mut mpsc::UnboundedReceiver<SwitchRequest>,
    ) -> Follow {
        let quiet = || tokio::time::Instant::now() + self.timing.stall;
        let mut deadline = quiet();
        loop {
            tokio::select! {
                biased;
                _ = elsewhere.dropped.changed() => return Follow::Dropped,
                // Commit belongs only to this stream owner: no old update can be
                // projected after its route has been replaced.
                Some(request) = switches.recv() => {
                    // A caller that gave up waiting must not find its session
                    // selected later.
                    if request.accepted.is_closed() || self.route_for(request.generation).is_none() {
                        let _ = request.accepted.send(false);
                        continue;
                    }
                    let stopped = *elsewhere.stop.borrow_and_update();
                    elsewhere.maintenance.borrow_and_update();
                    let replace = if request.reload {
                        Replace::Reload
                    } else {
                        Replace::Switch {
                            id: request.id,
                            stopped,
                            switched_to: None,
                        }
                    };
                    let Some(applied) = self.replace_snapshot_for(
                        request.snapshot,
                        replace,
                        None,
                    ) else {
                        let _ = request.accepted.send(false);
                        self.refused("could not apply the selected session".into());
                        continue;
                    };
                    stream = request.stream;
                    // Opened as recorded: a daemon that loses it opens it so again.
                    self.reopen.lock().unwrap().options = None;
                    let _ = request.accepted.send(true);
                    if !self.recovered(applied, &mut elsewhere.dropped, switches).await {
                        return Follow::Dropped;
                    }
                    deadline = quiet();
                }
                changed = elsewhere.stop.changed() => {
                    if changed.is_err() {
                        return Follow::Dropped;
                    }
                    let turn = *elsewhere.stop.borrow_and_update();
                    let route = {
                        let state = self.state.lock().unwrap();
                        (turn > state.turn_base).then(|| (state.id.clone(), turn - state.turn_base))
                    };
                    let Some((id, wire_turn)) = route else {
                        // Stopper.stop also bumps maintenance. Do not let the
                        // companion of an old-session stop cancel the new root.
                        elsewhere.maintenance.borrow_and_update();
                        continue;
                    };
                    let stop = self.client.stop(pb::StopRequest {
                        conversation_id: id,
                        turn: Some(wire_turn),
                        ..Default::default()
                    });
                    if let Err(error) = self.answer(stop).await {
                        self.refused(format!("could not stop turn {turn}: {error:#}"));
                    }
                }
                changed = elsewhere.maintenance.changed() => {
                    if changed.is_err() {
                        return Follow::Dropped;
                    }
                    elsewhere.maintenance.borrow_and_update();
                    let stale_stop = elsewhere.stop.has_changed().unwrap_or(false)
                        && *elsewhere.stop.borrow() <= self.state.lock().unwrap().turn_base;
                    if stale_stop {
                        elsewhere.stop.borrow_and_update();
                        continue;
                    }
                    let stop = self.client.stop(pb::StopRequest {
                        conversation_id: self.id(),
                        maintenance_only: Some(true),
                        ..Default::default()
                    });
                    if let Err(error) = self.answer(stop).await {
                        self.notice(format!("could not cancel maintenance: {error:#}"));
                    }
                }
                message = stream.message() => {
                    let mut message = match message {
                        Ok(Some(message)) => message.to_owned_message(),
                        Ok(None) => {
                            return Follow::Lost("the daemon closed the conversation's stream".into());
                        }
                        Err(error) => return Follow::Lost(describe(&error)),
                    };
                    tokio::select! {
                        _ = self.held(message.seq) => {},
                        _ = elsewhere.dropped.changed() => return Follow::Dropped,
                    }
                    let switched_target = match &message.update {
                        Some(Update::SessionSwitch(sw))
                            if sw.state.as_known()
                                == Some(pb::SessionSwitchState::SESSION_SWITCH_STATE_SWITCHED)
                                && !sw.target_conversation_id.is_empty() =>
                        {
                            Some((sw.target_conversation_id.clone(), sw.target_label.clone()))
                        }
                        Some(Update::Snapshot(snapshot)) => snapshot
                            .session_switch
                            .as_option()
                            .filter(|sw| {
                                sw.state.as_known()
                                    == Some(pb::SessionSwitchState::SESSION_SWITCH_STATE_SWITCHED)
                                    && !sw.target_conversation_id.is_empty()
                            })
                            .map(|sw| (sw.target_conversation_id.clone(), sw.target_label.clone())),
                        _ => None,
                    };
                    if let Some((target_id, target_label)) = switched_target {
                        let _ = self.news.send(News::Event(Event::SessionSwitch(None)));
                        let opened = tokio::select! {
                            opened = async {
                                let (target_stream, target_snapshot) = watch_snapshot(&self.client, &target_id).await?;
                                hydrate_or_refresh(&self.client, &target_id, target_stream, target_snapshot).await
                            } => opened,
                            _ = elsewhere.dropped.changed() => return Follow::Dropped,
                        };
                        match opened {
                            Ok((target_stream, target_snapshot)) => {
                                let stopped = *elsewhere.stop.borrow_and_update();
                                elsewhere.maintenance.borrow_and_update();
                                if let Some(applied) = self.replace_snapshot_for(
                                    target_snapshot,
                                    Replace::Switch {
                                        id: target_id,
                                        stopped,
                                        switched_to: Some(target_label),
                                    },
                                    None,
                                ) {
                                    stream = target_stream;
                                    self.reopen.lock().unwrap().options = None;
                                    if !self.recovered(applied, &mut elsewhere.dropped, switches).await {
                                        return Follow::Dropped;
                                    }
                                    deadline = quiet();
                                    continue;
                                }
                                return Follow::Lost("switched session snapshot had no root status".into());
                            }
                            Err(error) => {
                                return Follow::Lost(format!("could not follow session switch: {error:#}"));
                            }
                        }
                    }
                    match message.update.take() {
                        Some(Update::Snapshot(snapshot)) => {
                            if let Some(sw) = snapshot.session_switch.as_option() {
                                self.apply_session_switch(sw);
                            }
                            let id = self.id();
                            let refreshed = tokio::select! {
                                refreshed = hydrate_or_refresh(&self.client, &id, stream, *snapshot) => refreshed,
                                _ = elsewhere.dropped.changed() => return Follow::Dropped,
                            };
                            match refreshed {
                                Ok((fresh_stream, snapshot)) => {
                                    stream = fresh_stream;
                                    message.update = Some(Update::Snapshot(Box::new(snapshot)));
                                }
                                Err(error) => {
                                    return Follow::Lost(format!("could not resynchronize: {error:#}"));
                                }
                            }
                        }
                        update => message.update = update,
                    }
                    if let Some(applied) = self.apply(message, tasks)
                        && !self.recovered(applied, &mut elsewhere.dropped, switches).await
                    {
                        return Follow::Dropped;
                    }
                    deadline = quiet();
                }
                // Last, so an update already waiting is never mistaken for
                // silence after a slow stop or a long recovery.
                _ = tokio::time::sleep_until(deadline) => {
                    return Follow::Lost(format!(
                        "no word from the daemon for {}",
                        bruh_core::fmt::duration(self.timing.stall)
                    ));
                }
            }
        }
    }

    /// Restore a lost stream: try at once, then back off, until a fresh Watch
    /// and its snapshot are in hand or the terminal goes. Meanwhile nothing
    /// the terminal asks for is sent or kept: a stop is not delivered later,
    /// a session switch is refused.
    ///
    /// Returns the new stream and the barrier the terminal acknowledges once
    /// it has shown the conversation again.
    async fn reconnect(
        &self,
        mut error: String,
        elsewhere: &mut Elsewhere,
        switches: &mut mpsc::UnboundedReceiver<SwitchRequest>,
    ) -> Option<(WatchStream, tokio::sync::oneshot::Receiver<()>)> {
        let since = Instant::now();
        let cause = error.clone();
        let epoch = self.state.lock().unwrap().root_epoch;
        // What was held numbers updates of the stream that is gone, and a
        // request waiting to see its own will not see them on it.
        self.release();
        self.connection.send_replace(ConnectionState::Reconnecting {
            error: error.clone(),
            attempts: 0,
            since,
            retry_at: Some(since),
        });
        self.applied.send_replace(());
        let mut attempts = 0u32;
        let mut lost = false;
        loop {
            let at = tokio::time::Instant::now() + self.timing.backoff(attempts);
            self.connection.send_replace(if lost {
                ConnectionState::Lost {
                    error: error.clone(),
                    since,
                }
            } else {
                ConnectionState::Reconnecting {
                    error: error.clone(),
                    attempts,
                    since,
                    retry_at: Some(at.into_std()),
                }
            });
            loop {
                tokio::select! {
                    biased;
                    _ = elsewhere.dropped.changed() => return None,
                    Some(request) = switches.recv() => {
                        let _ = request.accepted.send(false);
                    }
                    changed = elsewhere.stop.changed() => {
                        if changed.is_err() {
                            return None;
                        }
                        self.unsent_stop(*elsewhere.stop.borrow_and_update());
                    }
                    changed = elsewhere.maintenance.changed() => {
                        if changed.is_err() {
                            return None;
                        }
                        elsewhere.maintenance.borrow_and_update();
                    }
                    _ = self.retry.notified() => break,
                    _ = tokio::time::sleep_until(at), if !lost => break,
                }
            }
            attempts += 1;
            self.connection.send_replace(ConnectionState::Reconnecting {
                error: error.clone(),
                attempts,
                since,
                retry_at: None,
            });
            let attempt = tokio::time::timeout(self.timing.attempt, self.reattach());
            tokio::pin!(attempt);
            let outcome = loop {
                tokio::select! {
                    biased;
                    _ = elsewhere.dropped.changed() => return None,
                    Some(request) = switches.recv() => {
                        let _ = request.accepted.send(false);
                    }
                    changed = elsewhere.stop.changed() => {
                        if changed.is_err() {
                            return None;
                        }
                        self.unsent_stop(*elsewhere.stop.borrow_and_update());
                    }
                    changed = elsewhere.maintenance.changed() => {
                        if changed.is_err() {
                            return None;
                        }
                        elsewhere.maintenance.borrow_and_update();
                    }
                    outcome = &mut attempt => break outcome,
                }
            };
            let found = match outcome {
                Ok(Ok(found)) => found,
                Ok(Err(failure)) => {
                    lost = fatal(&failure);
                    error = format!("{failure:#}");
                    continue;
                }
                Err(_) => {
                    lost = false;
                    error = format!(
                        "no answer within {}",
                        bruh_core::fmt::duration(self.timing.attempt)
                    );
                    continue;
                }
            };
            let reopened = !found.replaced
                && epoch != 0
                && found
                    .snapshot
                    .agents
                    .first()
                    .is_some_and(|root| root.transcript_epoch != epoch);
            let stopped = *elsewhere.stop.borrow_and_update();
            elsewhere.maintenance.borrow_and_update();
            let replace = Replace::Reconnect {
                id: found.id,
                stopped,
                reconnected: Reconnected {
                    error: cause.clone(),
                    after: since.elapsed(),
                    reopened,
                    replaced: found.replaced,
                },
            };
            let Some(applied) = self.replace_snapshot_for(found.snapshot, replace, None) else {
                lost = false;
                error = "the daemon sent a snapshot without a root".into();
                continue;
            };
            // A retry asked for while trying belongs to this outage.
            let _ = self.retry.notified().now_or_never();
            self.connection.send_replace(ConnectionState::Connected);
            return Some((found.stream, applied));
        }
    }

    /// One attempt to open the conversation again. Opening its journal joins
    /// it while the daemon still has it, or opens it again — built as it was —
    /// when the daemon restarted or let it go. One never saved has no journal:
    /// Watch says whether the daemon still has it, and if not, a new one in
    /// the same directory takes its place, as nothing of it can be lost.
    async fn reattach(&self) -> Result<Found> {
        let (id, journal, saved, settings, cwd) = {
            let state = self.state.lock().unwrap();
            (
                state.id.clone(),
                state.session_path.clone(),
                state
                    .transcripts
                    .get(bruh_agents::ROOT)
                    .is_some_and(|transcript| !transcript.items.is_empty()),
                state.settings.clone(),
                state.cwd.clone(),
            )
        };
        let options = self.reopen.lock().unwrap().options.clone();
        let mut id = id;
        if let Some(journal) = &journal {
            // Its construction, not the selection it started with: the
            // journal knows what has been chosen since.
            let options = options.clone().map(|options| pb::ConversationOptions {
                provider: Default::default(),
                model: String::new(),
                effort: String::new(),
                ..options
            });
            match self
                .client
                .create_conversation(pb::CreateConversationRequest {
                    path: Some(journal.display().to_string()),
                    options: options.into(),
                    ..Default::default()
                })
                .await
            {
                Ok(opened) => id = opened.into_owned().id,
                Err(error) if !saved && error.code == ErrorCode::FailedPrecondition => {}
                Err(error) => return Err(rpc_err(error)),
            }
        }
        match watch_snapshot(&self.client, &id).await {
            Ok((stream, snapshot)) => {
                let (stream, snapshot) =
                    hydrate_or_refresh(&self.client, &id, stream, snapshot).await?;
                Ok(Found {
                    id,
                    stream,
                    snapshot,
                    replaced: false,
                })
            }
            Err(error) if !saved && rpc_code(&error) == Some(ErrorCode::NotFound) => {
                let options = pb::ConversationOptions {
                    provider: bruh_web::provider_identity::to_proto(&settings.provider).into(),
                    model: settings.model,
                    effort: settings.effort.unwrap_or_default(),
                    ..options.unwrap_or_else(|| pb::ConversationOptions {
                        profile: pb::ConversationProfile::Terminal.into(),
                        ..Default::default()
                    })
                };
                let id = self
                    .client
                    .create_conversation(pb::CreateConversationRequest {
                        cwd: cwd.display().to_string(),
                        options: options.into(),
                        ..Default::default()
                    })
                    .await
                    .map_err(rpc_err)?
                    .into_owned()
                    .id;
                let (stream, snapshot) = watch_snapshot(&self.client, &id).await?;
                let (stream, snapshot) =
                    hydrate_or_refresh(&self.client, &id, stream, snapshot).await?;
                Ok(Found {
                    id,
                    stream,
                    snapshot,
                    replaced: true,
                })
            }
            Err(error) => Err(error),
        }
    }

    /// A stop asked for while there is no connection. Not kept: once it is
    /// back, that turn may be over and another running.
    fn unsent_stop(&self, turn: u64) {
        if turn > self.state.lock().unwrap().turn_base {
            self.refused(format!("{OFFLINE}: turn {turn} was not stopped"));
        }
    }

    /// Refuse a request while the connection is down.
    fn online(&self) -> Result<()> {
        if self.connection.borrow().is_connected() {
            Ok(())
        } else {
            bail!(OFFLINE)
        }
    }

    /// A call the terminal waits for, bounded: a daemon that stopped answering
    /// must not freeze the terminal. Refused while the connection is down.
    fn call<T>(
        &self,
        request: impl std::future::Future<Output = Result<T, ConnectError>>,
    ) -> Result<T> {
        self.online()?;
        self.block_on(self.answer(request))
    }

    /// The answer to `request`, within the call timing.
    async fn answer<T>(
        &self,
        request: impl std::future::Future<Output = Result<T, ConnectError>>,
    ) -> Result<T> {
        match tokio::time::timeout(self.timing.call, request).await {
            Ok(answer) => answer.map_err(rpc_err),
            Err(_) => bail!(
                "the daemon did not answer within {}",
                bruh_core::fmt::duration(self.timing.call)
            ),
        }
    }

    /// `call` for a request the terminal awaits rather than blocks on, as
    /// panels do: refused offline, bounded the same.
    fn later<T: Send + 'static>(
        &self,
        request: impl std::future::Future<Output = Result<T, ConnectError>> + Send + 'static,
    ) -> BoxFuture<'static, Result<T>> {
        let online = self.online();
        let limit = self.timing.call;
        Box::pin(async move {
            online?;
            match tokio::time::timeout(limit, request).await {
                Ok(answer) => answer.map_err(rpc_err),
                Err(_) => bail!(
                    "the daemon did not answer within {}",
                    bruh_core::fmt::duration(limit)
                ),
            }
        })
    }

    /// A request of the human's that the daemon refused or never got.
    fn refused(&self, message: String) {
        let _ = self.news.send(News::Event(Event::Notice {
            source: bruh_tui::link::CONNECTION.into(),
            message,
        }));
    }
}

impl bruh_tui::link::Connection for Link {
    fn state(&self) -> ConnectionState {
        self.connection.borrow().clone()
    }
    fn subscribe(&self) -> watch::Receiver<ConnectionState> {
        self.connection.subscribe()
    }
    fn retry(&self) {
        self.retry.notify_one();
    }
}

/// A daemon's error, as the terminal shows it: its message alone. Its code
/// stays available to whoever decides what to do about it.
#[derive(Debug)]
struct RpcError(ConnectError);

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&describe(&self.0))
    }
}

impl std::error::Error for RpcError {}

fn rpc_err(error: ConnectError) -> anyhow::Error {
    anyhow::Error::new(RpcError(error))
}

fn describe(error: &ConnectError) -> String {
    // Nothing listening is the common case, and its transport wording names
    // a socket rather than what it means.
    let mut cause = std::error::Error::source(error);
    while let Some(inner) = cause {
        if let Some(io) = inner.downcast_ref::<std::io::Error>() {
            match io.kind() {
                std::io::ErrorKind::NotFound => {
                    return "daemon not running (no socket)".into();
                }
                std::io::ErrorKind::ConnectionRefused => {
                    return "daemon not running (connection refused)".into();
                }
                _ => {}
            }
        }
        cause = inner.source();
    }
    // A stream cut mid-body carries only the HTTP client's wording.
    if error
        .message
        .as_deref()
        .is_some_and(|message| message.contains("error reading a body from connection"))
    {
        return "the connection to the daemon broke".into();
    }
    match error
        .message
        .as_deref()
        .filter(|message| !message.is_empty())
    {
        Some(message) => message.to_string(),
        None => error.code.as_str().replace('_', " "),
    }
}

/// The daemon's error code somewhere in `error`.
fn rpc_code(error: &anyhow::Error) -> Option<ErrorCode> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<RpcError>()
            .map(|error| error.0.code)
            .or_else(|| cause.downcast_ref::<ConnectError>().map(|error| error.code))
    })
}

/// Trying again would fail the same way: the daemon refuses this terminal or
/// this conversation, rather than being away. Retried only when asked.
fn fatal(error: &anyhow::Error) -> bool {
    matches!(
        rpc_code(error),
        Some(
            // Only a saved conversation's absence reaches here: its journal
            // is gone.
            ErrorCode::NotFound
                | ErrorCode::InvalidArgument
                | ErrorCode::PermissionDenied
                | ErrorCode::Unauthenticated
                | ErrorCode::Unimplemented
        )
    )
}

impl bruh_tui::link::Queue for Link {
    fn snapshot(&self) -> Snapshot {
        self.state.lock().unwrap().snapshot.clone()
    }
    fn delivery(&self) -> delivery::Snapshot {
        self.state
            .lock()
            .unwrap()
            .delivery
            .clone()
            .unwrap_or_else(|| bruh_core::Inbox::new().delivery())
    }
    fn pending(&self) -> Vec<PendingInput> {
        self.state.lock().unwrap().pending.clone()
    }
    fn push_user(&self, text: String) -> Result<()> {
        self.online()?;
        let id = self.id();
        self.requesting();
        let res = self.call(self.client.send(pb::SendRequest {
            conversation_id: id.clone(),
            text,
            ..Default::default()
        }));
        match res {
            Ok(response) => {
                self.caught_up(&id, response.into_owned().watch_seq, true);
                Ok(())
            }
            Err(error) => {
                self.release();
                Err(error)
            }
        }
    }
    fn push_plugin(&self, _input: PluginInput) {
        self.notice("plugin input is applied by the daemon".into());
    }
    fn push_control(&self, _control: PluginControl) {
        self.notice("plugin control is applied by the daemon".into());
    }
    fn push_action(&self, action: Action) {
        if let Action::Resume(path) = action {
            let generation = self.state.lock().unwrap().snapshot.generation;
            self.switch(generation, path);
            return;
        }
        if let Err(error) = self.online() {
            self.refused(format!("{error}: the change was not sent"));
            return;
        }
        let id = self.id();
        self.requesting();
        let res = match action {
            Action::Compact => self
                .call(self.client.compact(pb::CompactRequest {
                    conversation_id: id.clone(),
                    ..Default::default()
                }))
                .map(|response| response.into_owned().watch_seq),
            other => self
                .call(self.client.run_action(pb::RunActionRequest {
                    conversation_id: id.clone(),
                    action: proto_conv::action_to_proto(&other).into(),
                    ..Default::default()
                }))
                .map(|response| response.into_owned().watch_seq),
        };
        match res {
            Ok(seq) => self.caught_up(&id, seq, true),
            Err(error) => {
                self.release();
                self.refused(format!("{error:#}"));
            }
        }
    }
    fn push_action_for(&self, generation: u64, action: Action) -> Option<u64> {
        let (id, wire_generation) = self.route_for(generation)?;
        if let Action::Resume(path) = action {
            // Navigation has no remote PendingAction. Zero is a connection-
            // local acceptance marker, including selecting the current session.
            return self.switch(generation, path).then_some(0);
        }
        if let Err(error) = self.online() {
            self.refused(format!("{error}: the change was not sent"));
            return None;
        }
        self.requesting();
        match self.call(self.client.run_action(pb::RunActionRequest {
            conversation_id: id.clone(),
            generation: Some(wire_generation),
            action: proto_conv::action_to_proto(&action).into(),
            ..Default::default()
        })) {
            Ok(resp) => {
                let resp = resp.into_owned();
                self.caught_up(&id, resp.watch_seq, true);
                resp.action_id
            }
            Err(error) => {
                self.release();
                self.refused(format!("{error:#}"));
                None
            }
        }
    }
    fn observe_effort_options(&self, provider: &ProviderId, model: &str, options: EffortOptions) {
        // What a catalog said, not something the human asked for: the next
        // catalog after reconnecting says it again.
        if self.online().is_err() {
            return;
        }
        let id = self.id();
        self.requesting();
        let res = self.call(
            self.client.run_action(pb::RunActionRequest {
                conversation_id: id.clone(),
                observe_effort_options: pb::ObservedEffortOptions {
                    provider: bruh_web::provider_identity::to_proto(provider).into(),
                    model: model.to_string(),
                    levels: options.levels,
                    default_effort: options.default,
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            }),
        );
        match res {
            Ok(response) => self.caught_up(&id, response.into_owned().watch_seq, false),
            Err(error) => {
                self.release();
                self.notice(format!("{error:#}"));
            }
        }
    }
    fn force_switch(&self) {
        let client = self.client.clone();
        let id = self.id();
        self.handle.spawn(async move {
            let _ = client
                .force_switch(pb::ForceSwitchRequest {
                    conversation_id: id,
                    ..Default::default()
                })
                .await;
        });
    }
    fn is_empty(&self) -> bool {
        self.state.lock().unwrap().empty
    }
    fn frame_boundary(&self) {
        self.release();
    }
    fn select_session(&self, generation: u64, path: PathBuf) -> bruh_tui::link::Selected {
        use bruh_tui::link::Selected;
        let Some((id, wire_generation)) = self.route_for(generation) else {
            return Selected::Changed;
        };
        let Ok(path) = std::path::absolute(path) else {
            return Selected::Changed;
        };
        let shown = self.state.lock().unwrap().session_path.as_deref() == Some(path.as_path());
        // The terminal's own: opening another (a daemon's conversation stays
        // the daemon's), or the one shown again, reloaded.
        if shown || !self.owned {
            return if self.switch(generation, path) {
                Selected::Done
            } else {
                Selected::Changed
            };
        }
        // The terminal owns the host: the host switches, waiting for the
        // running turn and tearing the session it leaves down, as a
        // `sessions.switch` does.
        let request = self.client.switch_session(pb::SwitchSessionRequest {
            conversation_id: id,
            generation: Some(wire_generation),
            path: path.display().to_string(),
            ..Default::default()
        });
        Selected::Said(match self.call(request) {
            Ok(response) => format!(
                "opening {} at the next idle boundary",
                response.into_owned().target_label
            ),
            Err(error) => format!("{error:#}"),
        })
    }
}

impl bruh_tui::link::CommandSource for Link {
    fn names(&self) -> Vec<String> {
        self.state.lock().unwrap().command_names.clone()
    }
    fn prepare(&self, line: &str) -> Result<Option<CommandOutput>> {
        let named = !line.contains(['\n', '\r'])
            && line.strip_prefix(':').is_some_and(|rest| {
                let name = rest.split_whitespace().next().unwrap_or_default();
                self.state
                    .lock()
                    .unwrap()
                    .command_names
                    .iter()
                    .any(|known| known == name)
            });
        if !named {
            return Ok(None);
        }
        self.online()?;
        let id = self.id();
        self.requesting();
        let resp = match self.call(self.client.send(pb::SendRequest {
            conversation_id: id.clone(),
            text: line.to_string(),
            command_only: Some(true),
            ..Default::default()
        })) {
            Ok(resp) => resp.into_owned(),
            Err(error) => {
                self.release();
                return Err(error);
            }
        };
        self.caught_up(&id, resp.watch_seq, true);
        Ok(Some(CommandOutput {
            message: resp.message.unwrap_or_default(),
            input: None,
            control: None,
            table: resp
                .table
                .as_option()
                .map(proto_conv::command_table_from_proto),
        }))
    }
    fn statuses(&self) -> Vec<PluginStatus> {
        self.state.lock().unwrap().plugin_statuses.clone()
    }
    fn subscribe(&self) -> watch::Receiver<u64> {
        self.commands.subscribe()
    }
}

impl bruh_tui::link::TaskView for Link {
    fn tally(&self) -> bruh_core::task::Tally {
        self.state.lock().unwrap().tally
    }
    fn elapsed(&self, id: u64) -> Option<Duration> {
        self.state.lock().unwrap().elapsed.get(&id).copied()
    }
    fn listing(&self) -> Vec<bruh_core::task::Listing> {
        use bruh_core::task::State;
        let state = self.state.lock().unwrap();
        let (tasks, _, at) = &state.task_list;
        let since = at.elapsed();
        tasks
            .iter()
            .cloned()
            .map(|mut task| {
                if matches!(task.state, State::Queued | State::Running) {
                    task.elapsed += since;
                }
                task
            })
            .collect()
    }
    fn omitted(&self) -> usize {
        self.state.lock().unwrap().task_list.1
    }
    fn subscribe_tally(&self) -> watch::Receiver<()> {
        self.tasks.subscribe()
    }
}

impl bruh_tui::link::AgentTable for Link {
    fn entries(&self) -> Vec<bruh_agents::Entry> {
        self.state.lock().unwrap().agents.clone()
    }
    fn deleted(&self) -> Vec<bruh_agents::Spec> {
        self.state.lock().unwrap().deleted_agents.clone()
    }
    fn delivery(&self, name: &str) -> Option<delivery::Snapshot> {
        self.state
            .lock()
            .unwrap()
            .agent_deliveries
            .get(name)
            .cloned()
    }
    fn subscribe(&self) -> watch::Receiver<u64> {
        self.agents.subscribe()
    }
    fn transcript(&self, name: &str) -> Option<bruh_tui::link::AgentTranscript> {
        self.state.lock().unwrap().transcripts.get(name).cloned()
    }
    fn computer(&self, name: &str) -> Option<bruh_tui::computers::Attached> {
        self.state.lock().unwrap().computers.get(name).cloned()
    }
    fn stop(&self, name: &str) -> Result<()> {
        self.call(self.client.stop(pb::StopRequest {
            conversation_id: self.id(),
            agent: name.to_string(),
            ..Default::default()
        }))
        .map(|_| ())
    }
    fn delete(&self, name: &str) -> Result<Vec<String>> {
        self.call(self.client.delete_agent(pb::DeleteAgentRequest {
            conversation_id: self.id(),
            agent: name.to_string(),
            ..Default::default()
        }))
        .map(|resp| resp.into_owned().deleted)
    }
    fn tell(&self, name: &str, text: &str) -> Result<()> {
        self.call(self.client.send(pb::SendRequest {
            conversation_id: self.id(),
            agent: name.to_string(),
            text: text.to_string(),
            ..Default::default()
        }))
        .map(|_| ())
    }
    fn human_input(&self) {
        let _ = self.call(self.client.run_action(pb::RunActionRequest {
            conversation_id: self.id(),
            human_input: true,
            ..Default::default()
        }));
    }
    fn shutdown(&self, _grace: Duration) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

fn browsers_from_proto(list: &pb::BrowserList) -> Vec<bruh_browser::live::Status> {
    list.browsers
        .iter()
        .map(proto_conv::browser_status_from_proto)
        .collect()
}

/// JPEG quality of a frame the terminal asks for: text
/// stays crisp, a frame stays small on a socket that is a memory copy away.
const FRAME_QUALITY: u32 = 85;

impl Link {
    /// `ControlBrowser` for `agent` in the shown conversation.
    fn control_browser(
        &self,
        agent: &str,
        action: pb::BrowserControlAction,
        note: String,
    ) -> BoxFuture<'static, Result<()>> {
        let client = self.client.clone();
        let request = pb::ControlBrowserRequest {
            conversation_id: self.id(),
            agent: agent.to_string(),
            action: action.into(),
            note,
            ..Default::default()
        };
        self.later(async move { client.control_browser(request).await.map(|_| ()) })
    }
}

/// The daemon's browsers, as Ctrl-N shows them (RFC 0026). Statuses come from
/// `Watch`; frames, input and control are the web pane's RPCs, in the binary
/// protocol `BrowserInput` needs, each bounded as a panel's call is. The
/// human's recorded steps never come here: the daemon's `Send` takes them
/// for whichever agent a message goes to, the root's or a viewed child's.
impl bruh_tui::BrowserView for Link {
    fn agents(&self) -> Vec<String> {
        let state = self.state.lock().unwrap();
        state.browsers.iter().map(|b| b.agent.clone()).collect()
    }

    fn changes(&self) -> watch::Receiver<u64> {
        self.browsers.subscribe()
    }

    fn status(&self, agent: &str) -> BoxFuture<'static, Option<bruh_browser::live::Status>> {
        let status = {
            let state = self.state.lock().unwrap();
            state.browsers.iter().find(|b| b.agent == agent).cloned()
        };
        Box::pin(async move { status })
    }

    fn open(&self, agent: &str) -> BoxFuture<'static, Result<()>> {
        let client = self.client.clone();
        let request = pb::OpenBrowserRequest {
            conversation_id: self.id(),
            agent: agent.to_string(),
            ..Default::default()
        };
        self.later(async move { client.open_browser(request).await.map(|_| ()) })
    }

    fn frame(
        &self,
        agent: &str,
        since: Option<String>,
    ) -> BoxFuture<'static, Result<Option<bruh_browser::live::Frame>>> {
        let client = self.client.clone();
        let request = pb::GetBrowserFrameRequest {
            conversation_id: self.id(),
            agent: agent.to_string(),
            quality: Some(FRAME_QUALITY),
            since: since.unwrap_or_default(),
            ..Default::default()
        };
        self.later(async move {
            let frame = client.get_browser_frame(request).await?.into_owned();
            Ok((!frame.unchanged).then_some(bruh_browser::live::Frame {
                jpeg: frame.jpeg,
                width: frame.width,
                height: frame.height,
                etag: frame.etag,
            }))
        })
    }

    fn take_control(&self, agent: &str) -> BoxFuture<'static, Result<()>> {
        self.control_browser(
            agent,
            pb::BrowserControlAction::BROWSER_CONTROL_ACTION_TAKE,
            String::new(),
        )
    }

    fn release_control(&self, agent: &str) -> BoxFuture<'static, Result<()>> {
        self.control_browser(
            agent,
            pb::BrowserControlAction::BROWSER_CONTROL_ACTION_RELEASE,
            String::new(),
        )
    }

    /// Asked for, not waited on: the terminal thread calls this. `Watch`
    /// shows private mode once it is on; a refusal arrives as a notice.
    fn set_private(&self, agent: &str, on: bool) -> Result<()> {
        self.online()?;
        let action = if on {
            pb::BrowserControlAction::BROWSER_CONTROL_ACTION_PRIVATE_ON
        } else {
            pb::BrowserControlAction::BROWSER_CONTROL_ACTION_PRIVATE_OFF
        };
        let request = self.control_browser(agent, action, String::new());
        let news = self.news.clone();
        self.handle.spawn(async move {
            if let Err(error) = request.await {
                let _ = news.send(News::Event(Event::Notice {
                    source: bruh_tui::link::CONNECTION.into(),
                    message: format!("private mode was not changed: {error}"),
                }));
            }
        });
        Ok(())
    }

    fn mark(&self, agent: &str, note: String) -> BoxFuture<'static, Result<()>> {
        self.control_browser(
            agent,
            pb::BrowserControlAction::BROWSER_CONTROL_ACTION_MARK,
            note,
        )
    }

    fn input(
        &self,
        agent: &str,
        events: Vec<bruh_browser::live::Input>,
    ) -> BoxFuture<'static, Result<()>> {
        let client = self.client.clone();
        let request = pb::BrowserInputRequest {
            conversation_id: self.id(),
            agent: agent.to_string(),
            events: events
                .iter()
                .map(proto_conv::browser_input_to_proto)
                .collect(),
            ..Default::default()
        };
        self.later(async move { client.browser_input(request).await.map(|_| ()) })
    }

    /// Nothing to take here: the daemon attaches the steps to the message.
    fn take_activity(
        &self,
        _agent: &str,
    ) -> BoxFuture<'static, Option<bruh_browser::live::Activity>> {
        Box::pin(async { None })
    }

    /// Never given any, so never any to put back: the daemon keeps a refused
    /// message's steps itself.
    fn restore_activity(&self, _activity: bruh_browser::live::Activity) {}
}

impl Link {
    fn mcp(&self) -> Arc<[bruh_tui::McpRuntimeEntry]> {
        self.state.lock().unwrap().mcp.clone()
    }
}

impl bruh_tui::McpControl for Link {
    fn action(
        &self,
        id: String,
        generation: u64,
        action: bruh_tui::McpAction,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> {
        use bruh_tui::McpAction;
        let wire = match action {
            // The browser opens where the human is: on this terminal's machine.
            McpAction::OpenBrowser(url) => {
                let current = self.mcp().iter().any(|server| {
                    server.id == id
                        && server.generation == generation
                        && matches!(&server.state, bruh_tui::McpRuntimeState::Authorizing(Some(current)) if current == &url)
                });
                return Box::pin(async move {
                    if !current {
                        bail!("Authorization link is no longer current");
                    }
                    tokio::task::spawn_blocking(move || crate::open_browser(&url)).await?
                });
            }
            McpAction::Authenticate => {
                self.state.lock().unwrap().mcp_logins.insert(id.clone());
                pb::McpAction::MCP_ACTION_AUTHENTICATE
            }
            McpAction::Reconnect => pb::McpAction::MCP_ACTION_RECONNECT,
            McpAction::CancelAuthorization => pb::McpAction::MCP_ACTION_CANCEL_AUTHORIZATION,
            McpAction::Enable => pb::McpAction::MCP_ACTION_ENABLE,
            McpAction::Disable => pb::McpAction::MCP_ACTION_DISABLE,
        };
        let client = self.client.clone();
        let conversation_id = self.id();
        self.later(async move {
            client
                .run_mcp_action(pb::RunMcpActionRequest {
                    conversation_id,
                    server_id: id,
                    generation,
                    action: wire.into(),
                    ..Default::default()
                })
                .await
                .map(|_| ())
        })
    }
}

/// The remote computer an agent's status says it is attached to.
fn attached_from_proto(status: &pb::AgentStatus) -> Option<bruh_tui::computers::Attached> {
    use bruh_tui::computers::Connection;
    use pb::execution_target::Connection as Wire;
    let target = status.execution.as_option()?;
    Some(bruh_tui::computers::Attached {
        id: target.computer.clone(),
        endpoint: target.endpoint.clone(),
        cwd: target.cwd.clone(),
        connection: match target.connection.as_known() {
            Some(Wire::CONNECTION_CONNECTED) => Connection::Connected,
            Some(Wire::CONNECTION_CONNECTING) => Connection::Connecting,
            _ => Connection::Disconnected,
        },
    })
}

fn mcp_from_proto(servers: &[pb::McpServer]) -> Arc<[bruh_tui::McpRuntimeEntry]> {
    use bruh_tui::McpRuntimeState as S;
    servers
        .iter()
        .map(|server| {
            let detail = server.detail.clone();
            bruh_tui::McpRuntimeEntry {
                id: server.id.clone(),
                generation: server.generation,
                tools: server.tools as usize,
                catalog: server
                    .catalog
                    .iter()
                    .map(|tool| bruh_tui::McpToolInfo {
                        name: tool.name.clone(),
                        description: tool.description.clone(),
                        input_schema: tool.input_schema.clone(),
                        output_schema: tool.output_schema.clone(),
                    })
                    .collect(),
                authenticated: server.authenticated,
                state: match server.state.as_known() {
                    Some(pb::McpServerState::MCP_SERVER_STATE_READY) => S::Ready,
                    Some(pb::McpServerState::MCP_SERVER_STATE_DEGRADED) => S::Degraded(detail),
                    Some(pb::McpServerState::MCP_SERVER_STATE_AUTHORIZATION_REQUIRED) => {
                        S::AuthorizationRequired(detail)
                    }
                    Some(pb::McpServerState::MCP_SERVER_STATE_AUTHORIZING) => {
                        S::Authorizing((!detail.is_empty()).then_some(detail))
                    }
                    Some(pb::McpServerState::MCP_SERVER_STATE_DISABLED) => S::Disabled,
                    _ => S::Applying,
                },
                transport: server.transport.clone(),
                endpoint: server.endpoint.clone(),
                config_location: server.config_location.clone(),
            }
        })
        .collect::<Vec<_>>()
        .into()
}

impl bruh_tui::SecretControl for Link {
    fn state(&self) -> bruh_secrets::SecretState {
        self.state.lock().unwrap().secrets.clone()
    }

    fn subscribe(&self) -> watch::Receiver<u64> {
        self.secrets.subscribe()
    }

    fn resolve(
        &self,
        request_id: &str,
        decision: bruh_secrets::ApprovalDecision,
    ) -> BoxFuture<'static, Result<()>> {
        let client = self.client.clone();
        let conversation_id = self.id();
        let request_id = request_id.to_string();
        self.later(async move {
            let (decision_enum, ttl_secs, deny_reason) = match decision {
                bruh_secrets::ApprovalDecision::Deny { reason } => (
                    pb::SecretDecision::SECRET_DECISION_DENY,
                    None,
                    reason.unwrap_or_default(),
                ),
                bruh_secrets::ApprovalDecision::ApproveOnce => (
                    pb::SecretDecision::SECRET_DECISION_APPROVE_ONCE,
                    None,
                    String::new(),
                ),
                bruh_secrets::ApprovalDecision::ApproveLease { ttl_secs } => (
                    pb::SecretDecision::SECRET_DECISION_APPROVE_LEASE,
                    ttl_secs,
                    String::new(),
                ),
            };
            client
                .resolve_secret_request(pb::ResolveSecretRequestRequest {
                    conversation_id,
                    request_id,
                    decision: decision_enum.into(),
                    ttl_secs,
                    deny_reason,
                    ..Default::default()
                })
                .await
                .map(|_| ())
        })
    }

    fn unlock(
        &self,
        vault: &str,
        password: Option<zeroize::Zeroizing<String>>,
    ) -> BoxFuture<'static, Result<()>> {
        let client = self.client.clone();
        let conversation_id = self.id();
        let vault = vault.to_string();
        self.later(async move {
            let password = password
                .as_deref()
                .map(ToString::to_string)
                .unwrap_or_default();
            client
                .unlock_vault(pb::UnlockVaultRequest {
                    conversation_id,
                    vault,
                    password,
                    ..Default::default()
                })
                .await
                .map(|_| ())
        })
    }

    fn lock(&self, vault: &str) -> BoxFuture<'static, Result<()>> {
        let client = self.client.clone();
        let conversation_id = self.id();
        let vault = vault.to_string();
        self.later(async move {
            client
                .lock_vault(pb::LockVaultRequest {
                    conversation_id,
                    vault,
                    ..Default::default()
                })
                .await
                .map(|_| ())
        })
    }

    fn sync(&self, vault: &str) -> BoxFuture<'static, Result<()>> {
        let client = self.client.clone();
        let conversation_id = self.id();
        let vault = vault.to_string();
        self.later(async move {
            client
                .sync_vault(pb::SyncVaultRequest {
                    conversation_id,
                    vault,
                    ..Default::default()
                })
                .await
                .map(|_| ())
        })
    }

    fn revoke(&self, lease_id: Option<&str>) -> BoxFuture<'static, Result<()>> {
        let client = self.client.clone();
        let conversation_id = self.id();
        let lease_id = lease_id.unwrap_or_default().to_string();
        self.later(async move {
            client
                .revoke_secret_lease(pb::RevokeSecretLeaseRequest {
                    conversation_id,
                    lease_id,
                    ..Default::default()
                })
                .await
                .map(|_| ())
        })
    }
}

async fn list_providers(
    client: &BruhServiceClient<Transport>,
) -> Result<pb::ListProvidersResponse> {
    Ok(client
        .list_providers(pb::ListProvidersRequest::default())
        .await
        .map_err(rpc_err)?
        .into_owned())
}

/// The daemon's provider instances. Nothing here asks a provider for its
/// catalog: on a cold daemon that is network work per provider, and the
/// terminal must not wait for it to start.
fn providers(
    link: &Arc<Link>,
    list: pb::ListProvidersResponse,
) -> (Providers, Option<Arc<dyn ProviderLogin>>) {
    let mut registry = Providers::new();
    let mut remote = HashMap::new();
    for entry in list.providers {
        let Some(id) = entry
            .id
            .as_option()
            .map(bruh_web::provider_identity::from_proto)
        else {
            continue;
        };
        let available = Arc::new(AtomicBool::new(entry.available));
        remote.insert(
            id.clone(),
            LoginProvider {
                available: available.clone(),
                interactive: entry.interactive_login,
                notice: entry.login_notice,
            },
        );
        registry.register(Arc::new(RemoteProvider {
            link: link.clone(),
            kind: id.kind.to_string(),
            id,
            available,
            default_model: entry.default_model,
        }));
    }
    let login = (!remote.is_empty()).then(|| {
        Arc::new(RemoteLogin {
            link: link.clone(),
            providers: Arc::new(remote),
        }) as Arc<dyn ProviderLogin>
    });
    (registry, login)
}

struct LoginProvider {
    available: Arc<AtomicBool>,
    interactive: bool,
    notice: Option<String>,
}

struct RemoteLogin {
    link: Arc<Link>,
    providers: Arc<HashMap<ProviderId, LoginProvider>>,
}

async fn refresh_provider_readiness(
    link: &Link,
    providers: &HashMap<ProviderId, LoginProvider>,
) -> Result<()> {
    link.online()?;
    let request = link
        .client
        .list_providers(pb::ListProvidersRequest::default());
    let list = link.answer(request).await?.into_owned();
    let available: HashMap<_, _> = list
        .providers
        .into_iter()
        .filter_map(|entry| {
            Some((
                bruh_web::provider_identity::from_proto(entry.id.as_option()?),
                entry.available,
            ))
        })
        .collect();
    for (id, provider) in providers {
        provider.available.store(
            available.get(id).copied().unwrap_or(false),
            Ordering::Relaxed,
        );
    }
    Ok(())
}

impl ProviderLogin for RemoteLogin {
    fn supports(&self, provider: &ProviderId) -> bool {
        self.providers.get(provider).is_some_and(|p| p.interactive)
    }

    fn refresh(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(refresh_provider_readiness(&self.link, &self.providers))
    }

    fn notice(&self, provider: &ProviderId) -> Option<String> {
        self.providers
            .get(provider)
            .filter(|p| p.interactive)?
            .notice
            .clone()
    }

    fn login(
        &self,
        provider: &ProviderId,
        url: oneshot::Sender<String>,
        manual: oneshot::Receiver<String>,
    ) -> BoxFuture<'static, Result<()>> {
        use pb::__buffa::oneof::start_provider_login_response::Update;

        let link = self.link.clone();
        let supported = self.supports(provider);
        let providers = self.providers.clone();
        let provider = bruh_web::provider_identity::to_proto(provider);
        Box::pin(async move {
            anyhow::ensure!(
                supported,
                "This provider does not support interactive sign-in"
            );
            link.online()?;
            // Canceling the TUI panel drops this future, and therefore the
            // daemon response body. There is no background login to rejoin.
            tokio::time::timeout(Duration::from_secs(310), async {
                let mut stream = link.answer(link.client.start_provider_login(
                    pb::StartProviderLoginRequest { provider: provider.into(), ..Default::default() },
                )).await?;
                let first = stream.message().await.map_err(rpc_err)?
                    .and_then(|frame| frame.to_owned_message().update);
                let final_update = if let Some(Update::Authorization(auth)) = first {
                    let input_handle = auth.input_handle;
                    url.send(auth.url).map_err(|_| anyhow::anyhow!("Provider sign-in panel closed"))?;
                    let submit = async {
                        let Ok(value) = manual.await else { return std::future::pending().await };
                        link.answer(link.client.submit_provider_login(pb::SubmitProviderLoginRequest {
                            input_handle,
                            value,
                            ..Default::default()
                        })).await
                    };
                    // A callback through the browser may complete even while
                    // the terminal's optional submission is in flight.
                    let frame = tokio::select! {
                        biased;
                        frame = stream.message() => frame,
                        sent = submit => {
                            if let Err(error) = sent
                                && !error.downcast_ref::<RpcError>().is_some_and(|err| err.0.code == ErrorCode::NotFound)
                            {
                                return Err(error);
                            }
                            stream.message().await
                        }
                    }.map_err(rpc_err)?;
                    frame.and_then(|frame| frame.to_owned_message().update)
                } else {
                    first
                };
                anyhow::ensure!(matches!(final_update, Some(Update::Completed(_))),
                    "The daemon ended provider sign-in without a result");
                refresh_provider_readiness(&link, &providers).await
            }).await.context("Provider sign-in timed out")?
        })
    }
}

struct RemoteProvider {
    link: Arc<Link>,
    kind: String,
    id: ProviderId,
    available: Arc<AtomicBool>,
    default_model: String,
}

impl RemoteProvider {
    async fn model_info(&self, model: &str) -> Option<pb::GetModelInfoResponse> {
        // A cold catalog can be network work on the daemon: bounded by the
        // attempt's allowance, not a quick call's.
        let request = self.link.client.get_model_info(pb::GetModelInfoRequest {
            provider: bruh_web::provider_identity::to_proto(&self.id).into(),
            model: model.to_string(),
            ..Default::default()
        });
        tokio::time::timeout(self.link.timing.attempt, request)
            .await
            .ok()?
            .ok()
            .map(|r| r.into_owned())
    }
}

#[async_trait]
impl Provider for RemoteProvider {
    fn name(&self) -> &str {
        &self.kind
    }
    fn id(&self) -> ProviderId {
        self.id.clone()
    }
    fn default_model(&self) -> &str {
        &self.default_model
    }
    async fn quota(
        &self,
        refresh: bruh_core::provider::quota::QuotaRefresh,
    ) -> bruh_core::provider::quota::QuotaReport {
        let refresh = refresh == bruh_core::provider::quota::QuotaRefresh::Refresh;
        let request = self
            .link
            .client
            .get_provider_quota(pb::GetProviderQuotaRequest {
                provider: bruh_web::provider_identity::to_proto(&self.id).into(),
                refresh,
                ..Default::default()
            });
        match tokio::time::timeout(self.link.timing.attempt, request)
            .await
            .unwrap_or_else(|_| Err(ConnectError::deadline_exceeded("quota")))
        {
            Ok(resp) => resp.into_owned().report.as_option().map_or_else(
                bruh_core::provider::quota::QuotaReport::unsupported,
                bruh_web::quota::from_proto,
            ),
            Err(_) => bruh_core::provider::quota::QuotaReport::failed(
                bruh_core::provider::quota::QuotaError::new(
                    bruh_core::provider::quota::QuotaErrorKind::Transport,
                ),
                None,
            ),
        }
    }
    async fn models(&self) -> Vec<String> {
        self.model_info("")
            .await
            .map(|info| info.models)
            .unwrap_or_else(|| vec![self.default_model.clone()])
    }
    async fn model_display_name(&self, model: &str) -> Option<String> {
        self.model_info(model).await?.display_name
    }
    async fn unavailable_models(&self) -> Vec<bruh_core::provider::UnavailableModel> {
        self.model_info("")
            .await
            .map(|info| {
                info.unavailable_models
                    .into_iter()
                    .map(|u| bruh_core::provider::UnavailableModel {
                        name: u.name,
                        reason: u.reason,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    async fn context_window(&self, model: &str) -> Option<u64> {
        self.model_info(model).await?.context_window
    }
    async fn effort_options(&self, model: &str) -> EffortOptions {
        match self.model_info(model).await {
            Some(info) => EffortOptions {
                levels: info.efforts,
                default: info.default_effort,
            },
            None => EffortOptions::default(),
        }
    }
    fn ready(&self) -> Result<()> {
        if self.available.load(Ordering::Relaxed) {
            Ok(())
        } else {
            bail!("provider `{}` is not ready on the daemon", self.id)
        }
    }
    async fn stream(
        &self,
        _request: bruh_core::provider::Request<'_>,
        _tx: &EventTx,
    ) -> Result<bruh_core::provider::Response> {
        bail!("an attached terminal makes no requests; the daemon does")
    }
}

/// A script's calls past its itemized ones, paged from the host's call log
/// (RFC 0036): the terminal never opens the host's journals itself.
impl bruh_tui::link::ExecutionCalls for Link {
    fn page(
        &self,
        request: bruh_tui::link::CallsRequest,
    ) -> BoxFuture<'static, Result<bruh_core::call_log::CallPage>> {
        let client = self.client.clone();
        let execution = request.call_id.clone();
        let wire = pb::ListExecutionCallsRequest {
            conversation_id: self.id(),
            agent: request.agent.unwrap_or_default(),
            call_id: request.call_id,
            offset: u32::try_from(request.offset).unwrap_or(u32::MAX),
            limit: u32::try_from(request.limit).unwrap_or(u32::MAX),
            expected_total: u32::try_from(request.expected_total).ok(),
            ..Default::default()
        };
        self.later(async move {
            let page = client.list_execution_calls(wire).await?.into_owned();
            Ok(bruh_core::call_log::CallPage {
                calls: page
                    .calls
                    .into_iter()
                    .map(|call| bruh_core::call_log::LoggedCall {
                        execution: execution.clone(),
                        ordinal: u64::from(call.ordinal),
                        name: call.name,
                        groups: Vec::new(),
                        arguments_bytes: call
                            .arguments_bytes
                            .unwrap_or(call.arguments.len() as u64),
                        arguments: call.arguments,
                        result_bytes: call.result_bytes.unwrap_or(call.result.len() as u64),
                        result: call.result,
                        is_error: call.is_error,
                        computer: call.computer,
                        elapsed_ms: call.elapsed_ms,
                        bare: call.bare,
                    })
                    .collect(),
                total: u64::from(page.total),
                unrecorded: u64::from(page.unrecorded),
                // The host checked the count against `expected_total`.
                recorded: u64::from(page.total),
            })
        })
    }
}

struct RemoteStore(Arc<Link>);

impl RemoteStore {
    fn summaries(&self) -> Result<Vec<pb::ConversationSummary>> {
        self.0
            .call(
                self.0
                    .client
                    .list_conversations(pb::ListConversationsRequest::default()),
            )
            .map(|r| r.into_owned().conversations)
    }

    fn summary_to_info(s: pb::ConversationSummary) -> SessionInfo {
        let provider = s.provider.as_option().map_or_else(
            || ProviderId::default_instance("anthropic"),
            bruh_web::provider_identity::from_proto,
        );
        SessionInfo {
            path: PathBuf::from(s.path.unwrap_or_default()),
            name: s.name.filter(|name| !name.is_empty()),
            meta: Meta {
                provider,
                model: s.model,
                cwd: s.cwd,
            },
            activity: s.activity,
            revision: s.revision,
        }
    }

    fn id_from_path(path: &Path) -> Result<String> {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .context("invalid session path")?;
        Ok(stem.strip_prefix("web-").unwrap_or(stem).to_string())
    }
}

fn session_page(
    summaries: Vec<pb::ConversationSummary>,
    query: &SessionQuery,
) -> Result<SessionPage> {
    anyhow::ensure!(
        (1..=200).contains(&query.limit),
        "session page limit must be 1..=200"
    );
    if let Some(after) = &query.after {
        anyhow::ensure!(
            after.project == query.project,
            "session cursor belongs to different filters"
        );
    }
    let mut sessions: Vec<_> = summaries
        .into_iter()
        .filter(|s| s.path.as_ref().is_some_and(|p| !p.is_empty()))
        .map(RemoteStore::summary_to_info)
        .filter(|s| {
            query.project.as_ref().is_none_or(|p| &s.meta.cwd == p)
                && query
                    .after
                    .as_ref()
                    .is_none_or(|a| (s.activity, &s.path) < (a.activity, &a.path))
        })
        .collect();
    sessions.sort_unstable_by(|a, b| (b.activity, &b.path).cmp(&(a.activity, &a.path)));
    let more = sessions.len() > query.limit;
    sessions.truncate(query.limit);
    let next = more
        .then(|| {
            sessions.last().map(|s| SessionCursor {
                activity: s.activity,
                path: s.path.clone(),
                project: query.project.clone(),
            })
        })
        .flatten();
    Ok(SessionPage { sessions, next })
}

impl SessionStore for RemoteStore {
    fn create(&self, _path: &Path, _meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        bail!("an attached terminal writes no journal")
    }
    fn open(&self, _path: &Path) -> Result<Box<dyn SessionWriter>> {
        bail!("an attached terminal writes no journal")
    }
    fn load(&self, path: &Path) -> Result<Loaded> {
        // Read only the display projection maintained by Watch. An attached
        // frontend must never open the daemon's journals, even on this host.
        let state = self.0.state.lock().unwrap();
        let (name, meta) = if state.session_path.as_deref() == Some(path) {
            (
                bruh_agents::ROOT,
                Meta {
                    provider: state.settings.provider.clone(),
                    model: state.settings.model.clone(),
                    cwd: state.cwd.display().to_string(),
                },
            )
        } else {
            let agent = state
                .agents
                .iter()
                .find(|a| a.journal.as_deref() == Some(path))
                .context("the session is not part of the watched conversation")?;
            (
                agent.name.as_str(),
                Meta {
                    provider: agent.provider.clone(),
                    model: agent.model.clone(),
                    cwd: agent.cwd.display().to_string(),
                },
            )
        };
        let items = state
            .transcripts
            .get(name)
            .context("the agent has no transcript")?
            .items
            .clone();
        Ok(Loaded {
            meta,
            records: items
                .iter()
                .cloned()
                .map(bruh_core::session::SessionRecord::Item)
                .collect(),
            items,
            usage: Vec::new(),
            auxiliary: Vec::new(),
        })
    }
    fn list(&self, query: &SessionQuery) -> Result<SessionPage> {
        session_page(self.summaries()?, query)
    }
    fn metadata(&self, path: &Path) -> Result<SessionInfo> {
        let id = Self::id_from_path(path)?;
        self.summaries()?
            .into_iter()
            .find(|s| s.id == id || s.path.as_deref().map(Path::new) == Some(path))
            .map(Self::summary_to_info)
            .or_else(|| {
                // A newly attached conversation has a deferred writer: Watch
                // owns its metadata before the journal appears in the catalog.
                let state = self.0.state.lock().unwrap();
                (state.session_path.as_deref() == Some(path)).then(|| SessionInfo {
                    path: path.to_path_buf(),
                    name: state.title.clone(),
                    meta: Meta {
                        provider: state.settings.provider.clone(),
                        model: state.settings.model.clone(),
                        cwd: state.cwd.display().to_string(),
                    },
                    activity: 0,
                    revision: state.title_revision,
                })
            })
            .with_context(|| format!("no session metadata for {}", path.display()))
    }
    fn rename(&self, path: &Path, revision: u64, name: Option<&str>) -> Result<SessionInfo> {
        let mut info = self.metadata(path)?;
        let id = Self::id_from_path(path)?;
        let resp = self
            .0
            .call(
                self.0
                    .client
                    .rename_conversation(pb::RenameConversationRequest {
                        id,
                        title: name.unwrap_or_default().to_string(),
                        revision,
                        ..Default::default()
                    }),
            )?
            .into_owned();
        info.name = (!resp.title.is_empty()).then_some(resp.title);
        info.revision = resp.revision;
        Ok(info)
    }
    fn reconcile(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
}
