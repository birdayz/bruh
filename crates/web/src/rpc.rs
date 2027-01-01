//! `bruh.web.v1.BruhService`: the browser's calls, mapped onto the server's
//! conversations. A command's effect reaches the browser on the
//! conversation's `Watch` stream; what a call returns is what only its caller
//! needs (a new conversation's id, a fork, a stream's offer), never state
//! `Watch` would contradict.

use std::sync::Arc;
use std::time::Duration;

use bruh_core::provider::ProviderId;
use buffa::MessageView as _;
use connectrpc::ServiceStream;
use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use futures_util::{StreamExt, TryStreamExt};

use crate::Server;
use crate::proto::bruh::web::v1 as pb;
use crate::quota;
use pb::__buffa::oneof::watch_response::Update;

#[cfg(test)]
#[path = "rpc_tests.rs"]
mod tests;

/// How often an idle stream says it is still there.
const HEARTBEAT: Duration = Duration::from_secs(20);

/// The most output text one `WatchTaskOutput` message carries; more follows
/// at once in the next.
const TASK_OUTPUT_MESSAGE: usize = 256 * 1024;

/// How long a task's output stream waits after a write for more before
/// sending, so a command printing line by line is not a message per line.
const TASK_OUTPUT_GATHER: Duration = Duration::from_millis(50);

/// The next `WatchTaskOutput` message from `read`: as many of its chunks as
/// fit one, and where the next starts.
fn task_output_message(
    read: bruh_core::task::output::Read,
) -> (pb::WatchTaskOutputResponse, u64, bool) {
    use bruh_core::task::output::Stream;
    let mut size = 0;
    let mut chunks = Vec::new();
    let mut all = true;
    for chunk in read.chunks {
        if !chunks.is_empty() && size + chunk.text.len() > TASK_OUTPUT_MESSAGE {
            all = false;
            break;
        }
        size += chunk.text.len();
        chunks.push(chunk);
    }
    let end = match (all, chunks.last()) {
        (false, Some(last)) => last.offset + last.text.len() as u64,
        _ => read.end,
    };
    let ended = all && read.ended;
    let message = pb::WatchTaskOutputResponse {
        chunks: chunks
            .into_iter()
            .map(|chunk| pb::TaskOutputChunk {
                stream: match chunk.stream {
                    Stream::Stdout => pb::TaskOutputStream::TASK_OUTPUT_STREAM_STDOUT,
                    Stream::Stderr => pb::TaskOutputStream::TASK_OUTPUT_STREAM_STDERR,
                }
                .into(),
                offset: chunk.offset,
                text: chunk.text,
                ..Default::default()
            })
            .collect(),
        end,
        ended,
        ..Default::default()
    };
    (message, end, ended)
}

/// How long a `Watch` stream, a browser's or a terminal's, gathers streamed
/// text before sending it as one update. Either shows text at most once a
/// frame, while a provider can stream hundreds of deltas a second, and every
/// message costs the server an encoding (a browser's also a compressor flush)
/// and the client a decode and a render.
const COALESCE: Duration = Duration::from_millis(16);

type Updates = tokio::sync::broadcast::Receiver<Arc<pb::WatchResponse>>;

/// `next`'s text appended to `delta`, when both are streamed text of the
/// same kind from the same agent; false otherwise, and `delta` is unchanged.
fn append_delta(delta: &mut pb::WatchResponse, next: &pb::WatchResponse) -> bool {
    use pb::__buffa::oneof::agent_update::Change;
    let (Some(Update::Agent(into)), Some(Update::Agent(from))) = (&mut delta.update, &next.update)
    else {
        return false;
    };
    if into.agent != from.agent {
        return false;
    }
    let (Some(Change::Delta(into_delta)), Some(Change::Delta(from_delta))) =
        (&mut into.change, &from.change)
    else {
        return false;
    };
    if into_delta.kind != from_delta.kind {
        return false;
    }
    into_delta.text.push_str(&from_delta.text);
    delta.seq = next.seq;
    true
}

fn is_delta(update: &pb::WatchResponse) -> bool {
    use pb::__buffa::oneof::agent_update::Change;
    matches!(
        &update.update,
        Some(Update::Agent(agent)) if matches!(agent.change, Some(Change::Delta(_)))
    )
}

/// What `updates` brings for the next `COALESCE`: streamed text that follows
/// `delta` is appended to it; the first other update is `held` for after it.
async fn coalesce(
    mut delta: pb::WatchResponse,
    updates: &mut Updates,
    conversation: &Arc<crate::conversation::Conversation>,
    held: &mut Option<pb::WatchResponse>,
) -> pb::WatchResponse {
    let deadline = tokio::time::Instant::now() + COALESCE;
    loop {
        let next = tokio::select! {
            biased;
            _ = conversation.closing_cancelled() => break,
            _ = tokio::time::sleep_until(deadline) => break,
            recv = updates.recv() => recv,
        };
        match next {
            Ok(update) => {
                if !append_delta(&mut delta, &update) {
                    *held = Some((*update).clone());
                    break;
                }
            }
            // Too far behind: the snapshot after this text replaces it.
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                *held = Some(resync(conversation, updates));
                break;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
    }
    delta
}

/// A watcher too far behind starts again from now: a snapshot, and every
/// update after it on `updates`.
fn resync(
    conversation: &Arc<crate::conversation::Conversation>,
    updates: &mut Updates,
) -> pb::WatchResponse {
    let (snapshot, fresh) = conversation.watch();
    *updates = fresh;
    pb::WatchResponse {
        update: Some(Update::Snapshot(Box::new(snapshot))),
        ..Default::default()
    }
}

/// Whether `message` ends a watch: the switch to another conversation, as
/// an update or as the state a snapshot shows.
fn switched(message: &pb::WatchResponse) -> bool {
    let done = |sw: &pb::SessionSwitch| {
        sw.state.as_known() == Some(pb::SessionSwitchState::SESSION_SWITCH_STATE_SWITCHED)
    };
    match &message.update {
        Some(Update::SessionSwitch(sw)) => done(sw),
        Some(Update::Snapshot(snapshot)) => snapshot.session_switch.as_option().is_some_and(done),
        _ => false,
    }
}

/// Why a conversation another process is writing cannot be opened here.
const IN_USE: &str = "This conversation is open in another bruh session, and only one \
                      can write to it at a time. Close it there to continue here.";

pub(crate) struct Api(pub Arc<Server>, pub bool);

impl Api {
    pub(crate) fn http(server: Arc<Server>) -> Self {
        Self(server, false)
    }

    pub(crate) fn socket(server: Arc<Server>) -> Self {
        Self(server, true)
    }
}

fn invalid(error: impl std::fmt::Display) -> ConnectError {
    ConnectError::invalid_argument(format!("{error:#}"))
}

fn failed(error: impl std::fmt::Display) -> ConnectError {
    ConnectError::failed_precondition(format!("{error:#}"))
}

/// Why a conversation could not be opened, typed when its provider is not ready.
fn not_opened(error: anyhow::Error) -> ConnectError {
    let response = failed(&error);
    match error.downcast_ref::<crate::ProviderNotReady>() {
        Some(not_ready) => response.with_detail(connectrpc::ErrorDetail::from_message(
            "bruh.web.v1.ProviderNotReady",
            &pb::ProviderNotReady {
                provider: crate::provider_identity::to_proto(&not_ready.provider).into(),
                reason: not_ready.reason.clone(),
                chosen: not_ready.chosen,
                ..Default::default()
            },
        )),
        None => response,
    }
}

fn internal(error: impl std::fmt::Display) -> ConnectError {
    ConnectError::internal(format!("{error:#}"))
}

/// Strings from the browser that name things are short.
fn bounded(value: &str, limit: usize, what: &str) -> Result<(), ConnectError> {
    if value.len() > limit {
        return Err(invalid(format!("{what} is too long")));
    }
    Ok(())
}

fn provider_id(
    value: Option<&pb::__buffa::view::ProviderIdentityView<'_>>,
) -> Result<Option<ProviderId>, ConnectError> {
    value
        .map(|id| {
            let id = ProviderId::new(id.r#type, id.name);
            id.validate().map_err(invalid)?;
            Ok(id)
        })
        .transpose()
}

/// Browser steps taken for a message, put back unless the message is sent:
/// refused, failed, or abandoned by a caller that went away mid-send.
pub(crate) struct Steps<'a> {
    pub(crate) conversation: &'a crate::conversation::Conversation,
    pub(crate) activity: Option<bruh_browser::live::Activity>,
}

impl Drop for Steps<'_> {
    fn drop(&mut self) {
        if let Some(activity) = self.activity.take() {
            self.conversation.restore_browser_activity(activity);
        }
    }
}

/// One viewer input event, checked. `None` for an event this server does not
/// know, which a newer client may send.
pub(crate) fn browser_input(
    kind: pb::__buffa::oneof::browser_input_event::Kind,
) -> Result<Option<bruh_browser::live::Input>, ConnectError> {
    use bruh_browser::live::{Input, Pointer};
    use pb::__buffa::oneof::browser_input_event::Kind;
    let point = |x: f64, y: f64| -> Result<(), ConnectError> {
        if x.is_finite() && y.is_finite() {
            Ok(())
        } else {
            Err(invalid("Input coordinates must be numbers"))
        }
    };
    Ok(Some(match kind {
        Kind::Pointer(pointer) => {
            point(pointer.x, pointer.y)?;
            let kind = match pointer.r#type.as_known() {
                Some(pb::browser_pointer::Type::TYPE_MOVE) => Pointer::Move,
                Some(pb::browser_pointer::Type::TYPE_DOWN) => Pointer::Down,
                Some(pb::browser_pointer::Type::TYPE_UP) => Pointer::Up,
                _ => return Ok(None),
            };
            let button = u8::try_from(pointer.button)
                .ok()
                .filter(|b| *b <= 4)
                .ok_or_else(|| invalid("Unknown pointer button"))?;
            Input::Pointer {
                kind,
                x: pointer.x,
                y: pointer.y,
                button,
            }
        }
        Kind::Wheel(wheel) => {
            point(wheel.x, wheel.y)?;
            point(wheel.delta_x, wheel.delta_y)?;
            Input::Wheel {
                x: wheel.x,
                y: wheel.y,
                delta_x: wheel.delta_x.clamp(-10_000.0, 10_000.0),
                delta_y: wheel.delta_y.clamp(-10_000.0, 10_000.0),
            }
        }
        Kind::Key(key) => {
            bounded(&key.key, 32, "key")?;
            let down = match key.r#type.as_known() {
                Some(pb::browser_key::Type::TYPE_DOWN) => true,
                Some(pb::browser_key::Type::TYPE_UP) => false,
                _ => return Ok(None),
            };
            Input::Key {
                down,
                key: key.key.clone(),
            }
        }
        Kind::Text(text) => {
            bounded(&text, 64 * 1024, "typed text")?;
            Input::Text(text)
        }
        Kind::Navigate(url) => {
            bounded(&url, 8 * 1024, "url")?;
            if url.trim().is_empty() {
                return Err(invalid("Enter an address"));
            }
            Input::Navigate(url)
        }
        Kind::History(history) => match history.as_known() {
            Some(pb::BrowserHistory::BROWSER_HISTORY_BACK) => Input::Back,
            Some(pb::BrowserHistory::BROWSER_HISTORY_FORWARD) => Input::Forward,
            Some(pb::BrowserHistory::BROWSER_HISTORY_RELOAD) => Input::Reload,
            _ => return Ok(None),
        },
        Kind::SelectTab(tab) => {
            bounded(&tab, 128, "tab")?;
            Input::SelectTab(tab)
        }
        Kind::NewTab(tab) => {
            bounded(&tab.url, 8 * 1024, "url")?;
            Input::NewTab(Some(tab.url.clone()))
        }
        Kind::CloseTab(tab) => {
            bounded(&tab, 128, "tab")?;
            Input::CloseTab(tab)
        }
    }))
}

impl Api {
    /// Validate every route that queues a provider/model selection identically.
    async fn validate_selection(
        &self,
        provider: &ProviderId,
        model: &str,
        effort: Option<&str>,
    ) -> Result<(), ConnectError> {
        provider.validate().map_err(invalid)?;
        bounded(model, 256, "model")?;
        if let Some(effort) = effort {
            bounded(effort, 64, "effort")?;
        }
        let selected = self.0.factory.provider(Some(provider)).map_err(invalid)?;
        selected.ready().map_err(failed)?;
        let info = self
            .0
            .factory
            .model_info(Some(provider.clone()), Some(model.to_string()))
            .await
            .map_err(invalid)?;
        if !info.models.iter().any(|available| available == model) {
            return Err(invalid("Model is not available from this provider"));
        }
        if effort.is_some_and(|effort| !info.efforts.iter().any(|level| level == effort)) {
            return Err(invalid("Reasoning effort is not available for this model"));
        }
        Ok(())
    }

    async fn validate_action(
        &self,
        action: &bruh_core::action::Action,
    ) -> Result<(), ConnectError> {
        use bruh_core::action::Action;
        match action {
            // A conversation's id, writer and observers must continue naming
            // the same journal. Open another conversation instead of replacing it.
            Action::Resume(_) => Err(failed(
                "A shared conversation cannot switch journals; open the journal as another conversation",
            )),
            Action::Select {
                provider,
                model,
                effort,
            } => {
                self.validate_selection(provider, model, effort.as_deref())
                    .await
            }
            Action::ChangeDirectory(path) => {
                if !self.1 {
                    return Err(invalid(
                        "Changing directories requires a local socket client",
                    ));
                }
                bounded(&path.to_string_lossy(), 4096, "directory")
            }
            Action::Effort(Some(level)) => bounded(level, 64, "effort"),
            Action::Name(Some(name)) => bruh_core::session_store::validate_name(name)
                .map(|_| ())
                .map_err(invalid),
            _ => Ok(()),
        }
    }

    /// The durable catalog, optionally extended with socket-only entries.
    async fn summaries(
        &self,
        include_socket_entries: bool,
    ) -> Result<Vec<pb::ConversationSummary>, ConnectError> {
        let server = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut list = crate::catalog::summaries(&server)?;
            if include_socket_entries {
                crate::catalog::add_socket_entries(&server, &mut list);
            }
            Ok::<_, anyhow::Error>(list)
        })
        .await
        .map_err(internal)?
        .map_err(internal)
    }

    /// An agent's browser in a conversation, the root's when unnamed.
    async fn browser(
        &self,
        conversation: &str,
        agent: &str,
    ) -> Result<bruh_browser::LiveBrowser, ConnectError> {
        bounded(agent, 64, "agent")?;
        self.conversation(conversation)
            .await?
            .browser(agent)
            .map_err(|error| ConnectError::not_found(format!("{error:#}")))
    }

    /// A conversation's secret broker, when secrets are enabled.
    async fn secrets(
        &self,
        conversation: &str,
    ) -> Result<Arc<bruh_secrets::SecretBroker>, ConnectError> {
        self.conversation(conversation)
            .await?
            .secrets()
            .cloned()
            .ok_or_else(|| failed("Secrets are not enabled for this conversation"))
    }

    /// A new conversation whose journal is written at `journal`, which must
    /// not exist yet; with `copy`, starting as a copy of that journal's
    /// records (a terminal's `--session`, with `--resume`).
    async fn create_journal(
        &self,
        journal: &std::path::Path,
        copy: Option<&std::path::Path>,
        cwd: &str,
        options: pb::ConversationOptions,
    ) -> ServiceResult<pb::CreateConversationResponse> {
        if journal.exists() {
            return Err(failed(format!("{} already exists", journal.display())));
        }
        let cwd = if cwd.is_empty() {
            self.0.options.cwd.clone()
        } else {
            let dir = std::path::PathBuf::from(cwd);
            if !dir.is_absolute() || !dir.is_dir() {
                return Err(failed(format!("{} is not a directory", dir.display())));
            }
            dir
        };
        let id = self.0.id_for_any(journal).map_err(invalid)?;
        // Where it was asked for, even in the session directory, where a
        // daemon would name a new journal `web-<id>`.
        self.0.pin_journal(&id, journal);
        let Some(source) = copy else {
            self.0
                .hub
                .create_native_at(&self.0, id.clone(), cwd, options)
                .await
                .map_err(not_opened)?;
            return Response::ok(pb::CreateConversationResponse {
                id,
                ..Default::default()
            });
        };
        let store = self.0.store.clone();
        let factory = self.0.factory.clone();
        let (source, journal) = (source.to_path_buf(), journal.to_path_buf());
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let mut loaded = store.load(&source).map_err(|error| {
                if error
                    .chain()
                    .any(|cause| cause.is::<bruh_core::session::InUse>())
                {
                    anyhow::anyhow!("it is open in another bruh process")
                } else {
                    error
                }
            })?;
            // Opening the copy also reads and writes its settings sidecar.
            // Neither adopt another conversation's provider nor replace its file.
            let settings = journal.with_extension("settings.json");
            anyhow::ensure!(
                !bruh_core::switching::same_file(
                    &settings,
                    &source.with_extension("settings.json")
                ),
                "the copy and its source must have separate settings paths"
            );
            match std::fs::symlink_metadata(&settings) {
                Ok(_) => anyhow::bail!("{} already exists", settings.display()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            // A setup retry sends the same source and destination. Refuse an
            // unready saved provider before creating anything at that path.
            let id = &loaded.meta.provider;
            if !factory
                .provider_login()
                .is_some_and(|login| login.supports(id))
            {
                factory
                    .provider(Some(id))?
                    .ready()
                    .map_err(|error| crate::ProviderNotReady {
                        provider: id.clone(),
                        reason: format!("{error:#}"),
                        chosen: true,
                    })?;
            }
            let meta = bruh_core::session::Meta {
                cwd: cwd.display().to_string(),
                ..loaded.meta
            };
            // The complete log, plugin facts and superseded history
            // included, not just what is shown.
            let mut writer = store.create(&journal, &meta)?;
            loaded
                .records
                .extend(bruh_core::durable::Durable::copy_boundary(&loaded.records));
            writer.append_records(&loaded.records)?;
            Ok(())
        })
        .await
        .map_err(failed)?
        .map_err(not_opened)?;
        self.0.mark_copy(&id);
        self.0
            .hub
            .get_native(&self.0, &id, options)
            .await
            .map_err(not_opened)?;
        Response::ok(pb::CreateConversationResponse {
            id,
            ..Default::default()
        })
    }

    async fn conversation(
        &self,
        id: &str,
    ) -> Result<crate::conversation::ConversationLease, ConnectError> {
        crate::valid_id(id).map_err(invalid)?;
        self.0.hub.acquire(&self.0, id).await.map_err(|error| {
            if self.0.path(id).is_ok_and(|path| !path.exists()) {
                ConnectError::not_found(format!("no conversation `{id}`"))
            } else if error.chain().any(|e| e.is::<bruh_core::session::InUse>()) {
                ConnectError::aborted(IN_USE)
            } else {
                failed(error)
            }
        })
    }
}

// Concrete return types, where the trait allows any `Encodable`.
#[allow(refining_impl_trait)]
impl crate::connect::bruh::web::v1::BruhService for Api {
    async fn get_account(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::GetAccountRequest>,
    ) -> ServiceResult<pb::GetAccountResponse> {
        Response::ok(pb::GetAccountResponse {
            cwd: self.0.options.cwd.display().to_string(),
            max_upload_bytes: crate::uploads::MAX_UPLOAD as u64,
            home: std::env::var("HOME").ok().filter(|h| !h.is_empty()),
            ..Default::default()
        })
    }

    async fn list_providers(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::ListProvidersRequest>,
    ) -> ServiceResult<pb::ListProvidersResponse> {
        let login = self.0.factory.provider_login();
        let providers = self.0.factory.providers();
        Response::ok(pb::ListProvidersResponse {
            first_run: self.0.factory.first_run(&providers),
            providers: providers
                .into_iter()
                .map(|p| pb::Provider {
                    id: crate::provider_identity::to_proto(&p.id).into(),
                    available: p.available,
                    interactive_login: login.as_ref().is_some_and(|login| login.supports(&p.id)),
                    login_notice: login
                        .as_ref()
                        .filter(|login| login.supports(&p.id))
                        .and_then(|login| login.notice(&p.id))
                        .filter(|notice| notice.len() <= 4096),
                    // Configured, not cataloged: an attaching terminal must
                    // not wait for every provider's model discovery.
                    default_model: self
                        .0
                        .factory
                        .provider(Some(&p.id))
                        .map(|provider| provider.default_model().to_string())
                        .unwrap_or_default(),
                    ..Default::default()
                })
                .collect(),
            default_provider: self
                .0
                .factory
                .provider(None)
                .ok()
                .map(|provider| crate::provider_identity::to_proto(&provider.id()))
                .into(),
            ..Default::default()
        })
    }

    async fn get_provider_setup(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::GetProviderSetupRequest>,
    ) -> ServiceResult<pb::GetProviderSetupResponse> {
        Response::ok(self.setup()?.list().await)
    }

    async fn prepare_provider_setup(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::PrepareProviderSetupRequest>,
    ) -> ServiceResult<ServiceStream<pb::PrepareProviderSetupResponse>> {
        let provider = provider_id(request.provider.as_option())?
            .ok_or_else(|| invalid("A provider instance is required"))?;
        let setup = self.setup()?;
        let install = request.install;
        let progress = if install {
            "Installing…"
        } else {
            "Checking requirements…"
        };
        let started = futures_util::stream::once(async move {
            Ok(pb::PrepareProviderSetupResponse {
                progress: progress.into(),
                ..Default::default()
            })
        });
        // The stream owns the future, so disconnecting cancels the work too.
        let shutdown = self.0.shutdown.clone();
        let finished = futures_util::stream::once(async move {
            let requirements = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Err(ConnectError::canceled("The daemon is shutting down")),
                result = setup.prepare(provider, install) => result.map_err(failed)?,
            };
            Ok(pb::PrepareProviderSetupResponse {
                requirements,
                ..Default::default()
            })
        });
        Response::stream_ok(started.chain(finished).boxed())
    }

    async fn save_provider_setup(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SaveProviderSetupRequest>,
    ) -> ServiceResult<pb::SaveProviderSetupResponse> {
        let text = |value: Option<&str>, what: &str| {
            let value = value.unwrap_or_default().trim();
            bounded(value, 8 * 1024, what)?;
            if value.chars().any(char::is_control) {
                return Err(invalid(format!("{what} must be one line")));
            }
            Ok(value.to_string())
        };
        // The key is moved into what wipes it before anything can fail.
        let key = zeroize::Zeroizing::new(text(request.key, "The key")?);
        let address = text(request.address, "The address")?;
        bounded(request.model, 256, "model")?;
        let result = self
            .setup()?
            .save(crate::SetupRequest {
                provider: provider_id(request.provider.as_option())?
                    .ok_or_else(|| invalid("A provider instance is required"))?,
                key: request.key.is_some().then_some(key),
                address: request.address.is_some().then_some(address),
                model: (!request.model.is_empty()).then(|| request.model.to_string()),
                select: request.select,
                unchecked: request.unchecked,
            })
            .await
            .map_err(failed)?;
        Response::ok(pb::SaveProviderSetupResponse {
            result: Some(result),
            ..Default::default()
        })
    }

    async fn start_provider_login(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::StartProviderLoginRequest>,
    ) -> ServiceResult<ServiceStream<pb::StartProviderLoginResponse>> {
        let id = provider_id(request.provider.as_option())?
            .ok_or_else(|| invalid("A provider instance is required"))?;
        if self.0.factory.provider(Some(&id)).is_err() {
            return Err(ConnectError::not_found("Unknown provider instance"));
        }
        let login = self
            .0
            .factory
            .provider_login()
            .filter(|login| login.supports(&id))
            .ok_or_else(|| failed("This provider instance does not support interactive sign-in"))?;
        Response::stream_ok(self.0.provider_logins.start(
            &*login,
            &id,
            self.1,
            self.0.shutdown.clone(),
        )?)
    }

    async fn submit_provider_login(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SubmitProviderLoginRequest>,
    ) -> ServiceResult<pb::SubmitProviderLoginResponse> {
        self.0
            .provider_logins
            .submit(request.input_handle, request.value, self.1)?;
        Response::ok(pb::SubmitProviderLoginResponse::default())
    }

    async fn get_model_info(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetModelInfoRequest>,
    ) -> ServiceResult<pb::GetModelInfoResponse> {
        let provider = provider_id(request.provider.as_option())?;
        bounded(request.model, 256, "model")?;
        let model = (!request.model.is_empty()).then(|| request.model.to_string());
        let info = self
            .0
            .factory
            .model_info(provider, model.clone())
            .await
            .map_err(invalid)?;
        if model.is_some_and(|model| !info.models.contains(&model)) {
            return Err(invalid("Model is not available from this provider"));
        }
        Response::ok(pb::GetModelInfoResponse {
            default_model: info.default_model,
            models: info.models,
            context_window: info.context_window,
            efforts: info.efforts,
            default_effort: info.default_effort,
            display_name: info.display_name,
            unavailable_models: info
                .unavailable_models
                .into_iter()
                .map(|u| pb::UnavailableModel {
                    name: u.name,
                    reason: u.reason,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    }

    async fn get_provider_quota(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetProviderQuotaRequest>,
    ) -> ServiceResult<pb::GetProviderQuotaResponse> {
        let id = provider_id(request.provider.as_option())?;
        // The registry's authoritative Arc owns auth, cache, and singleflight.
        // Never readiness-check inference or create a conversation for metadata.
        let provider = self
            .0
            .factory
            .provider(id.as_ref())
            .map_err(|_| invalid("Unknown provider"))?;
        let refresh = if request.refresh {
            bruh_core::provider::quota::QuotaRefresh::Refresh
        } else {
            bruh_core::provider::quota::QuotaRefresh::IfStale
        };
        // No spawned work: dropping the route future drops this cache waiter.
        let report = provider.quota(refresh).await;
        Response::ok(quota::response(report))
    }

    async fn list_conversations(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::ListConversationsRequest>,
    ) -> ServiceResult<pb::ListConversationsResponse> {
        let conversations = self.summaries(self.1).await?;
        Response::ok(pb::ListConversationsResponse {
            conversations,
            ..Default::default()
        })
    }

    async fn watch_conversations(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::WatchConversationsRequest>,
    ) -> ServiceResult<ServiceStream<pb::WatchConversationsResponse>> {
        use pb::__buffa::oneof::watch_conversations_response::Update as ListUpdate;
        let permit = self
            .0
            .list_watchers
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                ConnectError::resource_exhausted("Too many conversation lists open in browsers")
            })?;
        let changes = self.0.catalog.subscribe(&self.0);
        // The first list is read now, not taken from a poller that may only
        // just have started; everyone following gets it too.
        let list = self.summaries(false).await?;
        self.0.catalog.publish(list.clone());
        let sent: std::collections::HashMap<_, _> =
            list.iter().map(|s| (s.id.clone(), s.clone())).collect();
        let first = pb::WatchConversationsResponse {
            update: Some(ListUpdate::Snapshot(Box::new(
                pb::ListConversationsResponse {
                    conversations: list,
                    ..Default::default()
                },
            ))),
            ..Default::default()
        };
        let heartbeat = {
            let heartbeat = self.0.heartbeat(HEARTBEAT);
            tokio::time::interval_at(tokio::time::Instant::now() + heartbeat, heartbeat)
        };
        let shutdown = self.0.shutdown.clone();
        let state = (Some(first), sent, changes, heartbeat, shutdown, permit);
        let stream = futures_util::stream::unfold(state, |mut state| async move {
            let (first, sent, changes, heartbeat, shutdown, _permit) = &mut state;
            if let Some(first) = first.take() {
                return Some((Ok(first), state));
            }
            loop {
                let update = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return None,
                    changed = changes.changed() => {
                        changed.ok()?;
                        let list = changes.borrow_and_update().clone();
                        match crate::catalog::changes(sent, &list) {
                            Some(changed) => ListUpdate::Changed(Box::new(changed)),
                            None => continue,
                        }
                    }
                    _ = heartbeat.tick() => ListUpdate::Heartbeat(Box::default()),
                };
                let next = pb::WatchConversationsResponse {
                    update: Some(update),
                    ..Default::default()
                };
                return Some((Ok(next), state));
            }
        });
        Response::stream_ok(stream.boxed())
    }

    async fn watch_host(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::WatchHostRequest>,
    ) -> ServiceResult<ServiceStream<pb::WatchHostResponse>> {
        Response::stream_ok(self.0.watch_host(self.0.heartbeat(HEARTBEAT))?)
    }

    async fn create_conversation(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::CreateConversationRequest>,
    ) -> ServiceResult<pb::CreateConversationResponse> {
        bounded(request.cwd, 4096, "cwd")?;
        let req_path = request.path.unwrap_or_default();
        bounded(req_path, 4096, "path")?;
        let journal = request.journal.unwrap_or_default();
        bounded(journal, 4096, "journal")?;
        if !self.1
            && (request.path.is_some() || request.journal.is_some() || request.options.is_set())
        {
            return Err(invalid(
                "Journal paths and construction options require a local socket client",
            ));
        }
        if self.1 {
            if request.path.is_some()
                && (req_path.is_empty() || (request.journal.is_none() && !request.cwd.is_empty()))
            {
                return Err(invalid(
                    "Choose either a journal path or a working directory",
                ));
            }
            if request.journal.is_some() && journal.is_empty() {
                return Err(invalid("The new journal needs a path"));
            }
            if let Some(options) = request.options.as_option() {
                provider_id(options.provider.as_option())?;
                bounded(options.model, 256, "model")?;
                bounded(options.effort, 64, "effort")?;
                bounded(options.browser_profile, 4096, "browser profile")?;
                if options.profile.as_known().is_none() {
                    return Err(invalid("Unknown conversation profile"));
                }
            }
            let options = request
                .options
                .as_option()
                .map(|o| o.to_owned_message())
                .transpose()
                .map_err(invalid)?
                .unwrap_or_default();
            if !journal.is_empty() {
                return self
                    .create_journal(
                        std::path::Path::new(journal),
                        (!req_path.is_empty()).then(|| std::path::Path::new(req_path)),
                        request.cwd,
                        options,
                    )
                    .await;
            }
            if !req_path.is_empty() {
                let path = std::path::Path::new(req_path);
                // An open external conversation may still have a deferred journal.
                // An unopened external path must already be a file.
                let id = if path.parent() != Some(self.0.options.directory.as_path())
                    && !path.is_file()
                {
                    let known = self
                        .0
                        .external
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|(_, known)| known.as_path() == path)
                        .map(|(id, _)| id.clone());
                    known
                        .filter(|id| self.0.hub.live(id).is_some())
                        .ok_or_else(|| invalid(format!("no journal at {}", path.display())))?
                } else {
                    self.0.id_for_any(path).map_err(invalid)?
                };
                self.0
                    .hub
                    .get_native(&self.0, &id, options)
                    .await
                    .map_err(|error| {
                        if error.chain().any(|e| e.is::<bruh_core::session::InUse>()) {
                            ConnectError::aborted(IN_USE)
                        } else {
                            not_opened(error)
                        }
                    })?;
                return Response::ok(pb::CreateConversationResponse {
                    id,
                    ..Default::default()
                });
            }
            let cwd = if request.cwd.is_empty() {
                self.0.options.cwd.clone()
            } else {
                let dir = std::path::PathBuf::from(request.cwd);
                if !dir.is_absolute() || !dir.is_dir() {
                    return Err(failed(format!("{} is not a directory", dir.display())));
                }
                dir
            };
            let conversation = self
                .0
                .hub
                .create_native(&self.0, cwd, options)
                .await
                .map_err(not_opened)?;
            return Response::ok(pb::CreateConversationResponse {
                id: conversation.id.clone(),
                ..Default::default()
            });
        }
        let cwd =
            if request.cwd.is_empty() || std::path::Path::new(request.cwd) == self.0.options.cwd {
                None
            } else {
                // A project the server knows, never a path the browser made up.
                let wanted = request.cwd.to_string();
                let known = self
                    .summaries(false)
                    .await?
                    .iter()
                    .any(|summary| summary.cwd == wanted);
                if !known {
                    return Err(invalid("Not a known project"));
                }
                let dir = std::path::PathBuf::from(wanted);
                if !dir.is_dir() {
                    return Err(failed(format!("{} is not a directory", dir.display())));
                }
                Some(dir)
            };
        let conversation = self.0.hub.create(&self.0, cwd).await.map_err(not_opened)?;
        self.0.catalog.nudge();
        Response::ok(pb::CreateConversationResponse {
            id: conversation.id.clone(),
            ..Default::default()
        })
    }

    async fn fork_conversation(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ForkConversationRequest>,
    ) -> ServiceResult<pb::ForkConversationResponse> {
        bounded(request.source_conversation_id, 128, "source conversation")?;
        bounded(request.idempotency_key, 64, "fork key")?;
        let fork = self
            .0
            .forks
            .fork(
                &self.0,
                request.source_conversation_id,
                request.idempotency_key,
            )
            .await?;
        self.0.catalog.nudge();
        Response::ok(fork)
    }

    async fn rename_conversation(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::RenameConversationRequest>,
    ) -> ServiceResult<pb::RenameConversationResponse> {
        if !request.title.is_empty() {
            bruh_core::session_store::validate_name(request.title).map_err(invalid)?;
        }
        let path = self.0.path(request.id).map_err(invalid)?;
        let (title, revision) = (request.title.to_string(), request.revision);
        let store = self
            .0
            .hub
            .live(request.id)
            .map_or_else(|| self.0.store.clone(), |live| live.store.clone());
        let info = tokio::task::spawn_blocking(move || {
            store.rename(
                &path,
                revision,
                (!title.is_empty()).then_some(title.as_str()),
            )
        })
        .await
        .map_err(internal)?
        .map_err(failed)?;
        if let Some(live) = self.0.hub.live(request.id) {
            live.set_title(info.name.clone().unwrap_or_default(), info.revision);
        }
        self.0.catalog.nudge();
        Response::ok(pb::RenameConversationResponse {
            title: info.name.unwrap_or_default(),
            revision: info.revision,
            ..Default::default()
        })
    }

    async fn watch(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::WatchRequest>,
    ) -> ServiceResult<ServiceStream<pb::WatchResponse>> {
        if request.transcript_cache.len() > 256 {
            return Err(invalid("Too many cached transcripts"));
        }
        let mut names = std::collections::HashSet::new();
        for cursor in request.transcript_cache.iter() {
            bounded(cursor.agent, 64, "cached transcript agent")?;
            if !names.insert(cursor.agent.to_string()) {
                return Err(invalid("Duplicate cached transcript agent"));
            }
        }
        let permit = self.0.watchers.clone().try_acquire_owned().map_err(|_| {
            ConnectError::resource_exhausted("Too many open conversations in browsers")
        })?;
        let server = self.0.clone();
        let request = request.to_owned_message();
        // Opening may take longer than the browser's connection timeout. Do
        // it inside the body so heartbeats can flow during setup and replay;
        // dropping the stream still drops its unfinished open.
        let local = self.1;
        let opening = async move {
            if server.hub.live_any(&request.conversation_id).is_none()
                && let Some((target_id, target_label)) =
                    server.hub.redirect(&request.conversation_id)
            {
                let redirected = pb::WatchResponse {
                    update: Some(Update::SessionSwitch(Box::new(pb::SessionSwitch {
                        state: pb::SessionSwitchState::SESSION_SWITCH_STATE_SWITCHED.into(),
                        target_conversation_id: target_id,
                        target_label,
                        ..Default::default()
                    }))),
                    ..Default::default()
                };
                return Ok::<_, ConnectError>(
                    futures_util::stream::once(async move { Ok(redirected) }).boxed(),
                );
            }
            let lease = Api(server, local)
                .conversation(&request.conversation_id)
                .await?;
            let guard = lease.watcher();
            let conversation = lease.into_arc();
            let (snapshot, updates) = conversation.watch_with_cache(&request.transcript_cache);
            let snapshot_switched = snapshot.session_switch.as_option().is_some_and(|sw| {
                sw.state.as_known() == Some(pb::SessionSwitchState::SESSION_SWITCH_STATE_SWITCHED)
            });
            let first = pb::WatchResponse {
                update: Some(Update::Snapshot(Box::new(snapshot))),
                ..Default::default()
            };
            let state = (
                Some(first),
                updates,
                conversation,
                guard,
                None,
                false,
                snapshot_switched,
            );
            let stream = futures_util::stream::unfold(state, move |mut state| async move {
                let (first, updates, conversation, _guard, held, done, snapshot_switched) =
                    &mut state;
                if *done {
                    return None;
                }
                if let Some(first) = first.take() {
                    if *snapshot_switched {
                        *done = true;
                    }
                    return Some((Ok(first), state));
                }
                // Too far behind to catch up: start again from now. A lag
                // that a non-blocking read finds is the same lag, not an
                // empty queue: reading on past it would skip the updates the
                // channel dropped (streamed text, say) without a snapshot.
                let next = if let Some(held) = held.take() {
                    Some(held)
                } else {
                    match updates.try_recv() {
                        Ok(buffered) => Some((*buffered).clone()),
                        Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                            Some(resync(conversation, updates))
                        }
                        Err(_) if conversation.is_closing() => None,
                        Err(_) => tokio::select! {
                            biased;
                            recv = updates.recv() => match recv {
                                Ok(update) => Some((*update).clone()),
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                    Some(resync(conversation, updates))
                                }
                                // The conversation closed.
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
                            },
                            _ = conversation.closing_cancelled() => None,
                        },
                    }
                };
                if next.as_ref().is_some_and(switched) {
                    *done = true;
                }
                // Text goes out in frames, to a browser and a terminal alike
                // (`docs/specs/web.md`). A gathered delta carries its last
                // part's sequence, which a terminal holds it by.
                let next = match next {
                    Some(next) if is_delta(&next) => {
                        Some(coalesce(next, updates, conversation, held).await)
                    }
                    next => next,
                };
                next.map(|next| (Ok(next), state))
            });
            Ok::<_, ConnectError>(stream.boxed())
        };
        let updates = futures_util::stream::once(opening).try_flatten().boxed();
        // The first tick is immediate if opening is pending; subsequent ticks
        // also keep idle streams alive after the snapshot.
        let heartbeat = tokio::time::interval(self.0.heartbeat(HEARTBEAT));
        let shutdown = self.0.shutdown.clone();
        let state = (updates, heartbeat, permit, shutdown);
        let stream = futures_util::stream::unfold(state, |mut state| async move {
            let (updates, heartbeat, _permit, shutdown) = &mut state;
            let next = tokio::select! {
                biased;
                // Shutdown cancels an unfinished open as well as a live watch.
                _ = shutdown.cancelled() => None,
                update = updates.next() => update,
                _ = heartbeat.tick() => Some(Ok(pb::WatchResponse {
                    update: Some(Update::Heartbeat(Box::default())),
                    ..Default::default()
                })),
            };
            next.map(|next| (next, state))
        });
        Response::stream_ok(stream.boxed())
    }

    async fn get_transcript(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetTranscriptRequest>,
    ) -> ServiceResult<pb::GetTranscriptResponse> {
        bounded(request.agent, 64, "agent")?;
        crate::valid_id(request.conversation_id).map_err(invalid)?;
        // Indices belong to the open conversation a watcher was shown; a
        // closed one has none of them, so it is not reopened for this.
        let page = self
            .0
            .hub
            .live(request.conversation_id)
            .and_then(|live| live.transcript(request.agent, request.before, request.epoch))
            .ok_or_else(|| {
                ConnectError::failed_precondition("This transcript has changed; reload it.")
            })?;
        let (entries, start) = page;
        Response::ok(pb::GetTranscriptResponse {
            entries,
            start,
            ..Default::default()
        })
    }

    async fn list_execution_calls(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ListExecutionCallsRequest>,
    ) -> ServiceResult<pb::ListExecutionCallsResponse> {
        bounded(request.agent, 64, "agent")?;
        bounded(request.call_id, 256, "call id")?;
        crate::valid_id(request.conversation_id).map_err(invalid)?;
        if request.call_id.is_empty() {
            return Err(invalid("call id is required"));
        }
        let filter = match request.kind {
            None => None,
            Some(kind) => {
                let kind = kind
                    .as_known()
                    .and_then(crate::effects::kind_from_proto)
                    .ok_or_else(|| invalid("unknown activity kind"))?;
                if let Some(name) = request.name {
                    bounded(name, 1024, "name")?;
                }
                Some(bruh_core::call_log::CallFilter {
                    kind,
                    name: request.name.map(str::to_owned),
                })
            }
        };
        let root = self.0.path(request.conversation_id).map_err(invalid)?;
        let agent = request.agent.to_owned();
        let call_id = request.call_id.to_owned();
        let offset = request.offset as usize;
        let expected_total = request.expected_total;
        let limit = match request.limit {
            0 => 100,
            limit => (limit as usize).min(bruh_core::call_log::CALL_PAGE_LIMIT),
        };
        let store = self.0.store.clone();
        let page = tokio::task::spawn_blocking(move || -> Result<_, ConnectError> {
            if !root.is_file() {
                return Err(ConnectError::not_found(format!(
                    "no conversation `{}`",
                    root.file_stem().unwrap_or_default().to_string_lossy()
                )));
            }
            let journal = if agent.is_empty() || agent == bruh_agents::ROOT {
                root
            } else {
                bruh_agents::journal_of(&root, &agent)
                    .map_err(failed)?
                    .ok_or_else(|| ConnectError::not_found(format!("no agent `{agent}`")))?
            };
            let log = store.call_log(&journal).ok_or_else(|| {
                ConnectError::not_found("This conversation's store keeps no call log")
            })?;
            // A call id can repeat: a log that knows of a different number of
            // calls under it is another script's, or not all of this one's.
            use bruh_core::call_log::PageError;
            bruh_core::call_log::execution_page(
                log.as_ref(),
                &call_id,
                filter.as_ref(),
                offset,
                limit,
                expected_total.map(u64::from),
            )
            .map_err(|error| match error {
                PageError::Missing => ConnectError::not_found(error.to_string()),
                PageError::Mismatch => ConnectError::failed_precondition(error.to_string()),
                PageError::Failed(error) => failed(error),
            })
        })
        .await
        .map_err(internal)??;
        let count = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
        Response::ok(pb::ListExecutionCallsResponse {
            total: count(page.total),
            unrecorded: count(page.unrecorded),
            calls: page
                .calls
                .into_iter()
                .map(|call| pb::ExecutionCall {
                    arguments_bytes: (call.bare
                        || call.arguments_bytes > call.arguments.len() as u64)
                        .then_some(call.arguments_bytes),
                    result_bytes: (call.bare || call.result_bytes > call.result.len() as u64)
                        .then_some(call.result_bytes),
                    name: call.name,
                    arguments: call.arguments,
                    result: call.result,
                    is_error: call.is_error,
                    elapsed_ms: call.elapsed_ms,
                    computer: call.computer,
                    ordinal: count(call.ordinal),
                    bare: call.bare,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    }

    async fn send_session_message(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::SendSessionMessageRequest>,
    ) -> ServiceResult<pb::SendSessionMessageResponse> {
        Err(ConnectError::permission_denied(
            "session messaging requires its local owner endpoint",
        ))
    }

    async fn wait_session_message(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::WaitSessionMessageRequest>,
    ) -> ServiceResult<pb::WaitSessionMessageResponse> {
        Err(ConnectError::permission_denied(
            "session messaging requires its local owner endpoint",
        ))
    }

    async fn authorize_session_message(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::AuthorizeSessionMessageRequest>,
    ) -> ServiceResult<pb::AuthorizeSessionMessageResponse> {
        Err(ConnectError::permission_denied(
            "session messaging requires its local owner endpoint",
        ))
    }

    async fn dictate(
        &self,
        _: RequestContext,
        requests: connectrpc::InboundStream<pb::DictateRequest>,
    ) -> ServiceResult<ServiceStream<pb::DictateResponse>> {
        // Browsers have their WebSocket; this is the attached terminal's.
        if !self.1 {
            return Err(ConnectError::permission_denied(
                "dictation over RPC is for attached terminals",
            ));
        }
        let engine =
            self.0.speech.get().cloned().ok_or_else(|| {
                ConnectError::unimplemented("this daemon does not recognise speech")
            })?;
        let slot = self
            .0
            .speech_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                ConnectError::resource_exhausted("Too many dictations at once; try again shortly")
            })?;
        Response::ok(crate::speech::relay(self.0.clone(), engine, requests, slot))
    }

    async fn validate_session_message_source(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::ValidateSessionMessageSourceRequest>,
    ) -> ServiceResult<pb::ValidateSessionMessageSourceResponse> {
        Err(ConnectError::permission_denied(
            "session messaging requires its local owner endpoint",
        ))
    }

    async fn send(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SendRequest>,
    ) -> ServiceResult<pb::SendResponse> {
        bounded(request.agent, 64, "agent")?;
        let conversation = self.conversation(request.conversation_id).await?;
        let text = request.text.to_string();
        let ids: Vec<String> = request
            .attachment_ids
            .iter()
            .map(|s| s.to_string())
            .collect();
        let agent = request.agent.to_string();
        // What the human did in this agent's browser goes with what they say,
        // unless what they say is a command: an instruction to the harness,
        // not a message, whose input to the model (if any) is its own text.
        // With attachments it is a message, whatever it starts with.
        let activity = if ids.is_empty() && conversation.is_command(&agent, &text) {
            None
        } else {
            conversation.take_browser_activity(&agent).await
        };
        let mut steps = Steps {
            conversation: &conversation,
            activity,
        };
        let block = steps
            .activity
            .as_ref()
            .map(|activity| activity.prompt_block())
            .unwrap_or_default();
        let command_only = request.command_only.unwrap_or(false);
        let uploads = self.0.uploads.clone();
        let prompt = tokio::task::spawn_blocking(move || uploads.prompt(text, &block, ids))
            .await
            .map_err(internal)?
            .map_err(invalid)?;
        let reply = conversation
            .send(&agent, prompt, command_only)
            .await
            .map_err(failed)?;
        steps.activity = None;
        let (message, table) = match reply {
            Some((message, table)) => (
                Some(message),
                table
                    .as_ref()
                    .map(crate::proto_conv::command_table_to_proto),
            ),
            None => (None, None),
        };
        Response::ok(pb::SendResponse {
            message,
            table: table.into(),
            watch_seq: Some(conversation.published()),
            ..Default::default()
        })
    }

    async fn stop(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::StopRequest>,
    ) -> ServiceResult<pb::StopResponse> {
        bounded(request.agent, 64, "agent")?;
        let maintenance_only = request.maintenance_only.unwrap_or(false);
        // Child agents do not expose turn identities yet. Never silently
        // reinterpret a numbered child stop as an unguarded current-turn stop.
        if request.turn.is_some() && !request.agent.is_empty() && request.agent != bruh_agents::ROOT
        {
            return Err(invalid(
                "Turn-numbered stops are only supported for the root agent",
            ));
        }
        if maintenance_only && (!request.agent.is_empty() || request.turn.is_some()) {
            return Err(invalid(
                "Maintenance cancellation cannot name an agent or turn",
            ));
        }
        let conversation = self.conversation(request.conversation_id).await?;
        if maintenance_only {
            conversation.cancel_maintenance();
        } else {
            conversation
                .stop(request.agent, request.turn)
                .map_err(failed)?;
        }
        Response::ok(pb::StopResponse::default())
    }

    async fn configure(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ConfigureRequest>,
    ) -> ServiceResult<pb::ConfigureResponse> {
        let provider = provider_id(request.provider.as_option())?
            .ok_or_else(|| invalid("Provider type and name are required"))?;
        let model = request.model.to_string();
        let effort = (!request.effort.is_empty()).then(|| request.effort.to_string());
        // Checked before queueing, so a bad choice fails here, not later.
        self.validate_selection(&provider, &model, effort.as_deref())
            .await?;
        let conversation = self.conversation(request.conversation_id).await?;
        conversation
            .configure(provider, model, effort)
            .map_err(failed)?;
        Response::ok(pb::ConfigureResponse::default())
    }

    async fn compact(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::CompactRequest>,
    ) -> ServiceResult<pb::CompactResponse> {
        let conversation = self.conversation(request.conversation_id).await?;
        conversation.compact().map_err(failed)?;
        Response::ok(pb::CompactResponse {
            watch_seq: Some(conversation.published()),
            ..Default::default()
        })
    }

    async fn run_action(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::RunActionRequest>,
    ) -> ServiceResult<pb::RunActionResponse> {
        let action = request
            .action
            .as_option()
            .map(|spec| {
                let owned = spec.to_owned_message().map_err(invalid)?;
                crate::proto_conv::action_from_proto(&owned)
                    .ok_or_else(|| invalid("Unknown action"))
            })
            .transpose()?;
        if let Some(action) = &action {
            self.validate_action(action).await?;
        }
        let observed = if let Some(obs) = request.observe_effort_options.as_option() {
            // Only the trusted local picker may report provider metadata. A
            // browser must use the server's model-info route, not overwrite it.
            if !self.1 {
                return Err(invalid(
                    "Observing effort options requires a local socket client",
                ));
            }
            let provider = provider_id(obs.provider.as_option())?
                .ok_or_else(|| invalid("Provider type and name are required"))?;
            bounded(obs.model, 256, "model")?;
            if obs.levels.len() > 64 {
                return Err(invalid("Too many reasoning effort levels"));
            }
            for level in obs.levels.iter() {
                bounded(level, 64, "effort")?;
            }
            if let Some(default) = obs.default_effort {
                bounded(default, 64, "default effort")?;
            }
            Some((provider, obs))
        } else {
            None
        };
        // Validate the whole request before opening or mutating a conversation.
        let conversation = self.conversation(request.conversation_id).await?;
        if request.human_input {
            conversation.human_input();
        }
        if let Some((provider, obs)) = observed {
            conversation.observe_effort_options(
                &provider,
                obs.model,
                bruh_core::provider::EffortOptions {
                    levels: obs.levels.iter().map(|s| s.to_string()).collect(),
                    default: obs.default_effort.map(|s| s.to_string()),
                },
            );
        }
        let action_id = action
            .map(|action| conversation.queue(action, request.generation))
            .transpose()
            .map_err(failed)?
            .flatten();
        Response::ok(pb::RunActionResponse {
            action_id,
            watch_seq: Some(conversation.published()),
            ..Default::default()
        })
    }

    async fn open_browser(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::OpenBrowserRequest>,
    ) -> ServiceResult<pb::OpenBrowserResponse> {
        let browser = self.browser(request.conversation_id, request.agent).await?;
        browser.open().await.map_err(failed)?;
        Response::ok(pb::OpenBrowserResponse::default())
    }

    async fn start_browser_stream(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::StartBrowserStreamRequest>,
    ) -> ServiceResult<pb::StartBrowserStreamResponse> {
        bounded(request.tab, 128, "tab")?;
        let browser = self.browser(request.conversation_id, request.agent).await?;
        let (stream_id, offer) = browser
            .start_stream(Some(request.tab))
            .await
            .map_err(failed)?;
        // The viewer tries first the address it reached this host by.
        let reached = context
            .extensions()
            .get::<axum::extract::ConnectInfo<crate::Reached>>()
            .and_then(|info| info.0.0);
        let offer_sdp = match reached {
            Some(address) => bruh_browser::live::offer_preferring(&offer, address),
            None => offer,
        };
        Response::ok(pb::StartBrowserStreamResponse {
            stream_id,
            offer_sdp,
            ..Default::default()
        })
    }

    async fn answer_browser_stream(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::AnswerBrowserStreamRequest>,
    ) -> ServiceResult<pb::AnswerBrowserStreamResponse> {
        bounded(request.stream_id, 64, "stream")?;
        bounded(request.answer_sdp, 64 * 1024, "answer")?;
        let browser = self.browser(request.conversation_id, request.agent).await?;
        browser
            .answer_stream(request.stream_id, request.answer_sdp)
            .await
            .map_err(failed)?;
        Response::ok(pb::AnswerBrowserStreamResponse::default())
    }

    async fn switch_browser_stream(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SwitchBrowserStreamRequest>,
    ) -> ServiceResult<pb::SwitchBrowserStreamResponse> {
        bounded(request.stream_id, 64, "stream")?;
        bounded(request.tab, 128, "tab")?;
        let browser = self.browser(request.conversation_id, request.agent).await?;
        browser
            .switch_stream(request.stream_id, request.tab)
            .await
            .map_err(failed)?;
        Response::ok(pb::SwitchBrowserStreamResponse::default())
    }

    async fn stop_browser_stream(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::StopBrowserStreamRequest>,
    ) -> ServiceResult<pb::StopBrowserStreamResponse> {
        bounded(request.stream_id, 64, "stream")?;
        let browser = self.browser(request.conversation_id, request.agent).await?;
        browser
            .stop_stream(request.stream_id)
            .await
            .map_err(failed)?;
        Response::ok(pb::StopBrowserStreamResponse::default())
    }

    async fn control_browser(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ControlBrowserRequest>,
    ) -> ServiceResult<pb::ControlBrowserResponse> {
        use pb::BrowserControlAction as A;
        bounded(request.note, 2000, "note")?;
        bounded(request.tab, 128, "tab")?;
        let browser = self.browser(request.conversation_id, request.agent).await?;
        match request.action.as_known() {
            Some(A::BROWSER_CONTROL_ACTION_TAKE) => browser.take_control().await,
            Some(A::BROWSER_CONTROL_ACTION_RELEASE) => browser.release_control().await,
            Some(A::BROWSER_CONTROL_ACTION_PRIVATE_ON) => browser.set_private(true),
            Some(A::BROWSER_CONTROL_ACTION_PRIVATE_OFF) => browser.set_private(false),
            Some(A::BROWSER_CONTROL_ACTION_MARK) => {
                browser.mark(request.note, Some(request.tab)).await
            }
            Some(A::BROWSER_CONTROL_ACTION_DISCARD) => {
                browser.discard_activity();
                Ok(())
            }
            _ => return Err(invalid("Unknown browser control action")),
        }
        .map_err(failed)?;
        Response::ok(pb::ControlBrowserResponse::default())
    }

    async fn browser_input(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::BrowserInputRequest>,
    ) -> ServiceResult<pb::BrowserInputResponse> {
        bounded(request.tab, 128, "tab")?;
        if request.events.len() > 512 {
            return Err(invalid("Too many input events at once"));
        }
        let browser = self.browser(request.conversation_id, request.agent).await?;
        let request = request.to_owned_message();
        let events = request
            .events
            .into_iter()
            .filter_map(|event| browser_input(event.kind?).transpose())
            .collect::<Result<Vec<_>, _>>()?;
        let editable = browser
            .input(Some(&request.tab), events)
            .await
            .map_err(failed)?;
        Response::ok(pb::BrowserInputResponse {
            editable,
            ..Default::default()
        })
    }

    /// `GET /api/browser/frame` for a client with only this service: the
    /// attached terminal. The same bounds and the same distinction between
    /// nothing running and a capture that failed.
    async fn get_browser_frame(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetBrowserFrameRequest>,
    ) -> ServiceResult<pb::GetBrowserFrameResponse> {
        bounded(request.tab, 128, "tab")?;
        bounded(request.since, 128, "since")?;
        let quality = match request.quality {
            None => 75,
            Some(quality @ 1..=100) => quality as u8,
            Some(_) => return Err(invalid("Quality must be 1 to 100")),
        };
        let browser = self.browser(request.conversation_id, request.agent).await?;
        let since = (!request.since.is_empty()).then_some(request.since);
        let frame = match browser.frame(Some(request.tab), quality, since).await {
            Ok(frame) => frame,
            // Nothing to show is not a failure to show it: a viewer offers to
            // start one. A capture that failed is an error it should report.
            Err(error) if !browser.is_running().await => return Err(failed(error)),
            Err(error) => return Err(ConnectError::unavailable(format!("{error:#}"))),
        };
        Response::ok(match frame {
            None => pb::GetBrowserFrameResponse {
                unchanged: true,
                ..Default::default()
            },
            Some(frame) => pb::GetBrowserFrameResponse {
                jpeg: frame.jpeg,
                width: frame.width,
                height: frame.height,
                etag: frame.etag,
                ..Default::default()
            },
        })
    }

    async fn delete_agent(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::DeleteAgentRequest>,
    ) -> ServiceResult<pb::DeleteAgentResponse> {
        let conversation = self.conversation(request.conversation_id).await?;
        let deleted = conversation.delete_agent(request.agent).map_err(failed)?;
        Response::ok(pb::DeleteAgentResponse {
            deleted,
            ..Default::default()
        })
    }

    async fn report_panel_view(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ReportPanelViewRequest>,
    ) -> ServiceResult<pb::ReportPanelViewResponse> {
        crate::valid_id(request.conversation_id).map_err(invalid)?;
        // Only a conversation that is open: a report never opens one.
        if let Some(agents) = self
            .0
            .hub
            .live(request.conversation_id)
            .and_then(|conversation| conversation.agents().cloned())
        {
            agents.set_panel_view(Some(bruh_agents::PanelView {
                open: request.open,
                width_px: request.width_px.min(4096),
            }));
        }
        Response::ok(pb::ReportPanelViewResponse::default())
    }

    /// What one of the root's background tasks writes, as it writes it. Only
    /// a conversation already open: watching output never opens one.
    async fn watch_task_output(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::WatchTaskOutputRequest>,
    ) -> ServiceResult<ServiceStream<pb::WatchTaskOutputResponse>> {
        crate::valid_id(request.conversation_id).map_err(invalid)?;
        let conversation = self
            .0
            .hub
            .live(request.conversation_id)
            .ok_or_else(|| ConnectError::not_found("The conversation is not open"))?;
        let output = conversation
            .task_output(request.task_id)
            .ok_or_else(|| ConnectError::not_found("No output is kept for that task"))?;
        drop(conversation);
        let changes = output.subscribe();
        let heartbeat = {
            let heartbeat = self.0.heartbeat(HEARTBEAT);
            tokio::time::interval_at(tokio::time::Instant::now() + heartbeat, heartbeat)
        };
        let shutdown = self.0.shutdown.clone();
        // (output, changes, from, first, done, heartbeat, shutdown)
        let state = (
            output,
            changes,
            request.from,
            true,
            false,
            heartbeat,
            shutdown,
        );
        let stream = futures_util::stream::unfold(state, |mut state| async move {
            let (output, changes, from, first, done, heartbeat, shutdown) = &mut state;
            if *done {
                return None;
            }
            loop {
                // Seen before the read, so a write after it wakes the wait.
                changes.borrow_and_update();
                let read = output.read(*from);
                if *first || !read.chunks.is_empty() || read.ended {
                    *first = false;
                    let (message, end, ended) = task_output_message(read);
                    *from = end;
                    *done = ended;
                    heartbeat.reset();
                    return Some((Ok(message), state));
                }
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return None,
                    changed = changes.changed() => {
                        // The output is held here, so its sender is too.
                        changed.ok()?;
                        tokio::time::sleep(TASK_OUTPUT_GATHER).await;
                    }
                    _ = heartbeat.tick() => {
                        let message = pb::WatchTaskOutputResponse {
                            end: *from,
                            ..Default::default()
                        };
                        return Some((Ok(message), state));
                    }
                }
            }
        });
        Response::stream_ok(stream.boxed())
    }

    async fn force_switch(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ForceSwitchRequest>,
    ) -> ServiceResult<pb::ForceSwitchResponse> {
        bounded(request.conversation_id, 128, "conversation_id")?;
        if let Some(conversation) = self.0.hub.live_any(request.conversation_id) {
            conversation.force_switch();
        }
        Response::ok(pb::ForceSwitchResponse::default())
    }

    async fn switch_session(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SwitchSessionRequest>,
    ) -> ServiceResult<pb::SwitchSessionResponse> {
        if !self.1 {
            return Err(invalid("Switching sessions requires a local socket client"));
        }
        bounded(request.path, 4096, "path")?;
        let path = std::path::PathBuf::from(request.path);
        if !path.is_absolute() {
            return Err(invalid("The session's journal must be an absolute path"));
        }
        let conversation = self.conversation(request.conversation_id).await?;
        let conversation = conversation.conversation();
        let target = self.0.id_for_any(&path).map_err(invalid)?;
        if target == conversation.id {
            return Err(invalid("That is this conversation's own journal"));
        }
        if self
            .0
            .hub
            .live(&target)
            .is_some_and(|target| !target.is_switching())
        {
            if request
                .generation
                .is_some_and(|generation| generation != conversation.generation())
            {
                return Err(failed("session changed"));
            }
            // A picker can join an open conversation without retiring the one
            // it leaves. Agent-initiated switches still use the host switcher.
            return Err(ConnectError::already_exists(
                "That conversation is already open",
            ));
        }
        let target_label = conversation
            .queue_human_switch(&self.0, request.generation, &path)
            .await
            .map_err(failed)?;
        Response::ok(pb::SwitchSessionResponse {
            target_label,
            ..Default::default()
        })
    }

    async fn list_browser_profiles(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ListBrowserProfilesRequest>,
    ) -> ServiceResult<pb::ListBrowserProfilesResponse> {
        if !self.1 {
            return Err(invalid("Browser profiles require a local socket client"));
        }
        // Named so a conversation that is not this host's is refused alike.
        self.conversation(request.conversation_id).await?;
        let profiles = tokio::task::spawn_blocking(|| {
            crate::browser_profiles::list(&crate::browser_profiles::home()?)
        })
        .await
        .map_err(failed)?
        .map_err(failed)?;
        Response::ok(pb::ListBrowserProfilesResponse {
            profiles: profiles
                .into_iter()
                .map(crate::browser_profiles::Profile::to_proto)
                .collect(),
            ..Default::default()
        })
    }

    async fn set_browser_profile(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SetBrowserProfileRequest>,
    ) -> ServiceResult<pb::SetBrowserProfileResponse> {
        use pb::__buffa::view::oneof::set_browser_profile_request::Change;
        if !self.1 {
            return Err(invalid("Browser profiles require a local socket client"));
        }
        let change = match &request.change {
            Some(Change::Source(source)) => {
                bounded(source, 4096, "source")?;
                Some(source.to_string())
            }
            Some(Change::Unlink(true)) => None,
            _ => return Err(invalid("Choose a profile or unlink")),
        };
        let base = self
            .conversation(request.conversation_id)
            .await?
            .conversation()
            .browser_profile();
        // A profile import completes before another choice can replace it.
        let message = tokio::task::spawn_blocking(move || match change {
            Some(source) => {
                crate::browser_profiles::select(&crate::browser_profiles::home()?, &base, &source)
            }
            None => crate::browser_profiles::unlink(&base),
        })
        .await
        .map_err(failed)?
        .map_err(failed)?;
        Response::ok(pb::SetBrowserProfileResponse {
            message,
            ..Default::default()
        })
    }

    async fn resolve_secret_request(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ResolveSecretRequestRequest>,
    ) -> ServiceResult<pb::ResolveSecretRequestResponse> {
        bounded(request.request_id, 128, "request_id")?;
        bounded(request.deny_reason, 1024, "deny_reason")?;
        if request.request_id.trim().is_empty() {
            return Err(invalid("request_id is required"));
        }
        let decision = match request.decision.as_known() {
            Some(pb::SecretDecision::SECRET_DECISION_DENY) => {
                bruh_secrets::ApprovalDecision::Deny {
                    reason: (!request.deny_reason.trim().is_empty())
                        .then(|| request.deny_reason.to_string()),
                }
            }
            Some(pb::SecretDecision::SECRET_DECISION_APPROVE_ONCE) => {
                bruh_secrets::ApprovalDecision::ApproveOnce
            }
            Some(pb::SecretDecision::SECRET_DECISION_APPROVE_LEASE) => {
                if let Some(ttl_secs) = request.ttl_secs
                    && !(1..=bruh_secrets::MAX_LEASE_TTL_SECS).contains(&ttl_secs)
                {
                    return Err(invalid(format!(
                        "ttl_secs must be between 1 and {}",
                        bruh_secrets::MAX_LEASE_TTL_SECS
                    )));
                }
                bruh_secrets::ApprovalDecision::ApproveLease {
                    ttl_secs: request.ttl_secs,
                }
            }
            _ => return Err(invalid("Unknown secret decision")),
        };
        let secrets = self.secrets(request.conversation_id).await?;
        secrets
            .resolve_request(request.request_id, decision)
            .map_err(failed)?;
        Response::ok(pb::ResolveSecretRequestResponse::default())
    }

    async fn unlock_vault(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::UnlockVaultRequest>,
    ) -> ServiceResult<pb::UnlockVaultResponse> {
        let credential = (!request.password.is_empty())
            .then(|| zeroize::Zeroizing::new(request.password.to_string()));
        bounded(request.vault, 128, "vault")?;
        if request.vault.trim().is_empty() {
            return Err(invalid("vault is required"));
        }
        if credential.as_ref().is_some_and(|pw| pw.len() > 16 * 1024) {
            return Err(invalid("password is too long"));
        }
        let secrets = self.secrets(request.conversation_id).await?;
        secrets
            .unlock_vault(request.vault, credential)
            .await
            .map_err(failed)?;
        Response::ok(pb::UnlockVaultResponse::default())
    }

    async fn lock_vault(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::LockVaultRequest>,
    ) -> ServiceResult<pb::LockVaultResponse> {
        bounded(request.vault, 128, "vault")?;
        if request.vault.trim().is_empty() {
            return Err(invalid("vault is required"));
        }
        let secrets = self.secrets(request.conversation_id).await?;
        secrets.lock_vault(request.vault).await.map_err(failed)?;
        Response::ok(pb::LockVaultResponse::default())
    }

    async fn sync_vault(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SyncVaultRequest>,
    ) -> ServiceResult<pb::SyncVaultResponse> {
        bounded(request.vault, 128, "vault")?;
        if request.vault.trim().is_empty() {
            return Err(invalid("vault is required"));
        }
        let secrets = self.secrets(request.conversation_id).await?;
        secrets.sync_vault(request.vault).await.map_err(failed)?;
        Response::ok(pb::SyncVaultResponse::default())
    }

    async fn revoke_secret_lease(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::RevokeSecretLeaseRequest>,
    ) -> ServiceResult<pb::RevokeSecretLeaseResponse> {
        bounded(request.lease_id, 128, "lease_id")?;
        let secrets = self.secrets(request.conversation_id).await?;
        if request.lease_id.is_empty() {
            secrets.revoke_by_ref(None);
        } else {
            secrets.revoke_lease(request.lease_id);
        }
        Response::ok(pb::RevokeSecretLeaseResponse::default())
    }

    // A signed-in browser already directs agents that run commands on this
    // host, so managing its MCP servers grants it nothing new.
    async fn run_mcp_action(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::RunMcpActionRequest>,
    ) -> ServiceResult<pb::RunMcpActionResponse> {
        bounded(request.server_id, 256, "server_id")?;
        let action = match request.action.as_known() {
            Some(pb::McpAction::MCP_ACTION_UNSPECIFIED) | None => {
                return Err(invalid("Unknown MCP action"));
            }
            Some(action) => action,
        };
        let id = request.server_id.to_string();
        if request.conversation_id.is_empty() {
            self.host_mcp()?
                .action(id, request.generation, action)
                .await
                .map_err(failed)?;
        } else {
            let conversation = self.conversation(request.conversation_id).await?;
            conversation
                .mcp_action(id, request.generation, action)
                .await
                .map_err(failed)?;
        }
        Response::ok(pb::RunMcpActionResponse::default())
    }

    async fn save_mcp_server(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SaveMcpServerRequest>,
    ) -> ServiceResult<pb::SaveMcpServerResponse> {
        bounded(request.server_id, 256, "server_id")?;
        let config = request
            .config
            .as_option()
            .ok_or_else(|| invalid("A server needs its configuration"))?
            .to_owned_message()
            .map_err(invalid)?;
        mcp_config_bounded(&config)?;
        self.host_mcp()?
            .save(
                request.server_id.to_string(),
                request.generation,
                Some(config),
            )
            .await
            .map_err(failed)?;
        Response::ok(pb::SaveMcpServerResponse::default())
    }

    async fn remove_mcp_server(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::RemoveMcpServerRequest>,
    ) -> ServiceResult<pb::RemoveMcpServerResponse> {
        bounded(request.server_id, 256, "server_id")?;
        self.host_mcp()?
            .save(
                request.server_id.to_string(),
                Some(request.generation),
                None,
            )
            .await
            .map_err(failed)?;
        Response::ok(pb::RemoveMcpServerResponse::default())
    }

    async fn save_mcp_settings(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SaveMcpSettingsRequest>,
    ) -> ServiceResult<pb::SaveMcpSettingsResponse> {
        let settings = request
            .settings
            .as_option()
            .ok_or_else(|| invalid("Settings are missing"))?
            .to_owned_message()
            .map_err(invalid)?;
        self.host_mcp()?
            .save_settings(settings)
            .await
            .map_err(failed)?;
        Response::ok(pb::SaveMcpSettingsResponse::default())
    }
}

impl Api {
    fn setup(&self) -> Result<Arc<dyn crate::ProviderSetup>, ConnectError> {
        self.0
            .factory
            .setup()
            .ok_or_else(|| failed("This host cannot set up providers"))
    }

    /// The host's MCP servers, which every conversation shares.
    fn host_mcp(&self) -> Result<Arc<dyn crate::McpServers>, ConnectError> {
        self.0
            .factory
            .mcp()
            .ok_or_else(|| failed("This host runs no MCP servers"))
    }
}

/// A server configuration small enough to write into a config file.
fn mcp_config_bounded(config: &pb::McpServerConfig) -> Result<(), ConnectError> {
    use pb::__buffa::oneof::mcp_server_config::Transport;
    let variables = |list: &[pb::McpVariable], what: &str| {
        if list.len() > 256 {
            return Err(invalid(format!("too many {what}")));
        }
        for variable in list {
            bounded(&variable.name, 256, what)?;
            bounded(variable.value.as_deref().unwrap_or(""), 16 * 1024, what)?;
        }
        Ok(())
    };
    match &config.transport {
        Some(Transport::Stdio(stdio)) => {
            bounded(&stdio.command, 4096, "command")?;
            if stdio.args.len() > 256 {
                return Err(invalid("too many arguments"));
            }
            for arg in &stdio.args {
                bounded(arg, 16 * 1024, "argument")?;
            }
            bounded(stdio.cwd.as_deref().unwrap_or(""), 4096, "cwd")?;
            variables(&stdio.env, "environment variables")
        }
        Some(Transport::Http(http)) => {
            bounded(&http.url, 4096, "url")?;
            variables(&http.headers, "headers")
        }
        None => Err(invalid("A server needs stdio or http")),
    }
}
