//! Thin bridge to the pinned official Responses decoder. Telemetry retains
//! diagnostics/replay metadata, never supplies an alternative response parser.

use std::collections::{BTreeMap, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use bruh_core::event::{Event, EventTx};
use bruh_core::item::{Item, Usage};
use bruh_core::provider::{Request, Response, ResponseFailure};
use codex_api::{
    ApiError, AuthProvider, ResponseEvent, ResponsesClient, SseTelemetry, WebsocketTelemetry,
};
use codex_client::{ByteStream, HttpTransport, ReqwestTransport, StreamResponse, TransportError};
use futures_util::task::AtomicWaker;
use futures_util::{Stream, StreamExt};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde_json::Value;

use crate::{Codex, Interrupted, READ_IDLE_TIMEOUT, TransportMode, auth, diagnostics, wire};

mod silence;
pub(crate) mod websocket;

pub(crate) async fn stream_attempt(
    codex: &Codex,
    req: &Request<'_>,
    body: &Value,
    tx: &EventTx,
    started: Instant,
) -> Result<Response> {
    if codex.routed
        || codex.transport == TransportMode::Http
        || (codex.transport == TransportMode::Auto
            && codex
                .websockets
                .uses_http(req.conversation_id.unwrap_or(&codex.session_id)))
    {
        return http_attempt(codex, req, body, tx, started).await;
    }
    match websocket::try_stream(codex, req, body, tx, started).await {
        Ok(response) => Ok(response),
        Err(failure) if codex.transport == TransportMode::Auto && failure.fallback_safe => {
            // Only preparation or handshake failure can arrive here. A sent
            // response.create belongs to core's retry policy, never this path.
            http_attempt(codex, req, body, tx, started).await
        }
        Err(failure) => Err(failure.error),
    }
}

pub(crate) async fn http_attempt(
    codex: &Codex,
    req: &Request<'_>,
    body: &Value,
    tx: &EventTx,
    started: Instant,
) -> Result<Response> {
    let mut auth = auth::auth_or_refresh(&codex.auth_path, &codex.http).await?;
    let extra = codex.extra_headers(req.conversation_id).await?;
    for attempt in 0..=1 {
        let observation = Arc::new(Observation::default());
        let _owner = RunOwner(observation.clone());
        let client = ResponsesClient::new(
            Transport {
                stock: ReqwestTransport::new(codex.http.clone()),
                endpoint: codex.endpoint.clone(),
                extra: extra.clone(),
                observation: observation.clone(),
            },
            provider(&codex.endpoint),
            Arc::new(HeaderAuth::new(&auth)?),
        )
        .with_telemetry(None, Some(observation.clone()));
        let mut headers = extra.map.clone();
        headers.insert("originator", HeaderValue::from_static("codex_cli_rs"));
        headers.insert(
            "session-id",
            HeaderValue::from_str(
                body["prompt_cache_key"]
                    .as_str()
                    .unwrap_or(&codex.session_id),
            )?,
        );
        let state = crate::turn_state::for_auth(codex, req, &auth, &extra);
        if let Some(value) = crate::turn_state::request_header(state.as_ref()) {
            headers.insert(crate::turn_state::HEADER, value);
        }
        match client
            .stream(body.clone(), headers, codex_api::Compression::None, state)
            .await
        {
            Ok(stream) => {
                return consume(stream, &observation, req, tx, started)
                    .await
                    .map_err(|error| observation.attach(error));
            }
            Err(error) => {
                let unauthorized = matches!(&error,
                    ApiError::Transport(TransportError::Http { status, .. })
                    if *status == reqwest::StatusCode::UNAUTHORIZED);
                if unauthorized && codex.routed {
                    codex.gateway_keys.invalidate().await;
                }
                if unauthorized
                    && !codex.routed
                    && attempt == 0
                    && let Some(refreshed) =
                        auth::refresh_rejected(&codex.auth_path, &codex.http, &auth.access_token)
                            .await?
                {
                    auth = refreshed;
                    continue;
                }
                let error = if unauthorized && !codex.routed {
                    anyhow::Error::new(model_safe_api_error(error)).context(auth::Refused::new(
                        "codex: token refused (401 Unauthorized); run `bruh providers codex/<name> login` to renew.".into(),
                        &auth.access_token,
                    ))
                } else {
                    classify(error)
                };
                return Err(observation.attach(error));
            }
        }
    }
    unreachable!("the second authentication attempt returns")
}

fn provider(endpoint: &str) -> codex_api::Provider {
    codex_api::Provider {
        name: crate::NAME.into(),
        base_url: endpoint
            .strip_suffix("/responses")
            .unwrap_or(endpoint)
            .into(),
        query_params: None,
        headers: HeaderMap::new(),
        retry: codex_api::RetryConfig {
            // The SDK's zero means one HTTP attempt. Core owns all retries.
            max_attempts: 0,
            base_delay: Duration::from_millis(200),
            retry_429: false,
            retry_5xx: true,
            retry_transport: true,
        },
        stream_idle_timeout: READ_IDLE_TIMEOUT,
    }
}

struct HeaderAuth(HeaderMap);
impl HeaderAuth {
    fn new(auth: &auth::Auth) -> Result<Self> {
        let mut headers = HeaderMap::new();
        let mut token = HeaderValue::from_str(&format!("Bearer {}", auth.access_token))?;
        token.set_sensitive(true);
        headers.insert(AUTHORIZATION, token);
        headers.insert(
            "chatgpt-account-id",
            HeaderValue::from_str(&auth.account_id)?,
        );
        Ok(Self(headers))
    }
}
impl AuthProvider for HeaderAuth {
    fn add_auth_headers(&self, headers: &mut HeaderMap) {
        headers.extend(self.0.clone());
    }
}

struct Transport {
    stock: ReqwestTransport,
    endpoint: String,
    extra: crate::gateway::ExtraHeaders,
    observation: Arc<Observation>,
}
impl HttpTransport for Transport {
    async fn execute(
        &self,
        mut req: codex_client::Request,
    ) -> std::result::Result<codex_client::Response, TransportError> {
        req.url = self.endpoint.clone();
        self.stock.execute(req).await
    }

    async fn stream(
        &self,
        mut req: codex_client::Request,
    ) -> std::result::Result<StreamResponse, TransportError> {
        // Preserve with_endpoint's exact route, including a query string.
        req.url = self.endpoint.clone();
        let mut response = match self.stock.stream(req).await {
            Ok(response) => response,
            Err(error) => {
                // Stock transport exposes only its decoded error body, not raw
                // error bytes or the HTTP version. Do not invent either.
                if let TransportError::Http {
                    status,
                    headers,
                    body,
                    ..
                } = &error
                {
                    let mut headers = headers.clone().unwrap_or_default();
                    self.extra.redact(&mut headers);
                    let mut dump = diagnostics::ResponseDump::from_parts(None, *status, &headers);
                    if let Some(body) = body {
                        dump.record(body.as_bytes());
                    }
                    self.observation.state.lock().unwrap().dump = Some(dump);
                }
                return Err(error);
            }
        };
        self.extra.redact(&mut response.headers);
        self.observation.state.lock().unwrap().dump = Some(diagnostics::ResponseDump::from_parts(
            None,
            response.status,
            &response.headers,
        ));
        let observation = self.observation.clone();
        let bytes = response
            .bytes
            .inspect(move |part| {
                if let Ok(bytes) = part
                    && let Some(dump) = observation.state.lock().unwrap().dump.as_mut()
                {
                    dump.record(bytes);
                }
            })
            .boxed();
        let (bytes, owner) = Source::wrap(bytes);
        self.observation.state.lock().unwrap().source = Some(owner);
        response.bytes = bytes;
        Ok(response)
    }
}

#[derive(Default)]
struct Observation {
    state: Mutex<Observed>,
}
#[derive(Default)]
struct Observed {
    dump: Option<diagnostics::ResponseDump>,
    websocket_dump: Option<diagnostics::WebsocketDump>,
    source: Option<SourceOwner>,
    raw_done: BTreeMap<String, VecDeque<Value>>,
    terminal_usage: Option<Usage>,
    /// Usage of a confirmed output-limit stop seen on the raw terminal frame
    /// (`wire::output_limit_stop`). The SDK reports only the reason.
    cut_off: Option<Usage>,
    /// When the first function-call argument delta arrived. The SDK drops
    /// these events, but they are output, as in the native client.
    first_output: Option<Instant>,
    /// Completed items the service marked `incomplete`; a completed response
    /// after one is a failure, as in the native client.
    incomplete_items: usize,
    silence: silence::Certificate,
}
impl Observation {
    fn raw_done(&self, typed: &Value) -> Option<Value> {
        snapshot_key(typed).and_then(|key| {
            self.state
                .lock()
                .unwrap()
                .raw_done
                .get_mut(&key)?
                .pop_front()
        })
    }
    fn attach(&self, error: anyhow::Error) -> anyhow::Error {
        let mut state = self.state.lock().unwrap();
        if let Some(dump) = state.dump.take() {
            dump.attach(error)
        } else if let Some(dump) = state.websocket_dump.take() {
            dump.attach(error)
        } else {
            error
        }
    }

    fn reset_websocket(&self) {
        *self.state.lock().unwrap() = Observed {
            websocket_dump: Some(diagnostics::WebsocketDump::default()),
            ..Default::default()
        };
    }
    fn record_payload(&self, value: &Value) {
        let mut state = self.state.lock().unwrap();
        state.silence.record(value);
        match value["type"].as_str() {
            Some("response.output_item.done") => {
                if value.pointer("/item/status").and_then(Value::as_str) == Some("incomplete") {
                    state.incomplete_items += 1;
                }
                if let Some(item) = value.get("item")
                    && let Some(key) = snapshot_key(item)
                {
                    state
                        .raw_done
                        .entry(key)
                        .or_default()
                        .push_back(item.clone());
                }
            }
            Some("response.completed" | "response.failed" | "response.incomplete") => {
                // Only the SDK's Completed event can turn metadata into success.
                state.terminal_usage = value
                    .pointer("/response/usage")
                    .and_then(|usage| measured_usage(usage).ok());
                state.cut_off = wire::output_limit_stop(value);
            }
            Some("response.function_call_arguments.delta")
                if value["delta"]
                    .as_str()
                    .is_some_and(|delta| !delta.is_empty()) =>
            {
                state.first_output.get_or_insert_with(Instant::now);
            }
            _ => {}
        }
    }

    /// The earlier of the SDK's first delta and the first argument delta.
    fn ttft(&self, started: Instant, ttft: Option<Duration>) -> Option<Duration> {
        let arguments = self
            .state
            .lock()
            .unwrap()
            .first_output
            .map(|at| at.saturating_duration_since(started));
        match (ttft, arguments) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (left, right) => left.or(right),
        }
    }

    fn failure(&self, error: anyhow::Error, ttft: Option<Duration>) -> anyhow::Error {
        let state = self.state.lock().unwrap();
        // Both must agree: the SDK's typed reason and the raw terminal that
        // carries the measurement. Core resamples the step with a notice.
        let cut_off = error.chain().any(|cause| {
            matches!(cause.downcast_ref::<ApiError>(),
                Some(ApiError::ResponseIncomplete(reason)) if reason == "max_output_tokens")
        });
        if cut_off && let Some(usage) = state.cut_off {
            return error.context(ResponseFailure::truncated(
                "codex: upstream response was cut off at the output limit (max_output_tokens)",
                usage,
                ttft,
            ));
        }
        match state.terminal_usage {
            Some(usage) => error.context(ResponseFailure::new(
                "codex: upstream terminal response could not be used",
                usage,
                ttft,
            )),
            None => error,
        }
    }

    fn empty_completion(
        &self,
        error: anyhow::Error,
        ttft: Option<Duration>,
        end_turn: Option<bool>,
    ) -> anyhow::Error {
        let usage = {
            let state = self.state.lock().unwrap();
            state
                .terminal_usage
                .filter(|_| state.silence.allows(end_turn))
        };
        match usage {
            Some(usage) => error.context(ResponseFailure::silent(
                "codex: upstream terminal response could not be used",
                usage,
                ttft,
            )),
            None => self.failure(error, ttft),
        }
    }
}
impl SseTelemetry for Observation {
    fn on_sse_poll(
        &self,
        result: &std::result::Result<
            Option<
                std::result::Result<
                    eventsource_stream::Event,
                    eventsource_stream::EventStreamError<TransportError>,
                >,
            >,
            tokio::time::error::Elapsed,
        >,
        _duration: Duration,
    ) {
        let Ok(Some(Ok(event))) = result else {
            return;
        };
        let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
            self.state.lock().unwrap().silence.invalidate();
            return;
        };
        self.record_payload(&value);
    }
}

impl WebsocketTelemetry for Observation {
    fn on_ws_request(
        &self,
        _duration: Duration,
        _error: Option<&ApiError>,
        _connection_reused: bool,
    ) {
    }

    fn on_ws_event(
        &self,
        result: &std::result::Result<
            Option<
                std::result::Result<
                    tokio_tungstenite::tungstenite::Message,
                    tokio_tungstenite::tungstenite::Error,
                >,
            >,
            ApiError,
        >,
        _duration: Duration,
    ) {
        use tokio_tungstenite::tungstenite::Message;
        let Ok(Some(Ok(message))) = result else {
            return;
        };
        let bytes: &[u8] = match message {
            Message::Text(text) => text.as_bytes(),
            Message::Binary(bytes) => bytes,
            Message::Close(frame) => {
                if let Some(dump) = self.state.lock().unwrap().websocket_dump.as_mut() {
                    dump.record_close(
                        frame.as_ref().map(|frame| u16::from(frame.code)),
                        frame.as_ref().map(|frame| frame.reason.as_str()),
                    );
                }
                return;
            }
            _ => return,
        };
        if let Some(dump) = self.state.lock().unwrap().websocket_dump.as_mut() {
            dump.record(bytes);
        }
        if let Ok(value) = serde_json::from_slice(bytes) {
            self.record_payload(&value);
        } else {
            self.state.lock().unwrap().silence.invalidate();
        }
    }
}

fn snapshot_key(value: &Value) -> Option<String> {
    value["id"]
        .as_str()
        .map(|id| format!("item:{id}"))
        .or_else(|| value["call_id"].as_str().map(|id| format!("call:{id}")))
}

fn measured_usage(value: &Value) -> Result<Usage> {
    if let Some(total) = value.get("total_tokens") {
        ensure!(
            total.as_u64().is_some(),
            "codex: invalid unsigned total_tokens"
        );
    }
    for field in ["input_tokens_details", "output_tokens_details"] {
        if let Some(details) = value.get(field) {
            ensure!(
                details.is_null() || details.is_object(),
                "codex: invalid usage details"
            );
        }
    }
    let required = |field| {
        value
            .get(field)
            .and_then(Value::as_u64)
            .with_context(|| format!("codex: invalid unsigned usage {field}"))
    };
    let detail = |pointer| match value.pointer(pointer) {
        None => Ok(0),
        Some(value) => value
            .as_u64()
            .context("codex: invalid unsigned usage detail"),
    };
    checked_usage(Usage {
        input: required("input_tokens")?,
        output: required("output_tokens")?,
        cached_input: detail("/input_tokens_details/cached_tokens")?,
        cache_write: detail("/input_tokens_details/cache_write_tokens")?,
        reasoning: detail("/output_tokens_details/reasoning_tokens")?,
    })
}

async fn consume(
    mut stream: codex_api::ResponseStream,
    observation: &Arc<Observation>,
    req: &Request<'_>,
    tx: &EventTx,
    started: Instant,
) -> Result<Response> {
    let names = wire::tool_names(req);
    let mut model = req.model.to_owned();
    let mut snapshots: Vec<(Value, Item)> = Vec::new();
    let mut identities = BTreeMap::<String, usize>::new();
    let mut mapping_error = None;
    let mut ttft = None;
    while let Some(event) = stream.next().await {
        match event {
            Ok(ResponseEvent::ServerModel(server_model)) => model = server_model,
            Ok(ResponseEvent::OutputTextDelta(delta)) => {
                if !delta.is_empty() {
                    ttft.get_or_insert_with(|| started.elapsed());
                    let _ = tx.send(Event::TextDelta(delta));
                }
            }
            Ok(
                ResponseEvent::ReasoningSummaryDelta { delta, .. }
                | ResponseEvent::ReasoningContentDelta { delta, .. },
            ) => {
                if !delta.is_empty() {
                    ttft.get_or_insert_with(|| started.elapsed());
                    let _ = tx.send(Event::ReasoningDelta(delta));
                }
            }
            Ok(ResponseEvent::ReasoningSummaryPartAdded { summary_index }) if summary_index > 0 => {
                let _ = tx.send(Event::ReasoningDelta(wire::SUMMARY_PART_BREAK.into()));
            }
            Ok(ResponseEvent::ToolCallInputDelta { delta, .. }) => {
                if !delta.is_empty() {
                    ttft.get_or_insert_with(|| started.elapsed());
                }
            }
            Ok(ResponseEvent::OutputItemDone(item)) if mapping_error.is_none() => {
                let mapped = (|| -> Result<()> {
                    let mut typed = serde_json::to_value(&item)?;
                    if let Some(id) = item.id() {
                        typed["id"] = id.to_string().into();
                    }
                    let Some(mut item) = wire::from_wire(&typed, &model, &names)? else {
                        return Ok(());
                    };
                    if let Some(raw) = observation.raw_done(&typed)
                        && let Some(opaque) = opaque_mut(&mut item)
                    {
                        opaque.value = raw;
                    }
                    let keys = [
                        typed["id"].as_str().map(|id| format!("item:{id}")),
                        typed["call_id"].as_str().map(|id| format!("call:{id}")),
                    ];
                    let matches: Vec<_> = keys
                        .iter()
                        .flatten()
                        .filter_map(|key| identities.get(key).copied())
                        .collect();
                    ensure!(
                        matches.windows(2).all(|pair| pair[0] == pair[1]),
                        "codex: conflicting upstream item identities"
                    );
                    let old = matches.first().copied();
                    let index = if let Some(index) = old {
                        ensure!(
                            same_snapshot(&snapshots[index].0, &typed),
                            "codex: conflicting upstream completed snapshots"
                        );
                        snapshots[index].1 = item;
                        index
                    } else {
                        snapshots.push((typed, item));
                        snapshots.len() - 1
                    };
                    for key in keys.into_iter().flatten() {
                        identities.insert(key, index);
                    }
                    Ok(())
                })();
                if let Err(error) = mapped {
                    mapping_error = Some(error);
                }
            }
            Ok(ResponseEvent::Completed {
                token_usage,
                end_turn,
                ..
            }) => {
                let usage = token_usage
                    .map(|usage| -> Result<Usage> {
                        let _: u64 = usage.total_tokens.try_into()?;
                        checked_usage(Usage {
                            input: usage.input_tokens.try_into()?,
                            cached_input: usage.cached_input_tokens.try_into()?,
                            cache_write: usage.cache_write_input_tokens.try_into()?,
                            output: usage.output_tokens.try_into()?,
                            reasoning: usage.reasoning_output_tokens.try_into()?,
                        })
                    })
                    .transpose()?;
                let incomplete = {
                    let mut state = observation.state.lock().unwrap();
                    state.terminal_usage = usage;
                    state.incomplete_items
                };
                let mapping_error = mapping_error.or_else(|| {
                    (incomplete > 0).then(|| {
                        anyhow::anyhow!(
                            "codex: upstream response completed with {incomplete} incomplete output item(s)"
                        )
                    })
                });
                if let Some(error) = mapping_error {
                    return Err(observation.failure(error, observation.ttft(started, ttft)));
                }
                if !snapshots.iter().any(|(_, item)| {
                    matches!(item,
                        Item::Message { text, .. } if !text.trim().is_empty()
                    ) || matches!(item, Item::ToolCall { .. })
                }) {
                    return Err(
                        observation.empty_completion(
                            anyhow::anyhow!(
                                "codex: upstream response completed without usable output",
                            ),
                            observation.ttft(started, ttft),
                            end_turn,
                        ),
                    );
                }
                let mut items: Vec<_> = snapshots.into_iter().map(|(_, item)| item).collect();
                for item in &mut items {
                    if let Some(opaque) = opaque_mut(item) {
                        opaque.model = model.clone();
                    }
                }
                return Ok(Response {
                    items,
                    usage: usage.unwrap_or_default(),
                    ttft: observation.ttft(started, ttft),
                });
            }
            Err(error) => {
                return Err(observation.failure(classify(error), observation.ttft(started, ttft)));
            }
            _ => {}
        }
    }
    Err(observation.failure(
        classify(ApiError::Stream(
            "stream closed before response.completed".into(),
        )),
        observation.ttft(started, ttft),
    ))
}

fn checked_usage(usage: Usage) -> Result<Usage> {
    ensure!(
        usage
            .cached_input
            .checked_add(usage.cache_write)
            .is_some_and(|cached| cached <= usage.input),
        "codex: cached input exceeds input tokens"
    );
    ensure!(
        usage.reasoning <= usage.output,
        "codex: reasoning exceeds output tokens"
    );
    Ok(usage)
}

fn same_snapshot(left: &Value, right: &Value) -> bool {
    if left == right {
        return true;
    }
    if left["call_id"].as_str().is_none() || left["call_id"] != right["call_id"] {
        return false;
    }
    let (mut left, mut right) = (left.clone(), right.clone());
    left.as_object_mut().unwrap().remove("id");
    right.as_object_mut().unwrap().remove("id");
    left == right
}

fn opaque_mut(item: &mut Item) -> Option<&mut bruh_core::item::Opaque> {
    match item {
        Item::Message { opaque, .. }
        | Item::Reasoning { opaque, .. }
        | Item::ToolCall { opaque, .. } => opaque.as_mut(),
        _ => None,
    }
}

/// Opaque HTTP material belongs to the captured diagnostic report, not error
/// source formatting. Keep the SDK error type, status and original retry advice.
fn model_safe_api_error(mut error: ApiError) -> ApiError {
    if let ApiError::Transport(TransportError::Http {
        body, headers, url, ..
    }) = &mut error
    {
        *body = None;
        *headers = None;
        *url = None;
    }
    error
}

fn classify(error: ApiError) -> anyhow::Error {
    let error = model_safe_api_error(error);
    let retryable = match &error {
        ApiError::Transport(TransportError::Http { status, .. }) => status.is_server_error(),
        ApiError::Transport(
            TransportError::Timeout | TransportError::Connection(_) | TransportError::Network(_),
        )
        | ApiError::Retryable { .. }
        | ApiError::ServerOverloaded { .. }
        | ApiError::RateLimitExceeded { .. } => true,
        // The SDK collapses network, framing and malformed completions into
        // this variant. Its classification is intentionally not guessed from text.
        ApiError::Stream(_) => true,
        _ => false,
    };
    let error = anyhow::Error::new(error).context("codex: upstream request failed");
    if retryable {
        Interrupted::new("codex: stream interrupted", error, retryable).into()
    } else {
        error
    }
}

// The SDK spawns its reader. This independent owner drops the socket inline
// when the provider future is dropped, without waiting for that task to run.
struct Source {
    stream: Mutex<Option<ByteStream>>,
    waker: AtomicWaker,
}
impl Source {
    fn wrap(stream: ByteStream) -> (ByteStream, SourceOwner) {
        let source = Arc::new(Self {
            stream: Mutex::new(Some(stream)),
            waker: AtomicWaker::new(),
        });
        (Box::pin(OwnedBytes(source.clone())), SourceOwner(source))
    }
    fn close(&self) {
        let mut stream = self
            .stream
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        drop(stream.take());
        drop(stream);
        self.waker.wake();
    }
}
struct OwnedBytes(Arc<Source>);
impl Stream for OwnedBytes {
    type Item = std::result::Result<bytes::Bytes, TransportError>;
    fn poll_next(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        self.0.waker.register(cx.waker());
        match self
            .0
            .stream
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            Some(stream) => stream.as_mut().poll_next(cx),
            None => Poll::Ready(None),
        }
    }
}
impl Drop for OwnedBytes {
    fn drop(&mut self) {
        self.0.close();
    }
}
struct SourceOwner(Arc<Source>);
impl Drop for SourceOwner {
    fn drop(&mut self) {
        self.0.close();
    }
}
struct RunOwner(Arc<Observation>);
impl Drop for RunOwner {
    fn drop(&mut self) {
        let source = self.0.state.lock().unwrap().source.take();
        drop(source);
    }
}

#[cfg(test)]
mod tests;
