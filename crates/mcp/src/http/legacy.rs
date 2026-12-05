//! The MCP 2024-11-05 HTTP+SSE framing. rmcp handles HTTP, bounded SSE
//! decoding, OAuth, and the JSON-RPC peer; this transport joins the two URLs.
use super::{Diagnostics, LEGACY_POST_ACK, MAX_SSE_EVENT_SIZE};
use futures_util::{StreamExt, stream::BoxStream};
use http::{HeaderName, HeaderValue};
use rmcp::{
    RoleClient,
    model::{ClientJsonRpcMessage, ServerJsonRpcMessage},
    transport::{
        Transport,
        streamable_http_client::{
            StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse,
        },
    },
};
use std::{borrow::Cow, collections::HashMap, io, sync::Arc};
use tokio_util::sync::{CancellationToken, DropGuard};
use url::Url;

pub(super) struct Legacy<C> {
    client: C,
    endpoint: Arc<str>,
    headers: HashMap<HeaderName, HeaderValue>,
    incoming: Option<BoxStream<'static, Option<ServerJsonRpcMessage>>>,
    stop: CancellationToken,
    _stop_on_drop: DropGuard,
}

impl<C: StreamableHttpClient> Legacy<C> {
    pub(super) async fn open(
        client: C,
        url: Url,
        headers: HashMap<HeaderName, HeaderValue>,
        stop: CancellationToken,
        diagnostics: Diagnostics,
    ) -> Result<Self, StreamableHttpError<C::Error>> {
        let mut events = client
            .get_stream_with_max_sse_event_size(
                url.as_str().into(),
                None,
                None,
                None,
                headers.clone(),
                MAX_SSE_EVENT_SIZE,
            )
            .await?;
        let endpoint = loop {
            let event = events
                .next()
                .await
                .ok_or(StreamableHttpError::UnexpectedEndOfStream)??;
            // Retry/id-only frames do not dispatch a message in SSE.
            if event.event.is_none() && event.data.is_none() {
                continue;
            }
            let endpoint = event
                .data
                .as_deref()
                .filter(|_| event.event.as_deref() == Some("endpoint"))
                .and_then(|path| message_endpoint(&url, path))
                .ok_or(StreamableHttpError::UnexpectedServerResponse(
                    "expected a legacy SSE endpoint event with a same-origin URL".into(),
                ))?;
            break endpoint;
        };
        let incoming = events.filter_map(move |event| {
            let diagnostics = diagnostics.clone();
            async move {
                let result = match event {
                    Ok(event) if matches!(event.event.as_deref(), None | Some("message")) => {
                        let data = event.data?;
                        tokio::task::spawn_blocking(move || {
                            serde_json::from_str::<ServerJsonRpcMessage>(&data)
                        })
                        .await
                        .map_err(|_| "MCP legacy SSE decoder stopped".to_string())
                        .and_then(|result| {
                            result.map_err(|error| format!("invalid MCP SSE message: {error}"))
                        })
                    }
                    Ok(_) => return None,
                    Err(error) => Err(format!("MCP legacy SSE stream failed: {error}")),
                };
                match result {
                    Ok(message) => Some(Some(message)),
                    Err(detail) => {
                        diagnostics.transport("legacy SSE receive", detail).await;
                        Some(None)
                    }
                }
            }
        });
        Ok(Self {
            client,
            endpoint: endpoint.as_str().into(),
            headers,
            incoming: Some(incoming.boxed()),
            _stop_on_drop: stop.clone().drop_guard(),
            stop,
        })
    }

    fn shutdown(&mut self) {
        self.stop.cancel();
        self.incoming.take();
    }
}

fn message_endpoint(url: &Url, path: &str) -> Option<Url> {
    if path.trim().is_empty() || path.len() > 8 * 1024 {
        return None;
    }
    let endpoint = url.join(path).ok()?;
    (endpoint.scheme() == url.scheme()
        && endpoint.origin() == url.origin()
        && endpoint.username().is_empty()
        && endpoint.password().is_none()
        && endpoint.fragment().is_none())
    .then_some(endpoint)
}

impl<C: StreamableHttpClient> Transport<RoleClient> for Legacy<C> {
    type Error = StreamableHttpError<C::Error>;

    fn name() -> Cow<'static, str> {
        "legacy HTTP+SSE".into()
    }

    fn send(
        &mut self,
        message: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let client = self.client.clone();
        let endpoint = self.endpoint.clone();
        let headers = self.headers.clone();
        let stop = self.stop.clone();
        async move {
            // A response on the GET stream can complete the RPC before the
            // server acknowledges its POST. Bound that send independently.
            let post = client.post_message_with_max_sse_event_size(
                endpoint,
                message,
                None,
                None,
                headers,
                MAX_SSE_EVENT_SIZE,
            );
            let result = tokio::select! {
                biased;
                _ = stop.cancelled() => return Err(StreamableHttpError::TransportChannelClosed),
                result = tokio::time::timeout(LEGACY_POST_ACK, post) => result.unwrap_or_else(|_| {
                    Err(StreamableHttpError::Io(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "legacy SSE POST acknowledgment timed out",
                    )))
                }),
            };
            let result = result.and_then(|response| match response {
                StreamableHttpPostResponse::Accepted => Ok(()),
                _ => Err(StreamableHttpError::UnexpectedServerResponse(
                    "expected legacy SSE POST to acknowledge without a JSON-RPC response".into(),
                )),
            });
            if result.is_err() {
                stop.cancel();
            }
            result
        }
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        let stream = self.incoming.as_mut()?;
        let message = tokio::select! {
            biased;
            _ = self.stop.cancelled() => None,
            event = stream.next() => event.flatten(),
        };
        if message.is_none() {
            self.shutdown();
        }
        message
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.shutdown();
        Ok(())
    }
}
