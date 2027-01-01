//! Official WebSocket client with full-history requests and idle-only reuse.
//! No previous_response_id state is borrowed from the server. A typed encoding
//! that would lose replay data is rejected before any socket/request is opened.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use bruh_core::event::EventTx;
use bruh_core::provider::{Request, Response};
use codex_api::{
    ApiError, ResponseCreateWsRequest, ResponsesApiRequest, ResponsesWebsocketClient,
    ResponsesWebsocketConnection, ResponsesWsRequest,
};
use codex_client::{HttpClientFactory, OutboundProxyPolicy};
use codex_protocol::models::{ContentItem, ResponseItem};
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{Value, json};

use super::{HeaderAuth, Observation, classify, consume, model_safe_api_error, provider};
use crate::{Codex, auth, diagnostics, turn_state};

const CAPACITY: usize = 16;
const IDLE: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const HTTP_IDENTITIES: usize = 256;

/// A failure from sampling on an already-upgraded socket, not TLS, proxy,
/// authentication or endpoint negotiation. Core may choose an HTTP retry stage.
#[derive(Debug)]
pub(crate) struct SamplingFailure;
impl std::fmt::Display for SamplingFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("codex: WebSocket sampling failed")
    }
}
impl std::error::Error for SamplingFailure {}

pub(super) struct Failure {
    pub(super) error: anyhow::Error,
    /// Only preflight or the upgrade handshake can hand off to HTTP. Once a
    /// create has been submitted, the core owns any retries, never this adapter.
    pub(super) fallback_safe: bool,
}
impl Failure {
    fn new(error: anyhow::Error, fallback_safe: bool) -> Self {
        Self {
            error,
            fallback_safe,
        }
    }
}

#[derive(Default)]
pub(crate) struct Sessions(
    Arc<Mutex<BTreeMap<String, Cached>>>,
    Mutex<VecDeque<String>>,
);
struct Cached {
    warm: Warm,
    expires: tokio::time::Instant,
    expiry: Expiry,
}
struct Expiry(tokio::task::JoinHandle<()>);
impl Drop for Expiry {
    fn drop(&mut self) {
        self.0.abort();
    }
}
struct Warm {
    connection: ResponsesWebsocketConnection,
    observation: Arc<Observation>,
    token: auth::Fingerprint,
    account: String,
    model: String,
    endpoint: String,
}
impl Sessions {
    pub(crate) fn uses_http(&self, id: &str) -> bool {
        let mut identities = self.1.lock().unwrap();
        let Some(index) = identities.iter().position(|old| old == id) else {
            return false;
        };
        let id = identities.remove(index).unwrap();
        identities.push_back(id);
        true
    }

    pub(crate) fn prefer_http(&self, id: &str) {
        // Only idle sockets are in this map; active attempts keep their owner.
        self.0.lock().unwrap().remove(id);
        let mut identities = self.1.lock().unwrap();
        identities.retain(|old| old != id);
        identities.push_back(id.to_owned());
        if identities.len() > HTTP_IDENTITIES {
            identities.pop_front();
        }
    }

    fn take(
        &self,
        id: Option<&str>,
        auth: &auth::Auth,
        req: &Request<'_>,
        endpoint: &str,
    ) -> Option<Warm> {
        let cached = self.0.lock().unwrap().remove(id?)?;
        drop(cached.expiry);
        (cached.expires > tokio::time::Instant::now()
            && cached.warm.token == auth::fingerprint(&auth.access_token)
            && cached.warm.account == auth.account_id
            && cached.warm.model == req.model
            && cached.warm.endpoint == endpoint)
            .then_some(cached.warm)
    }

    fn put(&self, id: Option<&str>, warm: Warm) {
        let Some(id) = id else {
            return;
        };
        let expires = tokio::time::Instant::now() + IDLE;
        let weak = Arc::downgrade(&self.0);
        let expiry = Expiry(tokio::spawn(async move {
            tokio::time::sleep_until(expires).await;
            if let Some(cache) = weak.upgrade() {
                cache
                    .lock()
                    .unwrap()
                    .retain(|_, cached| cached.expires > tokio::time::Instant::now());
            }
        }));
        let mut cache = self.0.lock().unwrap();
        if cache.len() >= CAPACITY
            && !cache.contains_key(id)
            && let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, cached)| cached.expires)
                .map(|(key, _)| key.clone())
        {
            cache.remove(&oldest);
        }
        cache.insert(
            id.to_owned(),
            Cached {
                warm,
                expires,
                expiry,
            },
        );
    }
}

pub(super) async fn try_stream(
    codex: &Codex,
    req: &Request<'_>,
    body: &Value,
    tx: &EventTx,
    started: Instant,
) -> std::result::Result<Response, Failure> {
    let request = prepare(body).map_err(|error| Failure::new(error, true))?;
    let provider = endpoint_provider(&codex.endpoint).map_err(|error| Failure::new(error, true))?;
    let mut auth = auth::auth_or_refresh(&codex.auth_path, &codex.http)
        .await
        .map_err(|error| Failure::new(error, false))?;
    let extra = codex
        .extra_headers(req.conversation_id)
        .await
        .map_err(|error| Failure::new(error, false))?;
    // Active connections are removed from the idle cache. Concurrent calls for
    // one identity therefore get separate sockets, never overlapping readers.
    let cached = codex
        .websockets
        .take(req.conversation_id, &auth, req, &codex.endpoint);
    let mut reused = false;
    let warm = if let Some(warm) = cached {
        if warm.connection.is_closed().await {
            None
        } else {
            reused = true;
            Some(warm)
        }
    } else {
        None
    };
    let (warm, turn_state) = if let Some(warm) = warm {
        (warm, turn_state::for_auth(codex, req, &auth, &extra))
    } else {
        let observation = Arc::new(Observation::default());
        let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
        let mut connected = None;
        for attempt in 0..=1 {
            let turn_state = turn_state::for_auth(codex, req, &auth, &extra);
            let client = ResponsesWebsocketClient::new(
                provider.clone(),
                Arc::new(HeaderAuth::new(&auth).map_err(|error| Failure::new(error, false))?),
            );
            let mut headers = extra.map.clone();
            headers.insert("originator", HeaderValue::from_static("codex_cli_rs"));
            headers.insert(
                "openai-beta",
                HeaderValue::from_static("responses_websockets=2026-02-06"),
            );
            headers.insert(
                "session-id",
                HeaderValue::from_str(
                    body["prompt_cache_key"]
                        .as_str()
                        .unwrap_or(&codex.session_id),
                )
                .map_err(|error| Failure::new(error.into(), false))?,
            );
            let result = tokio::time::timeout(
                CONNECT_TIMEOUT,
                client.connect(
                    &factory,
                    headers,
                    HeaderMap::new(),
                    turn_state.clone(),
                    Some(observation.clone()),
                ),
            )
            .await
            .unwrap_or(Err(ApiError::Transport(
                codex_client::TransportError::Timeout,
            )));
            match result {
                Ok(connection) => {
                    connected = Some((connection, turn_state));
                    break;
                }
                Err(error) => {
                    let unauthorized = matches!(&error, ApiError::Transport(codex_client::TransportError::Http { status, .. })
                        if *status == reqwest::StatusCode::UNAUTHORIZED);
                    if unauthorized
                        && attempt == 0
                        && let Some(refreshed) = auth::refresh_rejected(
                            &codex.auth_path,
                            &codex.http,
                            &auth.access_token,
                        )
                        .await
                        .map_err(|error| Failure::new(error, false))?
                    {
                        auth = refreshed;
                        continue;
                    }
                    record_http_error(&observation, &error);
                    let fallback_safe = handshake_fallback(&error);
                    let error = if unauthorized {
                        anyhow::Error::new(model_safe_api_error(error)).context(auth::Refused::new(
                            "codex: WebSocket token refused (401 Unauthorized); run `bruh providers codex/<name> login` to renew.".into(),
                            &auth.access_token,
                        ))
                    } else {
                        classify(error)
                    };
                    return Err(Failure::new(observation.attach(error), fallback_safe));
                }
            }
        }
        let (connection, turn_state) =
            connected.expect("the second authentication attempt returns");
        (
            Warm {
                connection,
                observation,
                token: auth::fingerprint(&auth.access_token),
                account: auth.account_id,
                model: req.model.into(),
                endpoint: codex.endpoint.clone(),
            },
            turn_state,
        )
    };
    warm.observation.reset_websocket();
    let mut create = ResponseCreateWsRequest::from(&request);
    let mut client_metadata = HashMap::from([(
        "session_id".into(),
        body["prompt_cache_key"]
            .as_str()
            .unwrap_or(&codex.session_id)
            .into(),
    )]);
    if let Some(state) = turn_state.as_deref().and_then(|slot| slot.get()) {
        client_metadata.insert(turn_state::HEADER.into(), state.clone());
    }
    create.client_metadata = Some(client_metadata);
    let stream = warm
        .connection
        .stream_request(
            ResponsesWsRequest::ResponseCreate(create),
            reused,
            turn_state,
        )
        .await
        .map_err(|error| Failure::new(warm.observation.attach(classify(error)), false))?;
    // Dropping this receiver wakes the official reader's cancellation branch;
    // the SDK then discards its stream and aborts the socket pump. Cancelled or
    // failed calls never return their connection to the idle cache.
    let response = consume(stream, &warm.observation, req, tx, started)
        .await
        .map_err(|error| {
            let unauthorized = error.chain().find_map(|cause| cause.downcast_ref::<ApiError>())
                .is_some_and(|error| matches!(error,
                    ApiError::Transport(codex_client::TransportError::Http { status, .. })
                    | ApiError::Api { status, .. } if *status == reqwest::StatusCode::UNAUTHORIZED));
            let error = if unauthorized {
                error.context(auth::Refused::new(
                    "codex: WebSocket token refused after request submission; run `bruh providers codex/<name> login` to renew.".into(),
                    &auth.access_token,
                ))
            } else { error };
            Failure::new(warm.observation.attach(error.context(SamplingFailure)), false)
        })?;
    if !warm.connection.is_closed().await {
        warm.observation.reset_websocket();
        codex.websockets.put(req.conversation_id, warm);
    }
    Ok(response)
}

fn handshake_fallback(error: &ApiError) -> bool {
    use codex_client::TransportError;
    match error {
        ApiError::Transport(TransportError::Http { status, .. }) => {
            matches!(status.as_u16(), 400 | 404 | 405 | 426 | 501)
        }
        // The SDK erases I/O versus TLS/certificate failures into Network.
        // Never change trust domains by treating that lossy variant as fallback.
        ApiError::Transport(TransportError::Timeout) => true,
        _ => false,
    }
}

fn record_http_error(observation: &Observation, error: &ApiError) {
    if let ApiError::Transport(codex_client::TransportError::Http {
        status,
        headers,
        body,
        ..
    }) = error
    {
        let mut dump = diagnostics::ResponseDump::from_parts(
            None,
            *status,
            &headers.clone().unwrap_or_default(),
        );
        if let Some(body) = body {
            dump.record(body.as_bytes());
        }
        observation.state.lock().unwrap().dump = Some(dump);
    }
}

fn endpoint_provider(endpoint: &str) -> Result<codex_api::Provider> {
    let mut url = reqwest::Url::parse(endpoint).context("codex: invalid WebSocket endpoint")?;
    ensure!(
        url.fragment().is_none(),
        "codex: WebSocket endpoint cannot contain a fragment"
    );
    let base_path = url
        .path()
        .strip_suffix("/responses")
        .context("codex: official WebSocket client requires a /responses endpoint")?
        .to_owned();
    let query = url
        .query()
        .map(|query| -> Result<HashMap<String, String>> {
            let mut params = HashMap::new();
            for part in query.split('&') {
                let (key, value) = part
                    .split_once('=')
                    .context("codex: unsupported WebSocket endpoint query")?;
                ensure!(
                    params.insert(key.into(), value.into()).is_none(),
                    "codex: duplicate WebSocket endpoint query"
                );
            }
            Ok(params)
        })
        .transpose()?;
    let mut desired = url.clone();
    match desired.scheme() {
        "http" => {
            desired.set_scheme("ws").unwrap();
        }
        "https" => {
            desired.set_scheme("wss").unwrap();
        }
        "ws" | "wss" => {}
        _ => anyhow::bail!("codex: unsupported WebSocket endpoint scheme"),
    }
    url.set_path(&base_path);
    url.set_query(None);
    let mut provider = provider(url.as_str());
    provider.query_params = query;
    ensure!(
        provider.websocket_url_for_path("/responses")? == desired,
        "codex: official WebSocket client cannot preserve the exact endpoint"
    );
    Ok(provider)
}

fn prepare(body: &Value) -> Result<ResponsesApiRequest> {
    let instructions = body["instructions"]
        .as_str()
        .context("codex: missing WebSocket instructions")?;
    let mut input: Vec<ResponseItem> = serde_json::from_value(body["input"].clone())
        .context("codex: input cannot be represented by the official WebSocket client")?;
    if !instructions.is_empty() {
        input.insert(
            0,
            ResponseItem::Message {
                encrypted_content: None,
                status: None,
                id: None,
                role: "developer".into(),
                content: vec![ContentItem::InputText {
                    text: instructions.into(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            },
        );
    }
    let reasoning = body
        .get("reasoning")
        .map(|reasoning| -> Result<_> {
            Ok(codex_api::Reasoning {
                effort: serde_json::from_value(reasoning["effort"].clone())?,
                summary: serde_json::from_value(reasoning["summary"].clone())?,
                context: None,
            })
        })
        .transpose()?;
    let text = body
        .get("text")
        .map(|text| -> Result<_> {
            let format = &text["format"];
            ensure!(
                format["type"] == "json_schema",
                "codex: unsupported WebSocket text format"
            );
            let strict = format["strict"]
                .as_bool()
                .context("codex: missing WebSocket schema strictness")?;
            let mut controls = codex_api::create_text_param_for_request(
                None,
                &Some(format["schema"].clone()),
                strict,
            )
            .expect("a supplied schema creates text controls");
            controls.format.as_mut().unwrap().name = format["name"]
                .as_str()
                .context("codex: missing WebSocket schema name")?
                .into();
            Ok(controls)
        })
        .transpose()?;
    let request = ResponsesApiRequest {
        model: body["model"]
            .as_str()
            .context("codex: missing WebSocket model")?
            .into(),
        stream: body["stream"]
            .as_bool()
            .context("codex: missing WebSocket stream flag")?,
        input,
        tools: body
            .get("tools")
            .map(serde_json::value::to_raw_value)
            .transpose()?
            .map(|raw| Arc::<serde_json::value::RawValue>::from(raw).into()),
        tool_choice: body["tool_choice"]
            .as_str()
            .context("codex: missing WebSocket tool choice")?
            .into(),
        parallel_tool_calls: body["parallel_tool_calls"]
            .as_bool()
            .context("codex: missing WebSocket parallel-tool flag")?,
        reasoning,
        store: body["store"]
            .as_bool()
            .context("codex: missing WebSocket store flag")?,
        include: serde_json::from_value(body["include"].clone())?,
        prompt_cache_key: body
            .get("prompt_cache_key")
            .map(|value| {
                value
                    .as_str()
                    .map(ToOwned::to_owned)
                    .context("codex: invalid WebSocket cache key")
            })
            .transpose()?,
        text,
        stream_options: None,
        service_tier: None,
        client_metadata: None,
        access_programs: None,
    };
    let mut expected = body.clone();
    expected
        .as_object_mut()
        .context("codex: WebSocket request must be an object")?
        .remove("instructions");
    if !instructions.is_empty() {
        expected["input"].as_array_mut().unwrap().insert(0,
            json!({"type":"message","role":"developer","content":[{"type":"input_text","text":instructions}]}));
    }
    let mut encoded = serde_json::to_value(&request)?;
    normalize(&mut expected);
    normalize(&mut encoded);
    ensure!(
        expected == encoded,
        "codex: official WebSocket request encoding would lose native data"
    );
    Ok(request)
}

// Only documented wire omissions are allowed. Unknown fields, nonempty
// annotations/logprobs, unknown phases and encrypted metadata cannot disappear.
fn normalize(body: &mut Value) {
    let Some(input) = body["input"].as_array_mut() else {
        return;
    };
    for item in input {
        if let Some(object) = item.as_object_mut() {
            object.remove("id");
            object.remove("status");
            for field in [
                "encrypted_content",
                "phase",
                "namespace",
                "internal_chat_message_metadata_passthrough",
            ] {
                if object.get(field).is_some_and(Value::is_null) {
                    object.remove(field);
                }
            }
            if object.get("type").and_then(Value::as_str) == Some("reasoning")
                && object.get("content").is_some_and(|value| {
                    value.is_null() || value.as_array().is_some_and(Vec::is_empty)
                })
            {
                object.remove("content");
            }
            if let Some(content) = object.get_mut("content").and_then(Value::as_array_mut) {
                for part in content {
                    if part["type"] == "output_text"
                        && let Some(part) = part.as_object_mut()
                    {
                        for field in ["annotations", "logprobs"] {
                            if part.get(field).is_some_and(|value| {
                                value.is_null() || value.as_array().is_some_and(Vec::is_empty)
                            }) {
                                part.remove(field);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
