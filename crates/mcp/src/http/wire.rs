//! Select legacy POST acknowledgment framing without changing the SDK's
//! bounded SSE reader or its reactive OAuth wrapper.
use super::MAX_SSE_EVENT_SIZE;
use http::{HeaderName, HeaderValue, StatusCode, header::WWW_AUTHENTICATE};
use rmcp::{
    model::ClientJsonRpcMessage,
    transport::{
        auth::AuthClient,
        common::client_side_sse::BoxedSseResponse,
        streamable_http_client::{
            AuthRequiredError, StreamableHttpClient, StreamableHttpError as Error,
            StreamableHttpPostResponse as Post,
        },
    },
};
use std::{collections::HashMap, sync::Arc};

type Headers = HashMap<HeaderName, HeaderValue>;

pub(super) trait Wire: StreamableHttpClient + Sync {
    fn post_legacy(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        token: Option<String>,
        headers: Headers,
    ) -> impl Future<Output = Result<Post, Error<Self::Error>>> + Send + '_ {
        self.post_message(uri, message, None, token, headers)
    }
}

impl Wire for reqwest::Client {
    async fn post_legacy(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        token: Option<String>,
        headers: Headers,
    ) -> Result<Post, Error<Self::Error>> {
        let mut request = self
            .post(uri.as_ref())
            .headers(headers.into_iter().collect());
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let mut response = request
            .json(&message)
            .send()
            .await
            .map_err(|error| error.without_url())?;
        let status = response.status();
        if status.is_success() {
            return Ok(Post::Accepted);
        }
        if status == StatusCode::UNAUTHORIZED
            && let Some(challenge) = response.headers().get(WWW_AUTHENTICATE)
        {
            let challenge = challenge.to_str().map_err(|_| {
                Error::UnexpectedServerResponse(
                    "HTTP 401 Unauthorized: invalid authentication challenge".into(),
                )
            })?;
            return Err(Error::AuthRequired(AuthRequiredError::new(
                challenge.into(),
            )));
        }
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            return Err(Error::UnexpectedServerResponse(
                format!("HTTP {status}").into(),
            ));
        }
        // Unlike Streamable HTTP, this body is useful only as diagnostic data.
        const MAX_BODY: usize = 1024 * 1024;
        let mut detail = Vec::new();
        let mut note = "";
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    let remaining = MAX_BODY - detail.len();
                    detail.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                    if chunk.len() > remaining {
                        note = " [legacy POST error body truncated at 1 MiB]";
                        break;
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    note = " [failed to read the complete legacy POST error body]";
                    break;
                }
            }
        }
        Err(Error::UnexpectedServerResponse(
            format!("HTTP {status}: {}{note}", String::from_utf8_lossy(&detail)).into(),
        ))
    }
}

#[derive(Clone)]
pub(super) struct Client<C> {
    inner: C,
    legacy: bool,
}

impl<C> Client<C> {
    pub(super) fn new(inner: C) -> Self {
        Self {
            inner,
            legacy: false,
        }
    }
}

pub(super) trait SelectLegacy: StreamableHttpClient {
    fn use_legacy(&mut self);
}

impl<C: Wire> SelectLegacy for Client<C> {
    fn use_legacy(&mut self) {
        self.legacy = true;
    }
}

impl<C: Wire> SelectLegacy for AuthClient<Client<C>> {
    fn use_legacy(&mut self) {
        self.http_client.use_legacy();
    }
}

impl<C: Wire> StreamableHttpClient for Client<C> {
    type Error = C::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        token: Option<String>,
        headers: Headers,
    ) -> Result<Post, Error<Self::Error>> {
        self.post_message_with_max_sse_event_size(
            uri,
            message,
            session,
            token,
            headers,
            MAX_SSE_EVENT_SIZE,
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        token: Option<String>,
        headers: Headers,
        limit: usize,
    ) -> Result<Post, Error<Self::Error>> {
        if self.legacy {
            self.inner.post_legacy(uri, message, token, headers).await
        } else {
            self.inner
                .post_message_with_max_sse_event_size(uri, message, session, token, headers, limit)
                .await
        }
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session: Option<Arc<str>>,
        last_id: Option<String>,
        token: Option<String>,
        headers: Headers,
    ) -> Result<BoxedSseResponse, Error<Self::Error>> {
        self.inner
            .get_stream(uri, session, last_id, token, headers)
            .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session: Option<Arc<str>>,
        last_id: Option<String>,
        token: Option<String>,
        headers: Headers,
        limit: usize,
    ) -> Result<BoxedSseResponse, Error<Self::Error>> {
        self.inner
            .get_stream_with_max_sse_event_size(uri, session, last_id, token, headers, limit)
            .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session: Arc<str>,
        token: Option<String>,
        headers: Headers,
    ) -> Result<(), Error<Self::Error>> {
        self.inner
            .delete_session(uri, session, token, headers)
            .await
    }
}
